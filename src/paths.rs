//! Validated project-relative paths and related helpers.

use anyhow::{Result, ensure};
use std::path::{Path, PathBuf};

/// Tool-owned state directory at the project root.
pub const TACK_DIR: &str = ".tack";

/// Project-relative state paths, relative to the project root.
pub const LOCK_PATH: &str = ".tack/tack.lock";
pub const MANIFEST_PATH: &str = ".tack/tack.manifest";
pub const GITIGNORE_PATH: &str = ".tack/.gitignore";

/// The project-local cache directory.
pub fn tack_dir(root: &Path) -> PathBuf {
    root.join(TACK_DIR)
}

/// The project-local cache directory.
pub fn cache_dir(root: &Path) -> PathBuf {
    tack_dir(root).join("cache")
}

/// Whether a project-relative path is the reserved `.tack/` tree or lies
/// underneath it.
pub fn is_reserved(path: &str) -> bool {
    is_within(TACK_DIR, path)
}

/// Reject a project-relative path that overlaps the reserved `.tack/` tree.
pub fn ensure_not_reserved(path: &str, what: &str) -> Result<()> {
    ensure!(
        !is_reserved(path),
        "{what} `{path}` overlaps the reserved `{TACK_DIR}/` tree"
    );
    Ok(())
}

/// Whether a file name is a Tack atomic-write temporary. Both the original
/// numeric PID form and the current PID-plus-serial form are recognized;
/// unrelated names such as `.config.tack-tmp-backup` are not.
pub fn is_atomic_temporary_name(name: &str) -> bool {
    let Some(marker) = name.rfind(".tack-tmp-") else {
        return false;
    };
    if !name.starts_with('.') {
        return false;
    }
    let suffix = &name[marker + ".tack-tmp-".len()..];
    let mut parts = suffix.split('-');
    let Some(pid) = parts.next() else {
        return false;
    };
    if pid.is_empty() || !pid.bytes().all(|byte| byte.is_ascii_digit()) {
        return false;
    }
    match parts.next() {
        None => true,
        Some(serial) => {
            !serial.is_empty()
                && serial.bytes().all(|byte| byte.is_ascii_digit())
                && parts.next().is_none()
        }
    }
}

/// Lexically normalize an absolute path without accessing the filesystem.
/// Relative paths are returned unchanged.
pub fn normalize_absolute(path: &Path) -> PathBuf {
    use std::path::Component;
    let mut normalized = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                normalized.pop();
            }
            other => normalized.push(other.as_os_str()),
        }
    }
    normalized
}

/// Validate a strict project-relative path used for output destinations,
/// JSON patch targets, and Markdown entry files.
///
/// The path must be relative, use `/` separators, contain no empty, `.`,
/// or `..` components, and carry no NUL bytes.
pub fn validate_rel(path: &str, what: &str) -> Result<()> {
    ensure!(!path.is_empty(), "{what} must not be empty");
    ensure!(
        !path.starts_with('/'),
        "{what} `{path}` must be project-relative, not absolute"
    );
    ensure!(
        !path.ends_with('/'),
        "{what} `{path}` must not end with `/`"
    );
    for component in path.split('/') {
        ensure!(
            !component.is_empty(),
            "{what} `{path}` contains an empty component"
        );
        ensure!(component != ".", "{what} `{path}` contains a `.` component");
        ensure!(component != "..", "{what} `{path}` traverses with `..`");
        ensure!(
            !component.contains('\0'),
            "{what} `{path}` contains a NUL byte"
        );
    }
    Ok(())
}

/// Validate a local input source path: like [`validate_rel`] but allows a
/// single `.` to select the whole project, and allows absolute paths.
pub fn validate_local_input_path(path: &str) -> Result<()> {
    if path.starts_with('/') {
        anyhow::ensure!(
            !path.contains('\0'),
            "input path `{path}` contains a NUL byte"
        );
        return Ok(());
    }
    if path == "." {
        return Ok(());
    }
    validate_rel(path, "input path")
}

/// True when `child` is `parent` or lies underneath it, comparing whole
/// path components.
pub fn is_within(parent: &str, child: &str) -> bool {
    parent == child || child.starts_with(&format!("{parent}/"))
}

