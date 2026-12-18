//! Filesystem helpers: symlink policy, atomic writes, deterministic
//! directory walks, and cleanup of emptied directories.
//!
//! Safety policy for every project-relative path: the base directory
//! (project root, or the destination of `render --out`) is the trust
//! boundary, and no component *below* it may be a symlink. Reads and
//! removals also refuse a symlinked final component; writes replace it
//! by renaming a sibling temporary file into place, which never
//! follows the link. Components are re-checked immediately before the
//! renaming mutation to shrink path-replacement races.

use anyhow::{Context, Result, bail, ensure};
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

/// Refuse to traverse symlinked path components below `base`.
///
/// `rel` must be a `/`-separated path with no empty, `.`, `..`, or
/// NUL components — anything else fails loudly, which also protects
/// against escapes through a hand-edited `tack.manifest`. `base` itself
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
    refuse_symlinks(base, rel, what, false)?;
    let dest = base.join(rel);
    if let Some(parent) = dest.parent() {
        fs::create_dir_all(parent)
            .with_context(|| format!("failed to create `{}`", parent.display()))?;
    }
    refuse_symlinks(base, rel, what, false)?;
    let name = dest
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("file");
    let tmp = dest.with_file_name(format!(".{name}.tack-tmp-{}", std::process::id()));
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
            // Re-check the components immediately before the mutation
            // so a swapped-in symlink is caught before the rename.
            refuse_symlinks(base, rel, what, false)?;
            fs::rename(&tmp, &dest)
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
}
