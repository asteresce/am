#![cfg(unix)]

//! Strict configuration validation: every rule must fail loudly.

mod common;

use common::{Fixture, Source};
use tack::cli::Command;

/// Run `tack validate` and return the error message.
fn rejects(fixture: &Fixture, config: &str) -> String {
    fixture.config(config);
    fixture.expect_err(Command::Validate)
}

const INPUTS: &str = r#""inputs": {"src": {"type": "local", "path": "SRC"}}"#;
const OUTPUT: &str = r#""outputs": {"out": {"from": "src", "path": "a.md", "to": "vendor/a.md"}}"#;

fn base(src: &dyn std::fmt::Display) -> String {
    format!(
        r#"{{"version": 1, {}, {}}}"#,
        INPUTS.replace("SRC", &src.to_string()),
        OUTPUT
    )
}

#[test]
fn unknown_keys_are_rejected_everywhere() {
    let fixture = Fixture::new();
    let src = Source::new();

    let error = rejects(
        &fixture,
        &format!(
            r#"{{"version": 1, "bogus": true, {}, {}}}"#,
            INPUTS.replace("SRC", &src.path().display().to_string()),
            OUTPUT
        ),
    );
    assert!(
        error.contains("unknown field"),
        "unknown top-level keys should fail: {error}"
    );

    let error = rejects(
        &fixture,
        &format!(
            r#"{{"version": 1, {}, "outputs": {{"out": {{"from": "src", "path": "a.md", "to": "vendor/a.md", "bogus": 1}}}}}}"#,
            INPUTS.replace("SRC", &src.path().display().to_string()),
        ),
    );
    assert!(
        error.contains("unknown field"),
        "unknown output keys should fail: {error}"
    );
}

#[test]
fn unsupported_versions_are_rejected() {
    let fixture = Fixture::new();
    let src = Source::new();
    let error = rejects(
        &fixture,
        &format!(
            r#"{{"version": 2, {}, {}}}"#,
            INPUTS.replace("SRC", &src.path().display().to_string()),
            OUTPUT
        ),
    );
    assert!(
        error.contains("version"),
        "version 2 should be rejected: {error}"
    );
}

#[test]
fn global_markdown_entry_file_is_rejected() {
    let fixture = Fixture::new();
    let src = Source::new();
    let error = rejects(
        &fixture,
        &format!(
            r#"{{"version": 1, "patch": {{"markdown": {{"entryFile": "README.md"}}}}, {}, {}}}"#,
            INPUTS.replace("SRC", &src.path().display().to_string()),
            OUTPUT
        ),
    );
    assert!(
        error.contains("entryFile"),
        "global entryFile should fail: {error}"
    );
}

#[test]
fn markdown_entry_rules_are_enforced() {
    let fixture = Fixture::new();
    let src = Source::new();
    let src_path = src.path().display().to_string();
    let inputs = INPUTS.replace("SRC", &src_path);

    // A whole-input selection is a directory and requires an entryFile.
    let error = rejects(
        &fixture,
        &r#"{"version": 1, INPUTS, "outputs": {"out": {"from": "src", "to": "vendor/out",
            "patch": {"markdown": {"frontmatter": {"title": "T"}}}}}}"#
            .replace("INPUTS", &inputs),
    );
    assert!(
        error.contains("entryFile"),
        "directory outputs need an entryFile: {error}"
    );

    // A `.md` file output must not set an entryFile.
    let error = rejects(
        &fixture,
        &r#"{"version": 1, INPUTS, "outputs": {"out": {"from": "src", "path": "a.md",
            "to": "vendor/a.md", "patch": {"markdown": {"entryFile": "a.md"}}}}}"#
            .replace("INPUTS", &inputs),
    );
    assert!(
        error.contains("must not set `entryFile`"),
        "entryFile on file outputs should fail: {error}"
    );

    // Entry files must end in `.md`.
    let error = rejects(
        &fixture,
        &r#"{"version": 1, INPUTS, "outputs": {"out": {"from": "src", "path": "docs",
            "to": "vendor/out", "patch": {"markdown": {"entryFile": "readme.txt"}}}}}"#
            .replace("INPUTS", &inputs),
    );
    assert!(
        error.contains("must end in `.md`"),
        "non-markdown entryFiles should fail: {error}"
    );

    // Entry files must not traverse.
    let error = rejects(
        &fixture,
        &r#"{"version": 1, INPUTS, "outputs": {"out": {"from": "src", "path": "docs",
            "to": "vendor/out", "patch": {"markdown": {"entryFile": "../readme.md"}}}}}"#
            .replace("INPUTS", &inputs),
    );
    assert!(
        error.contains("traverses"),
        "traversing entryFiles should fail: {error}"
    );
}

