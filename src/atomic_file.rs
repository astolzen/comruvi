use std::{
    fs::{self, File, OpenOptions},
    io::ErrorKind,
    path::Path,
    sync::atomic::{AtomicU64, Ordering},
};

use anyhow::{Context, Result};

/// Write next to the destination and publish only a complete file.
pub fn replace(path: &Path, write: impl FnOnce(&mut File) -> Result<()>) -> Result<()> {
    static NEXT_TEMP: AtomicU64 = AtomicU64::new(0);
    let parent = path.parent().filter(|dir| !dir.as_os_str().is_empty()).unwrap_or(Path::new("."));
    fs::create_dir_all(parent).with_context(|| format!("creating {}", parent.display()))?;
    let (temp, mut file) = loop {
        let id = NEXT_TEMP.fetch_add(1, Ordering::Relaxed);
        let temp = parent.join(format!(".comruvi-{}-{id}.tmp", std::process::id()));
        match OpenOptions::new().write(true).create_new(true).open(&temp) {
            Ok(file) => break (temp, file),
            Err(error) if error.kind() == ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(error).with_context(|| format!("creating {}", temp.display())),
        }
    };
    let written = write(&mut file).with_context(|| format!("writing {}", temp.display()));
    drop(file);
    let result = written.and_then(|()| {
        fs::rename(&temp, path).with_context(|| format!("replacing {}", path.display()))
    });
    if result.is_err() {
        let _ = fs::remove_file(&temp);
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use crate::test_fixtures::TempDir;

    #[test]
    fn replacement_preserves_existing_file_until_success() {
        let dir = TempDir::new(&std::env::temp_dir());
        let path = dir.write("config.toml", b"old");
        assert!(replace(&path, |file| {
            file.write_all(b"partial")?;
            anyhow::bail!("simulated failed write")
        }).is_err());
        assert_eq!(fs::read(&path).unwrap(), b"old");
        replace(&path, |file| Ok(file.write_all(b"new")?)).unwrap();
        assert_eq!(fs::read(&path).unwrap(), b"new");
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);
    }
}
