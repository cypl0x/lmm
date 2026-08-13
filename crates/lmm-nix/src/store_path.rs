//! Store paths: `/nix/store/<32-char-hash>-<name>`.

use std::fmt;
use std::str::FromStr;

use serde::{Deserialize, Serialize};

use crate::Error;

/// The default store directory. Nix can be built with a different prefix, so
/// callers that care should consult `NIX_STORE_DIR` via [`store_dir`].
pub const DEFAULT_STORE_DIR: &str = "/nix/store";

/// Length of the base32 digest that prefixes every store path name.
pub const HASH_LEN: usize = 32;

/// Nix's base32 alphabet: lowercase alphanumerics minus `e`, `o`, `u`, `t`.
///
/// The omissions are deliberate — they keep digests from spelling words, and
/// avoid characters that are easy to confuse when read aloud.
const NIX_BASE32: &[u8] = b"0123456789abcdfghijklmnpqrsvwxyz";

/// The active store directory, honouring `NIX_STORE_DIR`.
pub fn store_dir() -> String {
    std::env::var("NIX_STORE_DIR").unwrap_or_else(|_| DEFAULT_STORE_DIR.to_string())
}

/// A validated Nix store path.
///
/// Stored as the full path string; the hash and name are substrings addressed
/// by fixed offsets, so accessors are free.
#[derive(Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct StorePath {
    full: String,
    /// Byte offset at which the `<hash>-<name>` component begins.
    base: usize,
}

impl StorePath {
    /// Parse an absolute store path.
    pub fn new(path: impl Into<String>) -> Result<Self, Error> {
        let full = path.into();
        let dir = store_dir();

        let rest = full
            .strip_prefix(&dir)
            .and_then(|r| r.strip_prefix('/'))
            .ok_or_else(|| Error::NotAStorePath(full.clone()))?;

        // A store path names a top-level store entry, never something inside
        // it: `/nix/store/<hash>-<name>/bin/foo` is not a store path.
        if rest.contains('/') {
            return Err(Error::NotAStorePath(full.clone()));
        }

        let base = full.len() - rest.len();
        validate_base_name(rest).map_err(|_| Error::NotAStorePath(full.clone()))?;

        Ok(Self { full, base })
    }

    /// Parse the `<hash>-<name>` form, relative to the store directory.
    pub fn from_base_name(base_name: &str) -> Result<Self, Error> {
        Self::new(format!("{}/{}", store_dir(), base_name))
    }

    /// The full path, e.g. `/nix/store/abc…-hello-2.12`.
    pub fn as_str(&self) -> &str {
        &self.full
    }

    /// The `<hash>-<name>` component, e.g. `abc…-hello-2.12`.
    pub fn base_name(&self) -> &str {
        &self.full[self.base..]
    }

    /// The 32-character base32 digest.
    pub fn hash_part(&self) -> &str {
        &self.base_name()[..HASH_LEN]
    }

    /// The human-readable name, e.g. `hello-2.12`.
    pub fn name(&self) -> &str {
        // Skip the digest and the '-' that follows it.
        &self.base_name()[HASH_LEN + 1..]
    }

    /// Whether this path is a derivation (`.drv`) rather than a build output.
    pub fn is_derivation(&self) -> bool {
        self.full.ends_with(".drv")
    }
}

/// Validate a `<hash>-<name>` base name.
fn validate_base_name(base: &str) -> Result<(), ()> {
    // <32 hash chars> + '-' + at least one name char.
    if base.len() < HASH_LEN + 2 {
        return Err(());
    }
    let bytes = base.as_bytes();

    if !bytes[..HASH_LEN].iter().all(|b| NIX_BASE32.contains(b)) {
        return Err(());
    }
    if bytes[HASH_LEN] != b'-' {
        return Err(());
    }

    // Nix's own name validation: alphanumerics plus `+-._?=`, and a name may
    // not start with a period (that would collide with hidden files).
    let name = &bytes[HASH_LEN + 1..];
    if name[0] == b'.' {
        return Err(());
    }
    if !name
        .iter()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'-' | b'.' | b'_' | b'?' | b'='))
    {
        return Err(());
    }
    Ok(())
}

impl FromStr for StorePath {
    type Err = Error;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::new(s)
    }
}

impl TryFrom<String> for StorePath {
    type Error = Error;
    fn try_from(s: String) -> Result<Self, Self::Error> {
        Self::new(s)
    }
}

impl From<StorePath> for String {
    fn from(p: StorePath) -> String {
        p.full
    }
}

impl fmt::Display for StorePath {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.full)
    }
}

impl fmt::Debug for StorePath {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "StorePath({})", self.full)
    }
}

impl AsRef<str> for StorePath {
    fn as_ref(&self) -> &str {
        &self.full
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const HELLO: &str = "/nix/store/9nlmm9v8pxzr3f0y8k1qd7hjw8vghnvv-hello-2.12.1";

    #[test]
    fn parses_a_real_store_path() {
        let p = StorePath::new(HELLO).unwrap();
        assert_eq!(p.hash_part(), "9nlmm9v8pxzr3f0y8k1qd7hjw8vghnvv");
        assert_eq!(p.name(), "hello-2.12.1");
        assert_eq!(
            p.base_name(),
            "9nlmm9v8pxzr3f0y8k1qd7hjw8vghnvv-hello-2.12.1"
        );
        assert_eq!(p.as_str(), HELLO);
        assert!(!p.is_derivation());
    }

    #[test]
    fn recognises_derivations() {
        let p =
            StorePath::new("/nix/store/9nlmm9v8pxzr3f0y8k1qd7hjw8vghnvv-hello-2.12.1.drv").unwrap();
        assert!(p.is_derivation());
        assert_eq!(p.name(), "hello-2.12.1.drv");
    }

    #[test]
    fn rejects_paths_inside_a_store_path() {
        // A file *within* a store path is not itself a store path.
        assert!(StorePath::new(format!("{HELLO}/bin/hello")).is_err());
    }

    #[test]
    fn rejects_malformed_paths() {
        for bad in [
            "/nix/store/short-name",
            "/usr/lib/whatever",
            "hello-2.12.1",
            // 'e', 'o', 'u' and 't' are not in Nix's base32 alphabet.
            "/nix/store/eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee-hello",
            // Missing the '-' separator after the digest.
            "/nix/store/9nlmm9v8pxzr3f0y8k1qd7hjw8vghnvvhello",
            // Names may not begin with a period.
            "/nix/store/9nlmm9v8pxzr3f0y8k1qd7hjw8vghnvv-.hidden",
        ] {
            assert!(StorePath::new(bad).is_err(), "should reject {bad:?}");
        }
    }

    #[test]
    fn serde_roundtrips_as_a_plain_string() {
        let p = StorePath::new(HELLO).unwrap();
        let json = serde_json::to_string(&p).unwrap();
        assert_eq!(json, format!("\"{HELLO}\""));
        let back: StorePath = serde_json::from_str(&json).unwrap();
        assert_eq!(back, p);
    }
}
