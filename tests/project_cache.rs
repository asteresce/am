#![cfg(unix)]

//! End-to-end coverage for the project-local cache redesign.

use std::fs;
use std::io::Write as _;
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::process::{Command as Process, Output};

use serde_json::{Value, json};
use tack::cli::{CacheCommand, Command};
use tack::commands::{self, Options};
use tack::input::git;

fn run(root: &Path, command: Command) -> anyhow::Result<i32> {
    commands::execute(
        command,
        &Options {
            root: root.to_path_buf(),
            palette: tack::ui::Palette::plain(),
        },
    )
}

fn ok(root: &Path, command: Command) {
    assert_eq!(run(root, command).expect("command should succeed"), 0);
}

fn err(root: &Path, command: Command) -> String {
    match run(root, command) {
        Ok(code) => panic!("command should fail, but exited {code}"),
        Err(error) => format!("{error:#}"),
    }
}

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

fn git_input(url: &str, selector: Value) -> Value {
    let mut input = json!({"type": "git", "url": url});
    for (key, value) in selector.as_object().unwrap() {
        input[key] = value.clone();
    }
    input
}

fn git_output(from: &str, path: &str, to: &str) -> Value {
    json!({"from": from, "path": path, "to": to})
}

fn git(dir: &Path, args: &[&str]) -> String {
    let output = Process::new("git")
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
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8_lossy(&output.stdout).trim().to_string()
}

