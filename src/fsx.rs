//! Filesystem helpers: symlink policy, atomic writes, deterministic
//! directory walks, and cleanup of emptied directories.
//!
//! Safety policy for every project-relative path: the base directory
//! (project root, or the destination of `render --out`) is the trust
//! boundary, and no component *below* it may be a symlink. Reads and
//! removals also refuse a symlinked final component; writes replace it
//! by renaming a temporary file into place, which never follows the link.
//! Project-owned writes stage their temporaries inside `.tack/` so the
//! reserved-tree ignore rule covers them. Components are re-checked
//! immediately before the renaming mutation to shrink path-replacement races.

use anyhow::{Context, Result, bail, ensure};
use std::fs::{self, File};
use std::io::Write as _;
use std::path::{Path, PathBuf};

/// Read a file's bytes, returning `None` when it does not exist.
pub fn read_optional(path: &Path) -> Result<Option<Vec<u8>>> {
    match fs::read(path) {
        Ok(bytes) => Ok(Some(bytes)),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(err).with_context(|| format!("failed to read `{}`", path.display())),
    }
}

/// Refuse to traverse symlinked path components below `base`.
///
/// `rel` must be a `/`-separated path with no empty, `.`, `..`, or
/// NUL components — anything else fails loudly, which also protects
/// against escapes through a hand-edited `.tack/tack.manifest`. `base` itself
/// is never inspected: it was chosen by the user or the caller and
/// may legitimately be reached through symlinks above it.
///
/// `include_final` decides whether the last component may be a
/// symlink: reads and removals reject it, because they would follow
/// or delete through the link; writes handle it separately by
/// renaming a sibling file over the link, which never follows it.
/// A missing component ends the scan: nothing below it can exist
/// yet, so no symlink can hide there.
pub fn refuse_symlinks(base: &Path, rel: &str, what: &str, include_final: bool) -> Result<()> {
    let components: Vec<&str> = rel.split('/').collect();
    // Syntax first: every component must be safe, even ones below a
    // missing path, so a bad tail can never slip through an early exit.
    for component in &components {
        ensure!(
            !component.is_empty() && *component != "." && *component != "..",
            "{what} `{rel}` is not a safe project-relative path"
        );
        ensure!(
            !component.contains('\0'),
            "{what} `{rel}` contains a NUL byte"
        );
    }
    let last = components.len() - 1;
    let mut path = base.to_path_buf();
    for (index, component) in components.iter().enumerate() {
        if !include_final && index == last {
            break;
        }
        path.push(component);
        match fs::symlink_metadata(&path) {
            Ok(meta) => ensure!(
                !meta.is_symlink(),
                "{what} `{rel}` passes through the symlink `{}`; \
                 refusing to follow symlinks below the project root",
                path.display()
            ),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(err) => {
                return Err(err).with_context(|| format!("failed to inspect `{}`", path.display()));
            }
        }
    }
    Ok(())
}

/// Resolve a path while allowing its final components to be absent. Existing
/// ancestors are canonicalized, so symlinked paths cannot hide a destination
/// inside a reserved tree.
pub fn canonicalize_allow_missing(path: &Path) -> Result<PathBuf> {
    let absolute = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()
            .with_context(|| "failed to determine the working directory")?
            .join(path)
    };
    let mut existing = absolute.clone();
    let mut missing = Vec::new();
    loop {
        match fs::canonicalize(&existing) {
            Ok(mut resolved) => {
                for component in missing.into_iter().rev() {
                    resolved.push(component);
                }
                return Ok(resolved);
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                let name = PathBuf::from(
                    existing
                        .file_name()
                        .ok_or_else(|| anyhow::anyhow!("cannot resolve `{}`", path.display()))?,
                );
                missing.push(name);
                if !existing.pop() {
                    return Ok(crate::paths::normalize_absolute(&absolute));
                }
            }
            Err(err) => {
                return Err(err).with_context(|| format!("failed to resolve `{}`", path.display()));
            }
        }
    }
}

