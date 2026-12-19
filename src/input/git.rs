//! Git inputs and the project-local bare repository cache.
//!
//! Repositories live at `.tack/cache/<sha256(url)>.git` and are read through
//! system Git without a working tree. `update` and `fetch` are the only
//! networked operations; snapshot reads are strictly offline. Locked commits
//! are pinned under `refs/tack/<rev>` so Git GC cannot remove active inputs.

use anyhow::{Context as _, Result, bail, ensure};
use std::collections::{BTreeMap, BTreeSet};
use std::io::{BufRead as _, BufReader, BufWriter, Read as _, Write as _};
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::Arc;

use super::{Snapshot, SnapshotFile};

/// The `git-tree-sha1:` prefix used in lock files.
pub const TREE_PREFIX: &str = "git-tree-sha1:";

/// Child-Git variables that can redirect repository or object storage.
const ISOLATED_ENV: [&str; 8] = [
    "GIT_OBJECT_DIRECTORY",
    "GIT_ALTERNATE_OBJECT_DIRECTORIES",
    "GIT_COMMON_DIR",
    "GIT_NAMESPACE",
    "GIT_DIR",
    "GIT_WORK_TREE",
    "GIT_INDEX_FILE",
    "GIT_QUARANTINE_PATH",
];

/// The project-local cache directory.
pub fn cache_dir(root: &Path) -> PathBuf {
    crate::paths::cache_dir(root)
}

/// The SHA-256 identity of an exact URL string.
pub fn repo_hash(url: &str) -> String {
    crate::hash::sha256_hex(url.as_bytes())
}

/// The cache repository directory for an exact URL.
pub fn repo_dir(root: &Path, url: &str) -> PathBuf {
    cache_dir(root).join(format!("{}.git", repo_hash(url)))
}

/// Whether a string looks like a full commit hash (SHA-1 or SHA-256 form).
pub fn is_commit_sha(value: &str) -> bool {
    let len = value.len();
    (len == 40 || len == 64) && value.bytes().all(|byte| byte.is_ascii_hexdigit())
}

/// Build an isolated Git command with non-interactive network settings and
/// hooks disabled. Cache repositories are tool-owned data, never a source of
/// executable hooks.
fn git_command(git_dir: Option<&Path>) -> Command {
    let mut command = Command::new("git");
    command.args(["-c", "core.hooksPath=/dev/null"]);
    if let Some(git_dir) = git_dir {
        command.arg("--git-dir").arg(git_dir);
    }
    for variable in ISOLATED_ENV {
        command.env_remove(variable);
    }
    // Network commands must fail loudly instead of waiting on terminal
    // prompts: SSH runs in batch mode unless the caller brings their own
    // command.
    let ssh_command =
        std::env::var("GIT_SSH_COMMAND").unwrap_or_else(|_| "ssh -oBatchMode=yes".to_string());
    command
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_SSH_COMMAND", ssh_command);
    command
}

/// Run Git after the caller has validated the repository once.
fn git(git_dir: Option<&Path>, args: &[&str]) -> Result<Output> {
    let output = git_command(git_dir)
        .args(args)
        .output()
        .with_context(|| "failed to run `git`")?;
    Ok(output)
}