fn git_status(dir: &Path, args: &[&str]) -> std::process::ExitStatus {
    Process::new("git")
        .current_dir(dir)
        .args(args)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .unwrap()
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

fn locked_rev(root: &Path, name: &str) -> String {
    let lock: Value =
        serde_json::from_slice(&fs::read(root.join(".tack/tack.lock")).unwrap()).unwrap();
    lock["inputs"][name]["rev"].as_str().unwrap().to_string()
}

fn binary(root: &Path, args: &[&str]) -> Output {
    Process::new(env!("CARGO_BIN_EXE_tack"))
        .current_dir(root)
        .args(args)
        .env("NO_COLOR", "1")
        .output()
        .unwrap()
}

fn binary_ok(root: &Path, args: &[&str]) -> String {
    let output = binary(root, args);
    assert!(
        output.status.success(),
        "tack {args:?} failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8_lossy(&output.stdout).into_owned()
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

/// Install a logging Git wrapper and return `(PATH, log path)`.
fn logging_git() -> (std::ffi::OsString, PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    let log = dir.path().join("git.log");
    let wrapper = dir.path().join("git");
    let mut script = fs::File::create(&wrapper).unwrap();
    writeln!(
        script,
        "#!/bin/sh\nprintf '%s\\n' \"$*\" >> \"$TACK_TEST_GIT_LOG\"\nexec \"$TACK_TEST_REAL_GIT\" \"$@\""
    )
    .unwrap();
    drop(script);
    fs::set_permissions(&wrapper, fs::Permissions::from_mode(0o755)).unwrap();
    let mut paths = vec![dir.path().to_path_buf()];
    paths.extend(std::env::split_paths(&std::env::var_os("PATH").unwrap()));
    let path = std::env::join_paths(paths).unwrap();
    std::mem::forget(dir);
    (path, log)
}

fn binary_with_git_log(root: &Path, args: &[&str]) -> (Output, PathBuf) {
    let (path, log) = logging_git();
    let output = Process::new(env!("CARGO_BIN_EXE_tack"))
        .current_dir(root)
        .args(args)
        .env("PATH", path)
        .env("TACK_TEST_REAL_GIT", real_git())
        .env("TACK_TEST_GIT_LOG", &log)
        .env("NO_COLOR", "1")
        .output()
        .unwrap();
    (output, log)
}

fn fetch_count(log: &Path) -> usize {
    fs::read_to_string(log)
        .unwrap_or_default()
        .lines()
        .filter(|line| line.split_whitespace().any(|arg| arg == "fetch"))
        .count()
}

fn batch_count(log: &Path) -> usize {
    fs::read_to_string(log)
        .unwrap_or_default()
        .lines()
        .filter(|line| line.contains("cat-file --batch"))
        .count()
}

fn copy_tree(from: &Path, to: &Path) {
    fs::create_dir_all(to).unwrap();
    for entry in fs::read_dir(from).unwrap() {
        let entry = entry.unwrap();
        let target = to.join(entry.file_name());
        let kind = entry.file_type().unwrap();
        if kind.is_dir() {
            copy_tree(&entry.path(), &target);
        } else if kind.is_file() {
            fs::copy(entry.path(), target).unwrap();
        } else {
            panic!("unexpected file type in copy fixture");
        }
    }
}

#[test]
fn init_creates_only_config_and_reserved_gitignore() {
    let project = tempfile::tempdir().unwrap();
    let root = project.path();
    ok(root, Command::Init);
    assert_eq!(
        fs::read_to_string(root.join(".tack/.gitignore")).unwrap(),
        "/cache/\n/.*.tack-tmp-*\n"
    );
    assert!(root.join("tack.json").is_file());
    assert!(!root.join(".tack/tack.lock").exists());
    assert!(!root.join(".tack/tack.manifest").exists());
    assert!(!root.join(".tack/cache").exists());
    assert!(!root.join("tack.lock").exists());
    assert!(!root.join("tack.manifest").exists());

    let mut entries: Vec<_> = fs::read_dir(root)
        .unwrap()
        .map(|entry| entry.unwrap().file_name())
        .collect();
    entries.sort();
    assert_eq!(entries, vec![".tack", "tack.json"]);

    assert!(err(root, Command::Init).contains("refusing to overwrite"));
    write(root, ".tack/.gitignore", b"# user edit\n");
    fs::remove_file(root.join("tack.json")).unwrap();
    ok(root, Command::Init);
    assert_eq!(
        fs::read_to_string(root.join(".tack/.gitignore")).unwrap(),
        "# user edit\n"
    );
}

#[test]
fn gitignore_tracks_state_but_hides_cache_and_atomic_temporaries() {
    let project = tempfile::tempdir().unwrap();
    let root = project.path();
    ok(root, Command::Init);
    init_remote(root);
    write(root, ".tack/tack.lock", b"{}\n");
    write(root, ".tack/tack.manifest", b"[]\n");
    write(root, ".tack/cache/repo.git/objects/pack/pack", b"cache");
    write(root, ".tack/.tack.lock.tack-tmp-123", b"temporary");
    for ignored in [
        ".tack/cache/repo.git/objects/pack/pack",
        ".tack/.tack.lock.tack-tmp-123",
    ] {
        assert!(git_status(root, &["check-ignore", "-q", ignored]).success());
    }
    for trackable in [".tack/tack.lock", ".tack/tack.manifest", ".tack/.gitignore"] {
        assert!(!git_status(root, &["check-ignore", "-q", trackable]).success());
    }
}

#[test]
fn update_cleans_regular_atomic_leftovers_without_touching_user_files() {
    let project = tempfile::tempdir().unwrap();
    let root = project.path();
    ok(root, Command::Init);
    write(root, ".tack/.tack.lock.tack-tmp-123", b"leftover");
    write(root, ".tack/user-file", b"keep");
    ok(root, Command::Update { input: None });
    assert!(!root.join(".tack/.tack.lock.tack-tmp-123").exists());
    assert_eq!(fs::read(root.join(".tack/user-file")).unwrap(), b"keep");

    let outside = tempfile::tempdir().unwrap();
    let target = outside.path().join("target");
    fs::write(&target, b"outside").unwrap();
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(&target, root.join(".tack/.tack.manifest.tack-tmp-456"))
            .unwrap();
        assert!(err(root, Command::Update { input: None }).contains("not a regular file"));
        assert_eq!(fs::read(&target).unwrap(), b"outside");
    }
}

#[test]
fn cache_is_project_local_and_ignores_global_cache_environment() {
    let project = tempfile::tempdir().unwrap();
    let root = project.path();
    let remote = remote();
    let url = remote.path().to_string_lossy().into_owned();
    config(
        root,
        json!({"upstream": git_input(&url, json!({"ref": "main"}))}),
        json!({"guide": git_output("upstream", "guide.md", "vendor/guide.md")}),
    );
    let decoy = tempfile::tempdir().unwrap();
    let output = Process::new(env!("CARGO_BIN_EXE_tack"))
        .current_dir(root)
        .args(["update"])
        .env("TACK_CACHE_DIR", decoy.path().join("explicit"))
        .env("XDG_CACHE_HOME", decoy.path().join("xdg"))
        .env("HOME", decoy.path().join("home"))
        .env("NO_COLOR", "1")
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "update failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let repo = git::repo_dir(root, &url);
    assert_eq!(
        repo,
        root.join(".tack/cache")
            .join(format!("{}.git", git::repo_hash(&url)))
    );
    assert_eq!(git(&repo, &["rev-parse", "--is-bare-repository"]), "true");
    assert!(!git_status(&repo, &["config", "--get", "remote.origin.url"]).success());
    assert!(!decoy.path().join("explicit").exists());
    assert!(!decoy.path().join("xdg").exists());
    assert!(!decoy.path().join("home").exists());
    assert!(!root.join("tack.lock").exists());
    assert!(!root.join("tack.manifest").exists());
}

#[test]
fn renaming_and_copying_change_cache_ownership_not_readability() {
    let parent = tempfile::tempdir().unwrap();
    let root = parent.path().join("original");
    fs::create_dir(&root).unwrap();
    let remote = remote();
    let url = remote.path().to_string_lossy().into_owned();
    config(
        &root,
        json!({"upstream": git_input(&url, json!({"ref": "main"}))}),
        json!({"guide": git_output("upstream", "guide.md", "vendor/guide.md")}),
    );
    ok(&root, Command::Update { input: None });
    ok(&root, Command::Sync { force: false });

    let renamed = parent.path().join("renamed");
    fs::rename(&root, &renamed).unwrap();
    assert!(git::repo_dir(&renamed, &url).is_dir());
    ok(&renamed, Command::Validate);

    let copied = parent.path().join("copied");
    copy_tree(&renamed, &copied);
    let rev = locked_rev(&renamed, "upstream");
    git(
        &git::repo_dir(&copied, &url),
        &["update-ref", "-d", &format!("refs/tack/{rev}")],
    );
    let original = binary_ok(&renamed, &["cache", "show", "upstream"]);
    let copy = binary_ok(&copied, &["cache", "show", "upstream"]);
    assert!(original.contains("healthy"));
    assert!(copy.contains("unpinned"));
    assert!(git::repo_dir(&renamed, &url).join("objects").is_dir());
}

#[test]
fn update_deduplicates_work_skips_cached_fetches_and_reconciles_refs() {
    let project = tempfile::tempdir().unwrap();
    let root = project.path();
    let remote = remote();
    let url = remote.path().to_string_lossy().into_owned();
    config(
        root,
        json!({
            "one": git_input(&url, json!({"ref": "main"})),
            "two": git_input(&url, json!({"ref": "main"})),
        }),
        json!({
            "one": git_output("one", "guide.md", "vendor/one.md"),
            "two": git_output("two", "guide.md", "vendor/two.md"),
        }),
    );
    let (output, log) = binary_with_git_log(root, &["update"]);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(
        fetch_count(&log),
        1,
        "duplicate URL/ref work must fetch once"
    );
    let first = locked_rev(root, "one");
    assert_eq!(first, locked_rev(root, "two"));

    let (output, log) = binary_with_git_log(root, &["update"]);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(fetch_count(&log), 0, "an unchanged ref must not refetch");

    write(remote.path(), "guide.md", b"# New guide\n");
    let second = commit(remote.path(), "second");
    ok(root, Command::Update { input: None });
    let repo = git::repo_dir(root, &url);
    assert!(
        !git_status(
            &repo,
            &["rev-parse", "--verify", &format!("refs/tack/{first}")]
        )
        .success()
    );
    assert_eq!(
        git(&repo, &["rev-parse", &format!("refs/tack/{second}")]),
        second
    );

    // An explicit revision already in the cache updates with no network.
    config(
        root,
        json!({"upstream": git_input(&url, json!({"rev": second}))}),
        json!({"guide": git_output("upstream", "guide.md", "vendor/guide.md")}),
    );
    let moved = remote.path().with_file_name(format!(
        "{}-offline",
        remote.path().file_name().unwrap().to_string_lossy()
    ));
    fs::rename(remote.path(), &moved).unwrap();
    ok(root, Command::Update { input: None });
    assert_eq!(locked_rev(root, "upstream"), second);
}

#[test]
fn unchanged_annotated_tags_do_not_refetch_cached_commits() {
    let project = tempfile::tempdir().unwrap();
    let root = project.path();
    let remote = remote();
    git(remote.path(), &["tag", "-a", "v1", "-m", "release"]);
    let url = remote.path().to_string_lossy().into_owned();
    config(
        root,
        json!({"upstream": git_input(&url, json!({"ref": "v1"}))}),
        json!({}),
    );
    let (output, log) = binary_with_git_log(root, &["update"]);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(fetch_count(&log), 1);
    let (output, log) = binary_with_git_log(root, &["update"]);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(
        fetch_count(&log),
        0,
        "a cached annotated tag must not refetch"
    );
}

#[test]
fn partial_update_reconciles_the_complete_lock_and_removed_urls() {
    let project = tempfile::tempdir().unwrap();
    let root = project.path();
    let one = remote();
    let two = remote();
    let url_one = one.path().to_string_lossy().into_owned();
    let url_two = two.path().to_string_lossy().into_owned();
    let make_config = |include_two: bool| {
        let mut inputs = json!({"one": git_input(&url_one, json!({"ref": "main"}))});
        let mut outputs = json!({"one": git_output("one", "guide.md", "vendor/one.md")});
        if include_two {
            inputs["two"] = git_input(&url_two, json!({"ref": "main"}));
            outputs["two"] = git_output("two", "guide.md", "vendor/two.md");
        }
        config(root, inputs, outputs);
    };
    make_config(true);
    ok(root, Command::Update { input: None });
    let rev_one = locked_rev(root, "one");
    let rev_two = locked_rev(root, "two");
    write(one.path(), "guide.md", b"# One changed\n");
    let new_one = commit(one.path(), "one changed");
    ok(
        root,
        Command::Update {
            input: Some("one".to_string()),
        },
    );
    assert_eq!(locked_rev(root, "one"), new_one);
    assert_eq!(locked_rev(root, "two"), rev_two);
    assert!(git::repo_dir(root, &url_two).is_dir());

    make_config(false);
    ok(
        root,
        Command::Update {
            input: Some("one".to_string()),
        },
    );
    assert!(!git::repo_dir(root, &url_two).exists());
    assert!(
        !git_status(
            &git::repo_dir(root, &url_one),
            &["rev-parse", "--verify", &format!("refs/tack/{rev_one}")],
        )
        .success()
    );
    assert!(
        git_status(
            &git::repo_dir(root, &url_one),
            &["rev-parse", "--verify", &format!("refs/tack/{new_one}")],
        )
        .success()
    );
    assert_ne!(rev_two, new_one);
}

#[test]
fn fetch_is_non_destructive_and_prune_removes_only_stale_cache_data() {
    let project = tempfile::tempdir().unwrap();
    let root = project.path();
    let remote = remote();
    let url = remote.path().to_string_lossy().into_owned();
    config(
        root,
        json!({"upstream": git_input(&url, json!({"ref": "main"}))}),
        json!({"guide": git_output("upstream", "guide.md", "vendor/guide.md")}),
    );
    ok(root, Command::Update { input: None });
    ok(root, Command::Sync { force: false });
    let first = locked_rev(root, "upstream");
    write(remote.path(), "guide.md", b"# Second\n");
    let second = commit(remote.path(), "second");
    ok(root, Command::Update { input: None });
    ok(root, Command::Sync { force: false });
    let repo = git::repo_dir(root, &url);
    git(&repo, &["update-ref", "refs/tack/stale", &second]);

    let orphan_url = "file:///definitely/not/the/active/remote.git";
    let orphan = git::repo_dir(root, orphan_url);
    fs::create_dir_all(orphan.parent().unwrap()).unwrap();
    copy_tree(&repo, &orphan);
    let lock_before = fs::read(root.join(".tack/tack.lock")).unwrap();
    let manifest_before = fs::read(root.join(".tack/tack.manifest")).unwrap();
    ok(root, Command::Fetch { input: None });
    assert_eq!(fs::read(root.join(".tack/tack.lock")).unwrap(), lock_before);
    assert_eq!(
        fs::read(root.join(".tack/tack.manifest")).unwrap(),
        manifest_before
    );
    assert!(git_status(&repo, &["rev-parse", "--verify", "refs/tack/stale"]).success());
    assert!(orphan.is_dir());

    ok(
        root,
        Command::Cache {
            command: CacheCommand::Gc,
        },
    );
    assert!(git_status(&repo, &["rev-parse", "--verify", "refs/tack/stale"]).success());
    ok(
        root,
        Command::Cache {
            command: CacheCommand::Prune {
                dry_run: true,
                apply: false,
            },
        },
    );
    assert!(orphan.is_dir());
    assert!(git_status(&repo, &["rev-parse", "--verify", "refs/tack/stale"]).success());

    ok(
        root,
        Command::Cache {
            command: CacheCommand::Prune {
                dry_run: false,
                apply: true,
            },
        },
    );
    assert!(!orphan.exists());
    assert!(!git_status(&repo, &["rev-parse", "--verify", "refs/tack/stale"]).success());
    assert_eq!(
        git(&repo, &["rev-parse", &format!("refs/tack/{second}")]),
        second
    );
    assert!(!git_status(&repo, &["cat-file", "-e", &format!("{first}^{{commit}}")]).success());
    ok(root, Command::Validate);
}

#[test]
fn fetch_of_a_cached_commit_is_offline_and_restores_its_pin() {
    let project = tempfile::tempdir().unwrap();
    let root = project.path();
    let remote = remote();
    let url = remote.path().to_string_lossy().into_owned();
    config(
        root,
        json!({"upstream": git_input(&url, json!({"ref": "main"}))}),
        json!({}),
    );
    ok(root, Command::Update { input: None });
    let rev = locked_rev(root, "upstream");
    let repo = git::repo_dir(root, &url);
    git(&repo, &["update-ref", "-d", &format!("refs/tack/{rev}")]);
    let moved = remote.path().with_file_name(format!(
        "{}-offline",
        remote.path().file_name().unwrap().to_string_lossy()
    ));
    fs::rename(remote.path(), &moved).unwrap();
    ok(root, Command::Fetch { input: None });
    assert_eq!(git(&repo, &["rev-parse", &format!("refs/tack/{rev}")]), rev);
    assert!(binary_ok(root, &["cache", "show", "upstream"]).contains("healthy"));
}

#[test]
fn inspection_reports_every_cache_health_state() {
    let project = tempfile::tempdir().unwrap();
    let root = project.path();
    let remote = remote();
    let url = remote.path().to_string_lossy().into_owned();
    config(
        root,
        json!({"upstream": git_input(&url, json!({"ref": "main"}))}),
        json!({}),
    );
    ok(root, Command::Update { input: None });
    let repo = git::repo_dir(root, &url);
    let rev = locked_rev(root, "upstream");
    assert!(binary_ok(root, &["cache", "show", "upstream"]).contains("healthy"));

    fs::remove_dir_all(&repo).unwrap();
    assert!(binary_ok(root, &["cache", "show", "upstream"]).contains("missing"));
    ok(root, Command::Fetch { input: None });

    git(&repo, &["update-ref", "-d", &format!("refs/tack/{rev}")]);
    assert!(binary_ok(root, &["cache", "show", "upstream"]).contains("unpinned"));
    ok(root, Command::Fetch { input: None });
    assert!(binary_ok(root, &["cache", "show", "upstream"]).contains("healthy"));

    let lock_path = root.join(".tack/tack.lock");
    let original_lock = fs::read(&lock_path).unwrap();
    let mut lock: Value = serde_json::from_slice(&original_lock).unwrap();
    lock["inputs"]["upstream"]["tree"] =
        json!("git-tree-sha1:0000000000000000000000000000000000000000");
    write(root, ".tack/tack.lock", &serde_json::to_vec(&lock).unwrap());
    assert!(binary_ok(root, &["cache", "show", "upstream"]).contains("tree-mismatch"));
    fs::write(&lock_path, original_lock).unwrap();

    fs::remove_dir_all(&repo).unwrap();
    git(root, &["init", "--bare", "--quiet", repo.to_str().unwrap()]);
    assert!(binary_ok(root, &["cache", "show", "upstream"]).contains("commit-missing"));
    fs::remove_dir_all(&repo).unwrap();
    fs::create_dir_all(&repo).unwrap();
    write(&repo, "not-a-repo", b"junk");
    assert!(binary_ok(root, &["cache", "show", "upstream"]).contains("invalid"));
}

#[test]
fn reserved_tree_is_excluded_from_local_inputs_and_render_destinations() {
    let project = tempfile::tempdir().unwrap();
    let root = project.path();
    write(root, "vendor/source.md", b"# Source\n");
    config(
        root,
        json!({"project": {"type": "local", "path": "."}}),
        json!({"guide": {"from": "project", "path": "vendor/source.md", "to": "vendor/guide.md"}}),
    );
    ok(root, Command::Update { input: None });
    let first = fs::read(root.join(".tack/tack.lock")).unwrap();
    write(root, ".tack/cache/random/objects/junk", b"ignored");
    ok(root, Command::Update { input: None });
    assert_eq!(fs::read(root.join(".tack/tack.lock")).unwrap(), first);
    write(root, ".config.tack-tmp-backup/keep.txt", b"legitimate");
    ok(root, Command::Update { input: None });
    assert_ne!(fs::read(root.join(".tack/tack.lock")).unwrap(), first);
    ok(root, Command::Sync { force: false });
    assert_eq!(
        fs::read(root.join("vendor/guide.md")).unwrap(),
        b"# Source\n"
    );

    let inside = root.join(".tack/rendered");
    assert!(err(root, Command::Render { out: inside }).contains("reserved `.tack/`"));
    assert!(!root.join(".tack/rendered").exists());

    config(
        root,
        json!({"project": {"type": "local", "path": "."}}),
        json!({"bad": git_output("project", "vendor/source.md", ".tack/guide.md")}),
    );
    assert!(err(root, Command::Update { input: None }).contains("reserved `.tack/`"));

    config(
        root,
        json!({"bad": {"type": "local", "path": ".tack"}}),
        json!({}),
    );
    assert!(err(root, Command::Update { input: None }).contains("reserved `.tack/`"));

    let outside = tempfile::tempdir().unwrap();
    #[cfg(unix)]
    {
        let alias = outside.path().join("alias");
        std::os::unix::fs::symlink(root.join(".tack"), &alias).unwrap();
        config(
            root,
            json!({"bad": {"type": "local", "path": alias}}),
            json!({}),
        );
        assert!(err(root, Command::Update { input: None }).contains("reserved `.tack/`"));
    }
}

#[test]
fn symlinked_state_and_cache_paths_are_rejected() {
    let project = tempfile::tempdir().unwrap();
    let root = project.path();
    let outside = tempfile::tempdir().unwrap();
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(outside.path(), root.join(".tack")).unwrap();
        assert!(err(root, Command::Init).contains("symlink"));
        assert!(!outside.path().join("tack.json").exists());
        fs::remove_file(root.join(".tack")).unwrap();
    }

    ok(root, Command::Init);
    let target = outside.path().join("lock");
    fs::write(&target, b"{}").unwrap();
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(&target, root.join(".tack/tack.lock")).unwrap();
        assert!(err(root, Command::Update { input: None }).contains("symlink"));
        fs::remove_file(root.join(".tack/tack.lock")).unwrap();
        std::os::unix::fs::symlink(outside.path(), root.join(".tack/cache")).unwrap();
        assert!(err(root, Command::Update { input: None }).contains("symlink"));
    }
}

