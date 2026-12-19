//! Multi-file sync recovery: `sync` is atomic per file, not across the
//! project. These tests inject failures mid-run and verify the recovery
//! model: a failed sync never loses data, `check` always describes the
//! remaining work precisely, and a repeated `sync` converges.
//!
//! Write failures are injected with read-only directories, which only
//! bite for non-root users; those tests skip when running as root. The
//! fail-fast tests use directories planted at planned destinations and
//! run everywhere.

#![cfg(unix)]

mod common;

use common::{Fixture, Source};
use std::fs;
use std::os::unix::fs::PermissionsExt as _;
use tack::cli::Command;

/// Whether the process can bypass directory permissions; when true the
/// permission-based failure injections cannot hold.
fn running_as_root() -> bool {
    std::process::Command::new("id")
        .arg("-u")
        .output()
        .map(|out| String::from_utf8_lossy(&out.stdout).trim() == "0")
        .unwrap_or(false)
}

/// Make a directory writable or read-only.
fn set_writable(dir: &std::path::Path, writable: bool) {
    let mut permissions = fs::metadata(dir).unwrap().permissions();
    permissions.set_mode(if writable { 0o755 } else { 0o555 });
    fs::set_permissions(dir, permissions).unwrap();
}

fn two_output_config(source: &std::path::Path, a_to: &str, b_to: &str) -> String {
    format!(
        r#"{{
  "version": 1,
  "inputs": {{
    "src": {{"type": "local", "path": "{}"}}
  }},
  "outputs": {{
    "a": {{"from": "src", "path": "a.md", "to": "{a_to}"}},
    "b": {{"from": "src", "path": "b.md", "to": "{b_to}"}}
  }}
}}"#,
        source.display()
    )
}

fn two_file_source() -> Source {
    let source = Source::new();
    source.write("a.md", "# A\n");
    source.write("b.md", "# B\n");
    source
}

#[test]
fn write_failure_midway_recovers() {
    if running_as_root() {
        eprintln!("skipping: permission-based failure injection cannot hold as root");
        return;
    }
    let fixture = Fixture::new();
    let source = two_file_source();
    fixture.config(&two_output_config(
        source.path(),
        "vendor/a.md",
        "vendor/read-only/b.md",
    ));
    fixture.expect_ok(common::update(None));
    fs::create_dir_all(fixture.root.join("vendor/read-only")).unwrap();
    set_writable(&fixture.root.join("vendor/read-only"), false);

    // The first output writes; the second fails on the read-only parent.
    let error = fixture.expect_err(common::sync(false));
    assert!(
        error.contains("failed to create") || error.contains("failed to move"),
        "sync should fail at the unwritable destination: {error}"
    );
    assert_eq!(fixture.read("vendor/a.md").unwrap(), "# A\n");
    assert!(!fixture.exists("vendor/read-only/b.md"));

    // check reports exactly the remaining work: file a is on disk but
    // not recorded (adopt), file b is still pending.
    assert_eq!(fixture.run(Command::Check).unwrap(), 1);

    // Fixing the cause and re-running converges.
    set_writable(&fixture.root.join("vendor/read-only"), true);
    fixture.expect_ok(common::sync(false));
    assert_eq!(fixture.read("vendor/read-only/b.md").unwrap(), "# B\n");
    assert_eq!(fixture.run(Command::Check).unwrap(), 0);
    let manifest = fixture.read(".tack/tack.manifest").unwrap();
    assert!(
        manifest.contains("vendor/read-only/b.md"),
        "manifest: {manifest}"
    );
}

fn one_output_config(source: &std::path::Path, a_to: &str) -> String {
    format!(
        r#"{{
  "version": 1,
  "inputs": {{
    "src": {{"type": "local", "path": "{}"}}
  }},
  "outputs": {{
    "a": {{"from": "src", "path": "a.md", "to": "{a_to}"}}
  }}
}}"#,
        source.display()
    )
}