#[test]
fn output_paths_are_checked_for_collisions() {
    let fixture = Fixture::new();
    let src = Source::new();
    let src_path = src.path().display().to_string();

    let error = rejects(
        &fixture,
        &format!(
            r#"{{"version": 1, {}, "outputs": {{
                "a": {{"from": "src", "path": "a.md", "to": "vendor/shared"}},
                "b": {{"from": "src", "path": "b.md", "to": "vendor/shared"}}
            }}}}"#,
            INPUTS.replace("SRC", &src_path)
        ),
    );
    assert!(
        error.contains("share the destination"),
        "duplicate destinations should fail: {error}"
    );

    let error = rejects(
        &fixture,
        &format!(
            r#"{{"version": 1, {}, "outputs": {{
                "a": {{"from": "src", "path": "a.md", "to": "vendor/tree"}},
                "b": {{"from": "src", "path": "b.md", "to": "vendor/tree/inside.md"}}
            }}}}"#,
            INPUTS.replace("SRC", &src_path)
        ),
    );
    assert!(
        error.contains("nested"),
        "nested destinations should fail: {error}"
    );

    let error = rejects(
        &fixture,
        &format!(
            r#"{{"version": 1, {}, "outputs": {{
                "a": {{"from": "src", "path": "a.md", "to": "."}}
            }}}}"#,
            INPUTS.replace("SRC", &src_path)
        ),
    );
    assert!(
        error.contains("`.` component"),
        "directory outputs at the project root should fail: {error}"
    );

    let error = rejects(
        &fixture,
        &format!(
            r#"{{"version": 1, {}, "outputs": {{
                "a": {{"from": "src", "path": "a.md", "to": "tack.json"}}
            }}}}"#,
            INPUTS.replace("SRC", &src_path)
        ),
    );
    assert!(
        error.contains("state file"),
        "outputs overlapping state files should fail: {error}"
    );
}

#[test]
fn outputs_may_not_collide_with_local_inputs() {
    let fixture = Fixture::new();
    fixture.write("vendor/keep.md", "# Keep\n");
    let error = rejects(
        &fixture,
        r#"{
            "version": 1,
            "inputs": {"vendor": {"type": "local", "path": "vendor"}},
            "outputs": {"out": {"from": "vendor", "path": "keep.md", "to": "vendor/owned.md"}}
        }"#,
    );
    assert!(
        error.contains("nested inside local input"),
        "outputs inside local inputs should fail: {error}"
    );

    let error = rejects(
        &fixture,
        r#"{
            "version": 1,
            "inputs": {"vendor": {"type": "local", "path": "vendor"}},
            "outputs": {"out": {"from": "vendor", "path": "keep.md", "to": "vendor"}}
        }"#,
    );
    assert!(
        error.contains("also local input"),
        "outputs equal to local inputs should fail: {error}"
    );
}