/// Join an optional base with a relative suffix. A bare `.` base selects
/// the same space as no base at all.
pub fn join(base: Option<&str>, sub: &str) -> String {
    match base {
        None | Some(".") => sub.to_string(),
        Some(base) => format!("{base}/{sub}"),
    }
}

/// Strip a base prefix from a project-relative path, returning the
/// remainder relative to the base. Returns an empty string for the base
/// itself. An empty or `.` base is the root and strips nothing.
///
/// # Panics
///
/// Panics when `path` is not `base` or underneath it.
pub fn strip_base<'a>(base: &str, path: &'a str) -> &'a str {
    match base {
        "" | "." => path,
        _ if path == base => "",
        _ => path
            .strip_prefix(&format!("{base}/"))
            .unwrap_or_else(|| panic!("`{path}` is not underneath `{base}`")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accepts_normal_relative_paths() {
        assert!(validate_rel("docs/guide.md", "to").is_ok());
        assert!(validate_rel("a/b/c.txt", "to").is_ok());
        assert!(validate_rel(".am", "to").is_ok());
    }

    #[test]
    fn rejects_invalid_relative_paths() {
        assert!(validate_rel("", "to").is_err());
        assert!(validate_rel("/abs", "to").is_err());
        assert!(validate_rel("a//b", "to").is_err());
        assert!(validate_rel("a/./b", "to").is_err());
        assert!(validate_rel("../a", "to").is_err());
        assert!(validate_rel("a/../b", "to").is_err());
        assert!(validate_rel("a/", "to").is_err());
        assert!(validate_rel(".", "to").is_err());
        assert!(validate_rel("a\u{0}b", "to").is_err());
    }

    #[test]
    fn accepts_local_input_paths() {
        assert!(validate_local_input_path(".").is_ok());
        assert!(validate_local_input_path("vendor").is_ok());
        assert!(validate_local_input_path("/abs/source").is_ok());
        assert!(validate_local_input_path("../escape").is_err());
    }

    #[test]
    fn is_within_compares_components() {
        assert!(is_within("a", "a"));
        assert!(is_within("a", "a/b"));
        assert!(!is_within("a", "ab"));
        assert!(!is_within("a/b", "a"));
    }

    #[test]
    fn join_treats_a_dot_base_as_the_root() {
        assert_eq!(join(Some("."), "a/b"), "a/b");
        assert_eq!(join(Some("base"), "a/b"), "base/a/b");
        assert_eq!(join(None, "a/b"), "a/b");
    }

    #[test]
    fn strip_base_returns_remainder() {
        assert_eq!(strip_base("a", "a/b/c"), "b/c");
        assert_eq!(strip_base("a", "a"), "");
    }

    #[test]
    fn project_paths_and_reserved_boundaries_are_stable() {
        let root = Path::new("/project");
        assert_eq!(tack_dir(root), PathBuf::from("/project/.tack"));
        assert_eq!(cache_dir(root), PathBuf::from("/project/.tack/cache"));
        assert_eq!(LOCK_PATH, ".tack/tack.lock");
        assert_eq!(MANIFEST_PATH, ".tack/tack.manifest");
        assert_eq!(GITIGNORE_PATH, ".tack/.gitignore");
        for path in [".tack", ".tack/tack.lock", ".tack/cache/repo.git"] {
            assert!(is_reserved(path), "`{path}` should be reserved");
            assert!(ensure_not_reserved(path, "destination").is_err());
        }
        for path in [".tackish", "vendor/.tack", "foo/.tackish"] {
            assert!(!is_reserved(path), "`{path}` should be allowed");
            assert!(ensure_not_reserved(path, "destination").is_ok());
        }
    }

    #[test]
    fn normalize_absolute_collapses_dot_and_parent_components() {
        assert_eq!(
            normalize_absolute(Path::new("/project/vendor/../.tack/cache")),
            PathBuf::from("/project/.tack/cache")
        );
        assert_eq!(
            normalize_absolute(Path::new("/project/./tack.json")),
            PathBuf::from("/project/tack.json")
        );
    }
}
