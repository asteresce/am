#![cfg(unix)]

//! Network smoke tests against the published repository.
//!
//! The Git input URL is resolved from this checkout's `origin` remote
//! rather than hardcoded, so forks smoke-test themselves and each
//! environment exercises its own transport: SSH where that is how the
//! repository was cloned, HTTPS on CI runners. These tests are ignored by
//! default to keep the normal suite offline, as the plan requires. Run
//! them explicitly:
//!
//! ```text
//! cargo test --test network_smoke -- --ignored
//! ```

mod common;

use common::{Fixture, drop_cache};
use tack::cli::Command;

/// Resolve the published repository from the `origin` remote of this
/// checkout, `None` when there is none (for example a source tarball).
fn origin_url() -> Option<String> {
    let output = std::process::Command::new("git")
        .args(["remote", "get-url", "origin"])
        .current_dir(env!("CARGO_MANIFEST_DIR"))
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let url = String::from_utf8(output.stdout).ok()?.trim().to_string();
    (!url.is_empty()).then_some(url)
}

/// Derive the anonymous HTTPS form of a GitHub SSH origin, so a local
/// smoke run covers both real transports. `None` when the origin is
/// already HTTPS (the ref round trip covers it) or not a GitHub remote
/// (no generic SSH-to-HTTPS mapping exists).
fn https_url(origin: &str) -> Option<String> {
    if origin.starts_with("https://") {
        return None;
    }
    let rest = origin
        .strip_prefix("git@github.com:")
        .or_else(|| origin.strip_prefix("ssh://git@github.com/"))
        .or_else(|| origin.strip_prefix("ssh://github.com/"))?;
    Some(format!("https://github.com/{rest}"))
}

fn self_config(url: &str, ref_or_rev: &str) -> String {
    format!(
        r#"{{
  "version": 1,
  "inputs": {{
    "self": {{
      "type": "git",
      "url": "{url}",
      {ref_or_rev}
    }}
  }},
  "outputs": {{
    "readme": {{"from": "self", "path": "README.md", "to": "vendor/readme.md"}},
    "license": {{"from": "self", "path": "LICENSE", "to": "vendor/LICENSE"}}
  }}
}}"#
    )
}

#[test]
#[ignore = "exercises the network against the published repository"]
fn remote_input_via_ref_round_trip() {
    let Some(url) = origin_url() else {
        eprintln!("skipped: this checkout has no `origin` remote");
        return;
    };
    let fixture = Fixture::new();
    fixture.config(&self_config(&url, r#""ref": "main""#));

    fixture.expect_ok(common::update(None));
    fixture.expect_ok(Command::Validate);

    // The lock resolved a real commit and tree identity over the network.
    let lock: serde_json::Value =
        serde_json::from_str(&fixture.read(".tack/tack.lock").unwrap()).unwrap();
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
        .read("vendor/readme.md")
        .expect("README output written");
    assert!(readme.contains("# tack"), "README: {readme}");
    assert!(fixture.exists("vendor/LICENSE"));
    assert_eq!(fixture.run(Command::Check).unwrap(), 0);

    // Offline commands work purely from the cache afterwards.
    fixture.expect_ok(common::ls(Some("self/src")));
    fixture.expect_ok(common::show("readme"));
}

#[test]
#[ignore = "exercises the network against the published repository"]
fn remote_rev_pin_fetches_by_commit_hash() {
    let Some(url) = origin_url() else {
        eprintln!("skipped: this checkout has no `origin` remote");
        return;
    };
    let fixture = Fixture::new();

    // Resolve `main` once, then re-pin the configuration to that commit.
    fixture.config(&self_config(&url, r#""ref": "main""#));
    fixture.expect_ok(common::update(None));
    let lock: serde_json::Value =
        serde_json::from_str(&fixture.read(".tack/tack.lock").unwrap()).unwrap();
    let rev = lock["inputs"]["self"]["rev"].as_str().unwrap().to_string();

    // Re-pinning changes the input identity, so the old lock is stale.
    fixture.config(&self_config(&url, &format!(r#""rev": "{rev}""#)));
    let error = fixture.expect_err(common::fetch(None));
    assert!(
        error.contains("stale lock"),
        "re-pinning should invalidate the old lock: {error}"
    );

    // With an empty cache, update must acquire the exact commit by hash
    // over the network: this is the raw-SHA shallow-fetch path.
    drop_cache(&fixture, &url);
    fixture.expect_ok(common::update(None));
    let lock: serde_json::Value =
        serde_json::from_str(&fixture.read(".tack/tack.lock").unwrap()).unwrap();
    assert_eq!(lock["inputs"]["self"]["rev"].as_str().unwrap(), rev);
    assert!(
        lock["inputs"]["self"]["ref"].is_null(),
        "a rev-pinned lock must not record a ref"
    );

    // fetch re-acquires the locked commit into an emptied cache and
    // verifies the tree identity, all without touching state files.
    drop_cache(&fixture, &url);
    let lock_before = fixture.read_bytes(".tack/tack.lock").unwrap();
    assert!(!fixture.exists(".tack/tack.manifest"));
    fixture.expect_ok(common::fetch(None));
    assert_eq!(fixture.read_bytes(".tack/tack.lock").unwrap(), lock_before);
    assert!(!fixture.exists(".tack/tack.manifest"));

    fixture.expect_ok(common::sync(false));
    assert!(fixture.exists("vendor/readme.md"));
    assert_eq!(fixture.run(Command::Check).unwrap(), 0);
}

#[test]
#[ignore = "exercises the network against the published repository"]
fn remote_https_round_trip() {
    let Some(origin) = origin_url() else {
        eprintln!("skipped: this checkout has no `origin` remote");
        return;
    };
    let Some(url) = https_url(&origin) else {
        eprintln!(
            "skipped: no anonymous HTTPS form can be derived from this origin \
             (an HTTPS origin is already covered by the ref round trip)"
        );
        return;
    };
    let fixture = Fixture::new();
    fixture.config(&self_config(&url, r#""ref": "main""#));

    fixture.expect_ok(common::update(None));
    fixture.expect_ok(common::sync(false));
    let readme = fixture
        .read("vendor/readme.md")
        .expect("README output written");
    assert!(readme.contains("# tack"), "README: {readme}");
    assert!(fixture.exists("vendor/LICENSE"));
    assert_eq!(fixture.run(Command::Check).unwrap(), 0);
}

#[test]
#[ignore = "exercises the network against the published repository"]
fn remote_input_rejects_missing_refs() {
    let Some(url) = origin_url() else {
        eprintln!("skipped: this checkout has no `origin` remote");
        return;
    };
    let fixture = Fixture::new();
    fixture.config(&self_config(&url, r#""ref": "this-ref-does-not-exist""#));

    let error = fixture.expect_err(common::update(None));
    assert!(
        error.contains("not found"),
        "missing refs should fail at update: {error}"
    );
}
