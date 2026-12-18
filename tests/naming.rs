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
    assert!(fixture.exists("tack.manifest"));
    assert_eq!(fixture.run(Command::Check).unwrap(), 0);
}

#[test]
fn tack_cache_dir_controls_the_cache_location() {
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
    "guide": {{"from": "upstream", "path": "guide.md", "to": ".tack/guide.md"}}
  }}
}}"#
    ));

    let output = std::process::Command::new(env!("CARGO_BIN_EXE_tack"))
        .current_dir(&fixture.root)
        .arg("update")
        .env("TACK_CACHE_DIR", &fixture.cache)
        .output()
        .expect("failed to run tack update");

    assert!(
        output.status.success(),
        "tack update failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let cache_dir = tack::input::git::repo_dir(&fixture.cache, &url);
    assert!(
        cache_dir.exists(),
        "cache repository should use TACK_CACHE_DIR"
    );
    let pinned = common::git(&cache_dir, &["rev-parse", &format!("refs/tack/{rev}")]);
    assert_eq!(pinned.trim(), rev);
}
