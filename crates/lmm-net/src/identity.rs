//! Node identity.
//!
//! A node's identity is an ed25519 keypair. The public half is its
//! `EndpointId`, which is simultaneously its name, its address (iroh resolves
//! it to network paths) and its authentication — connecting to an id proves you
//! reached the holder of that key, with no certificate authority in the loop.
//!
//! The key is therefore worth persisting: regenerating it makes a machine a
//! stranger to every peer that trusted it.

use std::path::Path;

use iroh::{EndpointId, SecretKey};

use crate::Error;

/// Load the node's secret key, generating and storing one on first run.
///
/// The key file is created with owner-only permissions; anyone who can read it
/// can impersonate this node on the network.
pub fn load_or_create_secret_key(path: &Path) -> Result<SecretKey, Error> {
    if path.exists() {
        return load_secret_key(path);
    }

    let key = SecretKey::generate();
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    write_secret_key(path, &key)?;
    tracing::info!(peer_id = %key.public(), "generated new node identity");
    Ok(key)
}

fn load_secret_key(path: &Path) -> Result<SecretKey, Error> {
    let text = std::fs::read_to_string(path)?;
    let bytes = data_encoding::HEXLOWER_PERMISSIVE
        .decode(text.trim().as_bytes())
        .map_err(|e| Error::Identity(format!("{}: {e}", path.display())))?;

    let bytes: [u8; 32] = bytes
        .try_into()
        .map_err(|_| Error::Identity(format!("{}: expected a 32-byte key", path.display())))?;
    Ok(SecretKey::from_bytes(&bytes))
}

fn write_secret_key(path: &Path, key: &SecretKey) -> Result<(), Error> {
    let encoded = data_encoding::HEXLOWER.encode(&key.to_bytes());

    // Create with restrictive permissions from the outset rather than
    // loosening them afterwards, so the key is never briefly world-readable.
    #[cfg(unix)]
    {
        use std::io::Write;
        use std::os::unix::fs::OpenOptionsExt;

        let mut f = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(path)?;
        f.write_all(encoded.as_bytes())?;
        f.write_all(b"\n")?;
        f.sync_all()?;
    }

    #[cfg(not(unix))]
    std::fs::write(path, format!("{encoded}\n"))?;

    Ok(())
}

/// Render a peer id in the short form used throughout the UIs.
///
/// Full ids are 64 hex characters, which is unreadable in a table. The first
/// eight are ample for humans to distinguish peers at a glance; anything that
/// must be unambiguous uses the full id.
pub fn short_id(id: &EndpointId) -> String {
    let s = id.to_string();
    s.chars().take(8).collect()
}

/// Parse a peer id from its hex string form.
pub fn parse_peer_id(s: &str) -> Result<EndpointId, Error> {
    s.parse::<EndpointId>()
        .map_err(|e| Error::Identity(format!("invalid peer id {s:?}: {e}")))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn generates_a_key_on_first_run_and_reuses_it_after() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("node.key");

        let first = load_or_create_secret_key(&path).unwrap();
        assert!(path.exists());

        // Identity must survive a restart, or peers would have to re-trust the
        // machine every time it reboots.
        let second = load_or_create_secret_key(&path).unwrap();
        assert_eq!(first.public(), second.public());
    }

    #[cfg(unix)]
    #[test]
    fn key_file_is_not_readable_by_others() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("node.key");
        load_or_create_secret_key(&path).unwrap();

        let mode = std::fs::metadata(&path).unwrap().permissions().mode();
        assert_eq!(
            mode & 0o077,
            0,
            "key file is group/world accessible: {mode:o}"
        );
    }

    #[test]
    fn creates_missing_parent_directories() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("deep/nested/node.key");
        assert!(load_or_create_secret_key(&path).is_ok());
        assert!(path.exists());
    }

    #[test]
    fn rejects_a_corrupt_key_file_instead_of_silently_regenerating() {
        // Silently generating a new identity would change who this machine is
        // without telling anyone; a loud failure is far better.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("node.key");
        std::fs::write(&path, "not a key").unwrap();

        assert!(load_or_create_secret_key(&path).is_err());
    }

    #[test]
    fn rejects_a_key_of_the_wrong_length() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("node.key");
        std::fs::write(&path, "deadbeef").unwrap();

        let err = load_or_create_secret_key(&path).unwrap_err().to_string();
        assert!(err.contains("32-byte"), "unhelpful error: {err}");
    }

    #[test]
    fn peer_ids_round_trip_and_shorten() {
        let key = SecretKey::generate();
        let id = key.public();

        let parsed = parse_peer_id(&id.to_string()).unwrap();
        assert_eq!(parsed, id);

        assert_eq!(short_id(&id).len(), 8);
        assert!(id.to_string().starts_with(&short_id(&id)));
    }

    #[test]
    fn rejects_garbage_peer_ids() {
        assert!(parse_peer_id("not-a-peer-id").is_err());
        assert!(parse_peer_id("").is_err());
    }
}
