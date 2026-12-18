#![allow(dead_code)]

//! Shared test harness: temporary projects, local inputs, and local Git
//! remotes. No network access anywhere.

use std::fs;
use std::io::Write as _;
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::process::Command as Process;

use tack::cli::Command;
use tack::commands::{self, Options};

/// A throwaway project with its own Git cache.
pub struct Fixture {
    /// Project root containing `tack.json`.
    pub root: PathBuf,
    /// Isolated Git cache root.
    pub cache: PathBuf,
    _project: tempfile::TempDir,
    _cache: tempfile::TempDir,
}

impl Fixture {
    /// Create an empty project.
    pub fn new() -> Fixture {
        let project = tempfile::tempdir().expect("failed to create the project directory");
        let cache = tempfile::tempdir().expect("failed to create the cache directory");
        Fixture {
            root: project.path().to_path_buf(),
            cache: cache.path().to_path_buf(),
            _project: project,
            _cache: cache,
        }
    }

    /// Write a text file under the project, creating parent directories.
    pub fn write(&self, rel: &str, content: &str) -> PathBuf {
        self.write_bytes(rel, content.as_bytes())
    }

    /// Write bytes under the project, creating parent directories.
    pub fn write_bytes(&self, rel: &str, bytes: &[u8]) -> PathBuf {
        let path = self.root.join(rel);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).expect("failed to create the parent directory");
        }
        let mut file = fs::File::create(&path).expect("failed to create the file");
        file.write_all(bytes).expect("failed to write the file");
        path
    }

    /// Install an `tack.json` configuration.
    pub fn config(&self, json: &str) {
        self.write("tack.json", json);
    }

    /// Read a project-relative file, `None` when it does not exist.
    pub fn read(&self, rel: &str) -> Option<String> {
        fs::read_to_string(self.root.join(rel)).ok()
    }

    /// Whether a project-relative path exists.
    pub fn exists(&self, rel: &str) -> bool {
        self.root.join(rel).exists()
    }

    /// Mark a project-relative file executable.
    pub fn set_executable(&self, rel: &str) {
        let path = self.root.join(rel);
        let mut permissions = fs::metadata(&path)
            .expect("file should exist")
            .permissions();
        permissions.set_mode(0o755);
        fs::set_permissions(&path, permissions).expect("failed to set permissions");
    }

    /// Whether a project-relative file is executable.
    pub fn is_executable(&self, rel: &str) -> bool {
        let mode = fs::metadata(self.root.join(rel))
            .expect("file should exist")
            .permissions()
            .mode();
        mode & 0o111 != 0
    }

    /// Run one command against the project, returning its exit code.
    /// Errors are returned so tests can assert on messages.
    pub fn run(&self, command: Command) -> anyhow::Result<i32> {
        commands::execute(
            command,
            &Options {
                root: self.root.clone(),
                cache_root: self.cache.clone(),
                palette: tack::ui::Palette::plain(),
            },
        )
    }

    /// Run one command, panicking when it fails.
    pub fn expect_ok(&self, command: Command) {
        let code = self.run(command).expect("command should succeed");
        assert_eq!(code, 0, "command should exit 0");
    }

    /// Run one command, returning its error message on failure.
    pub fn expect_err(&self, command: Command) -> String {
        match self.run(command) {
            Ok(code) => panic!("command should fail, but exited {code}"),
            Err(error) => format!("{error:#}"),
        }
    }
}

/// A local input source directory with its own lifetime.
pub struct Source(tempfile::TempDir);

impl Source {
    /// Create an empty source directory.
    pub fn new() -> Source {
        Source(tempfile::tempdir().expect("failed to create the source directory"))
    }

    /// The absolute path to configure as a local input.
    pub fn path(&self) -> &Path {
        self.0.path()
    }

    /// Write a file under the source, creating parent directories.
    pub fn write(&self, rel: &str, content: &str) {
        let path = self.0.path().join(rel);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).expect("failed to create the parent directory");
        }
        fs::write(path, content).expect("failed to write the file");
    }

    /// Mark a file executable.
    pub fn set_executable(&self, rel: &str) {
        let path = self.0.path().join(rel);
        let mut permissions = fs::metadata(&path)
            .expect("file should exist")
            .permissions();
        permissions.set_mode(0o755);
        fs::set_permissions(&path, permissions).expect("failed to set permissions");
    }

    /// Append to a file.
    pub fn append(&self, rel: &str, content: &str) {
        use std::io::Write as _;
        let path = self.0.path().join(rel);
        let mut file = fs::OpenOptions::new()
            .append(true)
            .open(path)
            .expect("failed to open the file");
        file.write_all(content.as_bytes())
            .expect("failed to append to the file");
    }
}

/// Run Git inside a directory, panicking on failure.
pub fn git(dir: &Path, args: &[&str]) -> String {
    let output = Process::new("git")
        .current_dir(dir)
        .args(args)
        .env("GIT_AUTHOR_NAME", "tack-test")
        .env("GIT_AUTHOR_EMAIL", "tack-test@example.invalid")
        .env("GIT_COMMITTER_NAME", "tack-test")
        .env("GIT_COMMITTER_EMAIL", "tack-test@example.invalid")
        .output()
        .expect("failed to run git");
    assert!(
        output.status.success(),
        "git {args:?} failed in `{}`: {}",
        dir.display(),
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8_lossy(&output.stdout).into_owned()
}

/// Initialize a local Git remote with a `main` branch.
pub fn init_remote(dir: &Path) {
    git(
        dir,
        &[
            "-c",
            "init.defaultBranch=main",
            "init",
            "--quiet",
            dir.to_str().expect("path should be UTF-8"),
        ],
    );
}

/// Commit everything in a Git remote.
pub fn commit(dir: &Path, message: &str) {
    git(dir, &["add", "-A"]);
    git(dir, &["commit", "--quiet", "-m", message]);
}

/// The current commit of a Git remote.
pub fn head(dir: &Path) -> String {
    let out = git(dir, &["rev-parse", "HEAD"]);
    out.trim().to_string()
}

/// Delete the cached repository of a URL so the input looks unfetched.
pub fn drop_cache(fixture: &Fixture, url: &str) {
    let dir = tack::input::git::repo_dir(&fixture.cache, url);
    if dir.exists() {
        fs::remove_dir_all(dir).expect("failed to drop the cached repository");
    }
}

/// `tack update` for one input or all of them.
pub fn update(input: Option<&str>) -> Command {
    Command::Update {
        input: input.map(str::to_string),
    }
}

/// `tack fetch` for one input or all of them.
pub fn fetch(input: Option<&str>) -> Command {
    Command::Fetch {
        input: input.map(str::to_string),
    }
}

/// `tack ls` over outputs, or a browse of `INPUT[/PATH]`.
pub fn ls(target: Option<&str>) -> Command {
    Command::Ls {
        target: target.map(str::to_string),
    }
}

/// `tack show OUTPUT` over source bytes.
pub fn show(output: &str) -> Command {
    Command::Show {
        rendered: false,
        output: output.to_string(),
    }
}

/// `tack show --rendered OUTPUT` over patched bytes.
pub fn show_rendered(output: &str) -> Command {
    Command::Show {
        rendered: true,
        output: output.to_string(),
    }
}

/// `tack render --out DIR`.
pub fn render(out: &Path) -> Command {
    Command::Render {
        out: out.to_path_buf(),
    }
}

/// `tack sync`, optionally forced.
pub fn sync(force: bool) -> Command {
    Command::Sync { force }
}