#[test]
fn batch_reads_handle_binary_large_and_shared_snapshots() {
    let project = tempfile::tempdir().unwrap();
    let root = project.path();
    let remote = tempfile::tempdir().unwrap();
    init_remote(remote.path());
    let url = remote.path().to_string_lossy().into_owned();
    let binary_bytes: Vec<u8> = (0..=255).cycle().take(8193).collect();
    let large_bytes: Vec<u8> = (0..3 * 1024 * 1024)
        .map(|index| ((index * 31 + index / 97) % 256) as u8)
        .collect();
    write(remote.path(), "binary.dat", &binary_bytes);
    write(remote.path(), "large.dat", &large_bytes);
    write(remote.path(), "duplicate.dat", &binary_bytes);
    commit(remote.path(), "binary and large files");
    config(
        root,
        json!({
            "one": git_input(&url, json!({"ref": "main"})),
            "two": git_input(&url, json!({"ref": "main"})),
        }),
        json!({
            "binary": git_output("one", "binary.dat", "vendor/binary.dat"),
            "large": git_output("one", "large.dat", "vendor/large.dat"),
            "duplicate": git_output("two", "duplicate.dat", "vendor/duplicate.dat"),
        }),
    );
    ok(root, Command::Update { input: None });
    let (output, log) = binary_with_git_log(root, &["sync"]);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(
        batch_count(&log),
        1,
        "shared Git identities must share one batch reader"
    );
    assert_eq!(
        fs::read(root.join("vendor/binary.dat")).unwrap(),
        binary_bytes
    );
    assert_eq!(
        fs::read(root.join("vendor/large.dat")).unwrap(),
        large_bytes
    );
    assert_eq!(
        fs::read(root.join("vendor/duplicate.dat")).unwrap(),
        binary_bytes
    );
}

