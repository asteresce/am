//! Adversarial filesystem tests: symlinks and special files inside and
//! around managed outputs must fail loudly, never redirecting reads,
//! writes, or deletions outside the project tree.

#![cfg(unix)]

mod common;

use common::{Fixture, Source};
use std::fs;
use std::os::unix::fs::symlink;
use tack::cli::Command;

fn config_with(source: &std::path::Path, outputs: &str) -> String {
    format!(
        r#"{{
  "version": 1,
  "patch": {{"json": []}},
  "inputs": {{
    "src": {{"type": "local", "path": "{}"}}
  }},
  "outputs": {{{outputs}}}
}}"#,
        source.display(),
    )
}

fn file_output(to: &str) -> String {
    format!(r#""guide": {{"from": "src", "path": "guide.md", "to": "{to}"}}"#)
}

/// A directory output over `templates` rooted at `to`.
fn dir_output(to: &str) -> String {
    format!(r#""templates": {{"from": "src", "path": "templates", "to": "{to}"}}"#)
}

fn base_fixture() -> (Fixture, Source) {
    let fixture = Fixture::new();
    let source = Source::new();
    source.write("guide.md", "# Hello\n");
    source.write("templates/a.md", "# A\n");
    (fixture, source)
}

#[test]
fn symlinked_output_root_is_refused() {
    let (fixture, source) = base_fixture();
    let outside = tempfile::tempdir().unwrap();
    fixture.config(&config_with(source.path(), &dir_output("vendor/templates")));
    fixture.expect_ok(common::update(None));

    // The managed destination root is replaced by a symlink to an
    // outside directory: discovery and sync refuse to follow it.
    // (`render` is unaffected: it never reads or writes project
    // destinations.)
    fs::create_dir_all(fixture.root.join("vendor")).unwrap();
    symlink(outside.path(), fixture.root.join("vendor/templates")).unwrap();

    for command in [Command::Check, common::sync(false)] {
        let error = fixture.expect_err(command);
        assert!(
            error.contains("symlink"),
            "a symlinked output root must be refused: {error}"
        );
    }
    assert_eq!(
        fs::read_dir(outside.path()).unwrap().count(),
        0,
        "nothing may be written or removed through the symlink"
    );
}

#[test]
fn symlinked_nested_directory_inside_managed_output_is_refused() {
    let (fixture, source) = base_fixture();
    fixture.config(&config_with(source.path(), &dir_output("vendor/templates")));
    fixture.expect_ok(common::update(None));
    fixture.expect_ok(common::sync(false));

    // A directory symlink appears inside the managed tree: discovery
    // fails loudly instead of traversing it.
    let outside = tempfile::tempdir().unwrap();
    fs::write(outside.path().join("evil.txt"), "stolen\n").unwrap();
    symlink(outside.path(), fixture.root.join("vendor/templates/linked")).unwrap();

    let error = fixture.expect_err(Command::Check);
    assert!(
        error.contains("symlink") && error.contains("linked"),
        "a symlink inside a managed directory must be refused: {error}"
    );
    let error = fixture.expect_err(common::sync(false));
    assert!(
        error.contains("symlink"),
        "sync must refuse the same symlink: {error}"
    );
    // The planned file is untouched, and nothing followed the link.
    assert_eq!(fixture.read("vendor/templates/a.md").unwrap(), "# A\n");
    assert!(outside.path().join("evil.txt").exists());
}

#[test]
fn symlinked_destination_parent_is_refused_for_writes() {
    let (fixture, source) = base_fixture();
    let outside = tempfile::tempdir().unwrap();
    fixture.config(&config_with(source.path(), &file_output("vendor/guide.md")));
    fixture.expect_ok(common::update(None));

    // The parent of a planned file is a symlink: no command may write
    // through it.
    symlink(outside.path(), fixture.root.join("vendor")).unwrap();
    let error = fixture.expect_err(common::sync(false));
    assert!(
        error.contains("symlink"),
        "a symlinked destination parent must be refused: {error}"
    );
    assert!(
        !outside.path().join("guide.md").exists(),
        "sync must not write through the symlinked parent"
    );
    // The symlink itself is left in place: refuse, never repair.
    assert!(
        fs::symlink_metadata(fixture.root.join("vendor"))
            .unwrap()
            .is_symlink()
    );
}

#[test]
fn symlink_replacing_a_planned_file_is_refused() {
    let (fixture, source) = base_fixture();
    fixture.config(&config_with(source.path(), &file_output("vendor/guide.md")));
    fixture.expect_ok(common::update(None));
    fixture.expect_ok(common::sync(false));

    // The planned file is replaced by a symlink: reads refuse to follow
    // it, so sync fails loudly instead of reconciling through it.
    let outside = tempfile::tempdir().unwrap();
    fs::write(outside.path().join("decoy.md"), "decoy\n").unwrap();
    fs::remove_file(fixture.root.join("vendor/guide.md")).unwrap();
    symlink(
        outside.path().join("decoy.md"),
        fixture.root.join("vendor/guide.md"),
    )
    .unwrap();

    let error = fixture.expect_err(Command::Check);
    assert!(
        error.contains("symlink"),
        "reading a symlinked planned file must be refused: {error}"
    );
    let error = fixture.expect_err(common::sync(true));
    assert!(
        error.contains("symlink"),
        "even --force must refuse to follow the symlink: {error}"
    );
    assert!(outside.path().join("decoy.md").exists());
}

#[test]
fn symlinked_json_targets_are_refused() {
    let (fixture, source) = base_fixture();
    let outside = tempfile::tempdir().unwrap();
    let config = format!(
        r#"{{
  "version": 1,
  "patch": {{"json": [
    {{"file": "cfg/settings.json", "content": {{"mode": "strict"}}}}
  ]}},
  "inputs": {{
    "src": {{"type": "local", "path": "{}"}}
  }},
  "outputs": {{{}}}
}}"#,
        source.path().display(),
        file_output("vendor/guide.md")
    );
    fixture.config(&config);
    fixture.expect_ok(common::update(None));

    // A symlinked target parent.
    symlink(outside.path(), fixture.root.join("cfg")).unwrap();
    let error = fixture.expect_err(common::sync(false));
    assert!(
        error.contains("symlink"),
        "a symlinked JSON target parent must be refused: {error}"
    );

    // A symlinked target file: unlink the directory link first —
    // removing a symlink is an unlink, not a rmdir.
    fs::remove_file(fixture.root.join("cfg")).unwrap();
    fs::write(outside.path().join("settings.json"), "{}").unwrap();
    fs::create_dir_all(fixture.root.join("cfg")).unwrap();
    symlink(
        outside.path().join("settings.json"),
        fixture.root.join("cfg/settings.json"),
    )
    .unwrap();
    let error = fixture.expect_err(common::sync(false));
    assert!(
        error.contains("symlink"),
        "a symlinked JSON target must be refused: {error}"
    );
    assert_eq!(
        fs::read_to_string(outside.path().join("settings.json")).unwrap(),
        "{}"
    );
}

