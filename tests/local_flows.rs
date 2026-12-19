#![cfg(unix)]

//! End-to-end flows over local inputs: locking, syncing, Markdown
//! patches, conflicts, orphans, upstream removals, locally added files,
//! and rendered previews.

mod common;

use common::{Fixture, Source};
use tack::cli::Command;

const LOCAL_INPUT: &str = r#"{
  "version": 1,
  "inputs": {
    "src": {"type": "local", "path": "SRC_PATH"}
  },
  "outputs": {
    "guide": {"from": "src", "path": "guide.md", "to": "vendor/guide.md"},
    "script": {"from": "src", "path": "run.sh", "to": "vendor/run.sh"},
    "templates": {"from": "src", "path": "templates", "to": "vendor/templates"}
  }
}"#;

fn local_config(src: &std::path::Path) -> String {
    LOCAL_INPUT.replace("SRC_PATH", &src.display().to_string())
}

fn directory_entries(path: &std::path::Path) -> Vec<String> {
    let mut entries = std::fs::read_dir(path)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .collect::<Vec<_>>();
    entries.sort();
    entries
}

#[test]
fn init_creates_exact_layout_and_refuses_to_overwrite() {
    let fixture = Fixture::new();

    fixture.expect_ok(Command::Init);
    assert!(fixture.exists("tack.json"));
    assert_eq!(directory_entries(&fixture.root), [".tack", "tack.json"]);
    assert_eq!(
        directory_entries(&fixture.root.join(".tack")),
        [".gitignore"]
    );
    assert_eq!(
        fixture.read(".tack/.gitignore").unwrap(),
        "/cache/\n/.*.tack-tmp-*\n"
    );
    assert!(!fixture.exists(".tack/tack.lock"));
    assert!(!fixture.exists(".tack/tack.manifest"));
    assert!(!fixture.exists(".tack/cache"));

    fixture.expect_ok(Command::Validate);
    let error = fixture.expect_err(Command::Init);
    assert!(
        error.contains("already exists"),
        "re-running init should refuse to overwrite: {error}"
    );

    // Initializing again after removing the config must preserve user edits
    // to the reserved tree's ignore file.
    fixture.write(".tack/.gitignore", "/custom-cache/\n");
    std::fs::remove_file(fixture.root.join("tack.json")).unwrap();
    fixture.expect_ok(Command::Init);
    assert_eq!(
        fixture.read(".tack/.gitignore").unwrap(),
        "/custom-cache/\n"
    );
}

#[test]
fn update_locks_and_sync_writes_outputs() {
    let fixture = Fixture::new();
    let source = Source::new();
    source.write("guide.md", "---\ntitle: Guide\n---\n# Hello\n");
    source.write("run.sh", "#!/bin/sh\necho hi\n");
    source.set_executable("run.sh");
    source.write("templates/a.md", "# A\n");
    source.write("templates/b.txt", "B\n");
    fixture.config(&local_config(source.path()));

    fixture.expect_err(Command::Check); // not locked yet
    fixture.expect_ok(common::update(None));
    fixture.expect_ok(Command::Validate);

    // Pending changes are reported without writing anything.
    assert_eq!(fixture.run(Command::Check).unwrap(), 1);
    assert!(!fixture.exists("vendor/guide.md"));

    fixture.expect_ok(common::sync(false));
    assert_eq!(
        fixture.read("vendor/guide.md").unwrap(),
        "---\ntitle: Guide\n---\n# Hello\n"
    );
    assert_eq!(
        fixture.read("vendor/run.sh").unwrap(),
        "#!/bin/sh\necho hi\n"
    );
    assert!(fixture.is_executable("vendor/run.sh"));
    assert_eq!(fixture.read("vendor/templates/a.md").unwrap(), "# A\n");
    assert_eq!(fixture.read("vendor/templates/b.txt").unwrap(), "B\n");

    // The manifest records every owned output.
    let manifest: serde_json::Value =
        serde_json::from_str(&fixture.read(".tack/tack.manifest").unwrap()).unwrap();
    let outputs: Vec<&str> = manifest
        .as_array()
        .unwrap()
        .iter()
        .map(|entry| entry["output"].as_str().unwrap())
        .collect();
    assert_eq!(outputs, ["guide", "script", "templates"]);

    // A second sync is a no-op.
    fixture.expect_ok(common::sync(false));
    assert_eq!(fixture.run(Command::Check).unwrap(), 0);
}

