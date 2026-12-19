//! Project-local cache reconciliation, maintenance, and inspection.

use anyhow::{Context as _, Result, bail, ensure};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use crate::guard::Guard;
use crate::input::git;
use crate::lock::{LockFile, LockedInput};

/// Health of one locked Git input in the project cache.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Health {
    /// The locked commit is present, pinned, and has the locked tree.
    Healthy,
    /// The repository directory is absent.
    Missing,
    /// The repository exists but the locked commit is absent.
    CommitMissing,
    /// The commit is present but its `refs/tack/<rev>` pin is absent or wrong.
    Unpinned,
    /// The commit's tree differs from the lock.
    TreeMismatch,
    /// The repository is not a valid bare Git repository.
    Invalid,
}

impl Health {
    /// Stable lowercase label for reports.
    pub fn as_str(self) -> &'static str {
        match self {
            Health::Healthy => "healthy",
            Health::Missing => "missing",
            Health::CommitMissing => "commit-missing",
            Health::Unpinned => "unpinned",
            Health::TreeMismatch => "tree-mismatch",
            Health::Invalid => "invalid",
        }
    }
}

/// One active input's cache state.
#[derive(Debug, Clone)]
pub struct InputInspection {
    /// Stable input name.
    pub name: String,
    /// Exact repository URL.
    pub url: String,
    /// Locked commit.
    pub rev: String,
    /// Locked tree identity.
    pub tree: String,
    /// Project-local repository path.
    pub path: PathBuf,
    /// Cache health.
    pub health: Health,
    /// Repository disk usage in bytes.
    pub size: usize,
}

/// One repository found under `.tack/cache`.
#[derive(Debug, Clone)]
pub struct RepositoryInspection {
    /// Hash directory name without `.git`.
    pub hash: String,
    /// Repository path.
    pub path: PathBuf,
    /// Whether the current lock references this URL hash.
    pub active: bool,
    /// Whether this is a valid bare repository.
    pub valid: bool,
    /// Disk usage in bytes.
    pub size: usize,
    /// Pinned refs and their object ids.
    pub pins: BTreeMap<String, String>,
}

/// Complete cache inspection.
#[derive(Debug, Clone, Default)]
pub struct Inspection {
    /// Active Git inputs in lock order.
    pub inputs: Vec<InputInspection>,
    /// Every repository under the cache directory.
    pub repositories: Vec<RepositoryInspection>,
}

/// One stale pin found by prune.
#[derive(Debug, Clone)]
pub struct StaleRef {
    /// Repository path.
    pub repo: PathBuf,
    /// Full ref name.
    pub name: String,
    /// Object id recorded in the ref.
    pub object: String,
}

/// A prune plan and its execution summary.
#[derive(Debug, Clone, Default)]
pub struct PruneReport {
    /// Stale refs found (and deleted with `--apply`).
    pub stale_refs: Vec<StaleRef>,
    /// Orphan repositories found (and deleted with `--apply`).
    pub orphans: Vec<RepositoryInspection>,
    /// Whether the plan was applied.
    pub applied: bool,
}

/// Group locked Git commits by exact URL.
pub fn git_targets(lock: &LockFile) -> BTreeMap<String, BTreeSet<String>> {
    let mut targets: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    for input in lock.inputs.values() {
        if let LockedInput::Git { url, rev, .. } = input {
            targets.entry(url.clone()).or_default().insert(rev.clone());
        }
    }
    targets
}

/// Require every active repository to exist and be valid. Dry-run prune uses
/// this without repairing pins or mutating the cache.
fn require_active_repositories(root: &Path, lock: &LockFile) -> Result<()> {
    for url in git_targets(lock).keys() {
        let path = git::repo_dir(root, url);
        check_repo_path(root, url)?;
        ensure!(
            git::repo_exists(&path),
            "active cache repository `{}` is missing; run `tack fetch`",
            path.display()
        );
        ensure!(
            git::is_valid_repo(&path)?,
            "active cache repository `{}` is invalid; run `tack fetch`",
            path.display()
        );
    }
    Ok(())
}

