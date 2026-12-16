//! SHA-256 content and tree identifiers.

use sha2::{Digest, Sha256};

/// Raw SHA-256 hex digest of some bytes.
pub fn sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    let mut out = String::with_capacity(digest.len() * 2);
    for byte in digest {
        use std::fmt::Write as _;
        let _ = write!(out, "{byte:02x}");
    }
    out
}

/// Content identifier of a file's bytes: `sha256:<hex>`.
pub fn content_id(bytes: &[u8]) -> String {
    format!("sha256:{}", sha256_hex(bytes))
}

/// Deterministic SHA-256 tree hash for local inputs.
///
/// For every file, in ascending order of its `/`-separated relative path
/// byte string, the hasher absorbs:
///
/// ```text
/// <relative-path> NUL <"1"|"0"> NUL <file-bytes> NUL
/// ```
///
/// where the flag records the executable bit. Empty directories do not
/// contribute. The final identifier is `sha256:<hex>`.
#[derive(Default)]
pub struct TreeHash {
    hasher: Sha256,
}

impl TreeHash {
    pub fn new() -> Self {
        Self::default()
    }

    /// Absorb one file. Callers must pass files in ascending path order.
    pub fn add_file(&mut self, path: &str, executable: bool, bytes: &[u8]) {
        self.hasher.update(path.as_bytes());
        self.hasher.update([0]);
        self.hasher.update([u8::from(executable)]);
        self.hasher.update(bytes);
        self.hasher.update([0]);
    }

    /// Finish and produce the `sha256:<hex>` tree identifier.
    pub fn finish(self) -> String {
        format!("sha256:{}", sha256_hex(&self.hasher.finalize()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn content_id_is_prefixed_sha256() {
        assert_eq!(content_id(b""), format!("sha256:{}", sha256_hex(b"")));
    }

    #[test]
    fn tree_hash_follows_input_order() {
        // Callers must feed files in ascending path order; a different
        // order deliberately produces a different tree.
        let mut a = TreeHash::new();
        a.add_file("a.txt", false, b"hello");
        a.add_file("b.txt", true, b"world");

        let mut b = TreeHash::new();
        b.add_file("b.txt", true, b"world");
        b.add_file("a.txt", false, b"hello");

        let a_id = a.finish();
        assert_ne!(a_id, b.finish());

        // The same order produces the same tree.
        let mut c = TreeHash::new();
        c.add_file("a.txt", false, b"hello");
        c.add_file("b.txt", true, b"world");
        assert_eq!(a_id, c.finish());
    }

    #[test]
    fn tree_hash_distinguishes_exec_bits() {
        let mut a = TreeHash::new();
        a.add_file("f", false, b"x");
        let mut b = TreeHash::new();
        b.add_file("f", true, b"x");
        assert_ne!(a.finish(), b.finish());
    }
}