/// Ensure `base.join(rel)` is absent or a real directory, never a symlink.
/// Returns whether the directory exists.
pub fn real_dir_optional(base: &Path, rel: &str, what: &str) -> Result<bool> {
    refuse_symlinks(base, rel, what, true)?;
    let path = base.join(rel);
    match fs::symlink_metadata(&path) {
        Ok(meta) => {
            ensure!(
                meta.is_dir() && !meta.is_symlink(),
                "{what} `{}` must be a real directory, not a symlink or other file",
                path.display()
            );
            Ok(true)
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(err) => Err(err).with_context(|| format!("failed to inspect `{}`", path.display())),
    }
}

/// Ensure a real directory exists, creating it when absent.
pub fn ensure_real_dir(base: &Path, rel: &str, what: &str) -> Result<()> {
    if !real_dir_optional(base, rel, what)? {
        let path = base.join(rel);
        fs::create_dir(&path).with_context(|| format!("failed to create `{}`", path.display()))?;
        ensure!(
            real_dir_optional(base, rel, what)?,
            "{what} `{}` was not created",
            path.display()
        );
    }
    Ok(())
}

/// Remove regular atomic-write temporary files from a real directory.
/// Symlinks and other file types are refused rather than followed or
/// deleted. Returns the number of files removed.
pub fn cleanup_atomic_temporaries(base: &Path, rel: &str, what: &str) -> Result<usize> {
    if !real_dir_optional(base, rel, what)? {
        return Ok(0);
    }
    let dir = base.join(rel);
    let mut removed = 0usize;
    for entry in read_dir_sorted(&dir)? {
        let name = entry.file_name();
        let Some(name) = name.to_str() else {
            continue;
        };
        if !crate::paths::is_atomic_temporary_name(name) {
            continue;
        }
        let file_type = entry
            .file_type()
            .with_context(|| format!("failed to inspect `{}`", entry.path().display()))?;
        ensure!(
            file_type.is_file() && !file_type.is_symlink(),
            "atomic temporary `{}` is not a regular file; refusing to remove it",
            entry.path().display()
        );
        fs::remove_file(entry.path())
            .with_context(|| format!("failed to remove `{}`", entry.path().display()))?;
        removed += 1;
    }
    Ok(removed)
}

/// Write bytes to `base.join(rel)` atomically: a sibling temporary
/// file is written and renamed into place. Missing parent directories
/// are created. The path components below `base` are checked for
/// symlinks before the directories are created and re-checked
/// immediately before the rename.
pub fn write_atomic_under(
    base: &Path,
    rel: &str,
    what: &str,
    bytes: &[u8],
    executable: bool,
) -> Result<()> {
    write_atomic_under_impl(base, rel, what, bytes, executable, false)
}

/// Atomically write a state file, refusing even a symlinked final component.
/// State files are tool-owned and must never be replaced through a link.
pub fn write_atomic_state_under(base: &Path, rel: &str, what: &str, bytes: &[u8]) -> Result<()> {
    write_atomic_under_impl(base, rel, what, bytes, false, true)
}

/// Create a unique atomic temporary beside a destination or inside `.tack`.
fn create_atomic_temporary(dir: &Path, stem: &str) -> Result<(PathBuf, File)> {
    static NEXT_TEMP: std::sync::Mutex<std::collections::BTreeMap<(PathBuf, String), usize>> =
        std::sync::Mutex::new(std::collections::BTreeMap::new());
    let mut counters = NEXT_TEMP
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let counter = counters
        .entry((dir.to_path_buf(), stem.to_string()))
        .or_default();
    for _ in 0..128 {
        let serial = *counter;
        *counter += 1;
        let path = dir.join(format!(".{stem}.tack-tmp-{}-{serial}", std::process::id()));
        match fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&path)
        {
            Ok(file) => return Ok((path, file)),
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(err) => {
                return Err(err)
                    .with_context(|| format!("failed to create temporary `{}`", path.display()));
            }
        }
    }
    bail!(
        "failed to allocate a unique atomic temporary in `{}`",
        dir.display()
    )
}

