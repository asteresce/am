#![cfg(unix)]

//! End-to-end flows over Git inputs, using local repositories as remotes
//! so no network access is ever required.

mod common;

use common::{Fixture, Source, commit, drop_cache, git, head, init_remote};
use tack::cli::Command;

/// Create a local Git remote with a guide, an executable script, and a
/// templates directory, then return its path.
fn remote_with_files() -> Source {
    let remote = Source::new();
    init_remote(remote.path());
    remote.write("guide.md", "---\ntitle: Guide\n---\n# Hello\n");
    remote.write("run.sh", "#!/bin/sh\necho hi\n");
    remote.set_executable("run.sh");
    remote.write("templates/a.md", "# A\n");
    commit(remote.path(), "initial");
    remote
}

fn git_config(url: &std::path::Path, rev_or_ref: &str) -> String {
    format!(
        r#"{{
  "version": 1,
  "patch": {{"markdown": {{"frontmatter": {{"owner": "platform"}}}}}},
  "inputs": {{
    "upstream": {{
      "type": "git",
      "url": "{}",
      {}
    }}
  }},
  "outputs": {{
    "guide": {{
      "from": "upstream",
      "path": "guide.md",
      "to": ".tack/guide.md",
      "patch": {{"markdown": {{"frontmatter": {{"title": "Project guide"}}}}}}
    }},
    "script": {{"from": "upstream", "path": "run.sh", "to": ".tack/run.sh"}},
    "templates": {{"from": "upstream", "path": "templates", "to": ".tack/templates"}}
  }}
}}"#,
        url.display(),
        rev_or_ref
    )
}

