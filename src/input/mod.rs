//! Pinned inputs.
//!
//! An input is materialized into a [`Snapshot`]: the full set of files
//! under the input root, keyed by `/`-separated paths relative to that
//! root, with content and executable bits. Snapshots are taken from the
//! locked state: local inputs are walked live and compared against the
//! lock, Git inputs are read from the repository cache. Only `update` and
//! `fetch` may access the network.

pub mod git;
pub mod local;

use anyhow::{Result, bail, ensure};
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::sync::Arc;

use crate::config::Input;
use crate::lock::LockedInput;

/// One file in a snapshot.
#[derive(Debug, Clone)]
pub struct SnapshotFile {
    /// File bytes, shared when multiple paths reference the same Git blob.
    pub bytes: Arc<Vec<u8>>,
    /// Whether the executable bit is set.
    pub executable: bool,
}

/// Identity of a materialized snapshot. Git snapshots are shared by every
/// input name that locks the same URL, commit, and tree; local snapshots are
/// shared by path and tree.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub enum SnapshotKey {
    /// A Git input identity.
    Git {
        /// Repository URL.
        url: String,
        /// Locked full commit hash.
        rev: String,
        /// Locked tree identity.
        tree: String,
    },
    /// A local input identity.
    Local {
        /// Configured source path.
        path: String,
        /// Locked tree hash.
        tree: String,
    },
}

/// Memoized snapshots and repository validation for one read operation.
/// Snapshots are keyed by locked identity rather than input name, while Git
/// repositories are validated once per URL even when different commits from
/// the same repository are materialized.
#[derive(Debug, Default)]
pub struct SnapshotCache {
    pub(crate) snapshots: BTreeMap<SnapshotKey, Snapshot>,
    pub(crate) validated_urls: BTreeSet<String>,
}

impl SnapshotCache {
    /// Create an empty read-operation cache.
    pub fn new() -> Self {
        Self::default()
    }
}

/// A materialized input: every file under the input root.
#[derive(Debug, Clone)]
pub struct Snapshot {
    /// Files keyed by `/`-separated paths relative to the input root.
    pub files: BTreeMap<String, SnapshotFile>,
    /// The locked tree identifier (`sha256:...` or `git-tree-sha1:...`).
    pub tree: String,
}

/// A selection of an input: the whole input, a single file, or a subtree.
#[derive(Debug)]
pub struct Selection {
    /// The selected subpath, `None` for the whole input.
    pub path: Option<String>,
    /// Files of the selection, keyed relative to the input root.
    pub files: BTreeMap<String, SnapshotFile>,
}

impl Snapshot {
    /// Select the whole input, one file, or a subtree.
    pub fn select(&self, path: Option<&str>) -> Result<Selection> {
        match path {
            None => Ok(Selection {
                path: None,
                files: self.files.clone(),
            }),
            Some(path) => {
                if let Some(file) = self.files.get(path) {
                    let mut files = BTreeMap::new();
                    files.insert(path.to_string(), file.clone());
                    return Ok(Selection {
                        path: Some(path.to_string()),
                        files,
                    });
                }
                let prefix = format!("{path}/");
                let files: BTreeMap<String, SnapshotFile> = self
                    .files
                    .range(prefix.clone()..)
                    .take_while(|(key, _)| key.starts_with(&prefix))
                    .map(|(key, value)| (key.clone(), value.clone()))
                    .collect();
                if files.is_empty() {
                    bail!("`{path}` does not exist in this input");
                }
                Ok(Selection {
                    path: Some(path.to_string()),
                    files,
                })
            }
        }
    }
}

impl Selection {
    /// Whether the selection is a single file rather than a directory.
    pub fn is_file(&self) -> bool {
        match &self.path {
            Some(path) => self.files.contains_key(path),
            None => false,
        }
    }
}

/// Resolve the absolute path of a local input and its project-relative
/// form, when it lives inside the project.
pub fn resolve_local(root: &Path, path: &str) -> (std::path::PathBuf, Option<String>) {
    let absolute = if path.starts_with('/') {
        std::path::PathBuf::from(path)
    } else {
        root.join(path)
    };
    let project_rel = crate::validate::local_input_project_rel(root, path);
    (absolute, project_rel)
}

/// Paths excluded from local input snapshots.
///
/// A local input that covers the project must not absorb the tool's own
/// writes, or the lock could never stabilize: `tack update` hashes the tree
/// while `tack sync` rewrites parts of it. The entire `.tack/` tree,
/// configuration, output destinations, and JSON patch targets are therefore
/// excluded. Configuration validation already prevents outputs from
/// overlapping local inputs other than the project root, so in practice these
/// exclusions only apply to a project-root input.
#[derive(Debug, Clone)]
pub struct Exclusions {
    /// Project-relative path prefixes (and exact paths) to skip.
    paths: Vec<String>,
}