#[test]
fn markdown_frontmatter_merges_global_then_per_output() {
    let fixture = Fixture::new();
    let source = Source::new();
    source.write("guide.md", "---\ntitle: Old\n---\nBody\n");
    source.write("raw.md", "---\ntitle: Untouched\n---\nRaw\n");
    fixture.config(&format!(
        r#"{{
  "version": 1,
  "patch": {{
    "markdown": {{
      "sourceFrontmatter": true,
      "frontmatter": {{"owner": "platform", "title": "Global title"}}
    }}
  }},
  "inputs": {{
    "src": {{"type": "local", "path": "{}"}}
  }},
  "outputs": {{
    "guide": {{
      "from": "src",
      "path": "guide.md",
      "to": "vendor/guide.md",
      "patch": {{"markdown": {{"frontmatter": {{"title": "Project guide"}}}}}}
    }},
    "raw": {{"from": "src", "path": "raw.md", "to": "vendor/raw.md"}}
  }}
}}"#,
        source.path().display()
    ));

    fixture.expect_ok(common::update(None));
    fixture.expect_ok(common::sync(false));

    // Per-output values override global values; authored fields survive.
    assert_eq!(
        fixture.read("vendor/guide.md").unwrap(),
        "---\ntitle: Project guide\nowner: platform\n---\nBody\n"
    );
    // Without patch.markdown the output is byte-for-byte identical.
    assert_eq!(
        fixture.read("vendor/raw.md").unwrap(),
        "---\ntitle: Untouched\n---\nRaw\n"
    );
}

#[test]
fn source_frontmatter_false_discards_and_validates() {
    let fixture = Fixture::new();
    let source = Source::new();
    source.write("guide.md", "---\nsecret: yes\n---\nBody\n");
    let base_config = format!(
        r#"{{
  "version": 1,
  "patch": {{"markdown": {{"frontmatter": {{"owner": "platform"}}}}}},
  "inputs": {{
    "src": {{"type": "local", "path": "{}"}}
  }},
  "outputs": {{}}
}}"#,
        source.path().display()
    );
    let with_output = |extra: &str| {
        base_config.replace("\"outputs\": {}", &format!("\"outputs\": {{ {extra} }}"))
    };

    fixture.config(&with_output(
        r#""guide": {
            "from": "src", "path": "guide.md", "to": "vendor/guide.md",
            "patch": {"markdown": {"sourceFrontmatter": false}}
        }"#,
    ));
    fixture.expect_ok(common::update(None));
    fixture.expect_ok(common::sync(false));

    // Authored fields are discarded even though the block was validated.
    assert_eq!(
        fixture.read("vendor/guide.md").unwrap(),
        "---\nowner: platform\n---\nBody\n"
    );

    // Adding an output whose source has malformed frontmatter fails
    // loudly even though the authored fields would be discarded.
    source.write("broken.md", "---\nnot a pair\n---\nBody\n");
    fixture.config(&with_output(
        r#""guide": {
            "from": "src", "path": "guide.md", "to": "vendor/guide.md",
            "patch": {"markdown": {"sourceFrontmatter": false}}
        },
        "broken": {
            "from": "src", "path": "broken.md", "to": "vendor/broken.md",
            "patch": {"markdown": {"sourceFrontmatter": false}}
        }"#,
    ));
    // The changed input is caught first...
    let error = fixture.expect_err(Command::Check);
    assert!(
        error.contains("changed since it was locked"),
        "the changed input should be caught before planning: {error}"
    );
    // ...and after re-locking, the malformed frontmatter fails loudly.
    fixture.expect_ok(common::update(None));
    let error = fixture.expect_err(Command::Check);
    assert!(
        error.contains("malformed frontmatter"),
        "malformed frontmatter should fail loudly: {error}"
    );
}

