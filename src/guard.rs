//! Advisory guards against concurrent `tack` processes.
//!
//! State-changing commands hold an exclusive guard while they run, so two
//! processes can never interleave writes to `tack.lock`, `tack.manifest`, or
//! the Git cache. Guards are lock files in the system temporary
//! directory, keyed by a hash of what they protect: the project root for
//! state files, the repository URL for the cache. Keeping them outside
//! the project avoids polluting local input snapshots, and the lock
//! lives in the file handle, so a crashed process releases it
//! automatically.
//!
//! Lock ordering is fixed — a command may hold the project guard and
//! then acquire the Git guard, never the reverse — so the two kinds can
//! never deadlock.

use anyhow::{Context as _, Result};
use std::fs::File;
use std::path::{Path, PathBuf};

/// An exclusively held guard. The lock is released when the value drops.
pub struct Guard {
    _file: File,
}

/// The canonical identity of a project root for guard keys.
fn project_identity(root: &Path) -> String {
    root.canonicalize()
        .map(|path| path.to_string_lossy().into_owned())
        .unwrap_or_else(|_| root.to_string_lossy().into_owned())
}

/// The guard file path for a key and identity.
fn guard_path(key: &str, identity: &str) -> PathBuf {
    let digest = crate::hash::sha256_hex(identity.as_bytes());
    std::env::temp_dir().join(format!("tack-guard-{key}-{digest}.lock"))
}

/// Open a guard file without locking it.
fn open(path: &Path) -> Result<File> {
    File::options()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(path)
        .with_context(|| format!("failed to open the guard `{}`", path.display()))
}

impl Guard {
    /// Acquire the project guard: one state-changing command per project.
    pub fn project(root: &Path) -> Result<Guard> {
        Guard::acquire("project", &project_identity(root))
    }

    /// Acquire the guard for one cached Git repository, serializing
    /// fetches into it.
    pub fn repository(url: &str) -> Result<Guard> {
        Guard::acquire("git", url)
    }

    /// Acquire the guard for a key, failing immediately when another
    /// process holds it.
    pub fn try_acquire(key: &str, identity: &str) -> Result<Guard> {
        let file = open(&guard_path(key, identity))?;
        file.try_lock()
            .map_err(|_| anyhow::anyhow!("another `tack` process holds the `{key}` guard"))?;
        Ok(Guard { _file: file })
    }

    /// Acquire the guard for a key, waiting with a note when another
    /// process holds it.
    pub fn acquire(key: &str, identity: &str) -> Result<Guard> {
        let file = open(&guard_path(key, identity))?;
        if file.try_lock().is_err() {
            let note = format!("waiting for another `tack` process holding the `{key}` guard …");
            eprintln!(
                "{}",
                crate::ui::Palette::stderr().paint(crate::ui::Style::Dim, &note)
            );
            file.lock().context("failed to acquire the guard")?;
        }
        Ok(Guard { _file: file })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn guards_are_exclusive() {
        let guard = Guard::try_acquire("test", "guard-exclusivity").unwrap();
        assert!(
            Guard::try_acquire("test", "guard-exclusivity").is_err(),
            "a second acquisition of a held guard must fail"
        );
        drop(guard);
        assert!(
            Guard::try_acquire("test", "guard-exclusivity").is_ok(),
            "a released guard must be acquirable again"
        );
    }

    #[test]
    fn blocking_acquire_waits_for_release() {
        let held = Guard::try_acquire("test", "guard-waiting").unwrap();
        let waiter = std::thread::spawn(|| {
            Guard::acquire("test", "guard-waiting").unwrap();
        });
        // Give the waiter a moment, then confirm it is still stuck:
        // while `held` is alive the waiter cannot possibly finish.
        std::thread::sleep(std::time::Duration::from_millis(100));
        assert!(
            !waiter.is_finished(),
            "the blocking acquire must not return while the guard is held"
        );
        drop(held);
        waiter.join().unwrap();
    }
}