/// Run Git with transactional ref updates on standard input after validation.
fn git_stdin(git_dir: &Path, args: &[&str], input: &str) -> Result<Output> {
    use std::io::Write as _;
    let mut child = git_command(Some(git_dir))
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .with_context(|| "failed to run `git`")?;
    let write_result = child
        .stdin
        .take()
        .expect("Git stdin is piped")
        .write_all(input.as_bytes());
    let output = child
        .wait_with_output()
        .with_context(|| "failed to wait for `git`")?;
    write_result.context("failed to send input to `git`")?;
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

/// Validate a cached repository without following links or accepting special
/// files. Git follows paths such as `objects` and `refs`, and alternates or a
/// `commondir` could silently move object storage outside the project cache.
pub fn validate_repository(git_dir: &Path) -> Result<()> {
    match std::fs::symlink_metadata(git_dir) {
        Ok(meta) => {
            ensure!(
                meta.is_dir() && !meta.is_symlink(),
                "cache repository `{}` must be a real directory, not a symlink or other file",
                git_dir.display()
            );
            validate_repository_inner(git_dir)?;
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(err) => {
            return Err(err).with_context(|| format!("failed to inspect `{}`", git_dir.display()));
        }
    }
    for relative in [
        "objects/info/alternates",
        "objects/info/http-alternates",
        "commondir",
    ] {
        match std::fs::symlink_metadata(git_dir.join(relative)) {
            Ok(_) => bail!(
                "cache repository `{}` contains forbidden `{relative}`",
                git_dir.display()
            ),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            Err(err) => {
                return Err(err).with_context(|| {
                    format!("failed to inspect `{}`", git_dir.join(relative).display())
                });
            }
        }
    }
    Ok(())
}

fn validate_repository_inner(dir: &Path) -> Result<()> {
    for entry in crate::fsx::read_dir_sorted(dir)? {
        let path = entry.path();
        let file_type = entry
            .file_type()
            .with_context(|| format!("failed to inspect `{}`", path.display()))?;
        ensure!(
            !file_type.is_symlink(),
            "cache entry `{}` is a symlink; refusing to follow it",
            path.display()
        );
        ensure!(
            file_type.is_dir() || file_type.is_file(),
            "cache entry `{}` is a special file; refusing to use it",
            path.display()
        );
        if file_type.is_dir() {
            validate_repository_inner(&path)?;
        }
    }
    Ok(())
}

/// Whether a cache path exists without following a final symlink.
pub fn repo_exists(git_dir: &Path) -> bool {
    std::fs::symlink_metadata(git_dir).is_ok()
}

/// Run `rev-parse --is-bare-repository` after repository validation.
pub(crate) fn is_valid_repo_unchecked(git_dir: &Path) -> Result<bool> {
    let output = git_command(Some(git_dir))
        .args(["rev-parse", "--is-bare-repository"])
        .output()
        .with_context(|| format!("failed to inspect `{}`", git_dir.display()))?;
    Ok(output.status.success() && output.stdout.trim_ascii() == b"true")
}

/// Whether a path is a valid bare Git repository. Read-only.
pub fn is_valid_repo(git_dir: &Path) -> Result<bool> {
    if !repo_exists(git_dir) {
        return Ok(false);
    }
    validate_repository(git_dir)?;
    is_valid_repo_unchecked(git_dir)
}

/// Ensure a cached bare repository exists. A partially initialized directory
/// left by a crash is repaired by `git init --bare`.
pub fn ensure_repo(git_dir: &Path) -> Result<()> {
    match std::fs::symlink_metadata(git_dir) {
        Ok(meta) => {
            ensure!(
                meta.is_dir() && !meta.is_symlink(),
                "cache repository `{}` must be a real directory, not a symlink or other file",
                git_dir.display()
            );
            validate_repository(git_dir)?;
            if is_valid_repo_unchecked(git_dir)? {
                return Ok(());
            }
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
        Err(err) => {
            return Err(err).with_context(|| {
                format!("failed to inspect cache repository `{}`", git_dir.display())
            });
        }
    }
    if let Some(parent) = git_dir.parent() {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("failed to create `{}`", parent.display()))?;
    }
    let dir = git_dir.to_string_lossy().into_owned();
    check(
        git(
            None,
            &["init", "--bare", "--quiet", "--template=", "--", &dir],
        )?,
        format_args!("initializing the repository cache"),
    )?;
    validate_repository(git_dir)?;
    ensure!(
        is_valid_repo_unchecked(git_dir)?,
        "cache repository `{}` is not a valid bare repository",
        git_dir.display()
    );
    Ok(())
}

/// Resolve a ref to an object hash using `git ls-remote`.
///
/// Branches are preferred over tags, and an ambiguous ref is an error. A
/// value that already looks like a commit hash is returned as-is.
pub fn resolve_ref(url: &str, ref_name: &str) -> Result<String> {
    if is_commit_sha(ref_name) {
        return Ok(ref_name.to_string());
    }
    let output = check(
        git(None, &["ls-remote", "--", url, ref_name])?,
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
    bail!("ref `{ref_name}` is ambiguous in `{url}`")
}

/// Shallow-fetch an object into the cached repository without changing refs.
///
/// The caller pins the resolved commit only after the new lock is durable.
/// Implicit Git maintenance is disabled so Tack alone decides when GC runs.
pub fn fetch(git_dir: &Path, url: &str, target: &str) -> Result<()> {
    let _guard = crate::guard::Guard::repository(git_dir)?;
    ensure_repo(git_dir)?;
    fetch_command(git_dir, url, target)
}

/// Fetch into a repository that was already validated in the current
/// high-level operation.
pub(crate) fn fetch_validated(git_dir: &Path, url: &str, target: &str) -> Result<()> {
    let _guard = crate::guard::Guard::repository(git_dir)?;
    fetch_command(git_dir, url, target)
}

fn fetch_command(git_dir: &Path, url: &str, target: &str) -> Result<()> {
    check(
        git(
            Some(git_dir),
            &[
                "fetch",
                "--depth",
                "1",
                "--no-tags",
                "--no-auto-maintenance",
                "--",
                url,
                target,
            ],
        )?,
        format_args!("fetching `{target}` from `{url}`"),
    )?;
    Ok(())
}

/// Pin a commit under `refs/tack/`, idempotently.
pub fn pin(git_dir: &Path, commit: &str) -> Result<()> {
    validate_repository(git_dir)?;
    pin_unchecked(git_dir, commit)
}

pub(crate) fn pin_unchecked(git_dir: &Path, commit: &str) -> Result<()> {
    let pin = format!("refs/tack/{commit}");
    check(
        git(Some(git_dir), &["update-ref", &pin, commit])?,
        format_args!("pinning the fetched commit as `{pin}`"),
    )?;
    Ok(())
}

/// Add all expected pins in one transaction. Existing pins are idempotent.
pub fn pin_many(git_dir: &Path, commits: &BTreeSet<String>) -> Result<()> {
    validate_repository(git_dir)?;
    pin_many_unchecked(git_dir, commits)
}

pub(crate) fn pin_many_unchecked(git_dir: &Path, commits: &BTreeSet<String>) -> Result<()> {
    if commits.is_empty() {
        return Ok(());
    }
    let mut transaction = String::from("start\n");
    for commit in commits {
        transaction.push_str(&format!("update refs/tack/{commit} {commit}\n"));
    }
    transaction.push_str("prepare\ncommit\n");
    check(
        git_stdin(git_dir, &["update-ref", "--stdin"], &transaction)?,
        format_args!("pinning locked commits"),
    )?;
    Ok(())
}

/// List pinned refs as `(refname, objectname)` pairs.
pub fn pins(git_dir: &Path) -> Result<BTreeMap<String, String>> {
    validate_repository(git_dir)?;
    pins_unchecked(git_dir)
}

pub(crate) fn pins_unchecked(git_dir: &Path) -> Result<BTreeMap<String, String>> {
    let output = check(
        git(
            Some(git_dir),
            &[
                "for-each-ref",
                "--format=%(refname) %(objectname)",
                "refs/tack/",
            ],
        )?,
        format_args!("listing pinned commits"),
    )?;
    let mut refs = BTreeMap::new();
    for line in String::from_utf8_lossy(&output.stdout).lines() {
        let (name, object) = line
            .split_once(' ')
            .ok_or_else(|| anyhow::anyhow!("unexpected `git for-each-ref` output: `{line}`"))?;
        refs.insert(name.to_string(), object.to_string());
    }
    Ok(refs)
}

/// Delete refs in one transaction, checking each old value so a concurrent
/// change aborts the whole deletion.
pub fn delete_refs(git_dir: &Path, refs: &BTreeMap<String, String>) -> Result<()> {
    validate_repository(git_dir)?;
    delete_refs_unchecked(git_dir, refs)
}

pub(crate) fn delete_refs_unchecked(git_dir: &Path, refs: &BTreeMap<String, String>) -> Result<()> {
    if refs.is_empty() {
        return Ok(());
    }
    let mut transaction = String::from("start\n");
    for (name, old) in refs {
        transaction.push_str(&format!("delete {name} {old}\n"));
    }
    transaction.push_str("prepare\ncommit\n");
    check(
        git_stdin(git_dir, &["update-ref", "--stdin"], &transaction)?,
        format_args!("deleting stale cache refs"),
    )?;
    Ok(())
}

/// Run Git object garbage collection. `prune_now` requests immediate
/// reclamation; automatic maintenance uses Git's normal thresholds and never
/// detaches from Tack's repository guard.
pub fn gc(git_dir: &Path, prune_now: bool) -> Result<()> {
    let _guard = crate::guard::Guard::repository(git_dir)?;
    validate_repository(git_dir)?;
    gc_command(git_dir, prune_now)
}

/// Run GC after the caller has validated the repository in the same
/// high-level operation.
pub(crate) fn gc_validated(git_dir: &Path, prune_now: bool) -> Result<()> {
    let _guard = crate::guard::Guard::repository(git_dir)?;
    gc_command(git_dir, prune_now)
}

fn gc_command(git_dir: &Path, prune_now: bool) -> Result<()> {
    let args = if prune_now {
        vec!["gc", "--prune=now", "--quiet"]
    } else {
        vec!["gc", "--auto", "--no-detach", "--quiet"]
    };
    check(
        git(Some(git_dir), &args)?,
        format_args!("garbage-collecting the repository cache"),
    )?;
    Ok(())
}

/// Resolve `spec` inside a cached repository to a full object hash.
pub fn rev_parse(git_dir: &Path, spec: &str) -> Result<String> {
    validate_repository(git_dir)?;
    rev_parse_unchecked(git_dir, spec)
}

pub(crate) fn rev_parse_unchecked(git_dir: &Path, spec: &str) -> Result<String> {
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

pub(crate) fn fetched_commit_unchecked(git_dir: &Path) -> Result<String> {
    rev_parse_unchecked(git_dir, "FETCH_HEAD^{commit}")
}

/// The tree hash of a commit.
pub fn commit_tree(git_dir: &Path, rev: &str) -> Result<String> {
    rev_parse(git_dir, &format!("{rev}^{{tree}}"))
}

pub(crate) fn commit_tree_unchecked(git_dir: &Path, rev: &str) -> Result<String> {
    rev_parse_unchecked(git_dir, &format!("{rev}^{{tree}}"))
}

/// Verify that `rev` is the exact locked commit and return its tree.
pub fn verify_commit(git_dir: &Path, rev: &str, locked_tree: &str) -> Result<String> {
    validate_repository(git_dir)?;
    verify_commit_unchecked(git_dir, rev, locked_tree)
}

pub(crate) fn verify_commit_unchecked(
    git_dir: &Path,
    rev: &str,
    locked_tree: &str,
) -> Result<String> {
    let commit = rev_parse_unchecked(git_dir, &format!("{rev}^{{commit}}"))?;
    ensure!(
        commit.eq_ignore_ascii_case(rev),
        "cached object `{rev}` resolves to commit `{commit}`"
    );
    let expected = locked_tree
        .strip_prefix(TREE_PREFIX)
        .with_context(|| format!("malformed locked tree id `{locked_tree}`"))?;
    let tree = commit_tree_unchecked(git_dir, &commit)?;
    ensure!(
        tree == expected,
        "commit `{rev}` has tree `{tree}` but the lock records `{expected}`; \
         run `tack update` to re-resolve the input"
    );
    Ok(tree)
}

/// Whether a cached repository already contains a commit.
pub fn has_commit(git_dir: &Path, rev: &str) -> Result<bool> {
    validate_repository(git_dir)?;
    has_commit_unchecked(git_dir, rev)
}

pub(crate) fn has_commit_unchecked(git_dir: &Path, rev: &str) -> Result<bool> {
    let output = git(
        Some(git_dir),
        &["cat-file", "-e", &format!("{rev}^{{commit}}")],
    )?;
    Ok(output.status.success())
}

/// Read a locked commit from the cache and verify its tree identity.
///
/// Never touches the network. The repository is validated once, then blob
/// bytes are streamed through one `git cat-file --batch` process. Blob storage
/// is shared with `Arc`, so duplicate paths do not duplicate large byte buffers.
pub fn snapshot(git_dir: &Path, rev: &str, locked_tree: &str) -> Result<Snapshot> {
    validate_repository(git_dir)?;
    snapshot_validated(git_dir, rev, locked_tree)
}

/// Read a snapshot after the caller has validated the repository once.
pub(crate) fn snapshot_validated(git_dir: &Path, rev: &str, locked_tree: &str) -> Result<Snapshot> {
    verify_commit_unchecked(git_dir, rev, locked_tree)?;
    let output = check(
        git(Some(git_dir), &["ls-tree", "-r", "--full-tree", "-z", rev])?,
        format_args!("listing files of `{rev}`"),
    )?;
    let text = String::from_utf8_lossy(&output.stdout).into_owned();
    let mut by_sha: BTreeMap<String, Vec<(String, bool)>> = BTreeMap::new();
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
        ensure!(!sha.is_empty(), "git entry `{path}` has no object id");
        by_sha
            .entry(sha.to_string())
            .or_default()
            .push((path.to_string(), mode == "100755"));
    }

    let blobs = read_blobs(git_dir, &by_sha)?;
    let mut files = BTreeMap::new();
    for (sha, paths) in by_sha {
        let bytes = blobs
            .get(&sha)
            .cloned()
            .with_context(|| format!("missing blob `{sha}`"))?;
        for (path, executable) in paths {
            files.insert(
                path,
                SnapshotFile {
                    bytes: bytes.clone(),
                    executable,
                },
            );
        }
    }
    Ok(Snapshot {
        files,
        tree: locked_tree.to_string(),
    })
}

/// Read each unique blob through one persistent `git cat-file --batch`.
fn read_blobs(
    git_dir: &Path,
    shas: &BTreeMap<String, Vec<(String, bool)>>,
) -> Result<BTreeMap<String, Arc<Vec<u8>>>> {
    if shas.is_empty() {
        return Ok(BTreeMap::new());
    }
    let mut child = git_command(Some(git_dir))
        .args(["cat-file", "--batch"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        // Inherit stderr so a noisy Git wrapper or diagnostic can never fill a
        // pipe and deadlock the batch reader.
        .stderr(Stdio::inherit())
        .spawn()
        .with_context(|| "failed to run `git cat-file --batch`")?;
    let mut stdout = BufReader::new(child.stdout.take().expect("Git stdout is piped"));
    let mut stdin = BufWriter::new(child.stdin.take().expect("Git stdin is piped"));
    let result = (|| {
        let mut blobs = BTreeMap::new();
        for sha in shas.keys() {
            stdin.write_all(sha.as_bytes())?;
            stdin.write_all(b"\n")?;
            stdin.flush()?;
            let mut header = String::new();
            stdout.read_line(&mut header)?;
            let header = header.trim_end_matches(['\r', '\n']);
            let mut parts = header.split(' ');
            let found_sha = parts.next().unwrap_or_default();
            let kind = parts.next().unwrap_or_default();
            let size = parts
                .next()
                .and_then(|size| size.parse::<usize>().ok())
                .with_context(|| format!("unexpected `git cat-file` header `{header}`"))?;
            ensure!(
                found_sha == sha && kind == "blob",
                "unexpected `git cat-file` result `{header}`"
            );
            let mut bytes = vec![0; size];
            stdout.read_exact(&mut bytes)?;
            let mut newline = [0u8; 1];
            stdout.read_exact(&mut newline)?;
            ensure!(newline == *b"\n", "unterminated `git cat-file` blob");
            blobs.insert(sha.clone(), Arc::new(bytes));
        }
        Ok(blobs)
    })();
    drop(stdin);
    match result {
        Ok(blobs) => {
            let status = child.wait().context("failed to wait for `git cat-file`")?;
            ensure!(status.success(), "`git cat-file --batch` failed");
            Ok(blobs)
        }
        Err(err) => {
            let _ = child.kill();
            let _ = child.wait();
            Err(err)
        }
    }
}