#[test]
fn concurrent_fetch_prune_and_update_serialize_without_losing_pins() {
    let project = tempfile::tempdir().unwrap();
    let root = project.path();
    let remote = remote();
    let url = remote.path().to_string_lossy().into_owned();
    config(
        root,
        json!({"upstream": git_input(&url, json!({"ref": "main"}))}),
        json!({"guide": git_output("upstream", "guide.md", "vendor/guide.md")}),
    );
    ok(root, Command::Update { input: None });
    let mut children = Vec::new();
    for args in [
        vec!["fetch"],
        vec!["cache", "prune", "--apply"],
        vec!["update"],
    ] {
        children.push(
            Process::new(env!("CARGO_BIN_EXE_tack"))
                .current_dir(root)
                .args(args)
                .env("NO_COLOR", "1")
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::piped())
                .spawn()
                .unwrap(),
        );
    }
    for child in children {
        let output = child.wait_with_output().unwrap();
        assert!(
            output.status.success(),
            "concurrent command failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
    let rev = locked_rev(root, "upstream");
    assert_eq!(
        git(
            &git::repo_dir(root, &url),
            &["rev-parse", &format!("refs/tack/{rev}")]
        ),
        rev
    );
    ok(root, Command::Validate);
}

#[test]
fn cache_gc_refuses_to_prune_unpinned_active_commits() {
    let project = tempfile::tempdir().unwrap();
    let root = project.path();
    let remote = remote();
    let url = remote.path().to_string_lossy().into_owned();
    config(
        root,
        json!({"upstream": git_input(&url, json!({"ref": "main"}))}),
        json!({}),
    );
    ok(root, Command::Update { input: None });
    let first = locked_rev(root, "upstream");
    write(remote.path(), "guide.md", b"# Second\n");
    let second = commit(remote.path(), "second");
    let repo = git::repo_dir(root, &url);
    git::fetch(&repo, &url, &second).unwrap();
    let tree = git::commit_tree(&repo, &second).unwrap();
    let mut lock: Value =
        serde_json::from_slice(&fs::read(root.join(".tack/tack.lock")).unwrap()).unwrap();
    lock["inputs"]["upstream"]["rev"] = json!(second);
    lock["inputs"]["upstream"]["tree"] = json!(format!("git-tree-sha1:{tree}"));
    write(
        root,
        ".tack/tack.lock",
        &serde_json::to_vec_pretty(&lock).unwrap(),
    );

    let error = err(
        root,
        Command::Cache {
            command: CacheCommand::Gc,
        },
    );
    assert!(
        error.contains("not pinned"),
        "GC must refuse the crash window: {error}"
    );
    assert!(
        git_status(
            &repo,
            &["rev-parse", "--verify", &format!("refs/tack/{first}")]
        )
        .success()
    );
    assert!(git_status(&repo, &["cat-file", "-e", &format!("{second}^{{commit}}")]).success());

    ok(root, Command::Fetch { input: None });
    ok(
        root,
        Command::Cache {
            command: CacheCommand::Gc,
        },
    );
    assert_eq!(
        git(&repo, &["rev-parse", &format!("refs/tack/{second}")]),
        second
    );
}

#[test]
fn prune_recovers_the_lock_saved_before_pins_crash_window() {
    let project = tempfile::tempdir().unwrap();
    let root = project.path();
    let remote = remote();
    let url = remote.path().to_string_lossy().into_owned();
    config(
        root,
        json!({"upstream": git_input(&url, json!({"ref": "main"}))}),
        json!({}),
    );
    ok(root, Command::Update { input: None });
    let first = locked_rev(root, "upstream");
    write(remote.path(), "guide.md", b"# Second\n");
    let second = commit(remote.path(), "second");
    let repo = git::repo_dir(root, &url);
    git::fetch(&repo, &url, &second).unwrap();
    let tree = git::commit_tree(&repo, &second).unwrap();
    let mut lock: Value =
        serde_json::from_slice(&fs::read(root.join(".tack/tack.lock")).unwrap()).unwrap();
    lock["inputs"]["upstream"]["rev"] = json!(second);
    lock["inputs"]["upstream"]["tree"] = json!(format!("git-tree-sha1:{tree}"));
    write(
        root,
        ".tack/tack.lock",
        &serde_json::to_vec_pretty(&lock).unwrap(),
    );

    ok(
        root,
        Command::Cache {
            command: CacheCommand::Prune {
                dry_run: false,
                apply: true,
            },
        },
    );
    assert_eq!(
        git(&repo, &["rev-parse", &format!("refs/tack/{second}")]),
        second
    );
    assert!(
        !git_status(
            &repo,
            &["rev-parse", "--verify", &format!("refs/tack/{first}")]
        )
        .success()
    );
    assert!(git_status(&repo, &["cat-file", "-e", &format!("{second}^{{commit}}")]).success());
    ok(root, Command::Validate);
}

#[test]
fn symlinks_inside_cached_repositories_are_refused() {
    let project = tempfile::tempdir().unwrap();
    let root = project.path();
    let remote = remote();
    let url = remote.path().to_string_lossy().into_owned();
    config(
        root,
        json!({"upstream": git_input(&url, json!({"ref": "main"}))}),
        json!({}),
    );
    ok(root, Command::Update { input: None });
    let repo = git::repo_dir(root, &url);
    let outside = tempfile::tempdir().unwrap();
    fs::rename(repo.join("objects"), outside.path().join("objects")).unwrap();
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(outside.path().join("objects"), repo.join("objects")).unwrap();
        let error = err(
            root,
            Command::Cache {
                command: CacheCommand::Show {
                    input: "upstream".to_string(),
                },
            },
        );
        assert!(
            error.contains("symlink"),
            "inspection must reject links: {error}"
        );
        let error = err(root, Command::Fetch { input: None });
        assert!(
            error.contains("symlink"),
            "fetch must reject links: {error}"
        );
        assert!(outside.path().join("objects").is_dir());
    }
}