#[test]
fn json_patch_targets_are_validated() {
    let fixture = Fixture::new();
    let src = Source::new();
    let src_path = src.path().display().to_string();

    let error = rejects(
        &fixture,
        &format!(
            r#"{{"version": 1, "patch": {{"json": [
                {{"file": "tack.json", "content": {{"x": 1}}}}
            ]}}, {}, {}}}"#,
            INPUTS.replace("SRC", &src_path),
            OUTPUT
        ),
    );
    assert!(
        error.contains("state file"),
        "JSON patches on state files should fail: {error}"
    );

    let error = rejects(
        &fixture,
        &format!(
            r#"{{"version": 1, {}, "outputs": {{
                "out": {{"from": "src", "path": "a.md", "to": "vendor/a.md", "patch": {{"json": [
                    {{"file": "vendor/a.md", "content": {{"x": 1}}}}
                ]}}}}
            }}}}"#,
            INPUTS.replace("SRC", &src_path)
        ),
    );
    assert!(
        error.contains("overlaps output"),
        "JSON patches on owned outputs should fail: {error}"
    );

    let error = rejects(
        &fixture,
        &format!(
            r#"{{"version": 1, "patch": {{"json": [
                {{"file": "../escape.json", "content": {{"x": 1}}}}
            ]}}, {}, {}}}"#,
            INPUTS.replace("SRC", &src_path),
            OUTPUT
        ),
    );
    assert!(
        error.contains("traverses"),
        "traversing JSON targets should fail: {error}"
    );
}

#[test]
fn reserved_tack_paths_are_rejected() {
    let fixture = Fixture::new();
    let src = Source::new();
    let inputs = INPUTS.replace("SRC", &src.path().display().to_string());

    let error = rejects(
        &fixture,
        &format!(
            r#"{{"version": 1, {}, "outputs": {{
                "out": {{"from": "src", "path": "a.md", "to": ".tack/out.md"}}
            }}}}"#,
            inputs
        ),
    );
    assert!(
        error.contains("reserved"),
        "outputs may not target `.tack/`: {error}"
    );

    let error = rejects(
        &fixture,
        &format!(
            r#"{{"version": 1, "patch": {{"json": [
                {{"file": ".tack/settings.json", "content": {{"x": 1}}}}
            ]}}, {}, "outputs": {{}}}}"#,
            inputs
        ),
    );
    assert!(
        error.contains("reserved"),
        "JSON patches may not target `.tack/`: {error}"
    );

    let error = rejects(
        &fixture,
        r#"{"version": 1, "inputs": {"state": {"type": "local", "path": ".tack"}}, "outputs": {}}"#,
    );
    assert!(
        error.contains("reserved"),
        "local inputs may not point into `.tack/`: {error}"
    );
}

#[test]
fn frontmatter_values_must_be_scalars() {
    let fixture = Fixture::new();
    let src = Source::new();
    let error = rejects(
        &fixture,
        &format!(
            r#"{{"version": 1, "patch": {{"markdown": {{"frontmatter": {{"nested": {{"a": 1}}}}}}}}, {}, {}}}"#,
            INPUTS.replace("SRC", &src.path().display().to_string()),
            OUTPUT
        ),
    );
    assert!(
        error.contains("scalar"),
        "non-scalar frontmatter values should fail: {error}"
    );
}

#[test]
fn input_references_and_shapes_are_validated() {
    let fixture = Fixture::new();
    let src = Source::new();
    let src_path = src.path().display().to_string();

    // Unknown input references fail.
    let config = r#"{"version": 1, "inputs": {"src": {"type": "local", "path": "SRC"}},
        "outputs": {"out": {"from": "nope", "path": "a.md", "to": "vendor/a.md"}}}"#
        .replace("SRC", &src_path);
    let error = rejects(&fixture, &config);
    assert!(
        error.contains("unknown input"),
        "unknown input references should fail: {error}"
    );

    // Git inputs need exactly one of `ref` or `rev`.
    let error = rejects(
        &fixture,
        r#"{"version": 1, "inputs": {"up": {"type": "git", "url": "https://example.invalid/x.git",
            "ref": "main", "rev": "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"}}, "outputs": {}}"#,
    );
    assert!(
        error.contains("not both"),
        "ref and rev together should fail: {error}"
    );

    let error = rejects(
        &fixture,
        r#"{"version": 1, "inputs": {"up": {"type": "git", "url": "https://example.invalid/x.git"}},
            "outputs": {}}"#,
    );
    assert!(
        error.contains("`ref` or `rev`"),
        "git inputs without a ref or rev should fail: {error}"
    );

    // `rev` must be a full commit hash.
    let error = rejects(
        &fixture,
        r#"{"version": 1, "inputs": {"up": {"type": "git", "url": "https://example.invalid/x.git",
            "rev": "short"}}, "outputs": {}}"#,
    );
    assert!(
        error.contains("full commit"),
        "short revs should fail: {error}"
    );

    // Local inputs must not traverse.
    let error = rejects(
        &fixture,
        r#"{"version": 1, "inputs": {"src": {"type": "local", "path": "../outside"}}, "outputs": {}}"#,
    );
    assert!(
        error.contains("traverses"),
        "traversing input paths should fail: {error}"
    );
}

