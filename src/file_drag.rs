//! Drag original files to the desktop or to applications such as ComfyUI.

#[cfg(not(windows))]
use std::path::PathBuf;

#[cfg(windows)]
mod windows;
#[cfg(windows)]
pub use windows::drag_files;

#[cfg(not(windows))]
pub fn drag_files(paths: &[PathBuf]) -> anyhow::Result<bool> {
    // eframe/winit has no GTK source window. Keep the existing Linux fallback.
    #[cfg(target_os = "linux")]
    if let Some(folder) = paths.first().and_then(|path| path.parent()) {
        std::process::Command::new("xdg-open").arg(folder).spawn()?;
        anyhow::bail!("Opened source folder — drag the files from the file manager.");
    }
    let _ = paths;
    anyhow::bail!("Native drag-out is not supported on this OS. Drag the files from your file manager.");
}
