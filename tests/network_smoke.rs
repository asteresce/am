//! Network smoke tests against the published repository.
//!
//! These are ignored by default so the normal suite stays offline, as the
//! plan requires. Run them explicitly:
//!
//! ```text
//! cargo test --test network_smoke -- --ignored
//! ```

mod common;

use am::cli::Command;
use common::{Fixture, drop_cache};

/// The published repository, used as its own input.
const URL: &str = "https://github.com/asteresce/am";

fn self_config(ref_or_rev: &str) -> String {
    format!(
        r#"{{
  "version": 1,
  "inputs": {{
    "self": {{
      "type": "git",
      "url": "{URL}",
      {ref_or_rev}
    }}
  }},
  "outputs": {{
    "readme": {{"from": "self", "path": "README.md", "to": ".am/readme.md"}},
    "license": {{"from": "self", "path": "LICENSE", "to": ".am/LICENSE"}}
  }}
}}"#
    )
}

#[test]
#[ignore = "exercises the network against the published repository"]
fn github_input_via_ref_round_trip() {
    let fixture = Fixture::new();
    fixture.config(&self_config(r#""ref": "main""#));

    fixture.expect_ok(common::update(None));
    fixture.expect_ok(Command::Validate);

    // The lock resolved a real commit and tree identity from GitHub.
    let lock: serde_json::Value = serde_json::from_str(&fixture.read("am.lock").unwrap()).unwrap();
    let input = &lock["inputs"]["self"];
    assert!(input["rev"].as_str().unwrap().len() >= 40);
    assert!(
        input["tree"]
            .as_str()
            .unwrap()
            .starts_with("git-tree-sha1:")
    );

    fixture.expect_ok(common::sync(false));
    let readme = fixture
        .read(".am/readme.md")
        .expect("README output written");
    assert!(readme.contains("# am"), "README: {readme}");
    assert!(fixture.exists(".am/LICENSE"));
    assert_eq!(fixture.run(Command::Check).unwrap(), 0);

    // Offline commands work purely from the cache afterwards.
    fixture.expect_ok(common::ls(Some("self/src")));
    fixture.expect_ok(common::show("readme"));
}

#[test]
#[ignore = "exercises the network against the published repository"]
fn github_rev_pin_fetches_by_commit_hash() {
    let fixture = Fixture::new();

    // Resolve `main` once, then re-pin the configuration to that commit.
    fixture.config(&self_config(r#""ref": "main""#));
    fixture.expect_ok(common::update(None));
    let lock: serde_json::Value = serde_json::from_str(&fixture.read("am.lock").unwrap()).unwrap();
    let rev = lock["inputs"]["self"]["rev"].as_str().unwrap().to_string();

    // Re-pinning changes the input identity, so the old lock is stale.
    fixture.config(&self_config(&format!(r#""rev": "{rev}""#)));
    let error = fixture.expect_err(common::fetch(None));
    assert!(
        error.contains("stale lock"),
        "re-pinning should invalidate the old lock: {error}"
    );

    // With an empty cache, update must acquire the exact commit by hash
    // from GitHub: this is the raw-SHA shallow-fetch path.
    drop_cache(&fixture, URL);
    fixture.expect_ok(common::update(None));
    let lock: serde_json::Value = serde_json::from_str(&fixture.read("am.lock").unwrap()).unwrap();
    assert_eq!(lock["inputs"]["self"]["rev"].as_str().unwrap(), rev);
    assert!(
        lock["inputs"]["self"]["ref"].is_null(),
        "a rev-pinned lock must not record a ref"
    );

    // fetch re-acquires the locked commit into an emptied cache and
    // verifies the tree identity, all without touching state files.
    drop_cache(&fixture, URL);
    let lock_before = fixture.read("am.lock").unwrap();
    fixture.expect_ok(common::fetch(None));
    assert_eq!(fixture.read("am.lock").unwrap(), lock_before);

    fixture.expect_ok(common::sync(false));
    assert!(fixture.exists(".am/readme.md"));
    assert_eq!(fixture.run(Command::Check).unwrap(), 0);
}

#[test]
#[ignore = "exercises the network against the published repository"]
fn github_input_rejects_missing_refs() {
    let fixture = Fixture::new();
    fixture.config(&self_config(r#""ref": "this-ref-does-not-exist""#));

    let error = fixture.expect_err(common::update(None));
    assert!(
        error.contains("not found"),
        "missing refs should fail at update: {error}"
    );
}
