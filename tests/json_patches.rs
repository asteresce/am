//! JSON merge patches: creation, recursive merging, deterministic
//! ordering, and separation from the manifest.

mod common;

use am::cli::Command;
use common::{Fixture, Source};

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
    "a": {{"from": "src", "path": "a.md", "to": ".am/a.md"}}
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
    let manifest = fixture.read("am.manifest").unwrap();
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
    "a": {{"from": "src", "path": "a.md", "to": ".am/a.md"}}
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
      "to": ".am/zeta.md",
      "patch": {{"json": [
        {{"file": "cfg/shared.json", "content": {{"order": ["zeta"]}}}}
      ]}}
    }},
    "alpha": {{
      "from": "src",
      "path": "b.md",
      "to": ".am/alpha.md",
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
    "a": {{"from": "src", "path": "a.md", "to": ".am/a.md"}}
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
    "a": {{"from": "src", "path": "a.md", "to": ".am/a.md"}}
  }}
}}"#,
        source.path().display()
    ));
    fixture.expect_ok(common::update(None));

    let out = tempfile::tempdir().unwrap();
    fixture.expect_ok(common::render(out.path()));
    assert!(out.path().join(".am/a.md").exists());
    assert!(
        !out.path().join("cfg/settings.json").exists(),
        "render must exclude JSON patches"
    );
}