/// Verify every active repository contains and pins its locked
/// commits. With `repair`, missing pins are restored before any destructive
/// maintenance; without it, an unpinned active commit is an error.
fn preflight_active_pins(root: &Path, lock: &LockFile, repair: bool) -> Result<()> {
    for (url, commits) in git_targets(lock) {
        let path = git::repo_dir(root, &url);
        check_repo_path(root, &url)?;
        if !git::repo_exists(&path) {
            bail!(
                "active cache repository `{}` is missing; run `tack fetch`",
                path.display()
            );
        }
        let _guard = Guard::repository(&path)?;
        git::validate_repository(&path)?;
        ensure!(
            git::is_valid_repo_unchecked(&path)?,
            "cache repository `{}` invalid; run `tack fetch`",
            path.display()
        );
        for commit in &commits {
            ensure!(
                git::has_commit_unchecked(&path, commit)?,
                "active locked commit `{commit}` is missing from `{}`; run `tack fetch`",
                path.display()
            );
        }
        let pins = git::pins_unchecked(&path)?;
        let mut unpinned = false;
        for commit in &commits {
            let name = format!("refs/tack/{commit}");
            if pins.get(&name).map(String::as_str) != Some(commit.as_str()) {
                unpinned = true;
                break;
            }
        }
        if unpinned {
            if repair {
                git::pin_many_unchecked(&path, &commits)?;
            } else {
                bail!(
                    "active locked commits in `{}` are not pinned; run `tack fetch` before GC",
                    path.display()
                );
            }
        }
    }
    Ok(())
}

/// Check the cache root without creating it. Symlinked `.tack` or `cache`
/// components are always rejected.
pub fn check_cache_root(root: &Path) -> Result<bool> {
    crate::fsx::real_dir_optional(root, ".tack/cache", "cache directory")
}

/// Check one repository path without following symlinks.
pub fn check_repo_path(root: &Path, url: &str) -> Result<()> {
    check_cache_root(root)?;
    let rel = git::repo_dir(root, url)
        .strip_prefix(root)
        .expect("cache repositories are project-local")
        .to_string_lossy()
        .into_owned();
    crate::fsx::refuse_symlinks(root, &rel, "cache repository", true)
}

/// Ensure the cache root exists as real directories.
pub fn ensure_cache_root(root: &Path) -> Result<()> {
    crate::fsx::ensure_real_dir(root, crate::paths::TACK_DIR, "state directory")?;
    crate::fsx::ensure_real_dir(root, ".tack/cache", "cache directory")
}

/// List repository directories under the cache root. Symlinks are refused.
fn repository_paths(root: &Path) -> Result<Vec<PathBuf>> {
    if !check_cache_root(root)? {
        return Ok(Vec::new());
    }
    let cache = git::cache_dir(root);
    let mut repos = Vec::new();
    for entry in crate::fsx::read_dir_sorted(&cache)? {
        let file_type = entry
            .file_type()
            .with_context(|| format!("failed to inspect `{}`", entry.path().display()))?;
        ensure!(
            !file_type.is_symlink(),
            "cache entry `{}` is a symlink; refusing to follow it",
            entry.path().display()
        );
        let name = entry.file_name();
        let Some(name) = name.to_str() else {
            continue;
        };
        if !name.ends_with(".git") {
            continue;
        }
        ensure!(
            file_type.is_dir(),
            "cache repository `{}` is not a real directory",
            entry.path().display()
        );
        repos.push(entry.path());
    }
    Ok(repos)
}

/// Recursively measure a repository without following symlinks.
fn disk_usage(dir: &Path) -> Result<usize> {
    let mut total = 0usize;
    for entry in crate::fsx::read_dir_sorted(dir)? {
        let file_type = entry
            .file_type()
            .with_context(|| format!("failed to inspect `{}`", entry.path().display()))?;
        ensure!(
            !file_type.is_symlink(),
            "cache entry `{}` is a symlink; refusing to follow it",
            entry.path().display()
        );
        if file_type.is_dir() {
            total = total.saturating_add(disk_usage(&entry.path())?);
        } else if file_type.is_file() {
            let len = entry
                .metadata()
                .with_context(|| format!("failed to inspect `{}`", entry.path().display()))?
                .len();
            total = total.saturating_add(usize::try_from(len).unwrap_or(usize::MAX));
        }
    }
    Ok(total)
}