#[test]
fn directory_output_patches_only_the_entry_file() {
    let fixture = Fixture::new();
    let source = Source::new();
    // The entry carries a BOM and CRLF; both are normalized.
    source.write(
        "templates/readme.md",
        "\u{FEFF}---\r\ntitle: Readme\r\n---\r\n# Readme\r\n",
    );
    source.write("templates/data.txt", "line1\r\nline2\r\n");
    fixture.config(&format!(
        r#"{{
  "version": 1,
  "inputs": {{
    "src": {{"type": "local", "path": "{}"}}
  }},
  "outputs": {{
    "templates": {{
      "from": "src",
      "path": "templates",
      "to": "vendor/templates",
      "patch": {{"markdown": {{"entryFile": "readme.md", "frontmatter": {{"owner": "platform"}}}}}}
    }}
  }}
}}"#,
        source.path().display()
    ));

    fixture.expect_ok(common::update(None));
    fixture.expect_ok(common::sync(false));

    assert_eq!(
        fixture.read("vendor/templates/readme.md").unwrap(),
        "---\ntitle: Readme\nowner: platform\n---\n# Readme\n"
    );
    // Non-entry files are copied verbatim, CRLF included.
    assert_eq!(
        fixture.read("vendor/templates/data.txt").unwrap(),
        "line1\r\nline2\r\n"
    );
}

#[test]
fn hand_edits_conflict_until_forced() {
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
    "guide": {{"from": "src", "path": "guide.md", "to": "vendor/guide.md"}}
  }}
}}"#,
        source.path().display()
    ));

    fixture.expect_ok(common::update(None));
    fixture.expect_ok(common::sync(false));

    // A hand edit conflicts with the manifest.
    fixture.write("vendor/guide.md", "# Hand edit\n");
    let error = fixture.expect_err(common::sync(false));
    assert!(
        error.contains("refusing to overwrite hand edits"),
        "sync should report the conflict: {error}"
    );
    assert_eq!(fixture.run(Command::Check).unwrap(), 1);

    // --force restores the managed content.
    fixture.expect_ok(common::sync(true));
    assert_eq!(fixture.read("vendor/guide.md").unwrap(), "# Hello\n");
    assert_eq!(fixture.run(Command::Check).unwrap(), 0);
}

#[test]
fn dropped_outputs_are_deleted_as_orphans() {
    let fixture = Fixture::new();
    let source = Source::new();
    source.write("a.md", "# A\n");
    source.write("b.md", "# B\n");
    fixture.config(&format!(
        r#"{{
  "version": 1,
  "inputs": {{
    "src": {{"type": "local", "path": "{}"}}
  }},
  "outputs": {{
    "a": {{"from": "src", "path": "a.md", "to": "vendor/a.md"}},
    "b": {{"from": "src", "path": "b.md", "to": "vendor/b.md"}}
  }}
}}"#,
        source.path().display()
    ));
    fixture.expect_ok(common::update(None));
    fixture.expect_ok(common::sync(false));
    assert!(fixture.exists("vendor/a.md"));

    // Drop output `a` from the configuration.
    fixture.config(&format!(
        r#"{{
  "version": 1,
  "inputs": {{
    "src": {{"type": "local", "path": "{}"}}
  }},
  "outputs": {{
    "b": {{"from": "src", "path": "b.md", "to": "vendor/b.md"}}
  }}
}}"#,
        source.path().display()
    ));
    assert_eq!(fixture.run(Command::Check).unwrap(), 1);
    fixture.expect_ok(common::sync(false));
    assert!(!fixture.exists("vendor/a.md"));
    assert!(fixture.exists("vendor/b.md"));

    // The manifest no longer records the orphan.
    let manifest = fixture.read(".tack/tack.manifest").unwrap();
    assert!(!manifest.contains("\"a\""), "manifest: {manifest}");
}

