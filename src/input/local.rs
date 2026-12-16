//! Local filesystem inputs.
//!
//! Paths may be relative or absolute; relative paths resolve from the
//! project root. Every local input is locked with a deterministic SHA-256
//! tree hash covering sorted relative paths, file bytes, and executable
//! bits. Empty directories are ignored. Inputs must be directories of
//! regular files: symlinks and other special files fail loudly.

use anyhow::{Context as _, Result, bail, ensure};
use std::collections::BTreeMap;
use std::path::Path;

use super::{Exclusions, Snapshot, SnapshotFile};
use crate::hash::TreeHash;

/// Materialize a local input directory into a snapshot.
///
/// `project_rel` is the input's project-relative path when it lives inside
/// the project; exclusions are matched against each file's project-relative
/// path and only apply then.
pub fn materialize(
    absolute: &Path,
    project_rel: Option<&str>,
    exclusions: &Exclusions,
) -> Result<Snapshot> {
    ensure!(
        absolute.is_dir(),
        "`{}` is not a directory; local inputs must select directories",
        absolute.display()
    );
    let mut files = BTreeMap::new();
    let mut hasher = TreeHash::new();
    walk(
        absolute,
        "",
        project_rel,
        exclusions,
        &mut files,
        &mut hasher,
    )?;
    Ok(Snapshot {
        tree: hasher.finish(),
        files,
    })
}

/// Recursively collect regular files under `dir`, in sorted order.
fn walk(
    dir: &Path,
    input_rel: &str,
    project_rel: Option<&str>,
    exclusions: &Exclusions,
    files: &mut BTreeMap<String, SnapshotFile>,
    hasher: &mut TreeHash,
) -> Result<()> {
    for entry in crate::fsx::read_dir_sorted(dir)? {
        let name = entry.file_name().to_string_lossy().into_owned();
        let child_rel = if input_rel.is_empty() {
            name.clone()
        } else {
            format!("{input_rel}/{name}")
        };
        let file_type = entry
            .file_type()
            .with_context(|| format!("failed to inspect `{}`", entry.path().display()))?;
        if file_type.is_symlink() {
            bail!(
                "symlinks are not supported in local inputs: `{}`",
                entry.path().display()
            );
        }
        if file_type.is_dir() {
            walk(
                &entry.path(),
                &child_rel,
                project_rel,
                exclusions,
                files,
                hasher,
            )?;
            continue;
        }
        ensure!(
            file_type.is_file(),
            "special file `{}` is not supported in local inputs",
            entry.path().display()
        );

        let project_file_rel = match project_rel {
            Some(base) => crate::paths::join(Some(base), &child_rel),
            None => child_rel.clone(),
        };
        if exclusions.contains(&project_file_rel) {
            continue;
        }

        let bytes = std::fs::read(entry.path())
            .with_context(|| format!("failed to read `{}`", entry.path().display()))?;
        let executable = is_executable(&entry.path())?;
        hasher.add_file(&child_rel, executable, &bytes);
        files.insert(child_rel, SnapshotFile { bytes, executable });
    }
    Ok(())
}

/// Whether a file carries any executable bit. Non-Unix platforms have
/// no executable bits; files there are recorded as non-executable, and
/// the Unix-only permission API never compiles.
fn is_executable(path: &Path) -> Result<bool> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let metadata = std::fs::metadata(path)
            .with_context(|| format!("failed to inspect `{}`", path.display()))?;
        Ok(metadata.permissions().mode() & 0o111 != 0)
    }
    #[cfg(not(unix))]
    {
        let _ = path;
        Ok(false)
    }
}
