#![cfg(unix)]

//! Regression coverage for the project-cache review fixes.
//!
//! These tests deliberately exercise the CLI and public filesystem helpers so
//! they also cover process-environment handling, Git hooks, and lock ordering.

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::fs::{self, File};
use std::os::unix::fs::{FileTypeExt as _, PermissionsExt as _};
use std::os::unix::net::UnixListener;
use std::os::unix::process::CommandExt as _;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Output, Stdio};
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use tack::input::git;

const NORMAL_TIMEOUT: Duration = Duration::from_secs(30);

fn write(root: &Path, rel: &str, bytes: &[u8]) -> PathBuf {
    let path = root.join(rel);
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    fs::write(&path, bytes).unwrap();
    path
}

fn config(root: &Path, inputs: Value, outputs: Value) {
    write(
        root,
        "tack.json",
        &serde_json::to_vec_pretty(&json!({
            "version": 1,
            "inputs": inputs,
            "outputs": outputs,
        }))
        .unwrap(),
    );
}

fn git_input(url: &str) -> Value {
    json!({"type": "git", "url": url, "ref": "main"})
}

fn git_output(from: &str, path: &str, to: &str) -> Value {
    json!({"from": from, "path": path, "to": to})
}

fn git(dir: &Path, args: &[&str]) -> String {
    let output = Command::new("git")
        .current_dir(dir)
        .args(args)
        .env("GIT_AUTHOR_NAME", "tack-test")
        .env("GIT_AUTHOR_EMAIL", "tack-test@example.invalid")
        .env("GIT_COMMITTER_NAME", "tack-test")
        .env("GIT_COMMITTER_EMAIL", "tack-test@example.invalid")
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "git {args:?} failed in `{}`: {}",
        dir.display(),
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8_lossy(&output.stdout).trim().to_string()
}

fn init_remote(dir: &Path) {
    git(dir, &["-c", "init.defaultBranch=main", "init", "--quiet"]);
}

fn commit(dir: &Path, message: &str) -> String {
    git(dir, &["add", "-A"]);
    git(dir, &["commit", "--quiet", "-m", message]);
    git(dir, &["rev-parse", "HEAD"])
}

fn remote() -> tempfile::TempDir {
    let remote = tempfile::tempdir().unwrap();
    init_remote(remote.path());
    write(remote.path(), "guide.md", b"# Guide\n");
    commit(remote.path(), "initial");
    remote
}

fn configure_one(root: &Path, url: &str) {
    config(
        root,
        json!({"upstream": git_input(url)}),
        json!({"guide": git_output("upstream", "guide.md", "vendor/guide.md")}),
    );
}

fn cached_fixture() -> (tempfile::TempDir, tempfile::TempDir, String, PathBuf) {
    let project = tempfile::tempdir().unwrap();
    let remote = remote();
    let url = remote.path().to_string_lossy().into_owned();
    configure_one(project.path(), &url);
    run_ok(project.path(), &["update"]);
    let repo = git::repo_dir(project.path(), &url);
    (project, remote, url, repo)
}

fn locked_rev(root: &Path, name: &str) -> String {
    let lock: Value =
        serde_json::from_slice(&fs::read(root.join(".tack/tack.lock")).unwrap()).unwrap();
    lock["inputs"][name]["rev"].as_str().unwrap().to_string()
}

fn excerpt(text: &str) -> String {
    if text.chars().count() > 800 {
        format!("{}…", text.chars().take(800).collect::<String>())
    } else {
        text.to_string()
    }
}

fn assert_success(output: &Output, context: &str) {
    assert!(
        output.status.success(),
        "{context} failed ({}): {}",
        output.status,
        excerpt(&String::from_utf8_lossy(&output.stderr))
    );
}

fn stdout_text(output: &Output) -> String {
    String::from_utf8_lossy(&output.stdout).into_owned()
}

fn stderr_text(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

fn tack_command(root: &Path) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_tack"));
    command
        .current_dir(root)
        .env("NO_COLOR", "1")
        .process_group(0);
    command
}

struct TackChild {
    child: Child,
    status: Option<ExitStatus>,
    _capture: tempfile::TempDir,
    stdout_path: PathBuf,
    stderr_path: PathBuf,
}

impl TackChild {
    fn poll(&mut self) -> Option<ExitStatus> {
        if self.status.is_none() {
            self.status = self.child.try_wait().expect("failed to poll tack");
        }
        self.status
    }

    fn stderr_so_far(&self) -> String {
        fs::read_to_string(&self.stderr_path).unwrap_or_default()
    }

    fn finish(self, status: ExitStatus) -> Output {
        Output {
            status,
            stdout: fs::read(&self.stdout_path).unwrap_or_default(),
            stderr: fs::read(&self.stderr_path).unwrap_or_default(),
        }
    }