#[test]
fn partial_update_on_a_clone_fetches_the_complete_locked_set() {
    let parent = tempfile::tempdir().unwrap();
    let root = parent.path().join("project");
    fs::create_dir(&root).unwrap();
    ok(&root, Command::Init);
    let one = remote();
    let two = remote();
    let url_one = one.path().to_string_lossy().into_owned();
    let url_two = two.path().to_string_lossy().into_owned();
    config(
        &root,
        json!({
            "one": git_input(&url_one, json!({"ref": "main"})),
            "two": git_input(&url_two, json!({"ref": "main"})),
        }),
        json!({
            "one": git_output("one", "guide.md", "vendor/one.md"),
            "two": git_output("two", "guide.md", "vendor/two.md"),
        }),
    );
    ok(&root, Command::Update { input: None });
    git(&root, &["init", "--quiet"]);
    git(&root, &["add", "-A"]);
    git(&root, &["commit", "--quiet", "-m", "track tack state"]);
    let clone = parent.path().join("clone");
    git(
        parent.path(),
        &[
            "clone",
            "--quiet",
            root.to_str().unwrap(),
            clone.to_str().unwrap(),
        ],
    );
    assert!(!clone.join(".tack/cache").exists());

    ok(
        &clone,
        Command::Update {
            input: Some("one".to_string()),
        },
    );
    assert!(git::repo_dir(&clone, &url_one).is_dir());
    assert!(git::repo_dir(&clone, &url_two).is_dir());
    ok(&clone, Command::Validate);
}

