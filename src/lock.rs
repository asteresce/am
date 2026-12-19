//! Typed model of `.tack/tack.lock`.
//!
//! Records resolved inputs. `update` changes only `.tack/tack.lock`.
//!
//! Local inputs are locked with a deterministic SHA-256 tree hash covering
//! sorted relative paths, file bytes, and executable bits. Git inputs are
//! locked with a full commit and the repository tree identity.

use serde::{Deserialize, Serialize};
use std::path::Path;

use anyhow::{Context as _, Result};

/// `tack.lock` document.
#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct LockFile {
    /// Lock schema version; must be `1`.
    pub version: u32,
    /// Resolved inputs keyed by their stable configuration names. A
    /// hand-edited lock with duplicate names fails loudly.
    pub inputs: crate::config::UniqueMap<String, LockedInput>,
}

/// One resolved input.
#[derive(Debug, Deserialize, Serialize)]
#[serde(tag = "type", rename_all = "lowercase", deny_unknown_fields)]
pub enum LockedInput {
    /// A locked filesystem input.
    Local {
        /// Source path as written in the configuration.
        path: String,
        /// Deterministic SHA-256 tree hash of the input tree.
        tree: String,
    },
    /// A locked Git input.
    Git {
        /// Repository URL.
        url: String,
        /// Ref the input was resolved from, if any.
        #[serde(rename = "ref")]
        git_ref: Option<String>,
        /// Full commit hash the ref resolved to.
        rev: String,
        /// Tree identity of the locked commit, as `git-tree-sha1:...`.
        tree: String,
    },
}

/// The name of the lock file inside `.tack/`.
pub const LOCK_FILE: &str = "tack.lock";

impl LockFile {
    /// Path of the lock file inside a project root.
    pub fn path(root: &Path) -> std::path::PathBuf {
        crate::paths::tack_dir(root).join(LOCK_FILE)
    }

    /// Load the lock file, returning `None` when it does not exist.
    pub fn load(root: &Path) -> Result<Option<LockFile>> {
        if !crate::fsx::real_dir_optional(root, crate::paths::TACK_DIR, "state directory")? {
            return Ok(None);
        }
        let path = Self::path(root);
        crate::fsx::refuse_symlinks(root, crate::paths::LOCK_PATH, "lock file", true)?;
        let bytes = match std::fs::read(&path) {
            Ok(bytes) => bytes,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(err) => {
                return Err(err).with_context(|| format!("failed to read `{}`", path.display()));
            }
        };
        let lock: LockFile = serde_json::from_slice(&bytes)
            .with_context(|| format!("invalid lock file `{}`", path.display()))?;
        anyhow::ensure!(
            lock.version == 1,
            "unsupported lock version {} (expected 1)",
            lock.version
        );
        for (name, input) in lock.inputs.iter() {
            if let LockedInput::Git { rev, tree, .. } = input {
                anyhow::ensure!(
                    crate::input::git::is_commit_sha(rev),
                    "invalid lock file `{}`: input `{name}` has invalid commit `{rev}`",
                    path.display()
                );
                let tree_sha = tree
                    .strip_prefix(crate::input::git::TREE_PREFIX)
                    .ok_or_else(|| {
                        anyhow::anyhow!(
                            "invalid lock file `{}`: input `{name}` has malformed tree id `{tree}`",
                            path.display()
                        )
                    })?;
                anyhow::ensure!(
                    crate::input::git::is_commit_sha(tree_sha),
                    "invalid lock file `{}`: input `{name}` has invalid tree id `{tree}`",
                    path.display()
                );
            }
        }
        Ok(Some(lock))
    }

    /// Write the lock file atomically.
    pub fn save(&self, root: &Path) -> Result<()> {
        crate::fsx::ensure_real_dir(root, crate::paths::TACK_DIR, "state directory")?;
        let mut json =
            serde_json::to_string_pretty(self).with_context(|| "failed to serialize tack.lock")?;
        json.push('\n');
        crate::fsx::write_atomic_state_under(
            root,
            crate::paths::LOCK_PATH,
            "lock file",
            json.as_bytes(),
        )
    }

    /// Whether the lock mirrors the configured inputs exactly.
    ///
    /// The input sets must match, local paths must match, and Git identity
    /// fields must match. A lock that fails this check is stale and every
    /// offline command must reject it in favor of `tack update`.
    pub fn is_fresh(&self, cfg: &crate::config::Config) -> bool {
        self.staleness(cfg).is_none()
    }

    /// Describe the first staleness problem, if any.
    pub fn staleness(&self, cfg: &crate::config::Config) -> Option<String> {
        if self.inputs.len() != cfg.inputs.len() {
            return Some("configuration inputs no longer match the lock".into());
        }
        for (name, input) in cfg.inputs.iter() {
            let Some(locked) = self.inputs.get(name) else {
                return Some(format!("input `{name}` is not locked yet"));
            };
            match (input, locked) {
                (
                    crate::config::Input::Local { path },
                    LockedInput::Local {
                        path: locked_path, ..
                    },
                ) => {
                    if path != locked_path {
                        return Some(format!(
                            "input `{name}` is locked at path `{locked_path}` but configured at `{path}`"
                        ));
                    }
                }
                (
                    crate::config::Input::Git { url, git_ref, rev },
                    LockedInput::Git {
                        url: locked_url,
                        git_ref: locked_ref,
                        rev: locked_rev,
                        ..
                    },
                ) => {
                    if url != locked_url {
                        return Some(format!(
                            "input `{name}` is locked for `{locked_url}` but configured for `{url}`"
                        ));
                    }
                    if git_ref != locked_ref {
                        return Some(format!(
                            "input `{name}` is locked at ref `{}` but configured at ref `{}`",
                            locked_ref.as_deref().unwrap_or("-"),
                            git_ref.as_deref().unwrap_or("-")
                        ));
                    }
                    if rev.is_some() && Some(rev.as_deref().unwrap()) != Some(locked_rev.as_str()) {
                        return Some(format!(
                            "input `{name}` is pinned to `{}` but locked at `{locked_rev}`",
                            rev.as_deref().unwrap_or("-")
                        ));
                    }
                }
                (crate::config::Input::Local { .. }, LockedInput::Git { .. })
                | (crate::config::Input::Git { .. }, LockedInput::Local { .. }) => {
                    return Some(format!("input `{name}` changed type; run `tack update`"));
                }
            }
        }
        None
    }
}
