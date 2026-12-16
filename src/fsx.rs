//! Filesystem helpers: atomic writes, deterministic directory walks, and
//! cleanup of emptied directories.

use anyhow::{Context, Result};
use std::fs;
use std::io::Write as _;
use std::path::Path;

/// Read a file's bytes, returning `None` when it does not exist.
pub fn read_optional(path: &Path) -> Result<Option<Vec<u8>>> {
    match fs::read(path) {
        Ok(bytes) => Ok(Some(bytes)),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(err).with_context(|| format!("failed to read `{}`", path.display())),
    }
}

/// Write bytes to `path` atomically: a sibling temporary file is written
/// and renamed into place. Missing parent directories are created.
pub fn write_atomic(path: &Path, bytes: &[u8], executable: bool) -> Result<()> {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent)
            .with_context(|| format!("failed to create `{}`", parent.display()))?;
    }
    let name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("file");
    let tmp = path.with_file_name(format!(".{name}.am-tmp-{}", std::process::id()));
    let result = (|| {
        let mut file = fs::File::create(&tmp)
            .with_context(|| format!("failed to create `{}`", tmp.display()))?;
        file.write_all(bytes)
            .with_context(|| format!("failed to write `{}`", tmp.display()))?;
        drop(file);
        set_executable(&tmp, executable)?;
        Ok(())
    })();
    match result {
        Ok(()) => {
            fs::rename(&tmp, path)
                .with_context(|| format!("failed to move `{}` into place", tmp.display()))?;
            Ok(())
        }
        Err(err) => {
            let _ = fs::remove_file(&tmp);
            Err(err)
        }
    }
}

/// Set or clear the executable bits on a file.
pub fn set_executable(path: &Path, executable: bool) -> Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = if executable { 0o755 } else { 0o644 };
        fs::set_permissions(path, fs::Permissions::from_mode(mode))
            .with_context(|| format!("failed to set permissions on `{}`", path.display()))?;
    }
    #[cfg(not(unix))]
    let _ = (path, executable);
    Ok(())
}

/// List the entries of a directory sorted by name.
pub fn read_dir_sorted(dir: &Path) -> Result<Vec<fs::DirEntry>> {
    let mut entries: Vec<fs::DirEntry> = fs::read_dir(dir)
        .with_context(|| format!("failed to read directory `{}`", dir.display()))?
        .collect::<std::io::Result<_>>()
        .with_context(|| format!("failed to read directory `{}`", dir.display()))?;
    entries.sort_by_key(|entry| entry.file_name());
    Ok(entries)
}

/// Whether a path exists and is a directory.
pub fn is_dir(path: &Path) -> bool {
    path.is_dir()
}

/// Remove a file if it exists, then remove now-empty parent directories up
/// to (but not including) `stop`.
pub fn remove_file_and_prune(path: &Path, stop: &Path) -> Result<()> {
    if path.exists() {
        fs::remove_file(path).with_context(|| format!("failed to remove `{}`", path.display()))?;
    }
    let mut dir = path.parent();
    while let Some(current) = dir {
        if current == stop {
            break;
        }
        if !current.is_dir() {
            break;
        }
        if fs::read_dir(current).is_ok() {
            match fs::read_dir(current) {
                Ok(mut entries) => {
                    if entries.next().is_some() {
                        break;
                    }
                }
                Err(_) => break,
            }
        }
        fs::remove_dir(current)
            .with_context(|| format!("failed to remove `{}`", current.display()))?;
        dir = current.parent();
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn write_atomic_round_trips() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("nested/file.txt");
        write_atomic(&path, b"hello", false).unwrap();
        assert_eq!(fs::read(&path).unwrap(), b"hello");
        write_atomic(&path, b"again", false).unwrap();
        assert_eq!(fs::read(&path).unwrap(), b"again");
    }

    #[test]
    fn write_atomic_sets_executable_bit() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("run.sh");
        write_atomic(&path, b"#!/bin/sh\n", true).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert!(fs::metadata(&path).unwrap().permissions().mode() & 0o111 != 0);
        }
    }

    #[test]
    fn remove_file_and_prune_empties_parents() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a/b/c.txt");
        write_atomic(&path, b"x", false).unwrap();
        remove_file_and_prune(&path, dir.path()).unwrap();
        assert!(!path.exists());
        assert!(!dir.path().join("a/b").exists());
        assert!(dir.path().exists());
    }
}