#[test]
fn fetch_checks_every_locked_tree_for_duplicate_identities() {
    let project = tempfile::tempdir().unwrap();
    let root = project.path();
    let remote = remote();
    let url = remote.path().to_string_lossy().into_owned();
    config(
        root,
        json!({
            "one": git_input(&url, json!({"ref": "main"})),
            "two": git_input(&url, json!({"ref": "main"})),
        }),
        json!({}),
    );
    ok(root, Command::Update { input: None });
    let lock_path = root.join(".tack/tack.lock");
    let mut lock: Value = serde_json::from_slice(&fs::read(&lock_path).unwrap()).unwrap();
    lock["inputs"]["two"]["tree"] = json!("git-tree-sha1:0000000000000000000000000000000000000000");
    write(
        root,
        ".tack/tack.lock",
        &serde_json::to_vec_pretty(&lock).unwrap(),
    );
    let tampered = fs::read(&lock_path).unwrap();
    let error = err(root, Command::Fetch { input: None });
    assert!(
        error.contains("lock records"),
        "every duplicate tree must be checked: {error}"
    );
    assert_eq!(fs::read(&lock_path).unwrap(), tampered);
}

#[test]
fn partial_update_checks_every_retained_locked_tree() {
    let project = tempfile::tempdir().unwrap();
    let root = project.path();
    let remote = remote();
    let url = remote.path().to_string_lossy().into_owned();
    config(
        root,
        json!({
            "one": git_input(&url, json!({"ref": "main"})),
            "two": git_input(&url, json!({"ref": "main"})),
        }),
        json!({}),
    );
    ok(root, Command::Update { input: None });
    let lock_path = root.join(".tack/tack.lock");
    let mut lock: Value = serde_json::from_slice(&fs::read(&lock_path).unwrap()).unwrap();
    lock["inputs"]["two"]["tree"] = json!("git-tree-sha1:0000000000000000000000000000000000000000");
    write(
        root,
        ".tack/tack.lock",
        &serde_json::to_vec_pretty(&lock).unwrap(),
    );
    let tampered = fs::read(&lock_path).unwrap();
    let error = err(
        root,
        Command::Update {
            input: Some("one".to_string()),
        },
    );
    assert!(
        error.contains("lock records"),
        "partial update must validate retained trees: {error}"
    );
    assert_eq!(fs::read(&lock_path).unwrap(), tampered);
}