#[test]
fn special_files_inside_managed_directories_fail_loudly() {
    let (fixture, source) = base_fixture();
    fixture.config(&config_with(source.path(), &dir_output("vendor/templates")));
    fixture.expect_ok(common::update(None));
    fixture.expect_ok(common::sync(false));

    // A FIFO inside the managed directory is an error, never a silent
    // traversal target or something sync "manages".
    let status = std::process::Command::new("mkfifo")
        .arg(fixture.root.join("vendor/templates/pipe"))
        .status()
        .expect("mkfifo should be available on Unix");
    assert!(status.success(), "mkfifo should succeed");

    let error = fixture.expect_err(Command::Check);
    assert!(
        error.contains("special file") && error.contains("pipe"),
        "special files inside managed directories must fail loudly: {error}"
    );
    let error = fixture.expect_err(common::sync(false));
    assert!(
        error.contains("special file"),
        "sync must refuse special files: {error}"
    );
    assert!(fixture.exists("vendor/templates/pipe"));
}

#[test]
fn orphan_removal_refuses_symlinked_paths() {
    let (fixture, source) = base_fixture();
    fixture.config(&config_with(
        source.path(),
        r#""guide": {"from": "src", "path": "guide.md", "to": "vendor/guide.md"},
           "other": {"from": "src", "path": "templates/a.md", "to": "vendor/other.md"}"#,
    ));
    fixture.expect_ok(common::update(None));
    fixture.expect_ok(common::sync(false));

    // Drop an output and replace its file with a symlink: cleanup must
    // refuse rather than remove through (or even remove) the link.
    let outside = tempfile::tempdir().unwrap();
    fs::write(outside.path().join("keep.md"), "keep\n").unwrap();
    fs::remove_file(fixture.root.join("vendor/other.md")).unwrap();
    symlink(
        outside.path().join("keep.md"),
        fixture.root.join("vendor/other.md"),
    )
    .unwrap();
    fixture.config(&config_with(
        source.path(),
        r#""guide": {"from": "src", "path": "guide.md", "to": "vendor/guide.md"}"#,
    ));
    fixture.expect_ok(common::update(None));

    let error = fixture.expect_err(common::sync(false));
    assert!(
        error.contains("symlink"),
        "orphan cleanup must refuse symlinks: {error}"
    );
    assert!(outside.path().join("keep.md").exists());
}

