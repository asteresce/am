//! Git inputs, read through system Git.
//!
//! `ref` or `rev` resolves to a full commit, repositories are
//! shallow-fetched with `--depth 1` into a cache outside the project, and
//! files are read through `git ls-tree` and `git cat-file` without checking
//! out a working tree. The locked commit and tree identity are verified
//! before any read. Symlinks and submodules are rejected; all other file
//! types are treated as opaque bytes.

use anyhow::{Context as _, Result, bail, ensure};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use super::{Snapshot, SnapshotFile};

/// The `git-tree-sha1:` prefix used in lock files.
pub const TREE_PREFIX: &str = "git-tree-sha1:";

/// Resolve the cache root: `$TACK_CACHE_DIR`, else `$XDG_CACHE_HOME/tack`, else
/// `$HOME/.cache/tack`.
pub fn default_cache_root() -> PathBuf {
    if let Ok(dir) = std::env::var("TACK_CACHE_DIR") {
        return PathBuf::from(dir);
    }
    let base = match std::env::var("XDG_CACHE_HOME") {
        Ok(dir) => PathBuf::from(dir),
        Err(_) => match std::env::var("HOME") {
            Ok(home) => PathBuf::from(home).join(".cache"),
            Err(_) => return std::env::temp_dir().join("tack-cache"),
        },
    };
    base.join("tack")
}

/// The cache repository directory for a URL.
pub fn repo_dir(cache_root: &Path, url: &str) -> PathBuf {
    cache_root
        .join("git")
        .join(format!("{}.git", crate::hash::sha256_hex(url.as_bytes())))
}

/// Whether a string looks like a full commit hash (SHA-1 or SHA-256 form).
pub fn is_commit_sha(value: &str) -> bool {
    let len = value.len();
    (len == 40 || len == 64)
        && !value.is_empty()
        && value.bytes().all(|byte| byte.is_ascii_hexdigit())
}

/// Run Git, capturing output. `git_dir` scopes the command to a cached
/// repository when given.
fn git(git_dir: Option<&Path>, args: &[&str]) -> Result<Output> {
    let mut command = Command::new("git");
    if let Some(git_dir) = git_dir {
        command.arg("--git-dir").arg(git_dir);
    }
    // Network commands must fail loudly instead of waiting on terminal
    // prompts: SSH runs in batch mode unless the caller brings their own
    // command.
    let ssh_command =
        std::env::var("GIT_SSH_COMMAND").unwrap_or_else(|_| "ssh -oBatchMode=yes".to_string());
    let output = command
        .args(args)
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_SSH_COMMAND", ssh_command)
        .output()
        .with_context(|| "failed to run `git`")?;
    Ok(output)
}

/// Fail with Git's stderr when a command did not succeed.
fn check(output: Output, what: std::fmt::Arguments<'_>) -> Result<Output> {
    if output.status.success() {
        return Ok(output);
    }
    let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
    bail!(
        "{what} failed: {}",
        if stderr.is_empty() {
            "git reported no details".to_string()
        } else {
            stderr
        }
    );
}

/// Ensure a cached bare repository exists.
pub fn ensure_repo(git_dir: &Path) -> Result<()> {
    if git_dir.join("HEAD").exists() {
        return Ok(());
    }
    if let Some(parent) = git_dir.parent() {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("failed to create `{}`", parent.display()))?;
    }
    let dir = git_dir.to_string_lossy().into_owned();
    check(
        git(None, &["init", "--bare", "--quiet", &dir])?,
        format_args!("initializing the repository cache"),
    )?;
    Ok(())
}

/// Resolve a ref to a full commit hash using `git ls-remote`.
///
/// Branches are preferred over tags, and an ambiguous ref is an error. A
/// value that already looks like a commit hash is returned as-is.
pub fn resolve_ref(url: &str, ref_name: &str) -> Result<String> {
    if is_commit_sha(ref_name) {
        return Ok(ref_name.to_string());
    }
    let output = check(
        git(None, &["ls-remote", url, ref_name])?,
        format_args!("resolving ref `{ref_name}` of `{url}`"),
    )?;
    let text = String::from_utf8_lossy(&output.stdout).into_owned();
    let mut matches: Vec<(String, String)> = Vec::new();
    for line in text.lines() {
        let (sha, reference) = line
            .split_once('\t')
            .ok_or_else(|| anyhow::anyhow!("unexpected `git ls-remote` output: `{line}`"))?;
        matches.push((sha.to_string(), reference.to_string()));
    }
    for prefix in ["refs/heads/", "refs/tags/"] {
        let wanted = format!("{prefix}{ref_name}");
        if let Some((sha, _)) = matches.iter().find(|(_, reference)| *reference == wanted) {
            return Ok(sha.clone());
        }
    }
    if matches.len() == 1 {
        return Ok(matches[0].0.clone());
    }
    if matches.is_empty() {
        bail!("ref `{ref_name}` not found in `{url}`");
    }
    bail!("ref `{ref_name}` is ambiguous in `{url}`");
}