#[test]
fn locally_added_files_are_kept_until_forced() {
    let fixture = Fixture::new();
    let source = Source::new();
    source.write("templates/a.md", "# A\n");
    fixture.config(&format!(
        r#"{{
  "version": 1,
  "inputs": {{
    "src": {{"type": "local", "path": "{}"}}
  }},
  "outputs": {{
    "templates": {{"from": "src", "path": "templates", "to": "vendor/templates"}}
  }}
}}"#,
        source.path().display()
    ));
    fixture.expect_ok(common::update(None));
    fixture.expect_ok(common::sync(false));

    // Files added inside the managed directory are locally added: a
    // normal sync keeps them and check reports them, without failing.
    fixture.write("vendor/templates/extra.txt", "stray\n");
    fixture.write("vendor/templates/nested/deep.txt", "stray\n");
    assert_eq!(fixture.run(Command::Check).unwrap(), 0);
    fixture.expect_ok(common::sync(false));
    assert_eq!(
        fixture.read("vendor/templates/extra.txt").unwrap(),
        "stray\n"
    );
    assert!(fixture.exists("vendor/templates/nested/deep.txt"));
    assert!(fixture.exists("vendor/templates/a.md"));

    // `--force` removes them.
    fixture.expect_ok(common::sync(true));
    assert!(!fixture.exists("vendor/templates/extra.txt"));
    assert!(!fixture.exists("vendor/templates/nested/deep.txt"));
    assert!(!fixture.exists("vendor/templates/nested"));
    assert!(fixture.exists("vendor/templates/a.md"));
    assert_eq!(fixture.run(Command::Check).unwrap(), 0);

    // The manifest still records only the planned file.
    let manifest = fixture.read(".tack/tack.manifest").unwrap();
    assert!(!manifest.contains("extra.txt"), "manifest: {manifest}");
}

#[test]
fn files_removed_upstream_are_removed_by_normal_sync() {
    let fixture = Fixture::new();
    let source = Source::new();
    source.write("templates/a.md", "# A\n");
    source.write("templates/b.md", "# B\n");
    fixture.config(&format!(
        r#"{{
  "version": 1,
  "inputs": {{
    "src": {{"type": "local", "path": "{}"}}
  }},
  "outputs": {{
    "templates": {{"from": "src", "path": "templates", "to": "vendor/templates"}}
  }}
}}"#,
        source.path().display()
    ));
    fixture.expect_ok(common::update(None));
    fixture.expect_ok(common::sync(false));
    assert!(fixture.exists("vendor/templates/b.md"));

    // Removing a file upstream turns its output into an upstream removal
    // candidate: a normal sync removes it.
    std::fs::remove_file(source.path().join("templates/b.md")).unwrap();
    fixture.expect_ok(common::update(None));
    assert_eq!(fixture.run(Command::Check).unwrap(), 1);
    fixture.expect_ok(common::sync(false));
    assert!(!fixture.exists("vendor/templates/b.md"));
    assert!(fixture.exists("vendor/templates/a.md"));
    assert_eq!(fixture.run(Command::Check).unwrap(), 0);
}

#[test]
fn hand_edited_files_awaiting_upstream_removal_conflict() {
    let fixture = Fixture::new();
    let source = Source::new();
    source.write("templates/a.md", "# A\n");
    source.write("templates/b.md", "# B\n");
    fixture.config(&format!(
        r#"{{
  "version": 1,
  "inputs": {{
    "src": {{"type": "local", "path": "{}"}}
  }},
  "outputs": {{
    "templates": {{"from": "src", "path": "templates", "to": "vendor/templates"}}
  }}
}}"#,
        source.path().display()
    ));
    fixture.expect_ok(common::update(None));
    fixture.expect_ok(common::sync(false));

    // The file disappears upstream while it was hand-edited locally:
    // sync refuses without --force and keeps the local edit.
    std::fs::remove_file(source.path().join("templates/b.md")).unwrap();
    fixture.expect_ok(common::update(None));
    fixture.write("vendor/templates/b.md", "# Hand edit\n");
    let error = fixture.expect_err(common::sync(false));
    assert!(
        error.contains("refusing to overwrite hand edits"),
        "a hand-edited file removed upstream should conflict: {error}"
    );
    assert_eq!(
        fixture.read("vendor/templates/b.md").unwrap(),
        "# Hand edit\n"
    );

    // Forcing removes it, restoring the upstream shape.
    fixture.expect_ok(common::sync(true));
    assert!(!fixture.exists("vendor/templates/b.md"));
    assert_eq!(fixture.run(Command::Check).unwrap(), 0);
}