#[test]
fn removal_failure_during_orphan_cleanup_recovers() {
    if running_as_root() {
        eprintln!("skipping: permission-based failure injection cannot hold as root");
        return;
    }
    let fixture = Fixture::new();
    let source = two_file_source();
    fixture.config(&two_output_config(
        source.path(),
        "vendor/a.md",
        "vendor/other/b.md",
    ));
    fixture.expect_ok(common::update(None));
    fixture.expect_ok(common::sync(false));
    assert!(fixture.exists("vendor/other/b.md"));

    // Drop output `b`, then make its directory read-only: cleanup now
    // fails after the sync has committed to removing the orphan.
    fixture.config(&one_output_config(source.path(), "vendor/a.md"));
    fixture.expect_ok(common::update(None));
    set_writable(&fixture.root.join("vendor/other"), false);

    let error = fixture.expect_err(common::sync(false));
    assert!(
        error.contains("failed to remove"),
        "orphan cleanup should fail loudly: {error}"
    );
    // The surviving output and the orphan are both untouched.
    assert_eq!(fixture.read("vendor/a.md").unwrap(), "# A\n");
    assert!(fixture.exists("vendor/other/b.md"));

    // Recovery: restore permissions and sync again.
    set_writable(&fixture.root.join("vendor/other"), true);
    fixture.expect_ok(common::sync(false));
    assert!(!fixture.exists("vendor/other/b.md"));
    assert_eq!(fixture.run(Command::Check).unwrap(), 0);
}

#[test]
fn json_write_failure_after_outputs_recovers() {
    if running_as_root() {
        eprintln!("skipping: permission-based failure injection cannot hold as root");
        return;
    }
    let fixture = Fixture::new();
    let source = two_file_source();
    fixture.config(&format!(
        r#"{{
  "version": 1,
  "patch": {{"json": [
    {{"file": "cfg/settings.json", "content": {{"mode": "strict"}}}}
  ]}},
  "inputs": {{
    "src": {{"type": "local", "path": "{}"}}
  }},
  "outputs": {{
    "a": {{"from": "src", "path": "a.md", "to": "vendor/a.md"}}
  }}
}}"#,
        source.path().display()
    ));
    fixture.expect_ok(common::update(None));
    fs::create_dir_all(fixture.root.join("cfg")).unwrap();
    set_writable(&fixture.root.join("cfg"), false);

    // The managed output is written; the JSON target cannot be.
    let error = fixture.expect_err(common::sync(false));
    assert!(
        error.contains("failed to create") || error.contains("failed to move"),
        "sync should fail at the JSON target: {error}"
    );
    assert_eq!(fixture.read("vendor/a.md").unwrap(), "# A\n");
    assert!(!fixture.exists("cfg/settings.json"));

    // The manifest was not rewritten: check still sees the written
    // output as unrecorded and the JSON change as pending.
    assert_eq!(fixture.run(Command::Check).unwrap(), 1);

    // Recovery: fix the target directory and converge.
    set_writable(&fixture.root.join("cfg"), true);
    fixture.expect_ok(common::sync(false));
    let settings: serde_json::Value =
        serde_json::from_str(&fixture.read("cfg/settings.json").unwrap()).unwrap();
    assert_eq!(settings, serde_json::json!({"mode": "strict"}));
    assert_eq!(fixture.run(Command::Check).unwrap(), 0);
}