    fn wait(mut self, timeout: Duration) -> Output {
        let started = Instant::now();
        loop {
            if let Some(status) = self.poll() {
                return self.finish(status);
            }
            if started.elapsed() >= timeout {
                let pid = self.child.id();
                // Children inherit this process group. Kill the whole group so
                // a blocked Git wrapper cannot outlive a failed regression test.
                let _ = Command::new("kill")
                    .args(["-KILL", "--", &format!("-{pid}")])
                    .status();
                let _ = self.child.wait();
                panic!(
                    "tack timed out after {}ms; stderr: {}",
                    timeout.as_millis(),
                    excerpt(&self.stderr_so_far())
                );
            }
            std::thread::sleep(Duration::from_millis(5));
        }
    }
}

fn spawn_capture(mut command: Command) -> TackChild {
    let capture = tempfile::tempdir().unwrap();
    let stdout_path = capture.path().join("stdout");
    let stderr_path = capture.path().join("stderr");
    let stdout = File::create(&stdout_path).unwrap();
    let stderr = File::create(&stderr_path).unwrap();
    command
        .stdout(Stdio::from(stdout))
        .stderr(Stdio::from(stderr));
    let child = command.spawn().expect("failed to spawn tack");
    TackChild {
        child,
        status: None,
        _capture: capture,
        stdout_path,
        stderr_path,
    }
}

fn run_command(command: Command, timeout: Duration) -> Output {
    spawn_capture(command).wait(timeout)
}

fn run_tack(root: &Path, args: &[&str]) -> Output {
    let mut command = tack_command(root);
    command.args(args);
    run_command(command, NORMAL_TIMEOUT)
}

fn run_ok(root: &Path, args: &[&str]) -> String {
    let output = run_tack(root, args);
    assert_success(&output, &format!("tack {args:?}"));
    stdout_text(&output)
}

struct GitWrapper {
    _directory: tempfile::TempDir,
    path: OsString,
    log: PathBuf,
    real_git: PathBuf,
}

fn real_git() -> PathBuf {
    for dir in std::env::split_paths(&std::env::var_os("PATH").unwrap()) {
        let candidate = dir.join("git");
        if candidate.is_file() {
            return candidate;
        }
    }
    panic!("git not found on PATH");
}

fn install_git_wrapper() -> GitWrapper {
    let directory = tempfile::tempdir().unwrap();
    let log = directory.path().join("git.log");
    let wrapper = directory.path().join("git");
    let real_git = real_git();
    let script = r#"#!/bin/sh
printf '%s\n' "$*" >> "$TACK_TEST_GIT_LOG"
if [ -n "${TACK_TEST_BLOCK_MATCH:-}" ]; then
    case " $* " in
        *" $TACK_TEST_BLOCK_MATCH "*)
            : > "$TACK_TEST_BLOCK_ENTERED"
            while [ ! -e "$TACK_TEST_BLOCK_RELEASE" ]; do
                sleep 0.01
            done
            ;;
    esac
fi
if [ "${TACK_TEST_HEAVY_STDERR:-}" = "1" ]; then
    case " $* " in
        *" cat-file --batch "*)
            dd if=/dev/zero bs=65536 count=16 >&2 2>/dev/null
            ;;
    esac
fi
exec "$TACK_TEST_REAL_GIT" "$@"
"#;
    fs::write(&wrapper, script).unwrap();
    fs::set_permissions(&wrapper, fs::Permissions::from_mode(0o755)).unwrap();
    let mut paths = vec![directory.path().to_path_buf()];
    paths.extend(std::env::split_paths(&std::env::var_os("PATH").unwrap()));
    GitWrapper {
        path: std::env::join_paths(paths).unwrap(),
        log,
        real_git,
        _directory: directory,
    }
}

fn configure_wrapper(command: &mut Command, wrapper: &GitWrapper) {
    command
        .env("PATH", &wrapper.path)
        .env("TACK_TEST_REAL_GIT", &wrapper.real_git)
        .env("TACK_TEST_GIT_LOG", &wrapper.log);
}

fn run_with_wrapper(root: &Path, args: &[&str], wrapper: &GitWrapper) -> Output {
    let mut command = tack_command(root);
    command.args(args);
    configure_wrapper(&mut command, wrapper);
    run_command(command, NORMAL_TIMEOUT)
}

fn git_log_lines(path: &Path) -> Vec<String> {
    fs::read_to_string(path)
        .unwrap_or_default()
        .lines()
        .map(str::to_string)
        .collect()
}