fn write_atomic_under_impl(
    base: &Path,
    rel: &str,
    what: &str,
    bytes: &[u8],
    executable: bool,
    reject_final_symlink: bool,
) -> Result<()> {
    refuse_symlinks(base, rel, what, reject_final_symlink)?;
    let dest = base.join(rel);
    if let Some(parent) = dest.parent() {
        fs::create_dir_all(parent)
            .with_context(|| format!("failed to create `{}`", parent.display()))?;
    }
    refuse_symlinks(base, rel, what, reject_final_symlink)?;
    let name = dest
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("file");
    let parent = dest
        .parent()
        .expect("a project-relative destination has a parent");
    let (tmp, mut file) = create_atomic_temporary(parent, name)?;
    let result = (|| {
        file.write_all(bytes)
            .with_context(|| format!("failed to write `{}`", tmp.display()))?;
        drop(file);
        set_executable(&tmp, executable)?;
        Ok(())
    })();
    if let Err(err) = result {
        let _ = fs::remove_file(&tmp);
        return Err(err);
    }
    // Re-check the components immediately before the mutation so a swapped-in
    // symlink is caught before the rename.
    refuse_symlinks(base, rel, what, reject_final_symlink)?;
    if let Err(err) = fs::rename(&tmp, &dest) {
        let _ = fs::remove_file(&tmp);
        return Err(err).with_context(|| format!("failed to move `{}` into place", tmp.display()));
    }
    Ok(())
}

