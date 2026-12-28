use std::{
    os::windows::ffi::OsStrExt,
    path::{Component, Path, PathBuf, Prefix},
    ptr,
};

use ::windows::{
    Win32::{
        System::{
            Com::{CoTaskMemFree, IDataObject},
            Ole::{DROPEFFECT_COPY, DROPEFFECT_MOVE, OleInitialize, OleUninitialize},
        },
        UI::{
            Shell::{BHID_DataObject, Common::ITEMIDLIST, SHCreateShellItemArrayFromIDLists, SHDoDragDrop, SHParseDisplayName},
            Input::KeyboardAndMouse::GetActiveWindow,
        },
    },
    core::PCWSTR,
};
use anyhow::{Context, Result};

struct OleApartment;

impl OleApartment {
    fn new() -> Result<Self> {
        // OLE's modal drag loop must run on the UI thread in a single-threaded apartment.
        unsafe { OleInitialize(None) }.context("initializing Windows drag and drop")?;
        Ok(Self)
    }
}

impl Drop for OleApartment {
    fn drop(&mut self) {
        // Balance every successful OleInitialize, including an already initialized apartment.
        unsafe { OleUninitialize() };
    }
}

struct ShellPath(*mut ITEMIDLIST);

impl Drop for ShellPath {
    fn drop(&mut self) {
        // SHParseDisplayName allocates the list with the COM task allocator.
        unsafe { CoTaskMemFree(Some(self.0.cast())) };
    }
}

fn shell_path_wide(path: &Path) -> Vec<u16> {
    let mut wide: Vec<_> = path.as_os_str().encode_wide().collect();
    // Use normal Shell spellings for verbatim drive and UNC paths. Preserve the
    // UTF-16 spelling and do not resolve symlinks to a different file to move.
    if let Some(Component::Prefix(prefix)) = path.components().next() {
        match prefix.kind() {
            Prefix::VerbatimDisk(_) => { wide.drain(..4); }
            Prefix::VerbatimUNC(..) => { wide.drain(2..8); }
            _ => {}
        }
    }
    wide.push(0);
    wide
}

fn shell_data_object(paths: &[PathBuf]) -> Result<IDataObject> {
    anyhow::ensure!(!paths.is_empty(), "No files to drag");
    let items = paths.iter().map(|path| -> Result<_> {
        let absolute = std::path::absolute(path).with_context(|| format!("resolving {}", path.display()))?;
        let wide = shell_path_wide(&absolute);
        anyhow::ensure!(!wide[..wide.len() - 1].contains(&0), "Invalid path: {}", path.display());
        let mut item = ShellPath(ptr::null_mut());
        // The UTF-16 string is NUL terminated and remains live for the call.
        unsafe { SHParseDisplayName(PCWSTR(wide.as_ptr()), None, &mut item.0, 0, None) }
            .with_context(|| format!("finding {} in the Windows Shell", path.display()))?;
        Ok(item)
    }).collect::<Result<Vec<_>>>()?;
    let lists: Vec<_> = items.iter().map(|item| item.0.cast_const()).collect();
    // The lists stay alive while the Shell builds the array and its data object.
    let array = unsafe { SHCreateShellItemArrayFromIDLists(&lists) }?;
    // The Shell supplies standard formats, including CF_HDROP for browsers.
    unsafe { array.BindToHandler(None, &BHID_DataObject) }.context("creating the Windows file payload")
}

/// Returns whether the destination reported a move, so the grid can rescan.
pub fn drag_files(paths: &[PathBuf]) -> Result<bool> {
    let _ole = OleApartment::new()?;
    let data = shell_data_object(paths)?;
    // The Shell provides the default drop source and handles the file transfer.
    // Let the destination and current Ctrl/Shift state negotiate Copy or Move;
    // do not copy or delete files ourselves, even when it reports a move.
    let effect = unsafe { SHDoDragDrop(GetActiveWindow(), &data, None, DROPEFFECT_COPY | DROPEFFECT_MOVE) }
        .context("starting Windows drag and drop")?;
    Ok(effect.0 & DROPEFFECT_MOVE.0 != 0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use ::windows::Win32::{
        System::{Com::{DVASPECT_CONTENT, FORMATETC, TYMED_HGLOBAL}, Ole::{CF_HDROP, ReleaseStgMedium}},
        UI::Shell::{DragQueryFileW, HDROP},
    };
    use std::{ffi::OsString, os::windows::ffi::OsStringExt};
    use crate::test_fixtures::TempDir;

    #[test]
    fn shell_exposes_single_and_multiple_original_paths_as_hdrop() {
        let dir = TempDir::new(&std::env::temp_dir());
        let paths = [dir.write("one file.png", b"one"), dir.write("zweité.png", b"two")];
        let _ole = OleApartment::new().unwrap();
        for count in [1, 2] {
            let data = shell_data_object(&paths[..count]).unwrap();
            let format = FORMATETC {
                cfFormat: CF_HDROP.0,
                ptd: ptr::null_mut(),
                dwAspect: DVASPECT_CONTENT.0,
                lindex: -1,
                tymed: TYMED_HGLOBAL.0 as u32,
            };
            let mut medium = unsafe { data.GetData(&format) }.unwrap();
            let drop = HDROP(unsafe { medium.u.hGlobal }.0 as isize);
            let files: Vec<_> = (0..unsafe { DragQueryFileW(drop, u32::MAX, None) }).map(|i| {
                let size = unsafe { DragQueryFileW(drop, i, None) };
                let mut buf = vec![0; size as usize + 1];
                let written = unsafe { DragQueryFileW(drop, i, Some(&mut buf)) };
                PathBuf::from(OsString::from_wide(&buf[..written as usize]))
            }).collect();
            unsafe { ReleaseStgMedium(&mut medium) };
            assert_eq!(files, paths[..count]);
        }
    }

    #[test]
    fn shell_path_normalizes_verbatim_drive_and_unc_without_losing_unicode() {
        for (verbatim, normal) in [(r"\\?\C:\Bilder\Grün.png", r"C:\Bilder\Grün.png"),
            (r"\\?\UNC\server\share\Grün.png", r"\\server\share\Grün.png")] {
            assert_eq!(shell_path_wide(Path::new(verbatim)), shell_path_wide(Path::new(normal)));
        }
    }
}