#[test]
fn manifest_write_failure_after_outputs_recovers() {
    let fixture = Fixture::new();
    let source = two_file_source();
    fixture.config(&two_output_config(
        source.path(),
        "vendor/a.md",
        "vendor/b.md",
    ));
    fixture.expect_ok(common::update(None));

    // Project outputs use temporaries inside `.tack/`, but the manifest has
    // its own predictable temporary family. Block every serial so only the
    // final state write fails, after both outputs have been written.
    let outside = tempfile::tempdir().unwrap();
    let target = outside.path().join("target");
    fs::write(&target, b"outside").unwrap();
    let mut stale = Vec::new();
    for serial in 0..128 {
        let path = fixture.root.join(format!(
            ".tack/.tack.manifest.tack-tmp-{}-{serial}",
            std::process::id()
        ));
        std::os::unix::fs::symlink(&target, &path).unwrap();
        stale.push(path);
    }

    let error = fixture.expect_err(common::sync(false));
    assert!(
        error.contains("unique atomic temporary"),
        "sync should fail at the manifest: {error}"
    );
    assert_eq!(fixture.read("vendor/a.md").unwrap(), "# A\n");
    assert_eq!(fixture.read("vendor/b.md").unwrap(), "# B\n");
    assert!(!fixture.exists(".tack/tack.manifest"));
    assert_eq!(fs::read(&target).unwrap(), b"outside");

    // With the manifest missing, check reports both files as correct on
    // disk but unrecorded — exactly the remaining work.
    assert_eq!(fixture.run(Command::Check).unwrap(), 1);

    // Removing the stale temporary and repeating sync converges without
    // rewriting the already-correct file contents.
    for path in stale {
        fs::remove_file(path).unwrap();
    }
    fixture.expect_ok(common::sync(false));
    assert_eq!(fixture.read("vendor/a.md").unwrap(), "# A\n");
    assert_eq!(fixture.run(Command::Check).unwrap(), 0);
}

#[test]
fn unreadable_destinations_fail_before_any_write() {
    // No permission injection: a directory planted at a planned
    // destination makes discovery fail, and diff runs to completion
    // before any mutation.
    let fixture = Fixture::new();
    let source = two_file_source();
    fixture.config(&two_output_config(
        source.path(),
        "vendor/a.md",
        "vendor/b.md",
    ));
    fixture.expect_ok(common::update(None));
    fs::create_dir_all(fixture.root.join("vendor/b.md")).unwrap();

    for command in [Command::Check, common::sync(false)] {
        let error = fixture.expect_err(command);
        assert!(
            error.contains("failed to read") && error.contains("vendor/b.md"),
            "an unreadable destination must fail loudly: {error}"
        );
    }
    // Nothing was written: the failure happened before any mutation.
    assert!(!fixture.exists("vendor/a.md"));
    assert!(!fixture.exists(".tack/tack.manifest"));

    // Removing the obstacle restores a normal flow.
    fs::remove_dir_all(fixture.root.join("vendor/b.md")).unwrap();
    fixture.expect_ok(common::sync(false));
    assert_eq!(fixture.run(Command::Check).unwrap(), 0);
}

#[test]
fn conflicts_block_all_writes() {
    let fixture = Fixture::new();
    let source = two_file_source();
    fixture.config(&two_output_config(
        source.path(),
        "vendor/a.md",
        "vendor/b.md",
    ));
    fixture.expect_ok(common::update(None));
    fixture.expect_ok(common::sync(false));

    // Change the source and hand-edit one output: the conflict blocks
    // the entire sync, so the other output is never updated either.
    source.append("a.md", "changed\n");
    source.append("b.md", "changed\n");
    fixture.expect_ok(common::update(None));
    fixture.write("vendor/a.md", "# A\nhand edit\n");
    let error = fixture.expect_err(common::sync(false));
    assert!(
        error.contains("refusing to overwrite hand edits"),
        "the hand edit must block sync: {error}"
    );
    assert_eq!(fixture.read("vendor/b.md").unwrap(), "# B\n");
    // The hand edit survives the refusal untouched.
    assert_eq!(fixture.read("vendor/a.md").unwrap(), "# A\nhand edit\n");

    // --force is the documented way past the conflict.
    fixture.expect_ok(common::sync(true));
    assert_eq!(fixture.read("vendor/a.md").unwrap(), "# A\nchanged\n");
    assert_eq!(fixture.read("vendor/b.md").unwrap(), "# B\nchanged\n");
    assert_eq!(fixture.run(Command::Check).unwrap(), 0);
}