impl Exclusions {
    /// Compute the exclusions for a configuration.
    pub fn from_config(cfg: &crate::config::Config) -> Exclusions {
        let mut paths = vec![
            crate::config::CONFIG_FILE.to_string(),
            crate::paths::TACK_DIR.to_string(),
        ];
        for output in cfg.outputs.values() {
            paths.push(output.to.clone());
        }
        for patch in &cfg.patch.json {
            paths.push(patch.file.clone());
        }
        for output in cfg.outputs.values() {
            if let Some(patch) = &output.patch {
                for entry in &patch.json {
                    paths.push(entry.file.clone());
                }
            }
        }
        Exclusions { paths }
    }

    /// Whether a project-relative file path is excluded.
    pub fn contains(&self, project_rel: &str) -> bool {
        self.contains_dir(project_rel)
            || project_rel
                .rsplit('/')
                .next()
                .is_some_and(crate::paths::is_atomic_temporary_name)
    }

    /// Whether a project-relative directory path is excluded. Temporary-file
    /// matching deliberately does not apply to directories.
    pub fn contains_dir(&self, project_rel: &str) -> bool {
        self.paths
            .iter()
            .any(|path| project_rel == path || project_rel.starts_with(&format!("{path}/")))
    }
}

/// Materialize one locked input offline.
///
/// Local inputs are walked live and must still match their locked tree;
/// Git inputs are read from the repository cache and must already be
/// fetched. This function never touches the network.
pub fn materialize(
    root: &Path,
    name: &str,
    input: &Input,
    locked: &LockedInput,
    exclusions: &Exclusions,
    validated_urls: &mut BTreeSet<String>,
) -> Result<Snapshot> {
    match (input, locked) {
        (
            Input::Local { path },
            LockedInput::Local {
                path: locked_path,
                tree,
            },
        ) => {
            ensure!(
                path == locked_path,
                "input `{name}` is locked at a different path; run `tack update`"
            );
            let (absolute, project_rel) = resolve_local(root, path);
            let snapshot = local::materialize(&absolute, project_rel.as_deref(), exclusions)
                .map_err(|err| anyhow::anyhow!("input `{name}`: {err}"))?;
            ensure!(
                snapshot.tree == *tree,
                "local input `{name}` changed since it was locked (locked {tree}, found {}); \
                 run `tack update`",
                snapshot.tree
            );
            Ok(snapshot)
        }
        (
            Input::Git { url, .. },
            LockedInput::Git {
                url: locked_url,
                rev,
                tree,
                ..
            },
        ) => {
            ensure!(
                url == locked_url,
                "input `{name}` is locked for a different URL; run `tack update`"
            );
            let git_dir = git::repo_dir(root, locked_url);
            crate::fsx::real_dir_optional(root, ".tack/cache", "cache directory")?;
            if validated_urls.insert(locked_url.clone()) {
                git::validate_repository(&git_dir)?;
            }
            if !git::has_commit_unchecked(&git_dir, rev)? {
                bail!(
                    "git input `{name}` has not been fetched; run `tack fetch {name}` \
                     (or `tack update`)"
                );
            }
            git::snapshot_validated(&git_dir, rev, tree)
                .map_err(|err| anyhow::anyhow!("input `{name}`: {err}"))
        }
        (Input::Local { .. }, LockedInput::Git { .. })
        | (Input::Git { .. }, LockedInput::Local { .. }) => {
            bail!("input `{name}` changed type since it was locked; run `tack update`")
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn git_snapshot_keys_share_only_identical_locked_identity() {
        let key = |url: &str, rev: &str, tree: &str| SnapshotKey::Git {
            url: url.to_string(),
            rev: rev.to_string(),
            tree: tree.to_string(),
        };
        assert_eq!(key("url", "rev", "tree"), key("url", "rev", "tree"));
        assert_ne!(key("url", "rev", "tree"), key("other", "rev", "tree"));
        assert_ne!(key("url", "rev", "tree"), key("url", "other", "tree"));
        assert_ne!(key("url", "rev", "tree"), key("url", "rev", "other"));
    }

    #[test]
    fn exclusions_cover_the_entire_reserved_tree_only() {
        let config: crate::config::Config =
            serde_json::from_str(r#"{"version":1,"inputs":{},"outputs":{}}"#).unwrap();
        let exclusions = Exclusions::from_config(&config);
        assert!(exclusions.contains(".tack"));
        assert!(exclusions.contains(".tack/cache/repo.git/objects/pack/pack.pack"));
        assert!(!exclusions.contains(".tackish/file"));
        assert!(!exclusions.contains("vendor/.tack/file"));
        assert!(exclusions.contains("vendor/.guide.md.tack-tmp-123"));
        assert!(exclusions.contains("vendor/nested/.data.tack-tmp-123"));
        assert!(exclusions.contains("vendor/.guide.md.tack-tmp-123-4"));
        assert!(!exclusions.contains("vendor/.config.tack-tmp-backup"));
        assert!(!exclusions.contains_dir("vendor/.cache.tack-tmp-123"));
        assert!(!exclusions.contains("vendor/.cache.tack-tmp-123/file"));
    }
}