#[test]
fn validate_memoizes_shared_git_snapshots() {
    let project = tempfile::tempdir().unwrap();
    let root = project.path();
    let remote = remote();
    let url = remote.path().to_string_lossy().into_owned();
    config(
        root,
        json!({
            "one": git_input(&url, json!({"ref": "main"})),
            "two": git_input(&url, json!({"ref": "main"})),
        }),
        json!({}),
    );
    ok(root, Command::Update { input: None });
    let (output, log) = binary_with_git_log(root, &["validate"]);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(batch_count(&log), 1);
}

#[test]
fn cache_inspection_is_read_only_and_reports_orphans() {
    let project = tempfile::tempdir().unwrap();
    let root = project.path();
    ok(root, Command::Init);
    config(root, json!({}), json!({}));
    ok(root, Command::Update { input: None });
    assert!(!root.join(".tack/cache").exists());
    assert!(binary_ok(root, &["cache", "ls"]).contains("cache empty"));
    assert!(!root.join(".tack/cache").exists());

    let orphan_url = "file:///orphan.git";
    let orphan = git::repo_dir(root, orphan_url);
    git::ensure_repo(&orphan).unwrap();
    let output = binary_ok(root, &["cache", "ls"]);
    assert!(output.contains("orphan"));
    assert!(output.contains(&git::repo_hash(orphan_url)));
    assert!(output.contains(&orphan.display().to_string()));
    assert!(!binary_ok(root, &["cache", "prune", "--dry-run"]).contains("nothing to prune"));
    assert!(orphan.is_dir());
}