fn inspect_repo(path: &Path, active: bool) -> Result<RepositoryInspection> {
    let hash = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or_default()
        .strip_suffix(".git")
        .unwrap_or_default()
        .to_string();
    git::validate_repository(path)?;
    let valid = git::is_valid_repo_unchecked(path)?;
    let pins = if valid {
        git::pins_unchecked(path)?
    } else {
        BTreeMap::new()
    };
    Ok(RepositoryInspection {
        hash,
        path: path.to_path_buf(),
        active,
        valid,
        size: disk_usage(path)?,
        pins,
    })
}

/// Redact URL credentials and query strings for human-facing cache reports.
pub fn redact_url(url: &str) -> String {
    let redacted = if let Some(scheme) = url.find("://") {
        let authority_start = scheme + 3;
        let authority_end = url[authority_start..]
            .find(['/', '?', '#'])
            .map(|offset| authority_start + offset)
            .unwrap_or(url.len());
        let authority = &url[authority_start..authority_end];
        let authority = if let Some(at) = authority.rfind('@') {
            format!("***@{}", &authority[at + 1..])
        } else {
            authority.to_string()
        };
        format!(
            "{}{}{}",
            &url[..authority_start],
            authority,
            &url[authority_end..]
        )
    } else {
        url.to_string()
    };
    if let Some(query) = redacted.find('?') {
        let suffix = redacted[query..]
            .find('#')
            .map(|offset| &redacted[query + offset..])
            .unwrap_or("");
        format!("{}?***{}", &redacted[..query], suffix)
    } else {
        redacted
    }
}

fn input_health(
    path: &Path,
    repo: Option<&RepositoryInspection>,
    rev: &str,
    tree: &str,
) -> Result<Health> {
    let health = match repo {
        None => Health::Missing,
        Some(repo) if !repo.valid => Health::Invalid,
        Some(_) if !git::has_commit_unchecked(path, rev)? => Health::CommitMissing,
        Some(repo) => {
            let expected_pin = format!("refs/tack/{rev}");
            if repo.pins.get(&expected_pin).map(String::as_str) != Some(rev) {
                Health::Unpinned
            } else {
                match git::commit_tree_unchecked(path, rev) {
                    Ok(found) if found == tree.strip_prefix(git::TREE_PREFIX).unwrap_or("") => {
                        Health::Healthy
                    }
                    Ok(_) => Health::TreeMismatch,
                    Err(_) => Health::Invalid,
                }
            }
        }
    };
    Ok(health)
}

fn inspect_input_at(
    root: &Path,
    name: &str,
    locked: &LockedInput,
) -> Result<(InputInspection, Option<RepositoryInspection>)> {
    let LockedInput::Git { url, rev, tree, .. } = locked else {
        bail!("input `{name}` is local and has no Git cache repository");
    };
    let path = git::repo_dir(root, url);
    check_repo_path(root, url)?;
    let repo = if git::repo_exists(&path) {
        Some(inspect_repo(&path, true)?)
    } else {
        None
    };
    let health = input_health(&path, repo.as_ref(), rev, tree)?;
    Ok((
        InputInspection {
            name: name.to_string(),
            url: url.clone(),
            rev: rev.clone(),
            tree: tree.clone(),
            path,
            health,
            size: repo.as_ref().map_or(0, |repo| repo.size),
        },
        repo,
    ))
}

/// Inspect one input and only its own repository.
pub fn inspect_input(
    root: &Path,
    lock: &LockFile,
    name: &str,
) -> Result<(InputInspection, Option<RepositoryInspection>)> {
    let locked = lock
        .inputs
        .get(name)
        .with_context(|| format!("input `{name}` is not locked"))?;
    inspect_input_at(root, name, locked)
}