#[test]
fn duplicate_names_are_rejected() {
    let fixture = Fixture::new();
    let src = Source::new();
    let src_path = src.path().display().to_string();

    // A repeated input name must not silently shadow the first entry.
    let error = rejects(
        &fixture,
        r#"{"version": 1, "inputs": {
                "src": {"type": "local", "path": "SRC"},
                "src": {"type": "local", "path": "SRC"}
            }, "outputs": {}}"#
            .replace("SRC", &src_path)
            .as_str(),
    );
    assert!(
        error.contains("duplicate key"),
        "duplicate input names should fail: {error}"
    );

    // Output names are stable identifiers too.
    let error = rejects(
        &fixture,
        r#"{"version": 1, "inputs": {"src": {"type": "local", "path": "SRC"}}, "outputs": {
                "out": {"from": "src", "path": "a.md", "to": "vendor/a.md"},
                "out": {"from": "src", "path": "b.md", "to": "vendor/b.md"}
            }}"#
        .replace("SRC", &src_path)
        .as_str(),
    );
    assert!(
        error.contains("duplicate key"),
        "duplicate output names should fail: {error}"
    );

    // A hand-edited lock with duplicate names fails loudly as well.
    fixture.config(
        r#"{"version": 1, "inputs": {"src": {"type": "local", "path": "SRC"}}, "outputs": {}}"#
            .replace("SRC", &src_path)
            .as_str(),
    );
    fixture.expect_ok(common::update(None));
    let lock = fixture.read(".tack/tack.lock").unwrap();
    let duplicated = lock.replacen(
        r#""inputs": {"#,
        r#""inputs": {"dup": {"type": "local", "path": "."}, "#,
        1,
    );
    fixture.write(".tack/tack.lock", &duplicated);
    let error = fixture.expect_err(Command::Validate);
    assert!(
        error.contains("duplicate key") || error.contains("invalid lock file"),
        "a corrupted lock should fail validate: {error}"
    );
}

#[test]
fn non_markdown_file_outputs_reject_markdown_patches_at_runtime() {
    let fixture = Fixture::new();
    let source = Source::new();
    source.write("data.txt", "plain\n");

    // Statically the configuration looks acceptable (the selection could be
    // a directory holding `x.md`); materializing reveals a non-`.md` file.
    fixture.config(&format!(
        r#"{{
  "version": 1,
  "inputs": {{
    "src": {{"type": "local", "path": "{}"}}
  }},
  "outputs": {{
    "out": {{
      "from": "src",
      "path": "data.txt",
      "to": "vendor/data.txt",
      "patch": {{"markdown": {{"entryFile": "x.md", "frontmatter": {{"title": "T"}}}}}}
    }}
  }}
}}"#,
        source.path().display()
    ));

    fixture.expect_ok(common::update(None));
    let error = fixture.expect_err(Command::Check);
    assert!(
        error.contains("non-`.md`"),
        "markdown patches on non-markdown files should fail at runtime: {error}"
    );
}

#[test]
fn stale_locks_are_rejected_by_offline_commands() {
    let fixture = Fixture::new();
    let source = Source::new();
    source.write("a.md", "# A\n");
    fixture.config(&base(&source.path().display()));
    fixture.expect_ok(common::update(None));

    // Changing the input's path in the configuration makes the lock stale.
    let other = Source::new();
    fixture.config(&base(&other.path().display()));
    let error = fixture.expect_err(Command::Check);
    assert!(
        error.contains("stale lock"),
        "offline commands should reject stale locks: {error}"
    );
    assert!(
        error.contains("tack update"),
        "stale lock errors should point at `tack update`: {error}"
    );
}