/// Atomically write a project-owned file using a temporary inside `.tack/`.
/// This keeps every project-write temporary covered by `.tack/.gitignore`
/// while the final rename still lands at the exact requested path. When the
/// destination is on another filesystem, fall back to a destination-sibling
/// temporary; local-input exclusions recognize that precise numeric temporary
/// name so a crash cannot change a project-root snapshot.
pub fn write_atomic_project_under(
    root: &Path,
    rel: &str,
    what: &str,
    bytes: &[u8],
    executable: bool,
) -> Result<()> {
    ensure_real_dir(root, crate::paths::TACK_DIR, "state directory")?;
    crate::paths::ensure_not_reserved(rel, what)?;
    refuse_symlinks(root, rel, what, false)?;
    let dest = root.join(rel);
    if let Some(parent) = dest.parent() {
        fs::create_dir_all(parent)
            .with_context(|| format!("failed to create `{}`", parent.display()))?;
    }
    refuse_symlinks(root, rel, what, false)?;

    let (tmp, mut file) = create_atomic_temporary(&crate::paths::tack_dir(root), "write")?;
    let result = (|| {
        file.write_all(bytes)
            .with_context(|| format!("failed to write `{}`", tmp.display()))?;
        drop(file);
        set_executable(&tmp, executable)?;
        refuse_symlinks(root, rel, what, false)?;
        match fs::rename(&tmp, &dest) {
            Ok(()) => Ok(()),
            Err(err) if err.kind() == std::io::ErrorKind::CrossesDevices => {
                let _ = fs::remove_file(&tmp);
                write_atomic_under(root, rel, what, bytes, executable)
            }
            Err(err) => {
                Err(err).with_context(|| format!("failed to move `{}` into place", tmp.display()))
            }
        }
    })();
    if result.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    result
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

/// Remove the file at `base.join(rel)` and prune now-empty parent
/// directories up to (but not including) `base`.
///
/// The path must resolve to a regular file below `base` with no
/// symlinked components: removal never follows or deletes through a
/// link, and each directory is re-verified as a real directory
/// immediately before it is pruned.
pub fn remove_under(base: &Path, rel: &str, what: &str) -> Result<()> {
    refuse_symlinks(base, rel, what, true)?;
    let path = base.join(rel);
    match fs::symlink_metadata(&path) {
        Ok(meta) if meta.is_file() => {
            fs::remove_file(&path)
                .with_context(|| format!("failed to remove `{}`", path.display()))?;
        }
        Ok(_) => bail!("{what} `{rel}` is not a regular file; refusing to remove it"),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
        Err(err) => {
            return Err(err).with_context(|| format!("failed to inspect `{}`", path.display()));
        }
    }
    let mut dir = path.parent();
    while let Some(current) = dir {
        if current == base {
            break;
        }
        // Re-verify the directory before pruning it: never remove a
        // symlink, and never remove anything a race may have swapped in.
        match fs::symlink_metadata(current) {
            Ok(meta) if meta.is_dir() => {}
            _ => break,
        }
        let empty = match fs::read_dir(current) {
            Ok(mut entries) => entries.next().is_none(),
            Err(_) => break,
        };
        if !empty {
            break;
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
        write_atomic_under(dir.path(), "nested/file.txt", "output", b"hello", false).unwrap();
        assert_eq!(
            fs::read(dir.path().join("nested/file.txt")).unwrap(),
            b"hello"
        );
        write_atomic_under(dir.path(), "nested/file.txt", "output", b"again", false).unwrap();
        assert_eq!(
            fs::read(dir.path().join("nested/file.txt")).unwrap(),
            b"again"
        );
    }

    #[test]
    fn write_atomic_sets_executable_bit() {
        let dir = tempfile::tempdir().unwrap();
        write_atomic_under(dir.path(), "run.sh", "output", b"#!/bin/sh\n", true).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert!(
                fs::metadata(dir.path().join("run.sh"))
                    .unwrap()
                    .permissions()
                    .mode()
                    & 0o111
                    != 0
            );
        }
    }

    #[test]
    fn refuse_symlinks_rejects_component_links() {
        let dir = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        fs::write(outside.path().join("real.txt"), b"outside").unwrap();
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(outside.path(), dir.path().join("linked")).unwrap();
            std::os::unix::fs::symlink(
                outside.path().join("real.txt"),
                dir.path().join("final.txt"),
            )
            .unwrap();
        }

        // A symlinked ancestor is always refused, whatever the final policy.
        assert!(refuse_symlinks(dir.path(), "linked/real.txt", "output", false).is_err());
        assert!(refuse_symlinks(dir.path(), "linked/real.txt", "output", true).is_err());
        // A symlinked final component is refused only when included:
        // writes replace it by renaming over the link, never through it.
        assert!(refuse_symlinks(dir.path(), "final.txt", "output", false).is_ok());
        assert!(refuse_symlinks(dir.path(), "final.txt", "output", true).is_err());
        // Missing paths are fine.
        assert!(refuse_symlinks(dir.path(), "missing/depth/file.txt", "output", true).is_ok());
    }

    #[test]
    fn refuse_symlinks_rejects_unsafe_paths() {
        let dir = tempfile::tempdir().unwrap();
        assert!(refuse_symlinks(dir.path(), "../escape", "output", true).is_err());
        assert!(refuse_symlinks(dir.path(), "a//b", "output", true).is_err());
        assert!(refuse_symlinks(dir.path(), "a/./b", "output", true).is_err());
        assert!(refuse_symlinks(dir.path(), "", "output", true).is_err());
    }

    #[test]
    fn writes_never_follow_symlinked_parents() {
        let dir = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(outside.path(), dir.path().join("out")).unwrap();

        let error = write_atomic_under(dir.path(), "out/file.txt", "output", b"x", false)
            .expect_err("a symlinked parent must be refused");
        assert!(
            format!("{error:#}").contains("symlink"),
            "the error should name the symlink: {error:#}"
        );
        assert!(!outside.path().join("file.txt").exists());
    }

    #[test]
    fn removal_never_follows_symlinks() {
        let dir = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        fs::write(outside.path().join("real.txt"), b"outside").unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(outside.path().join("real.txt"), dir.path().join("link.txt"))
            .unwrap();

        let error = remove_under(dir.path(), "link.txt", "output")
            .expect_err("removing through a symlink must be refused");
        assert!(
            format!("{error:#}").contains("symlink"),
            "the error should name the symlink: {error:#}"
        );
        assert!(outside.path().join("real.txt").exists());
    }

    #[test]
    fn remove_under_prunes_emptied_parents() {
        let dir = tempfile::tempdir().unwrap();
        write_atomic_under(dir.path(), "a/b/c.txt", "output", b"x", false).unwrap();
        remove_under(dir.path(), "a/b/c.txt", "output").unwrap();
        assert!(!dir.path().join("a/b").exists());
        assert!(dir.path().exists());
    }

    #[test]
    fn real_directories_must_not_be_symlinks_or_files() {
        let dir = tempfile::tempdir().unwrap();
        assert!(!real_dir_optional(dir.path(), ".tack", "state directory").unwrap());
        ensure_real_dir(dir.path(), ".tack", "state directory").unwrap();
        assert!(real_dir_optional(dir.path(), ".tack", "state directory").unwrap());
        fs::write(dir.path().join("file"), b"x").unwrap();
        assert!(real_dir_optional(dir.path(), "file", "state directory").is_err());
        #[cfg(unix)]
        {
            let outside = tempfile::tempdir().unwrap();
            std::os::unix::fs::symlink(outside.path(), dir.path().join("linked")).unwrap();
            assert!(real_dir_optional(dir.path(), "linked", "state directory").is_err());
        }
    }

    #[test]
    fn state_writes_reject_final_symlinks() {
        let dir = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let target = outside.path().join("state");
        fs::write(&target, b"outside").unwrap();
        #[cfg(unix)]
        {
            ensure_real_dir(dir.path(), ".tack", "state directory").unwrap();
            std::os::unix::fs::symlink(&target, dir.path().join(".tack/tack.lock")).unwrap();
            let error =
                write_atomic_state_under(dir.path(), ".tack/tack.lock", "lock file", b"inside")
                    .unwrap_err();
            assert!(format!("{error:#}").contains("symlink"));
            assert_eq!(fs::read(&target).unwrap(), b"outside");
        }
    }

    #[test]
    fn atomic_writes_do_not_follow_stale_temp_symlinks() {
        let dir = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let target = outside.path().join("target");
        fs::write(&target, b"outside").unwrap();
        #[cfg(unix)]
        {
            let tmp = dir
                .path()
                .join(format!(".state.tack-tmp-{}-0", std::process::id()));
            std::os::unix::fs::symlink(&target, &tmp).unwrap();
            write_atomic_state_under(dir.path(), "state", "state", b"inside").unwrap();
            assert_eq!(fs::read(dir.path().join("state")).unwrap(), b"inside");
            assert_eq!(fs::read(&target).unwrap(), b"outside");
            assert!(std::fs::symlink_metadata(&tmp).unwrap().is_symlink());
        }
    }

    #[test]
    fn stale_regular_temporaries_do_not_block_future_writes() {
        let dir = tempfile::tempdir().unwrap();
        let stale = dir
            .path()
            .join(format!(".state.tack-tmp-{}", std::process::id()));
        fs::write(&stale, b"stale").unwrap();
        write_atomic_state_under(dir.path(), "state", "state", b"inside").unwrap();
        assert_eq!(fs::read(dir.path().join("state")).unwrap(), b"inside");
        assert_eq!(fs::read(&stale).unwrap(), b"stale");
    }

    #[test]
    fn cleanup_preserves_unrelated_temp_like_names() {
        let dir = tempfile::tempdir().unwrap();
        ensure_real_dir(dir.path(), ".tack", "state directory").unwrap();
        fs::write(dir.path().join(".tack/.config.tack-tmp-backup"), b"keep").unwrap();
        fs::write(
            dir.path().join(".tack/.tack.lock.tack-tmp-123-4"),
            b"remove",
        )
        .unwrap();
        assert_eq!(
            cleanup_atomic_temporaries(dir.path(), ".tack", "state directory").unwrap(),
            1
        );
        assert_eq!(
            fs::read(dir.path().join(".tack/.config.tack-tmp-backup")).unwrap(),
            b"keep"
        );
        assert!(!dir.path().join(".tack/.tack.lock.tack-tmp-123-4").exists());
    }

    #[test]
    fn project_writes_keep_temporaries_in_the_reserved_tree() {
        let dir = tempfile::tempdir().unwrap();
        write_atomic_project_under(dir.path(), "vendor/file.txt", "output", b"hello", false)
            .unwrap();
        assert_eq!(
            fs::read(dir.path().join("vendor/file.txt")).unwrap(),
            b"hello"
        );
        assert!(dir.path().join(".tack").is_dir());
        assert!(!dir.path().join("vendor/.file.txt.tack-tmp-123").exists());
        let leftovers: Vec<_> = fs::read_dir(dir.path().join(".tack"))
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        assert!(
            leftovers.is_empty(),
            "temporary files should be renamed away"
        );
    }
}
