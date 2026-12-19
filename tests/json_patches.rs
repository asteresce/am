#![cfg(unix)]

//! JSON merge patches: creation, recursive merging, deterministic
//! ordering, scalar-overwrite semantics, and separation from the
//! manifest.

mod common;

use common::{Fixture, Source};
use tack::cli::Command;

#[test]
fn missing_targets_are_created_and_merged() {
    let fixture = Fixture::new();
    let source = Source::new();
    source.write("a.md", "# A\n");
    fixture.config(&format!(
        r#"{{
  "version": 1,
  "patch": {{"json": [
    {{"file": "cfg/settings.json", "content": {{"enabled": true}}}}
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
    assert_eq!(fixture.run(Command::Check).unwrap(), 1);
    fixture.expect_ok(common::sync(false));

    // The target was created with the global patch content.
    let settings: serde_json::Value =
        serde_json::from_str(&fixture.read("cfg/settings.json").unwrap()).unwrap();
    assert_eq!(settings, serde_json::json!({"enabled": true}));

    // JSON patch targets are never recorded in the manifest.
    let manifest = fixture.read(".tack/tack.manifest").unwrap();
    assert!(
        !manifest.contains("settings"),
        "the manifest must not record JSON targets: {manifest}"
    );

    // Nothing is pending anymore.
    assert_eq!(fixture.run(Command::Check).unwrap(), 0);
    fixture.expect_ok(common::sync(false));
}

#[test]
fn objects_merge_arrays_union_scalars_replace() {
    let fixture = Fixture::new();
    let source = Source::new();
    source.write("a.md", "# A\n");
    fixture.config(&format!(
        r#"{{
  "version": 1,
  "patch": {{"json": [
    {{"file": "cfg/state.json", "content": {{"list": [2, 3], "replaced": "new"}}}}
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
    fixture.write("cfg/state.json", r#"{"list": [1, 2], "replaced": "old"}"#);
    fixture.expect_ok(common::update(None));

    // check is read-only: the invalid content is reported, not written.
    assert_eq!(fixture.run(Command::Check).unwrap(), 1);
    assert_eq!(
        fixture.read("cfg/state.json").unwrap(),
        r#"{"list": [1, 2], "replaced": "old"}"#
    );

    fixture.expect_ok(common::sync(false));
    let state: serde_json::Value =
        serde_json::from_str(&fixture.read("cfg/state.json").unwrap()).unwrap();
    assert_eq!(state["list"], serde_json::json!([1, 2, 3]));
    assert_eq!(state["replaced"], serde_json::json!("new"));
}

#[test]
fn chunks_apply_globally_then_in_output_name_order() {
    let fixture = Fixture::new();
    let source = Source::new();
    source.write("a.md", "# A\n");
    source.write("b.md", "# B\n");
    fixture.config(&format!(
        r#"{{
  "version": 1,
  "patch": {{"json": [
    {{"file": "cfg/shared.json", "content": {{"order": ["global"]}}}}
  ]}},
  "inputs": {{
    "src": {{"type": "local", "path": "{}"}}
  }},
  "outputs": {{
    "zeta": {{
      "from": "src",
      "path": "a.md",
      "to": "vendor/zeta.md",
      "patch": {{"json": [
        {{"file": "cfg/shared.json", "content": {{"order": ["zeta"]}}}}
      ]}}
    }},
    "alpha": {{
      "from": "src",
      "path": "b.md",
      "to": "vendor/alpha.md",
      "patch": {{"json": [
        {{"file": "cfg/shared.json", "content": {{"order": ["alpha"]}}}}
      ]}}
    }}
  }}
}}"#,
        source.path().display()
    ));
    fixture.expect_ok(common::update(None));
    fixture.expect_ok(common::sync(false));

    // Global first, then per-output chunks in output-name order:
    // alpha, then zeta. The array union keeps that deterministic order.
    let shared: serde_json::Value =
        serde_json::from_str(&fixture.read("cfg/shared.json").unwrap()).unwrap();
    assert_eq!(
        shared["order"],
        serde_json::json!(["global", "alpha", "zeta"])
    );
}

#[test]
fn existing_targets_must_be_valid_json() {
    let fixture = Fixture::new();
    let source = Source::new();
    source.write("a.md", "# A\n");
    fixture.config(&format!(
        r#"{{
  "version": 1,
  "patch": {{"json": [
    {{"file": "cfg/broken.json", "content": {{"a": 1}}}}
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
    fixture.write("cfg/broken.json", "not json at all");
    fixture.expect_ok(common::update(None));

    let error = fixture.expect_err(common::sync(false));
    assert!(
        error.contains("valid JSON"),
        "invalid JSON targets should fail loudly: {error}"
    );
    // The broken file was not touched.
    assert_eq!(fixture.read("cfg/broken.json").unwrap(), "not json at all");
}

#[test]
fn render_excludes_json_patches() {
    let fixture = Fixture::new();
    let source = Source::new();
    source.write("a.md", "# A\n");
    fixture.config(&format!(
        r#"{{
  "version": 1,
  "patch": {{"json": [
    {{"file": "cfg/settings.json", "content": {{"enabled": true}}}}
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

    let out = tempfile::tempdir().unwrap();
    fixture.expect_ok(common::render(out.path()));
    assert!(out.path().join("vendor/a.md").exists());
    assert!(
        !out.path().join("cfg/settings.json").exists(),
        "render must exclude JSON patches"
    );
}

#[test]
fn unrelated_keys_survive_scalar_overwrites() {
    let fixture = Fixture::new();
    let source = Source::new();
    source.write("a.md", "# A\n");
    fixture.config(&format!(
        r#"{{
  "version": 1,
  "patch": {{"json": [
    {{"file": "cfg/state.json", "content": {{"mode": "strict", "nested": {{"x": 9}}}}}}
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
    fixture.write(
        "cfg/state.json",
        r#"{"mode": "loose", "keep": "me", "nested": {"x": 1, "y": 2}}"#,
    );
    fixture.expect_ok(common::update(None));

    // The patched scalar and nested value are overwritten; every
    // unrelated key survives.
    fixture.expect_ok(common::sync(false));
    let state: serde_json::Value =
        serde_json::from_str(&fixture.read("cfg/state.json").unwrap()).unwrap();
    assert_eq!(state["mode"], serde_json::json!("strict"));
    assert_eq!(state["nested"]["x"], serde_json::json!(9));
    assert_eq!(state["nested"]["y"], serde_json::json!(2));
    assert_eq!(state["keep"], serde_json::json!("me"));
    assert_eq!(fixture.run(Command::Check).unwrap(), 0);
}

#[test]
fn local_scalar_edits_at_patched_paths_are_overwritten() {
    // Documented semantics: JSON targets carry no applied-state
    // history, so a local edit to a patched value is overwritten by the
    // next sync. `check` reports the change before it happens.
    let fixture = Fixture::new();
    let source = Source::new();
    source.write("a.md", "# A\n");
    fixture.config(&format!(
        r#"{{
  "version": 1,
  "patch": {{"json": [
    {{"file": "cfg/state.json", "content": {{"mode": "strict"}}}}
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
    fixture.expect_ok(common::sync(false));

    // A local edit to the patched scalar becomes pending again...
    fixture.write("cfg/state.json", r#"{"mode": "local"}"#);
    assert_eq!(fixture.run(Command::Check).unwrap(), 1);
    // ...and the next sync overwrites it, as documented.
    fixture.expect_ok(common::sync(false));
    let state: serde_json::Value =
        serde_json::from_str(&fixture.read("cfg/state.json").unwrap()).unwrap();
    assert_eq!(state["mode"], serde_json::json!("strict"));
    assert_eq!(fixture.run(Command::Check).unwrap(), 0);
}

#[test]
fn repeated_syncs_are_idempotent_and_byte_stable() {
    let fixture = Fixture::new();
    let source = Source::new();
    source.write("a.md", "# A\n");
    fixture.config(&format!(
        r#"{{
  "version": 1,
  "patch": {{"json": [
    {{"file": "cfg/state.json", "content": {{"list": [1], "mode": "strict"}}}}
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
    fixture.expect_ok(common::sync(false));
    let once = fixture.read("cfg/state.json").unwrap();

    // Syncing again changes nothing and rewrites nothing: check is
    // clean, and the target file is byte-identical.
    fixture.expect_ok(common::sync(false));
    assert_eq!(fixture.run(Command::Check).unwrap(), 0);
    assert_eq!(fixture.read("cfg/state.json").unwrap(), once);

    // An unchanged repeated application is also byte-stable: forcing
    // the same merge yields the same pretty-printed bytes.
    fixture.write("cfg/state.json", &once);
    fixture.expect_ok(common::sync(false));
    assert_eq!(fixture.read("cfg/state.json").unwrap(), once);
}