/// Shallow-fetch a commit or ref into the cached repository and pin the
/// fetched commit with a ref.
///
/// `target` is always a resolved full commit hash in practice; fetching a
/// raw hash keeps the cache consistent regardless of later ref movement.
/// The pin keeps the commit reachable, so `git gc` in the cache can never
/// prune a locked input: `FETCH_HEAD` alone does not count as
/// reachability.
pub fn fetch(git_dir: &Path, url: &str, target: &str) -> Result<()> {
    ensure_repo(git_dir)?;
    // Serialize fetches into one cache repository. `update` may already
    // hold the project guard; the lock order is always project →
    // repository, so this cannot deadlock.
    let _guard = crate::guard::Guard::repository(url)?;
    let url = url.to_string();
    check(
        git(
            Some(git_dir),
            &["fetch", "--depth", "1", "--no-tags", &url, target],
        )?,
        format_args!("fetching `{target}` from `{url}`"),
    )?;
    pin(git_dir, &rev_parse(git_dir, "FETCH_HEAD^{commit}")?)
}

/// Pin a commit under `refs/tack/`, idempotently.
pub fn pin(git_dir: &Path, commit: &str) -> Result<()> {
    let pin = format!("refs/tack/{commit}");
    check(
        git(Some(git_dir), &["update-ref", &pin, commit])?,
        format_args!("pinning the fetched commit as `{pin}`"),
    )?;
    Ok(())
}

/// Resolve `spec` inside a cached repository to a full object hash.
pub fn rev_parse(git_dir: &Path, spec: &str) -> Result<String> {
    let output = check(
        git(Some(git_dir), &["rev-parse", spec])?,
        format_args!("resolving `{spec}`"),
    )?;
    let sha = String::from_utf8_lossy(&output.stdout).trim().to_string();
    ensure!(!sha.is_empty(), "could not resolve `{spec}`");
    Ok(sha)
}

/// The full commit hash `FETCH_HEAD` points at.
pub fn fetched_commit(git_dir: &Path) -> Result<String> {
    rev_parse(git_dir, "FETCH_HEAD^{commit}")
}

/// The tree hash of a commit.
pub fn commit_tree(git_dir: &Path, rev: &str) -> Result<String> {
    rev_parse(git_dir, &format!("{rev}^{{tree}}"))
}

/// Whether a cached repository already contains a commit.
pub fn has_commit(git_dir: &Path, rev: &str) -> bool {
    git(
        Some(git_dir),
        &["cat-file", "-e", &format!("{rev}^{{commit}}")],
    )
    .map(|output| output.status.success())
    .unwrap_or(false)
}

/// Resolve a ref or rev and shallow-fetch it, returning the full commit
/// hash and the `git-tree-sha1:` tree identity. May access the network.
pub fn update(
    cache_root: &Path,
    url: &str,
    git_ref: Option<&str>,
    rev: Option<&str>,
) -> Result<(String, String)> {
    let target = match (git_ref, rev) {
        (Some(ref_name), None) => resolve_ref(url, ref_name)?,
        (None, Some(rev)) => rev.to_string(),
        _ => bail!("git inputs must specify exactly one of `ref` or `rev`"),
    };
    let git_dir = repo_dir(cache_root, url);
    fetch(&git_dir, url, &target)?;
    let commit = fetched_commit(&git_dir)?;
    let tree = commit_tree(&git_dir, &commit)?;
    Ok((commit, format!("{TREE_PREFIX}{tree}")))
}

/// Read a locked commit from the cache and verify its tree identity.
///
/// Never touches the network.
pub fn snapshot(git_dir: &Path, rev: &str, locked_tree: &str) -> Result<Snapshot> {
    let expected = locked_tree
        .strip_prefix(TREE_PREFIX)
        .with_context(|| format!("malformed locked tree id `{locked_tree}`"))?;
    let tree = commit_tree(git_dir, rev)?;
    ensure!(
        tree == expected,
        "commit `{rev}` has tree `{tree}` but the lock records `{expected}`; \
         run `tack update` to re-resolve the input"
    );

    let output = check(
        git(Some(git_dir), &["ls-tree", "-r", "--full-tree", "-z", rev])?,
        format_args!("listing files of `{rev}`"),
    )?;
    let text = String::from_utf8_lossy(&output.stdout).into_owned();
    let mut files: BTreeMap<String, SnapshotFile> = BTreeMap::new();
    for entry in text.split('\0') {
        if entry.is_empty() {
            continue;
        }
        let (meta, path) = entry
            .split_once('\t')
            .with_context(|| format!("unexpected `git ls-tree` output: `{entry}`"))?;
        let mut parts = meta.split(' ');
        let mode = parts.next().unwrap_or_default();
        let kind = parts.next().unwrap_or_default();
        let sha = parts.next().unwrap_or_default();
        ensure!(
            kind == "blob",
            "git entry `{path}` has type `{kind}`; only blobs are supported"
        );
        ensure!(
            mode != "120000",
            "git entry `{path}` is a symlink; symlinks are not supported"
        );
        ensure!(
            mode != "160000",
            "git entry `{path}` is a submodule; submodules are not supported"
        );
        let executable = mode == "100755";
        let bytes = blob(git_dir, sha)?;
        files.insert(path.to_string(), SnapshotFile { bytes, executable });
    }
    Ok(Snapshot {
        files,
        tree: locked_tree.to_string(),
    })
}

/// Read one blob.
fn blob(git_dir: &Path, sha: &str) -> Result<Vec<u8>> {
    let output = check(
        git(Some(git_dir), &["cat-file", "blob", sha])?,
        format_args!("reading blob `{sha}`"),
    )?;
    Ok(output.stdout)
}