/// Inspect all active inputs and repositories without mutation or network.
pub fn inspect(root: &Path, lock: &LockFile) -> Result<Inspection> {
    let targets = git_targets(lock);
    let mut repositories = Vec::new();
    let mut by_hash: BTreeMap<String, RepositoryInspection> = BTreeMap::new();
    for path in repository_paths(root)? {
        let hash = path
            .file_name()
            .and_then(|name| name.to_str())
            .and_then(|name| name.strip_suffix(".git"))
            .unwrap_or_default()
            .to_string();
        let repo = inspect_repo(&path, targets.keys().any(|url| git::repo_hash(url) == hash))?;
        by_hash.insert(hash.clone(), repo.clone());
        repositories.push(repo);
    }

    let mut inputs = Vec::new();
    for (name, locked) in lock.inputs.iter() {
        let LockedInput::Git { url, rev, tree, .. } = locked else {
            continue;
        };
        let path = git::repo_dir(root, url);
        let hash = git::repo_hash(url);
        let repo = by_hash.get(&hash);
        let health = input_health(&path, repo, rev, tree)?;
        inputs.push(InputInspection {
            name: name.clone(),
            url: url.clone(),
            rev: rev.clone(),
            tree: tree.clone(),
            path,
            health,
            size: repo.map_or(0, |repo| repo.size),
        });
    }

    Ok(Inspection {
        inputs,
        repositories,
    })
}

/// Reconcile repositories and pins against a complete, already-saved lock.
///
/// Ordering is deliberate: add new pins, transactionally delete stale refs,
/// delete orphan repositories, then run automatic GC. A crash can leave extra
/// objects or repositories, but the new locked commits are already pinned
/// before anything stale is removed.
pub fn reconcile(root: &Path, lock: &LockFile) -> Result<()> {
    let targets = git_targets(lock);
    if targets.is_empty() && !check_cache_root(root)? {
        return Ok(());
    }
    if !targets.is_empty() {
        ensure_cache_root(root)?;
    }

    for (url, commits) in &targets {
        let git_dir = git::repo_dir(root, url);
        check_repo_path(root, url)?;
        let _guard = Guard::repository(&git_dir)?;
        git::ensure_repo(&git_dir)?;
        git::pin_many_unchecked(&git_dir, commits)?;
        let expected: BTreeSet<String> = commits
            .iter()
            .map(|commit| format!("refs/tack/{commit}"))
            .collect();
        let stale: BTreeMap<String, String> = git::pins_unchecked(&git_dir)?
            .into_iter()
            .filter(|(name, _)| !expected.contains(name))
            .collect();
        git::delete_refs_unchecked(&git_dir, &stale)?;
    }

    let active_hashes: BTreeSet<String> = targets.keys().map(|url| git::repo_hash(url)).collect();
    for path in repository_paths(root)? {
        let hash = path
            .file_name()
            .and_then(|name| name.to_str())
            .and_then(|name| name.strip_suffix(".git"))
            .unwrap_or_default();
        if active_hashes.contains(hash) {
            continue;
        }
        let _guard = Guard::repository(&path)?;
        git::validate_repository(&path)?;
        std::fs::remove_dir_all(&path)
            .with_context(|| format!("failed to remove orphan cache `{}`", path.display()))?;
    }

    for url in targets.keys() {
        git::gc_validated(&git::repo_dir(root, url), false)?;
    }
    Ok(())
}

/// Populate missing locked commits and ensure pins without changing the lock
/// or removing any cache data.
pub fn fetch_locked(root: &Path, lock: &LockFile, names: &BTreeSet<String>) -> Result<()> {
    let mut work: BTreeMap<(String, String, String), Vec<String>> = BTreeMap::new();
    for name in names {
        let locked = lock
            .inputs
            .get(name)
            .with_context(|| format!("input `{name}` is not locked"))?;
        if let LockedInput::Git { url, rev, tree, .. } = locked {
            work.entry((url.clone(), rev.clone(), tree.clone()))
                .or_default()
                .push(name.clone());
        }
    }
    let mut validated_urls = BTreeSet::new();
    for ((url, rev, tree), input_names) in work {
        let git_dir = git::repo_dir(root, &url);
        check_repo_path(root, &url)?;
        if validated_urls.insert(url.clone()) {
            git::ensure_repo(&git_dir)?;
        }
        if !git::has_commit_unchecked(&git_dir, &rev)? {
            git::fetch_validated(&git_dir, &url, &rev)
                .with_context(|| format!("input `{}`", input_names.join("`, `")))?;
        }
        let _guard = Guard::repository(&git_dir)?;
        git::verify_commit_unchecked(&git_dir, &rev, &tree)?;
        git::pin_unchecked(&git_dir, &rev)?;
    }
    Ok(())
}

