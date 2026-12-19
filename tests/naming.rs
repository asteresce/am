#![cfg(unix)]

//! Coverage for the public `tack` naming contract.

mod common;

use common::{Fixture, Source, commit, head, init_remote};
use tack::cli::Command;

#[test]
fn custom_am_output_directory_remains_valid() {
    let fixture = Fixture::new();
    let source = Source::new();
    source.write("guide.md", "# Hello\n");
    fixture.config(&format!(
        r#"{{
  "version": 1,
  "inputs": {{
    "src": {{"type": "local", "path": "{}"}}
  }},
  "outputs": {{
    "guide": {{"from": "src", "path": "guide.md", "to": ".am/guide.md"}}
  }}
}}"#,
        source.path().display()
    ));

    fixture.expect_ok(common::update(None));
    fixture.expect_ok(common::sync(false));

    assert_eq!(fixture.read(".am/guide.md").unwrap(), "# Hello\n");
    assert!(fixture.exists(".tack/tack.manifest"));
    assert_eq!(fixture.run(Command::Check).unwrap(), 0);
}

#[test]
fn global_cache_environment_variables_are_ignored() {
    let fixture = Fixture::new();
    let remote = Source::new();
    init_remote(remote.path());
    remote.write("guide.md", "# Hello\n");
    commit(remote.path(), "initial");
    let rev = head(remote.path());
    let url = remote.path().display().to_string();
    fixture.config(&format!(
        r#"{{
  "version": 1,
  "inputs": {{
    "upstream": {{"type": "git", "url": "{url}", "rev": "{rev}"}}
  }},
  "outputs": {{
    "guide": {{"from": "upstream", "path": "guide.md", "to": "vendor/guide.md"}}
  }}
}}"#
    ));

    // All former global cache settings point at isolated, empty directories.
    // A project-local cache must neither use nor populate any of them.
    let legacy = tempfile::tempdir().unwrap();
    let xdg = tempfile::tempdir().unwrap();
    let home = tempfile::tempdir().unwrap();
    let output = std::process::Command::new(env!("CARGO_BIN_EXE_tack"))
        .current_dir(&fixture.root)
        .arg("update")
        .env("TACK_CACHE_DIR", legacy.path())
        .env("XDG_CACHE_HOME", xdg.path())
        .env("HOME", home.path())
        .output()
        .expect("failed to run tack update");

    assert!(
        output.status.success(),
        "tack update failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let cache_dir = tack::input::git::repo_dir(&fixture.root, &url);
    assert!(
        cache_dir.exists(),
        "cache repository should be project-local regardless of environment"
    );
    let pinned = common::git(&cache_dir, &["rev-parse", &format!("refs/tack/{rev}")]);
    assert_eq!(pinned.trim(), rev);
    for (name, dir) in [
        ("TACK_CACHE_DIR", &legacy),
        ("XDG_CACHE_HOME", &xdg),
        ("HOME", &home),
    ] {
        assert_eq!(
            std::fs::read_dir(dir.path()).unwrap().count(),
            0,
            "{name} must be ignored"
        );
    }
}