#[test]
fn source_changes_require_update_and_then_sync() {
    let fixture = Fixture::new();
    let source = Source::new();
    source.write("guide.md", "# V1\n");
    source.write("run.sh", "#!/bin/sh\n");
    source.set_executable("run.sh");
    source.write("templates/a.md", "# A\n");
    fixture.config(&local_config(source.path()));

    fixture.expect_ok(common::update(None));
    fixture.expect_ok(common::sync(false));

    // A changed input demands a re-lock before anything else runs.
    source.write("guide.md", "# V2\n");
    let error = fixture.expect_err(Command::Check);
    assert!(
        error.contains("changed since it was locked"),
        "a changed input should demand `tack update`: {error}"
    );

    fixture.expect_ok(common::update(None));
    assert_eq!(fixture.run(Command::Check).unwrap(), 1);
    fixture.expect_ok(common::sync(false));
    assert_eq!(fixture.read("vendor/guide.md").unwrap(), "# V2\n");
}

#[test]
fn project_root_input_lock_stays_stable_across_sync() {
    let fixture = Fixture::new();
    fixture.write("docs/readme.md", "# Docs\n");
    fixture.config(
        r#"{
  "version": 1,
  "patch": {"json": []},
  "inputs": {
    "project": {"type": "local", "path": "."}
  },
  "outputs": {
    "docs": {"from": "project", "path": "docs/readme.md", "to": "vendor/docs.md"},
    "docs2": {"from": "project", "path": "docs/readme.md", "to": "vendor/docs2.md"}
  },
  "patch2": {}
}"#,
    );

    // That configuration is invalid: unknown top-level key.
    let error = fixture.expect_err(common::update(None));
    assert!(
        error.contains("unknown field"),
        "unknown keys must fail loudly: {error}"
    );

    fixture.config(
        r#"{
  "version": 1,
  "patch": {"json": [{"file": "cfg/local.json", "content": {"mode": "strict"}}]},
  "inputs": {
    "project": {"type": "local", "path": "."}
  },
  "outputs": {
    "docs": {"from": "project", "path": "docs/readme.md", "to": "vendor/docs.md"}
  }
}"#,
    );
    fixture.expect_ok(common::update(None));
    let lock_v1 = fixture.read(".tack/tack.lock").unwrap();
    fixture.expect_ok(common::sync(false));
    fixture.expect_ok(common::update(None));
    let lock_v2 = fixture.read(".tack/tack.lock").unwrap();

    // The tool's own writes (outputs, manifest, JSON targets) must not
    // destabilize the project input's tree hash.
    assert_eq!(
        lock_v1, lock_v2,
        "the project input lock must be stable across sync"
    );
    assert_eq!(fixture.run(Command::Check).unwrap(), 0);
}

#[test]
fn ls_lists_outputs_and_browses_inputs() {
    let fixture = Fixture::new();
    let source = Source::new();
    source.write("guide.md", "# Hello\n");
    source.write("templates/a.md", "# A\n");
    source.write("templates/nested/b.md", "# B\n");
    fixture.config(&local_config(source.path()));

    // Listing outputs needs only the configuration.
    fixture.expect_ok(common::ls(None));

    // Browsing a materialized input needs a fresh lock.
    let error = fixture.expect_err(common::ls(Some("src/templates")));
    assert!(
        error.contains("tack update"),
        "browsing before update should point at `tack update`: {error}"
    );
    fixture.expect_ok(common::update(None));
    fixture.expect_ok(common::ls(Some("src/templates")));
    fixture.expect_ok(common::ls(Some("src/templates/nested")));
    let error = fixture.expect_err(common::ls(Some("src/missing")));
    assert!(
        error.contains("does not exist"),
        "browsing a missing path should fail loudly: {error}"
    );
}