#[test]
fn git_input_update_fetch_sync_round_trip() {
    let fixture = Fixture::new();
    let remote = remote_with_files();
    fixture.config(&git_config(remote.path(), r#""ref": "main""#));

    fixture.expect_ok(common::update(None));
    fixture.expect_ok(Command::Validate);

    // The lock records the resolved commit and tree identity.
    let lock: serde_json::Value =
        serde_json::from_str(&fixture.read("tack.lock").unwrap()).unwrap();
    let input = &lock["inputs"]["upstream"];
    assert_eq!(input["type"], "git");
    assert!(input["rev"].as_str().unwrap().len() >= 40);
    assert!(
        input["tree"]
            .as_str()
            .unwrap()
            .starts_with("git-tree-sha1:"),
        "lock should record the tree identity: {lock}"
    );

    fixture.expect_ok(common::sync(false));
    assert_eq!(
        fixture.read(".tack/guide.md").unwrap(),
        "---\ntitle: Project guide\nowner: platform\n---\n# Hello\n"
    );
    assert!(fixture.is_executable(".tack/run.sh"));
    assert_eq!(fixture.read(".tack/templates/a.md").unwrap(), "# A\n");

    // Offline commands work from the cache.
    fixture.expect_ok(common::ls(Some("upstream/templates")));
    fixture.expect_ok(common::show("guide"));
    fixture.expect_ok(common::show_rendered("guide"));
    assert_eq!(fixture.run(Command::Check).unwrap(), 0);

    // Fetching again is idempotent and never changes state files.
    let manifest_before = fixture.read("tack.manifest").unwrap();
    let lock_before = fixture.read("tack.lock").unwrap();
    fixture.expect_ok(common::fetch(None));
    assert_eq!(fixture.read("tack.manifest").unwrap(), manifest_before);
    assert_eq!(fixture.read("tack.lock").unwrap(), lock_before);
}

#[test]
fn git_input_follows_new_commits() {
    let fixture = Fixture::new();
    let remote = remote_with_files();
    fixture.config(&git_config(remote.path(), r#""ref": "main""#));
    fixture.expect_ok(common::update(None));
    fixture.expect_ok(common::sync(false));
    assert_eq!(
        fixture.read(".tack/guide.md").unwrap(),
        "---\ntitle: Project guide\nowner: platform\n---\n# Hello\n"
    );

    remote.write("guide.md", "---\ntitle: Guide\n---\n# New content\n");
    commit(remote.path(), "update guide");

    fixture.expect_ok(common::update(None));
    assert_eq!(fixture.run(Command::Check).unwrap(), 1);
    fixture.expect_ok(common::sync(false));
    assert_eq!(
        fixture.read(".tack/guide.md").unwrap(),
        "---\ntitle: Project guide\nowner: platform\n---\n# New content\n"
    );
}

#[test]
fn git_input_can_pin_a_rev() {
    let fixture = Fixture::new();
    let remote = remote_with_files();
    let rev = head(remote.path());
    fixture.config(&git_config(remote.path(), &format!(r#""rev": "{rev}""#)));

    fixture.expect_ok(common::update(None));
    let lock: serde_json::Value =
        serde_json::from_str(&fixture.read("tack.lock").unwrap()).unwrap();
    assert_eq!(lock["inputs"]["upstream"]["rev"].as_str().unwrap(), rev);
    fixture.expect_ok(common::sync(false));
    assert!(fixture.exists(".tack/guide.md"));

    // A new commit does not move a pinned input.
    remote.write("guide.md", "---\ntitle: Guide\n---\n# Drift\n");
    commit(remote.path(), "drift");
    fixture.expect_ok(common::update(None));
    let lock: serde_json::Value =
        serde_json::from_str(&fixture.read("tack.lock").unwrap()).unwrap();
    assert_eq!(lock["inputs"]["upstream"]["rev"].as_str().unwrap(), rev);
}

#[test]
fn unfetched_inputs_are_rejected_offline_and_fetched_on_demand() {
    let fixture = Fixture::new();
    let remote = remote_with_files();
    let url = remote.path().display().to_string();
    fixture.config(&git_config(remote.path(), r#""ref": "main""#));
    fixture.expect_ok(common::update(None));
    drop_cache(&fixture, &url);

    let error = fixture.expect_err(Command::Check);
    assert!(
        error.contains("has not been fetched"),
        "offline commands should reject unfetched inputs: {error}"
    );

    fixture.expect_ok(common::fetch(None));
    // The input is materializable again; check runs and reports the
    // outputs as pending (they were never synced in this test).
    assert_eq!(fixture.run(Command::Check).unwrap(), 1);

    // Fetch needs a lock first.
    let fixture2 = Fixture::new();
    let remote2 = remote_with_files();
    fixture2.config(&git_config(remote2.path(), r#""ref": "main""#));
    let error = fixture2.expect_err(common::fetch(None));
    assert!(
        error.contains("tack update"),
        "fetch without a lock should point at `tack update`: {error}"
    );
}

#[test]
fn git_lock_must_match_the_configuration() {
    let fixture = Fixture::new();
    let remote = remote_with_files();
    fixture.config(&git_config(remote.path(), r#""ref": "main""#));
    fixture.expect_ok(common::update(None));

    // Rewriting the URL makes the lock stale for every offline command.
    let other = remote_with_files();
    fixture.config(&git_config(other.path(), r#""ref": "main""#));
    let error = fixture.expect_err(Command::Check);
    assert!(
        error.contains("stale lock"),
        "a changed URL should be a stale lock: {error}"
    );

    // A tampered tree identity is rejected when materializing.
    fixture.config(&git_config(remote.path(), r#""ref": "main""#));
    fixture.expect_ok(common::update(None));
    let mut lock: serde_json::Value =
        serde_json::from_str(&fixture.read("tack.lock").unwrap()).unwrap();
    lock["inputs"]["upstream"]["tree"] =
        "git-tree-sha1:0000000000000000000000000000000000000000".into();
    fixture.write("tack.lock", &serde_json::to_string_pretty(&lock).unwrap());
    let error = fixture.expect_err(Command::Check);
    assert!(
        error.contains("lock records"),
        "a tampered tree should be caught: {error}"
    );
}

#[test]
fn git_inputs_reject_symlinks_and_submodules() {
    let fixture = Fixture::new();
    let remote = Source::new();
    init_remote(remote.path());
    remote.write("guide.md", "# Hello\n");
    std::os::unix::fs::symlink("guide.md", remote.path().join("link.md"))
        .expect("failed to create the symlink");
    commit(remote.path(), "add symlink");
    fixture.config(&format!(
        r#"{{
  "version": 1,
  "inputs": {{
    "upstream": {{"type": "git", "url": "{}", "ref": "main"}}
  }},
  "outputs": {{
    "guide": {{"from": "upstream", "path": "link.md", "to": ".tack/link.md"}}
  }}
}}"#,
        remote.path().display()
    ));

    fixture.expect_ok(common::update(None));
    let error = fixture.expect_err(Command::Check);
    assert!(
        error.contains("symlink"),
        "symlinks in Git inputs should fail loudly: {error}"
    );

    // A ref that does not exist fails at update time.
    fixture.config(&format!(
        r#"{{
  "version": 1,
  "inputs": {{
    "upstream": {{"type": "git", "url": "{}", "ref": "does-not-exist"}}
  }},
  "outputs": {{}}
}}"#,
        remote.path().display()
    ));
    let error = fixture.expect_err(common::update(None));
    assert!(
        error.contains("not found"),
        "missing refs should fail at update: {error}"
    );
}

#[test]
fn fetched_commits_survive_cache_gc() {
    let fixture = Fixture::new();
    let remote = remote_with_files();
    let url = remote.path().display().to_string();
    fixture.config(&git_config(remote.path(), r#""ref": "main""#));
    fixture.expect_ok(common::update(None));

    let lock: serde_json::Value =
        serde_json::from_str(&fixture.read("tack.lock").unwrap()).unwrap();
    let rev = lock["inputs"]["upstream"]["rev"]
        .as_str()
        .unwrap()
        .to_string();
    let cache_dir = tack::input::git::repo_dir(&fixture.cache, &url);

    // The fetched commit is pinned under refs/tack/, and FETCH_HEAD alone
    // would not keep it reachable.
    let pinned = git(&cache_dir, &["rev-parse", &format!("refs/tack/{rev}")]);
    assert_eq!(pinned.trim(), rev);

    // A garbage-collected cache keeps the locked input usable: check
    // still materializes the input (exit 1 here only because the
    // outputs have not been synced in this test yet).
    git(&cache_dir, &["gc", "--prune=now", "--quiet"]);
    assert_eq!(fixture.run(Command::Check).unwrap(), 1);
    fixture.expect_ok(common::sync(false));
    assert_eq!(fixture.run(Command::Check).unwrap(), 0);

    // Re-pinning is idempotent: fetch succeeds with the commit present.
    fixture.expect_ok(common::fetch(None));
}

#[test]
fn annotated_tags_resolve_to_their_commits() {
    let fixture = Fixture::new();
    let remote = remote_with_files();
    git(remote.path(), &["tag", "-a", "v1", "-m", "first release"]);
    fixture.config(&git_config(remote.path(), r#""ref": "v1""#));

    fixture.expect_ok(common::update(None));
    let lock: serde_json::Value =
        serde_json::from_str(&fixture.read("tack.lock").unwrap()).unwrap();
    let rev = lock["inputs"]["upstream"]["rev"].as_str().unwrap();

    // `ls-remote` reports the tag OBJECT for an annotated tag; the lock
    // must record the commit it peels to, not the tag itself.
    let tag_object = git(remote.path(), &["rev-parse", "v1"]);
    let commit = git(remote.path(), &["rev-parse", "v1^{commit}"]);
    assert_ne!(
        rev,
        tag_object.trim(),
        "the lock must not record a tag object"
    );
    assert_eq!(rev, commit.trim());

    fixture.expect_ok(common::sync(false));
    assert!(fixture.exists(".tack/guide.md"));
    assert_eq!(fixture.run(Command::Check).unwrap(), 0);
}

#[test]
fn git_remote_commits_are_read_without_a_checkout() {
    // The cache must stay a bare repository with no working tree.
    let fixture = Fixture::new();
    let remote = remote_with_files();
    let url = remote.path().display().to_string();
    fixture.config(&git_config(remote.path(), r#""ref": "main""#));
    fixture.expect_ok(common::update(None));

    let cache_dir = tack::input::git::repo_dir(&fixture.cache, &url);
    assert!(
        cache_dir.to_string_lossy().ends_with(".git"),
        "the cache should live outside the project as a bare repository"
    );
    let bare = git(&cache_dir, &["rev-parse", "--is-bare-repository"]);
    assert_eq!(bare.trim(), "true");
}
