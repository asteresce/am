//! Typed model of `.tack/tack.manifest`.
//!
//! Records owned outputs after Markdown patching. `sync` changes only
//! `.tack/tack.manifest`. JSON patch targets are never recorded here and never
//! deleted.

use anyhow::{Context as _, Result, ensure};
use serde::{Deserialize, Serialize};
use std::path::Path;

use crate::paths::validate_rel;

/// `tack.manifest` document: owned outputs after Markdown patching.
pub type Manifest = Vec<ManifestOutput>;

/// One owned output in the manifest.
#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ManifestOutput {
    /// Stable output name from the configuration.
    pub output: String,
    /// Exact project-relative destination.
    pub path: String,
    /// Every file owned by this output.
    pub files: Vec<ManifestFile>,
}

/// One owned file inside a manifest output.
#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ManifestFile {
    /// Project-relative file path.
    pub path: String,
    /// `sha256:...` hash of the file bytes.
    pub hash: String,
    /// Whether the file is executable.
    pub executable: bool,
}

/// The name of the manifest file inside `.tack/`.
pub const MANIFEST_FILE: &str = "tack.manifest";

/// Path of the manifest file inside a project root.
pub fn manifest_path(root: &Path) -> std::path::PathBuf {
    crate::paths::tack_dir(root).join(MANIFEST_FILE)
}

/// Load the manifest, returning `None` when it does not exist.
///
/// Every recorded path must be a well-formed project-relative path:
/// the manifest drives removals, so a hand-edited manifest with an
/// escaping path is rejected instead of ever being followed.
pub fn load(root: &Path) -> Result<Option<Manifest>> {
    if !crate::fsx::real_dir_optional(root, crate::paths::TACK_DIR, "state directory")? {
        return Ok(None);
    }
    let path = manifest_path(root);
    crate::fsx::refuse_symlinks(root, crate::paths::MANIFEST_PATH, "manifest", true)?;
    let bytes = match std::fs::read(&path) {
        Ok(bytes) => bytes,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(err) => {
            return Err(err).with_context(|| format!("failed to read `{}`", path.display()));
        }
    };
    let manifest: Manifest = serde_json::from_slice(&bytes)
        .with_context(|| format!("invalid manifest `{}`", path.display()))?;
    let mut names: Vec<&str> = Vec::new();
    for entry in &manifest {
        ensure!(
            !entry.output.is_empty(),
            "invalid manifest `{}`: an output has an empty name",
            path.display()
        );
        ensure!(
            !names.contains(&entry.output.as_str()),
            "invalid manifest `{}`: duplicate output `{}`",
            path.display(),
            entry.output
        );
        names.push(&entry.output);
        validate_rel(&entry.path, "manifest output path")
            .with_context(|| format!("invalid manifest `{}`", path.display()))?;
        crate::paths::ensure_not_reserved(&entry.path, "manifest output path")
            .with_context(|| format!("invalid manifest `{}`", path.display()))?;
        for file in &entry.files {
            validate_rel(&file.path, "manifest file path")
                .with_context(|| format!("invalid manifest `{}`", path.display()))?;
            crate::paths::ensure_not_reserved(&file.path, "manifest file path")
                .with_context(|| format!("invalid manifest `{}`", path.display()))?;
        }
    }
    Ok(Some(manifest))
}

/// Write the manifest atomically.
pub fn save(root: &Path, manifest: &Manifest) -> Result<()> {
    crate::fsx::ensure_real_dir(root, crate::paths::TACK_DIR, "state directory")?;
    let mut json = serde_json::to_string_pretty(manifest)
        .with_context(|| "failed to serialize tack.manifest")?;
    json.push('\n');
    crate::fsx::write_atomic_state_under(
        root,
        crate::paths::MANIFEST_PATH,
        "manifest",
        json.as_bytes(),
    )
}