fn wait_for_block(child: &mut TackChild, marker: &Path, timeout: Duration) -> Result<(), String> {
    let started = Instant::now();
    while !marker.exists() {
        if let Some(status) = child.poll() {
            return Err(format!(
                "exclusive tack exited before entering the blocking Git command ({status}): {}",
                child.stderr_so_far()
            ));
        }
        if started.elapsed() >= timeout {
            return Err(format!(
                "exclusive tack did not enter the blocking Git command; stderr: {}",
                child.stderr_so_far()
            ));
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    Ok(())
}

fn assert_reader_waits_for_exclusive(
    root: &Path,
    reader_args: &[&str],
    exclusive_args: &[&str],
    block_match: &str,
) {
    let wrapper = install_git_wrapper();
    let sync = tempfile::tempdir().unwrap();
    let entered = sync.path().join("entered");
    let release = sync.path().join("release");
    let exclusive_log = sync.path().join("exclusive-git.log");
    let reader_log = sync.path().join("reader-git.log");

    let mut exclusive_command = tack_command(root);
    exclusive_command.args(exclusive_args);
    configure_wrapper(&mut exclusive_command, &wrapper);
    exclusive_command
        .env("TACK_TEST_GIT_LOG", &exclusive_log)
        .env("TACK_TEST_BLOCK_MATCH", block_match)
        .env("TACK_TEST_BLOCK_ENTERED", &entered)
        .env("TACK_TEST_BLOCK_RELEASE", &release);
    let mut exclusive = spawn_capture(exclusive_command);

    if let Err(error) = wait_for_block(&mut exclusive, &entered, Duration::from_secs(10)) {
        fs::write(&release, b"release").unwrap();
        let output = exclusive.wait(NORMAL_TIMEOUT);
        panic!("{error}; output: {}", stderr_text(&output));
    }

    let mut reader_command = tack_command(root);
    reader_command.args(reader_args);
    configure_wrapper(&mut reader_command, &wrapper);
    reader_command.env("TACK_TEST_GIT_LOG", &reader_log);
    let mut reader = spawn_capture(reader_command);

    let started = Instant::now();
    let mut waiting_note = false;
    let mut reader_started_git = false;
    let mut coordination_failure = None;
    loop {
        let stderr = reader.stderr_so_far();
        if stderr.contains("waiting for another `tack` process")
            && stderr.contains("`project` guard")
        {
            waiting_note = true;
            break;
        }
        if reader_log.exists() {
            reader_started_git = true;
            coordination_failure = Some(format!(
                "{reader_args:?} invoked Git while the exclusive command was blocked"
            ));
            break;
        }
        if reader.poll().is_some() {
            coordination_failure = Some(format!(
                "{reader_args:?} completed while the exclusive command was blocked"
            ));
            break;
        }
        if started.elapsed() >= Duration::from_secs(10) {
            coordination_failure = Some(format!(
                "{reader_args:?} neither waited nor invoked Git within 10 seconds"
            ));
            break;
        }
        std::thread::sleep(Duration::from_millis(5));
    }

    // Always release the exclusive process before asserting, including on a
    // regression, so no blocked wrapper is left behind.
    fs::write(&release, b"release").unwrap();
    let exclusive_output = exclusive.wait(NORMAL_TIMEOUT);
    let reader_output = reader.wait(NORMAL_TIMEOUT);

    assert_success(
        &exclusive_output,
        &format!("exclusive tack {exclusive_args:?}"),
    );
    let reader_code = reader_output.status.code();
    assert!(
        reader_code == Some(0) || (reader_args.first() == Some(&"check") && reader_code == Some(1)),
        "reader tack {reader_args:?} failed with {reader_code:?}: {}",
        excerpt(&stderr_text(&reader_output))
    );
    assert!(
        coordination_failure.is_none(),
        "{}",
        coordination_failure.unwrap_or_default()
    );
    assert!(
        waiting_note,
        "{reader_args:?} did not report waiting for the project guard; stderr: {}",
        excerpt(&stderr_text(&reader_output))
    );
    assert!(
        !reader_started_git,
        "{reader_args:?} read the cache before the exclusive command finished"
    );
}

#[test]
fn cache_readers_wait_for_exclusive_update() {
    let (project, remote, _url, _repo) = cached_fixture();
    let root = project.path();
    run_ok(root, &["sync"]);

    for (index, reader) in [
        vec!["check"],
        vec!["validate"],
        vec!["cache", "show", "upstream"],
    ]
    .into_iter()
    .enumerate()
    {
        write(
            remote.path(),
            "guide.md",
            format!("# Updated {index}\n").as_bytes(),
        );
        commit(remote.path(), &format!("update {index}"));
        assert_reader_waits_for_exclusive(root, &reader, &["update"], "ls-remote");
    }
}

#[test]
fn cache_readers_wait_for_exclusive_prune() {
    let (project, _remote, _url, _repo) = cached_fixture();
    let root = project.path();
    run_ok(root, &["sync"]);

    for reader in [
        vec!["check"],
        vec!["validate"],
        vec!["cache", "show", "upstream"],
    ] {
        let orphan_url = "file:///concurrent-prune-orphan.git";
        let orphan = git::repo_dir(root, orphan_url);
        fs::create_dir_all(&orphan).unwrap();
        git(&orphan, &["init", "--bare", "--quiet"]);
        assert_reader_waits_for_exclusive(
            root,
            &reader,
            &["cache", "prune", "--apply"],
            "rev-parse --is-bare-repository",
        );
    }
}

fn tokens(line: &str) -> Vec<&str> {
    line.split_whitespace().collect()
}

fn assert_option_terminator(tokens: &[&str], expected_tail: &[&str], context: &str) {
    let separator = tokens
        .iter()
        .position(|token| *token == "--")
        .unwrap_or_else(|| panic!("{context} has no `--` terminator: {tokens:?}"));
    assert_eq!(
        &tokens[separator + 1..],
        expected_tail,
        "{context} does not place URL/target after `--`: {tokens:?}"
    );
}

fn assert_fetch_is_isolated(log: &Path, url: &str, target: &str) {
    let lines = git_log_lines(log);
    let fetches: Vec<Vec<&str>> = lines
        .iter()
        .map(|line| tokens(line))
        .filter(|tokens| tokens.contains(&"fetch"))
        .collect();
    assert!(
        !fetches.is_empty(),
        "no fetch was logged in {}",
        log.display()
    );
    for fetch in fetches {
        assert!(
            fetch.contains(&"--no-auto-maintenance"),
            "cache fetch omitted --no-auto-maintenance: {fetch:?}"
        );
        assert_option_terminator(&fetch, &[url, target], "cache fetch");
    }
}

#[test]
fn cache_git_commands_disable_implicit_maintenance_and_use_option_terminators() {
    let project = tempfile::tempdir().unwrap();
    let root = project.path();
    let remote = remote();
    let url = remote.path().to_string_lossy().into_owned();
    let target = git(remote.path(), &["rev-parse", "HEAD"]);
    configure_one(root, &url);

    let update_wrapper = install_git_wrapper();
    let update = run_with_wrapper(root, &["update"], &update_wrapper);
    assert_success(&update, "logged update");
    assert_fetch_is_isolated(&update_wrapper.log, &url, &target);

    let update_lines = git_log_lines(&update_wrapper.log);
    let remote_lines: Vec<Vec<&str>> = update_lines
        .iter()
        .map(|line| tokens(line))
        .filter(|tokens| tokens.contains(&"ls-remote"))
        .collect();
    assert!(!remote_lines.is_empty(), "no ls-remote was logged");
    for remote in remote_lines {
        assert_option_terminator(&remote, &[&url, "main"], "ls-remote");
    }
    assert!(
        update_lines.iter().any(|line| {
            let tokens = tokens(line);
            tokens.contains(&"gc") && tokens.contains(&"--auto") && tokens.contains(&"--no-detach")
        }),
        "automatic cache GC omitted --no-detach; log: {update_lines:#?}"
    );

    // `tack fetch` uses the same cache-fetch path, but starts from a missing
    // repository and therefore must issue a real fetch as well.
    fs::remove_dir_all(git::repo_dir(root, &url)).unwrap();
    let fetch_wrapper = install_git_wrapper();
    let fetch = run_with_wrapper(root, &["fetch"], &fetch_wrapper);
    assert_success(&fetch, "logged fetch");
    assert_fetch_is_isolated(&fetch_wrapper.log, &url, &target);
}

fn assert_missing_active_repo_fails(args: &[&str]) {
    let (project, _remote, _url, repo) = cached_fixture();
    let root = project.path();
    let orphan_url = "file:///missing-active-orphan.git";
    let orphan = git::repo_dir(root, orphan_url);
    fs::create_dir_all(&orphan).unwrap();
    git(&orphan, &["init", "--bare", "--quiet"]);
    let sentinel = write(&orphan, "keep.txt", b"do not prune before preflight");

    fs::remove_dir_all(&repo).unwrap();
    let output = run_tack(root, args);
    assert!(
        !output.status.success(),
        "tack {args:?} succeeded with a missing active repository: {}",
        stdout_text(&output)
    );
    let stderr = stderr_text(&output);
    assert!(
        stderr.contains("tack fetch"),
        "tack {args:?} did not give an actionable `tack fetch` error: {stderr}"
    );
    assert!(
        stderr.contains(&repo.display().to_string()),
        "tack {args:?} did not identify the missing repository `{}`: {stderr}",
        repo.display()
    );
    assert!(
        sentinel.is_file(),
        "tack {args:?} deleted an orphan before refusing the missing active repository"
    );
}

#[test]
fn cache_gc_fails_when_an_active_repository_is_missing() {
    assert_missing_active_repo_fails(&["cache", "gc"]);
}

#[test]
fn cache_prune_dry_run_fails_when_an_active_repository_is_missing() {
    assert_missing_active_repo_fails(&["cache", "prune", "--dry-run"]);
}

#[test]
fn cache_prune_apply_fails_when_an_active_repository_is_missing() {
    assert_missing_active_repo_fails(&["cache", "prune", "--apply"]);
}

fn tree_files(root: &Path) -> BTreeMap<PathBuf, Vec<u8>> {
    fn walk(root: &Path, dir: &Path, files: &mut BTreeMap<PathBuf, Vec<u8>>) {
        for entry in fs::read_dir(dir).unwrap() {
            let entry = entry.unwrap();
            let path = entry.path();
            let file_type = entry.file_type().unwrap();
            if file_type.is_dir() {
                walk(root, &path, files);
            } else if file_type.is_file() {
                files.insert(
                    path.strip_prefix(root).unwrap().to_path_buf(),
                    fs::read(path).unwrap(),
                );
            }
        }
    }

    let mut files = BTreeMap::new();
    walk(root, root, &mut files);
    files
}

fn command_with_decoy_git_environment(root: &Path, decoy: &Path) -> Command {
    let decoy_git = decoy.join("decoy.git");
    let objects = decoy_git.join("objects");
    let mut command = tack_command(root);
    command
        .env("GIT_DIR", &decoy_git)
        .env("GIT_WORK_TREE", decoy.join("work"))
        .env("GIT_INDEX_FILE", decoy.join("index"))
        .env("GIT_OBJECT_DIRECTORY", &objects)
        .env("GIT_ALTERNATE_OBJECT_DIRECTORIES", &objects)
        .env("GIT_COMMON_DIR", &decoy_git)
        .env("GIT_NAMESPACE", "decoy-namespace");
    command
}

#[test]
fn cache_git_commands_ignore_decoy_object_and_repository_locations() {
    let (project, _remote, _url, repo) = cached_fixture();
    let root = project.path();
    // Start from a missing cache so repository creation and fetching are both
    // covered by the hostile environment.
    fs::remove_dir_all(&repo).unwrap();

    let decoy = tempfile::tempdir().unwrap();
    let decoy_git = decoy.path().join("decoy.git");
    fs::create_dir_all(&decoy_git).unwrap();
    git(&decoy_git, &["init", "--bare", "--quiet"]);
    fs::create_dir_all(decoy.path().join("work")).unwrap();
    fs::write(decoy.path().join("index"), b"decoy index").unwrap();
    let before = tree_files(decoy.path());

    for args in [&["update"][..], &["sync"][..], &["validate"][..]] {
        let mut command = command_with_decoy_git_environment(root, decoy.path());
        command.args(args);
        let output = run_command(command, NORMAL_TIMEOUT);
        assert_success(
            &output,
            &format!("tack {args:?} with decoy Git environment"),
        );
    }
    let mut show_command = command_with_decoy_git_environment(root, decoy.path());
    show_command.args(["cache", "show", "upstream"]);
    let show = run_command(show_command, NORMAL_TIMEOUT);
    assert_success(&show, "cache show with decoy Git environment");
    assert!(stdout_text(&show).contains("healthy"));

    let rev = locked_rev(root, "upstream");
    assert_eq!(git(&repo, &["rev-parse", &format!("refs/tack/{rev}")]), rev);
    git(&repo, &["cat-file", "-e", &format!("{rev}^{{commit}}")]);
    assert_eq!(
        fs::read(root.join("vendor/guide.md")).unwrap(),
        b"# Guide\n"
    );
    assert_eq!(
        tree_files(decoy.path()),
        before,
        "cache Git commands wrote through a decoy repository/object environment"
    );
}

fn assert_cache_hook_is_disabled(hook_name: &str, args: &[&str]) {
    let (project, _remote, _url, repo) = cached_fixture();
    let marker_dir = tempfile::tempdir().unwrap();
    let marker = marker_dir.path().join("hook-ran");
    let hook = write(
        &repo,
        &format!("hooks/{hook_name}"),
        format!("#!/bin/sh\nprintf '%s\\n' '{hook_name}' >> \"$TACK_TEST_HOOK_MARKER\"\n")
            .as_bytes(),
    );
    fs::set_permissions(&hook, fs::Permissions::from_mode(0o755)).unwrap();

    let mut command = tack_command(project.path());
    command.args(args).env("TACK_TEST_HOOK_MARKER", &marker);
    let output = run_command(command, NORMAL_TIMEOUT);
    assert_success(
        &output,
        &format!("tack {args:?} with executable {hook_name} hook"),
    );
    assert!(
        !marker.exists(),
        "cache command tack {args:?} executed {hook_name}"
    );
}

#[test]
fn cache_reference_transaction_hooks_are_never_run() {
    assert_cache_hook_is_disabled("reference-transaction", &["fetch"]);
}

#[test]
fn cache_pre_auto_gc_hooks_are_never_run() {
    assert_cache_hook_is_disabled("pre-auto-gc", &["cache", "gc"]);
}

fn assert_validate_rejects_repository_entry(root: &Path, expected: &str) {
    let wrapper = install_git_wrapper();
    let mut command = tack_command(root);
    command.args(["validate"]);
    configure_wrapper(&mut command, &wrapper);
    let output = run_command(command, Duration::from_secs(10));
    assert!(
        !output.status.success(),
        "validate accepted unsafe cache entry `{expected}`: {}",
        stdout_text(&output)
    );
    let stderr = stderr_text(&output);
    assert!(
        stderr.contains(expected),
        "validate error did not identify `{expected}`: {stderr}"
    );
    assert!(
        !wrapper.log.exists(),
        "validate invoked Git before rejecting `{expected}`; log: {:?}",
        git_log_lines(&wrapper.log)
    );
}

#[test]
fn cache_rejects_objects_info_alternates() {
    let (project, remote, _url, repo) = cached_fixture();
    write(
        &repo,
        "objects/info/alternates",
        remote
            .path()
            .join(".git/objects")
            .to_string_lossy()
            .as_bytes(),
    );
    assert_validate_rejects_repository_entry(project.path(), "alternates");
}

#[test]
fn cache_rejects_objects_info_http_alternates() {
    let (project, _remote, _url, repo) = cached_fixture();
    write(
        &repo,
        "objects/info/http-alternates",
        b"https://example.invalid/objects.git\n",
    );
    assert_validate_rejects_repository_entry(project.path(), "http-alternates");
}

#[test]
fn cache_rejects_commondir() {
    let (project, _remote, _url, repo) = cached_fixture();
    let common = project.path().join(".tack/common.git");
    fs::create_dir_all(&common).unwrap();
    git(&common, &["init", "--bare", "--quiet"]);
    write(&repo, "commondir", b"../../common.git\n");
    assert_validate_rejects_repository_entry(project.path(), "commondir");
}

fn make_fifo(path: &Path) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    let status = Command::new("mkfifo").arg(path).status().unwrap();
    assert!(
        status.success(),
        "failed to create test FIFO {}",
        path.display()
    );
}

#[test]
fn cache_rejects_fifo_entries() {
    let (project, _remote, _url, repo) = cached_fixture();
    let name = format!("ab/{}", "c".repeat(38));
    make_fifo(&repo.join("objects").join(&name));
    assert_validate_rejects_repository_entry(project.path(), &name);
}

#[test]
fn cache_rejects_unix_socket_entries() {
    // Unix socket pathnames have a small SUN_LEN limit. Keep this project root
    // short so the fixed 64-character cache hash still leaves room for a socket.
    let project = tempfile::Builder::new()
        .prefix("t")
        .tempdir_in("/tmp")
        .unwrap();
    let remote = remote();
    let url = remote.path().to_string_lossy().into_owned();
    configure_one(project.path(), &url);
    run_ok(project.path(), &["update"]);
    let repo = git::repo_dir(project.path(), &url);

    let path = repo.join("s");
    let _socket = UnixListener::bind(&path).unwrap();
    assert_validate_rejects_repository_entry(project.path(), "special file");
}

#[test]
fn failed_init_with_gitignore_directory_leaves_no_config_and_can_retry() {
    let project = tempfile::tempdir().unwrap();
    let root = project.path();
    let ignore = root.join(".tack/.gitignore");
    fs::create_dir_all(&ignore).unwrap();
    write(&ignore, "keep.txt", b"directory fixture");

    let output = run_tack(root, &["init"]);
    assert!(
        !output.status.success(),
        "init accepted a .gitignore directory"
    );
    assert!(stderr_text(&output).contains(".gitignore"));
    assert!(
        !root.join("tack.json").exists(),
        "failed init left an unrecoverable tack.json"
    );

    fs::remove_dir_all(&ignore).unwrap();
    run_ok(root, &["init"]);
    assert!(root.join("tack.json").is_file());
    assert_eq!(
        fs::read_to_string(&ignore).unwrap(),
        "/cache/\n/.*.tack-tmp-*\n"
    );
}

#[test]
fn failed_init_with_gitignore_symlink_leaves_no_config_and_can_retry() {
    let project = tempfile::tempdir().unwrap();
    let root = project.path();
    let outside = tempfile::tempdir().unwrap();
    let target = write(
        outside.path(),
        "gitignore",
        b"outside must stay unchanged\n",
    );
    fs::create_dir_all(root.join(".tack")).unwrap();
    let ignore = root.join(".tack/.gitignore");
    std::os::unix::fs::symlink(&target, &ignore).unwrap();

    let output = run_tack(root, &["init"]);
    assert!(
        !output.status.success(),
        "init accepted a .gitignore symlink"
    );
    assert!(stderr_text(&output).contains(".gitignore"));
    assert!(
        !root.join("tack.json").exists(),
        "failed init left an unrecoverable tack.json"
    );
    assert_eq!(fs::read(&target).unwrap(), b"outside must stay unchanged\n");

    fs::remove_file(&ignore).unwrap();
    run_ok(root, &["init"]);
    assert!(root.join("tack.json").is_file());
    assert_eq!(
        fs::read_to_string(&ignore).unwrap(),
        "/cache/\n/.*.tack-tmp-*\n"
    );
    assert_eq!(fs::read(&target).unwrap(), b"outside must stay unchanged\n");
}

#[test]
fn stale_regular_atomic_temporary_does_not_block_state_writes() {
    let project = tempfile::tempdir().unwrap();
    let root = project.path();
    fs::create_dir_all(root.join(".tack")).unwrap();
    write(
        root,
        &format!(".tack/.tack.lock.tack-tmp-{}", std::process::id()),
        b"stale regular temporary",
    );

    tack::fsx::write_atomic_state_under(root, ".tack/tack.lock", "lock file", b"new lock")
        .expect("a stale PID-only temporary must not block a new atomic state write");
    assert_eq!(fs::read(root.join(".tack/tack.lock")).unwrap(), b"new lock");
}

#[test]
fn atomic_cleanup_preserves_similarly_named_backup_files() {
    let project = tempfile::tempdir().unwrap();
    let root = project.path();
    fs::create_dir_all(root.join(".tack")).unwrap();
    let old_temp = write(root, ".tack/.tack.lock.tack-tmp-123", b"old temporary");
    let serial_temp = write(
        root,
        ".tack/.tack.manifest.tack-tmp-456-7",
        b"new temporary",
    );
    let backup = write(
        root,
        ".tack/.config.tack-tmp-backup",
        b"user backup must survive",
    );

    let removed = tack::fsx::cleanup_atomic_temporaries(root, ".tack", "state directory").unwrap();
    assert_eq!(
        removed, 2,
        "only precise atomic temporary names should be removed"
    );
    assert!(!old_temp.exists());
    assert!(!serial_temp.exists());
    assert_eq!(fs::read(&backup).unwrap(), b"user backup must survive");
}

#[test]
fn batch_reader_survives_heavy_stderr_and_large_duplicate_blobs() {
    let project = tempfile::tempdir().unwrap();
    let root = project.path();
    let remote = tempfile::tempdir().unwrap();
    init_remote(remote.path());
    let url = remote.path().to_string_lossy().into_owned();
    let binary: Vec<u8> = (0..=255u8).cycle().take(8193).collect();
    let large: Vec<u8> = (0..4 * 1024 * 1024u32)
        .map(|index| ((index.wrapping_mul(31).wrapping_add(index / 97)) % 256) as u8)
        .collect();
    write(remote.path(), "empty.bin", b"");
    write(remote.path(), "binary.bin", &binary);
    write(remote.path(), "large.bin", &large);
    write(remote.path(), "duplicate-one.bin", &large);
    write(remote.path(), "duplicate-two.bin", &large);
    commit(remote.path(), "empty, binary, large, and duplicate blobs");
    config(
        root,
        json!({
            "one": git_input(&url),
            "two": git_input(&url),
        }),
        json!({
            "empty": git_output("one", "empty.bin", "vendor/empty.bin"),
            "binary": git_output("one", "binary.bin", "vendor/binary.bin"),
            "large": git_output("one", "large.bin", "vendor/large.bin"),
            "duplicate-one": git_output("two", "duplicate-one.bin", "vendor/duplicate-one.bin"),
            "duplicate-two": git_output("two", "duplicate-two.bin", "vendor/duplicate-two.bin"),
        }),
    );
    run_ok(root, &["update"]);

    let wrapper = install_git_wrapper();
    let mut command = tack_command(root);
    command.args(["sync"]).env("TACK_TEST_HEAVY_STDERR", "1");
    configure_wrapper(&mut command, &wrapper);
    let output = run_command(command, Duration::from_secs(15));
    assert_success(&output, "sync with heavy cat-file stderr");
    assert_eq!(
        git_log_lines(&wrapper.log)
            .iter()
            .filter(|line| line.contains("cat-file --batch"))
            .count(),
        1,
        "shared inputs should still use one batch reader"
    );
    assert_eq!(fs::read(root.join("vendor/empty.bin")).unwrap(), b"");
    assert_eq!(fs::read(root.join("vendor/binary.bin")).unwrap(), binary);
    assert_eq!(fs::read(root.join("vendor/large.bin")).unwrap(), large);
    assert_eq!(
        fs::read(root.join("vendor/duplicate-one.bin")).unwrap(),
        large
    );
    assert_eq!(
        fs::read(root.join("vendor/duplicate-two.bin")).unwrap(),
        large
    );
}

#[test]
fn cache_show_does_not_inspect_an_unrelated_orphan_with_a_fifo() {
    let (project, _remote, _url, _repo) = cached_fixture();
    let root = project.path();
    let orphan_url = "file:///targeted-show-orphan.git";
    let orphan = git::repo_dir(root, orphan_url);
    fs::create_dir_all(&orphan).unwrap();
    git(&orphan, &["init", "--bare", "--quiet"]);
    let fifo_rel = format!("ab/{}", "e".repeat(38));
    let fifo = orphan.join("objects").join(fifo_rel);
    make_fifo(&fifo);

    let wrapper = install_git_wrapper();
    let mut command = tack_command(root);
    command.args(["cache", "show", "upstream"]);
    configure_wrapper(&mut command, &wrapper);
    let output = run_command(command, Duration::from_secs(10));
    assert_success(&output, "targeted cache show");
    assert!(stdout_text(&output).contains("healthy"));
    let log = git_log_lines(&wrapper.log).join("\n");
    assert!(
        !log.contains(&orphan.display().to_string()),
        "cache show inspected an unrelated orphan repository; log:\n{log}"
    );
    assert!(fs::symlink_metadata(&fifo).unwrap().file_type().is_fifo());
}

#[test]
fn cache_ls_groups_shared_repository_path_and_pins() {
    let project = tempfile::tempdir().unwrap();
    let root = project.path();
    let remote = remote();
    let url = remote.path().to_string_lossy().into_owned();
    config(
        root,
        json!({
            "one": git_input(&url),
            "two": git_input(&url),
        }),
        json!({
            "one": git_output("one", "guide.md", "vendor/one.md"),
            "two": git_output("two", "guide.md", "vendor/two.md"),
        }),
    );
    run_ok(root, &["update"]);

    let output = run_ok(root, &["cache", "ls"]);
    assert!(output.contains("one"));
    assert!(output.contains("two"));
    let repo = git::repo_dir(root, &url);
    assert_eq!(
        output.matches(&repo.display().to_string()).count(),
        1,
        "shared repository path should be printed once:\n{output}"
    );
    assert_eq!(
        output
            .lines()
            .filter(|line| line.trim_start().starts_with("pins"))
            .count(),
        1,
        "shared repository pins should be printed once:\n{output}"
    );
}

#[test]
fn cache_inspection_redacts_url_userinfo_and_query_credentials() {
    let (project, _remote, _url, _repo) = cached_fixture();
    let root = project.path();
    let credentialed_url =
        "https://url-user:url-pass@example.invalid/repo.git?token=query-secret&visible=ok";

    let mut config_value: Value =
        serde_json::from_slice(&fs::read(root.join("tack.json")).unwrap()).unwrap();
    config_value["inputs"]["upstream"]["url"] = json!(credentialed_url);
    write(
        root,
        "tack.json",
        &serde_json::to_vec_pretty(&config_value).unwrap(),
    );
    let mut lock: Value =
        serde_json::from_slice(&fs::read(root.join(".tack/tack.lock")).unwrap()).unwrap();
    lock["inputs"]["upstream"]["url"] = json!(credentialed_url);
    write(
        root,
        ".tack/tack.lock",
        &serde_json::to_vec_pretty(&lock).unwrap(),
    );

    for args in [&["cache", "ls"][..], &["cache", "show", "upstream"][..]] {
        let output = run_tack(root, args);
        assert_success(&output, &format!("tack {args:?} with credentialed URL"));
        let text = format!("{}{}", stdout_text(&output), stderr_text(&output));
        assert!(
            text.contains("example.invalid"),
            "URL host was lost: {text}"
        );
        assert!(text.contains("/repo.git"), "URL path was lost: {text}");
        for secret in ["url-user", "url-pass", "query-secret"] {
            assert!(
                !text.contains(secret),
                "tack {args:?} leaked URL credential `{secret}`: {text}"
            );
        }
    }
}
