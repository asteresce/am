#![cfg(unix)]

//! SSH-style input URLs, tested offline through a transport shim.
//!
//! `tack` delegates transport to system Git, so what needs proving here is
//! the engine's own handling of SSH URLs: ref resolution through
//! `git ls-remote`, shallow fetch by commit hash, and propagation of
//! `GIT_SSH_COMMAND`. Instead of a real sshd, `GIT_SSH_COMMAND` points at
//! a shim that answers Git's transport commands against the local
//! filesystem — no network, no keys, no host database. Real OpenSSH
//! authentication and batch mode are exercised separately by the network
//! smoke tests against the actual SSH origin.
//!
//! This file is a dedicated test binary so the environment variable it
//! sets cannot leak into any other suite.

mod common;

use common::{Fixture, Source, commit, drop_cache, init_remote};
use tack::cli::Command;

/// The fake `ssh`: answer `git-upload-pack` / `git-receive-pack` locally.
const SHIM: &str = r#"#!/bin/sh
# Fake ssh for tests: run git's transport commands on this filesystem.
strip() { p="${1#git-*-pack }"; p="${p#\'}"; p="${p%\'}"; printf '%s' "$p"; }
for arg in "$@"; do
  case "$arg" in
    -G) exit 1 ;;  # not a real OpenSSH; git falls back to simple mode
    git-upload-pack\'*) exec git upload-pack "$(strip "$arg")" ;;
    git-upload-pack\ *) exec git upload-pack "$(strip "$arg")" ;;
    git-receive-pack\'*) exec git receive-pack "$(strip "$arg")" ;;
    git-receive-pack\ *) exec git receive-pack "$(strip "$arg")" ;;
  esac
done
echo "shim: no transport command in $*" >&2
exit 1
"#;

#[test]
fn ssh_urls_resolve_fetch_and_sync_offline() {
    let fixture = Fixture::new();
    let remote = Source::new();
    init_remote(remote.path());
    remote.write("guide.md", "---\ntitle: Guide\n---\n# Hello\n");
    remote.write("run.sh", "#!/bin/sh\necho hi\n");
    remote.set_executable("run.sh");
    commit(remote.path(), "initial");

    // Install the shim as this process's SSH command. The engine
    // respects a caller-provided GIT_SSH_COMMAND verbatim, so its git
    // subprocesses inherit it. Safe here: this binary runs no other
    // tests, and nothing else in it reads the environment concurrently.
    let shim_dir = tempfile::tempdir().unwrap();
    let shim = shim_dir.path().join("fake-ssh");
    std::fs::write(&shim, SHIM).unwrap();
    use std::os::unix::fs::PermissionsExt as _;
    let mut permissions = std::fs::metadata(&shim).unwrap().permissions();
    permissions.set_mode(0o755);
    std::fs::set_permissions(&shim, permissions).unwrap();
    // SAFETY: see the comment above.
    unsafe { std::env::set_var("GIT_SSH_COMMAND", &shim) };

    let config = |url: &str| {
        format!(
            r#"{{
  "version": 1,
  "inputs": {{
    "self": {{"type": "git", "url": "{url}", "ref": "main"}}
  }},
  "outputs": {{
    "guide": {{"from": "self", "path": "guide.md", "to": "vendor/guide.md"}},
    "script": {{"from": "self", "path": "run.sh", "to": "vendor/run.sh"}}
  }}
}}"#
        )
    };

    // The scp-style `user@host:path` URL form.
    let scp_url = format!("git@localhost:{}", remote.path().display());
    fixture.config(&config(&scp_url));
    fixture.expect_ok(common::update(None));
    let lock: serde_json::Value =
        serde_json::from_str(&fixture.read(".tack/tack.lock").unwrap()).unwrap();
    assert!(
        lock["inputs"]["self"]["tree"]
            .as_str()
            .unwrap()
            .starts_with("git-tree-sha1:")
    );
    fixture.expect_ok(common::sync(false));
    assert_eq!(
        fixture.read("vendor/guide.md").unwrap(),
        "---\ntitle: Guide\n---\n# Hello\n"
    );
    assert!(fixture.is_executable("vendor/run.sh"));

    // fetch re-acquires the locked commit through the shim after the
    // cache is dropped, without touching state files.
    drop_cache(&fixture, &scp_url);
    let lock_before = fixture.read_bytes(".tack/tack.lock").unwrap();
    let manifest_before = fixture.read_bytes(".tack/tack.manifest").unwrap();
    fixture.expect_ok(common::fetch(None));
    assert_eq!(fixture.read_bytes(".tack/tack.lock").unwrap(), lock_before);
    assert_eq!(
        fixture.read_bytes(".tack/tack.manifest").unwrap(),
        manifest_before
    );
    assert_eq!(fixture.run(Command::Check).unwrap(), 0);

    // The ssh:// URL form is a different input identity: the lock goes
    // stale, and updating resolves it through the shim again.
    let ssh_url = format!("ssh://git@localhost{}", remote.path().display());
    fixture.config(&config(&ssh_url));
    let error = fixture.expect_err(Command::Check);
    assert!(
        error.contains("stale lock"),
        "a changed URL should be a stale lock: {error}"
    );
    fixture.expect_ok(common::update(None));
    fixture.expect_ok(common::sync(false));
    assert_eq!(fixture.run(Command::Check).unwrap(), 0);

    // SAFETY: restore the environment for any code run after the test.
    unsafe { std::env::remove_var("GIT_SSH_COMMAND") };
}