#[test]
fn show_and_render_preview_outputs() {
    let fixture = Fixture::new();
    let source = Source::new();
    source.write("guide.md", "---\ntitle: Old\n---\n# Hello\n");
    fixture.config(&format!(
        r#"{{
  "version": 1,
  "patch": {{"markdown": {{"frontmatter": {{"owner": "platform"}}}}}},
  "inputs": {{
    "src": {{"type": "local", "path": "{}"}}
  }},
  "outputs": {{
    "guide": {{
      "from": "src",
      "path": "guide.md",
      "to": "vendor/guide.md",
      "patch": {{"markdown": {{"frontmatter": {{"title": "New"}}}}}}
    }}
  }}
}}"#,
        source.path().display()
    ));
    fixture.expect_ok(common::update(None));

    // show --rendered previews the patched output without writing it.
    fixture.expect_ok(common::show_rendered("guide"));
    assert!(!fixture.exists("vendor/guide.md"));

    // render --out writes the full rendered tree outside the project.
    let out = tempfile::tempdir().unwrap();
    fixture.expect_ok(common::render(out.path()));
    let rendered = std::fs::read_to_string(out.path().join("vendor/guide.md")).unwrap();
    assert_eq!(rendered, "---\ntitle: New\nowner: platform\n---\n# Hello\n");
    // The project itself is untouched: no manifest, no output.
    assert!(!fixture.exists(".tack/tack.manifest"));
    assert!(!fixture.exists("vendor/guide.md"));

    fixture.expect_ok(common::show("guide"));
}

#[test]
fn update_and_fetch_target_one_input() {
    let fixture = Fixture::new();
    let a = Source::new();
    let b = Source::new();
    a.write("a.md", "# A\n");
    b.write("b.md", "# B\n");
    let config = format!(
        r#"{{
  "version": 1,
  "inputs": {{
    "a": {{"type": "local", "path": "{}"}},
    "b": {{"type": "local", "path": "{}"}}
  }},
  "outputs": {{
    "out_a": {{"from": "a", "path": "a.md", "to": "vendor/a.md"}},
    "out_b": {{"from": "b", "path": "b.md", "to": "vendor/b.md"}}
  }}
}}"#,
        a.path().display(),
        b.path().display()
    );
    fixture.config(&config);

    // Unknown names fail loudly.
    let error = fixture.expect_err(common::update(Some("nope")));
    assert!(
        error.contains("unknown input"),
        "unknown input names should fail: {error}"
    );
    let error = fixture.expect_err(common::fetch(Some("nope")));
    assert!(
        error.contains("unknown input"),
        "unknown input names should fail: {error}"
    );

    // A partial update needs an existing lock to build on.
    let error = fixture.expect_err(common::update(Some("a")));
    assert!(
        error.contains("without arguments first"),
        "partial updates need a lock: {error}"
    );

    fixture.expect_ok(common::update(None));
    fixture.expect_ok(common::sync(false));
    let lock_v1 = fixture.read(".tack/tack.lock").unwrap();

    // Changing input `b` and updating only `a` keeps `b` stale.
    b.write("b.md", "# B2\n");
    fixture.expect_ok(common::update(Some("a")));
    assert_eq!(fixture.read(".tack/tack.lock").unwrap(), lock_v1);
    let error = fixture.expect_err(Command::Check);
    assert!(
        error.contains("changed since it was locked"),
        "the untouched input should still demand an update: {error}"
    );

    // Updating `b` alone brings the project back in line.
    fixture.expect_ok(common::update(Some("b")));
    fixture.expect_ok(common::sync(false));
    assert_eq!(fixture.read("vendor/b.md").unwrap(), "# B2\n");
    assert_eq!(fixture.run(Command::Check).unwrap(), 0);

    // Fetching one input verifies it against the lock.
    fixture.expect_ok(common::fetch(Some("a")));
}

#[test]
fn symlinks_in_local_inputs_fail_loudly() {
    let fixture = Fixture::new();
    let source = Source::new();
    source.write("real.md", "# Real\n");
    std::os::unix::fs::symlink(source.path().join("real.md"), source.path().join("link.md"))
        .expect("failed to create the symlink");
    fixture.config(&local_config(source.path()));

    let error = fixture.expect_err(common::update(None));
    assert!(
        error.contains("symlinks"),
        "symlinks in local inputs should fail loudly: {error}"
    );
}