#[test]
fn render_refuses_reserved_tack_destination() {
    let (fixture, source) = base_fixture();
    fixture.config(&config_with(source.path(), &file_output("vendor/guide.md")));
    fixture.expect_ok(common::update(None));

    let error = fixture.expect_err(common::render(&fixture.root.join(".tack/rendered")));
    assert!(
        error.contains("reserved"),
        "render may not write into `.tack/`: {error}"
    );
    assert!(!fixture.exists(".tack/rendered"));
}

#[test]
fn render_refuses_symlinked_destination_components() {
    let (fixture, source) = base_fixture();
    let outside = tempfile::tempdir().unwrap();
    fixture.config(&config_with(source.path(), &file_output("vendor/guide.md")));
    fixture.expect_ok(common::update(None));

    // The render destination contains a symlinked component: nothing
    // may be written through it.
    let out = tempfile::tempdir().unwrap();
    symlink(outside.path(), out.path().join("vendor")).unwrap();
    let error = fixture.expect_err(common::render(out.path()));
    assert!(
        error.contains("symlink"),
        "render must refuse symlinked destinations: {error}"
    );
    assert!(
        !outside.path().join("guide.md").exists(),
        "render must not write through the symlink"
    );
}

#[test]
fn tampered_manifest_paths_are_rejected() {
    let (fixture, source) = base_fixture();
    fixture.config(&config_with(source.path(), &file_output("vendor/guide.md")));
    fixture.expect_ok(common::update(None));
    fixture.expect_ok(common::sync(false));

    // A hand-edited manifest with an escaping path must be rejected at
    // load time, before any removal follows it.
    let manifest: serde_json::Value =
        serde_json::from_str(&fixture.read(".tack/tack.manifest").unwrap()).unwrap();
    let mut tampered = manifest;
    tampered[0]["files"][0]["path"] = serde_json::json!("../outside.md");
    fixture.write(
        ".tack/tack.manifest",
        &serde_json::to_string_pretty(&tampered).unwrap(),
    );

    let error = fixture.expect_err(Command::Check);
    assert!(
        error.contains("manifest file path"),
        "escaping manifest paths must be rejected: {error}"
    );
    assert!(
        error.contains("traverses") || error.contains("not a safe"),
        "the rejection should name the problem: {error}"
    );
}