/// Run automatic Git object GC for every project repository. No refs or
/// repositories are deleted. Active locked commits must already be pinned;
/// otherwise GC refuses to run rather than risking their reachability.
pub fn gc(root: &Path, lock: &LockFile) -> Result<()> {
    preflight_active_pins(root, lock, false)?;
    let active_hashes: BTreeSet<String> = git_targets(lock)
        .keys()
        .map(|url| git::repo_hash(url))
        .collect();
    for path in repository_paths(root)? {
        let hash = path
            .file_name()
            .and_then(|name| name.to_str())
            .and_then(|name| name.strip_suffix(".git"))
            .unwrap_or_default();
        let valid = if active_hashes.contains(hash) {
            git::is_valid_repo_unchecked(&path)?
        } else {
            git::is_valid_repo(&path)?
        };
        ensure!(
            valid,
            "cache repository `{}` is invalid; run `tack cache prune`",
            path.display()
        );
        git::gc_validated(&path, false)?;
    }
    Ok(())
}

/// Report stale refs and orphan repositories, optionally deleting them and
/// immediately pruning unreachable objects.
pub fn prune(root: &Path, lock: &LockFile, apply: bool) -> Result<PruneReport> {
    let targets = git_targets(lock);
    // Recover the crash window between lock save and pin reconciliation
    // before deleting any old ref or running pruning GC.
    if apply {
        preflight_active_pins(root, lock, true)?;
    } else {
        require_active_repositories(root, lock)?;
    }
    let mut report = PruneReport {
        applied: apply,
        ..PruneReport::default()
    };

    for (url, commits) in &targets {
        let path = git::repo_dir(root, url);
        check_repo_path(root, url)?;
        let _guard = Guard::repository(&path)?;
        ensure!(
            git::is_valid_repo_unchecked(&path)?,
            "cache repository `{}` invalid; remove it and run `tack fetch`",
            path.display()
        );
        let expected: BTreeSet<String> = commits
            .iter()
            .map(|commit| format!("refs/tack/{commit}"))
            .collect();
        let stale: BTreeMap<String, String> = git::pins_unchecked(&path)?
            .into_iter()
            .filter(|(name, _)| !expected.contains(name))
            .collect();
        for (name, object) in &stale {
            report.stale_refs.push(StaleRef {
                repo: path.clone(),
                name: name.clone(),
                object: object.clone(),
            });
        }
        if apply {
            git::delete_refs_unchecked(&path, &stale)?;
        }
    }

    let active_hashes: BTreeSet<String> = targets.keys().map(|url| git::repo_hash(url)).collect();
    for path in repository_paths(root)? {
        let hash = path
            .file_name()
            .and_then(|name| name.to_str())
            .and_then(|name| name.strip_suffix(".git"))
            .unwrap_or_default();
        if active_hashes.contains(hash) {
            continue;
        }
        let repo = inspect_repo(&path, false)?;
        report.orphans.push(repo);
        if apply {
            let _guard = Guard::repository(&path)?;
            ensure!(
                std::fs::symlink_metadata(&path)
                    .with_context(|| format!("failed to inspect `{}`", path.display()))?
                    .is_dir(),
                "orphan cache repository `{}` is not a real directory",
                path.display()
            );
            std::fs::remove_dir_all(&path)
                .with_context(|| format!("failed to remove orphan cache `{}`", path.display()))?;
        }
    }

    if apply {
        for url in targets.keys() {
            let path = git::repo_dir(root, url);
            if git::is_valid_repo_unchecked(&path)? {
                git::gc_validated(&path, true)?;
            }
        }
    }
    Ok(report)
}

/// Resolve the cache path for one named Git input.
pub fn input_path(root: &Path, config: &crate::config::Config, name: &str) -> Result<PathBuf> {
    let input = config
        .inputs
        .get(name)
        .with_context(|| format!("unknown input `{name}`"))?;
    let crate::config::Input::Git { url, .. } = input else {
        bail!("input `{name}` is local and has no Git cache repository");
    };
    check_repo_path(root, url)?;
    Ok(git::repo_dir(root, url))
}
