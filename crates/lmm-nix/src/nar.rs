//! NAR — the Nix ARchive format.
//!
//! NAR is `tar` with every source of nondeterminism removed. It records only
//! what Nix considers semantically part of a store path:
//!
//! * the tree of directories, regular files and symlinks,
//! * file contents, and
//! * one permission bit per file: executable or not.
//!
//! It deliberately does *not* record mtimes, ownership, the full permission
//! mask, hardlinks, device nodes or xattrs, and it forces directory entries
//! into sorted order. That is what makes a NAR hash a stable identity for a
//! tree across machines.
//!
//! Note what a NAR is *not*: it holds no build recipe and no dependencies. The
//! recipe lives in a separate `.drv` store path ([`crate::drv`]), and the
//! dependency edges live in the `References` metadata that travels alongside
//! the archive ([`crate::serve`]).
//!
//! ## Grammar
//!
//! ```text
//! nar   := str("nix-archive-1") node
//! node  := str("(") str("type")
//!            ( str("regular")   [ str("executable") str("") ] str("contents") str(DATA)
//!            | str("symlink")   str("target") str(TARGET)
//!            | str("directory") entry* )
//!          str(")")
//! entry := str("entry") str("(") str("name") str(NAME) str("node") node str(")")
//! ```
//!
//! where `str` is the padded byte string of [`crate::wire`].

use std::collections::BTreeMap;
use std::path::Path;

use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

use crate::Error;
use crate::wire::{self, MAX_FIELD_LEN};

/// Magic string that opens every NAR stream.
pub const NAR_MAGIC: &str = "nix-archive-1";

/// Chunk size used when streaming file contents, so that archiving a large
/// file does not require buffering it whole.
const COPY_CHUNK: usize = 64 * 1024;

/// A node in a NAR tree.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Node {
    Regular {
        executable: bool,
        contents: Vec<u8>,
    },
    Symlink {
        target: String,
    },
    /// Entries are kept in a `BTreeMap` because NAR mandates name-sorted order;
    /// using an ordered map makes that property structural rather than a step
    /// the writer has to remember.
    Directory {
        entries: BTreeMap<String, Node>,
    },
}

impl Node {
    /// An empty directory node.
    pub fn empty_dir() -> Self {
        Node::Directory {
            entries: BTreeMap::new(),
        }
    }

    /// Total size of all file contents in this subtree, in bytes.
    pub fn content_size(&self) -> u64 {
        match self {
            Node::Regular { contents, .. } => contents.len() as u64,
            Node::Symlink { .. } => 0,
            Node::Directory { entries } => entries.values().map(Node::content_size).sum(),
        }
    }

    /// Number of nodes in this subtree, including itself.
    pub fn node_count(&self) -> usize {
        match self {
            Node::Directory { entries } => {
                1 + entries.values().map(Node::node_count).sum::<usize>()
            }
            _ => 1,
        }
    }
}

// -----------------------------------------------------------------------------
// Writing
// -----------------------------------------------------------------------------

/// Serialise a [`Node`] tree as a NAR stream.
pub async fn write_nar<W: AsyncWrite + Unpin + Send>(w: &mut W, root: &Node) -> Result<(), Error> {
    wire::write_str(w, NAR_MAGIC).await?;
    write_node(w, root).await?;
    w.flush().await?;
    Ok(())
}

/// Write a single node. Recursion is boxed because the tree is unbounded and
/// `async fn` recursion needs an indirection to have a finite future size.
fn write_node<'a, W: AsyncWrite + Unpin + Send>(
    w: &'a mut W,
    node: &'a Node,
) -> futures::future::BoxFuture<'a, Result<(), Error>> {
    Box::pin(async move {
        wire::write_str(w, "(").await?;
        wire::write_str(w, "type").await?;

        match node {
            Node::Regular {
                executable,
                contents,
            } => {
                wire::write_str(w, "regular").await?;
                if *executable {
                    // The executable bit is encoded as a marker token followed
                    // by an empty string, not as a boolean.
                    wire::write_str(w, "executable").await?;
                    wire::write_str(w, "").await?;
                }
                wire::write_str(w, "contents").await?;
                wire::write_bytes(w, contents).await?;
            }
            Node::Symlink { target } => {
                wire::write_str(w, "symlink").await?;
                wire::write_str(w, "target").await?;
                wire::write_str(w, target).await?;
            }
            Node::Directory { entries } => {
                wire::write_str(w, "directory").await?;
                // BTreeMap iteration is sorted, which is exactly the order NAR
                // requires.
                for (name, child) in entries {
                    wire::write_str(w, "entry").await?;
                    wire::write_str(w, "(").await?;
                    wire::write_str(w, "name").await?;
                    wire::write_str(w, name).await?;
                    wire::write_str(w, "node").await?;
                    write_node(w, child).await?;
                    wire::write_str(w, ")").await?;
                }
            }
        }

        wire::write_str(w, ")").await?;
        Ok(())
    })
}

// -----------------------------------------------------------------------------
// Reading
// -----------------------------------------------------------------------------

/// Parse a NAR stream into a [`Node`] tree.
///
/// This buffers file contents in memory. For large store paths prefer
/// [`unpack_nar`], which streams straight to disk.
pub async fn read_nar<R: AsyncRead + Unpin + Send>(r: &mut R) -> Result<Node, Error> {
    let magic = wire::read_string(r, MAX_FIELD_LEN).await?;
    if magic != NAR_MAGIC {
        return Err(Error::BadNarMagic(magic));
    }
    read_node(r).await
}

fn read_node<'a, R: AsyncRead + Unpin + Send>(
    r: &'a mut R,
) -> futures::future::BoxFuture<'a, Result<Node, Error>> {
    Box::pin(async move {
        wire::expect_str(r, "(").await?;
        wire::expect_str(r, "type").await?;

        let ty = wire::read_string(r, MAX_FIELD_LEN).await?;
        let node = match ty.as_str() {
            "regular" => {
                // `executable` is optional, so we must peek at the next token
                // to know whether it is the marker or already `contents`.
                let mut tok = wire::read_string(r, MAX_FIELD_LEN).await?;
                let mut executable = false;
                if tok == "executable" {
                    executable = true;
                    let empty = wire::read_string(r, MAX_FIELD_LEN).await?;
                    if !empty.is_empty() {
                        return Err(Error::UnexpectedToken {
                            expected: "empty string after \"executable\"".into(),
                            got: empty,
                        });
                    }
                    tok = wire::read_string(r, MAX_FIELD_LEN).await?;
                }
                if tok != "contents" {
                    return Err(Error::UnexpectedToken {
                        expected: "contents".into(),
                        got: tok,
                    });
                }
                let contents = wire::read_bytes(r, MAX_FIELD_LEN).await?;
                Node::Regular {
                    executable,
                    contents,
                }
            }
            "symlink" => {
                wire::expect_str(r, "target").await?;
                let target = wire::read_string(r, MAX_FIELD_LEN).await?;
                Node::Symlink { target }
            }
            "directory" => {
                let mut entries = BTreeMap::new();
                let mut last: Option<String> = None;
                loop {
                    let tok = wire::read_string(r, MAX_FIELD_LEN).await?;
                    match tok.as_str() {
                        ")" => break,
                        "entry" => {}
                        other => {
                            return Err(Error::UnexpectedToken {
                                expected: "entry or )".into(),
                                got: other.to_string(),
                            });
                        }
                    }
                    wire::expect_str(r, "(").await?;
                    wire::expect_str(r, "name").await?;
                    let name = wire::read_string(r, MAX_FIELD_LEN).await?;
                    validate_entry_name(&name)?;

                    // Canonical NARs are sorted and duplicate-free. Enforcing
                    // it on read means a tampered archive cannot smuggle a
                    // second entry that shadows an earlier one.
                    if let Some(prev) = &last {
                        if name <= *prev {
                            return Err(Error::UnsortedDirectory {
                                previous: prev.clone(),
                                current: name,
                            });
                        }
                    }
                    last = Some(name.clone());

                    wire::expect_str(r, "node").await?;
                    let child = read_node(r).await?;
                    wire::expect_str(r, ")").await?;
                    entries.insert(name, child);
                }
                // The directory arm consumed its own closing ")" as the loop
                // terminator, so return early rather than reading another.
                return Ok(Node::Directory { entries });
            }
            other => return Err(Error::UnknownNodeType(other.to_string())),
        };

        wire::expect_str(r, ")").await?;
        Ok(node)
    })
}

/// Reject entry names that would escape the archive root or collide with the
/// path separator when materialised on disk.
fn validate_entry_name(name: &str) -> Result<(), Error> {
    if name.is_empty()
        || name == "."
        || name == ".."
        || name.contains('/')
        || name.contains('\0')
        || name.contains('\\')
    {
        return Err(Error::UnsafeEntryName(name.to_string()));
    }
    Ok(())
}

// -----------------------------------------------------------------------------
// Filesystem bridge
// -----------------------------------------------------------------------------

/// Build a NAR node tree by walking a path on disk.
///
/// Only the node kinds NAR can represent are accepted; sockets, FIFOs and
/// device nodes are an error rather than a silent omission.
pub fn pack_path(path: &Path) -> Result<Node, Error> {
    let meta = std::fs::symlink_metadata(path)?;
    let ty = meta.file_type();

    if ty.is_symlink() {
        let target = std::fs::read_link(path)?;
        let target = target
            .to_str()
            .ok_or_else(|| Error::NotUtf8Path(path.to_path_buf()))?
            .to_string();
        Ok(Node::Symlink { target })
    } else if ty.is_file() {
        let contents = std::fs::read(path)?;
        Ok(Node::Regular {
            executable: is_executable(&meta),
            contents,
        })
    } else if ty.is_dir() {
        let mut entries = BTreeMap::new();
        for entry in std::fs::read_dir(path)? {
            let entry = entry?;
            let name = entry
                .file_name()
                .into_string()
                .map_err(|_| Error::NotUtf8Path(entry.path()))?;
            validate_entry_name(&name)?;
            entries.insert(name, pack_path(&entry.path())?);
        }
        Ok(Node::Directory { entries })
    } else {
        Err(Error::UnrepresentableFileType(path.to_path_buf()))
    }
}

/// Materialise a NAR node tree onto disk at `dest`.
///
/// `dest` must not already exist. Files are created with mode 0444 or 0555,
/// matching what Nix does when it unpacks into the store.
pub fn unpack_to_path(node: &Node, dest: &Path) -> Result<(), Error> {
    match node {
        Node::Regular {
            executable,
            contents,
        } => {
            std::fs::write(dest, contents)?;
            set_mode(dest, *executable)?;
        }
        Node::Symlink { target } => {
            symlink(target, dest)?;
        }
        Node::Directory { entries } => {
            std::fs::create_dir(dest)?;
            for (name, child) in entries {
                validate_entry_name(name)?;
                unpack_to_path(child, &dest.join(name))?;
            }
        }
    }
    Ok(())
}

/// Stream a NAR from a reader straight onto disk without buffering whole files.
///
/// This is the path to use for real store paths, which routinely contain
/// hundreds of megabytes.
pub async fn unpack_nar<R: AsyncRead + Unpin + Send>(r: &mut R, dest: &Path) -> Result<(), Error> {
    let magic = wire::read_string(r, MAX_FIELD_LEN).await?;
    if magic != NAR_MAGIC {
        return Err(Error::BadNarMagic(magic));
    }
    unpack_node(r, dest).await
}

fn unpack_node<'a, R: AsyncRead + Unpin + Send>(
    r: &'a mut R,
    dest: &'a Path,
) -> futures::future::BoxFuture<'a, Result<(), Error>> {
    Box::pin(async move {
        wire::expect_str(r, "(").await?;
        wire::expect_str(r, "type").await?;

        let ty = wire::read_string(r, MAX_FIELD_LEN).await?;
        match ty.as_str() {
            "regular" => {
                let mut tok = wire::read_string(r, MAX_FIELD_LEN).await?;
                let mut executable = false;
                if tok == "executable" {
                    executable = true;
                    let _ = wire::read_string(r, MAX_FIELD_LEN).await?;
                    tok = wire::read_string(r, MAX_FIELD_LEN).await?;
                }
                if tok != "contents" {
                    return Err(Error::UnexpectedToken {
                        expected: "contents".into(),
                        got: tok,
                    });
                }

                // Stream the payload in fixed-size chunks: the length prefix
                // here is attacker-controlled and can legitimately be huge, so
                // it must never become an allocation.
                let len = wire::read_u64(r).await?;
                let mut file = tokio::fs::File::create(dest).await?;
                let mut remaining = len;
                let mut buf = vec![0u8; COPY_CHUNK];
                while remaining > 0 {
                    let want = remaining.min(COPY_CHUNK as u64) as usize;
                    r.read_exact(&mut buf[..want]).await?;
                    file.write_all(&buf[..want]).await?;
                    remaining -= want as u64;
                }
                file.flush().await?;
                drop(file);

                wire::skip_padding(r, len as usize).await?;
                set_mode(dest, executable)?;
            }
            "symlink" => {
                wire::expect_str(r, "target").await?;
                let target = wire::read_string(r, MAX_FIELD_LEN).await?;
                symlink(&target, dest)?;
            }
            "directory" => {
                tokio::fs::create_dir(dest).await?;
                let mut last: Option<String> = None;
                loop {
                    let tok = wire::read_string(r, MAX_FIELD_LEN).await?;
                    match tok.as_str() {
                        ")" => break,
                        "entry" => {}
                        other => {
                            return Err(Error::UnexpectedToken {
                                expected: "entry or )".into(),
                                got: other.to_string(),
                            });
                        }
                    }
                    wire::expect_str(r, "(").await?;
                    wire::expect_str(r, "name").await?;
                    let name = wire::read_string(r, MAX_FIELD_LEN).await?;
                    validate_entry_name(&name)?;
                    if let Some(prev) = &last {
                        if name <= *prev {
                            return Err(Error::UnsortedDirectory {
                                previous: prev.clone(),
                                current: name,
                            });
                        }
                    }
                    last = Some(name.clone());

                    wire::expect_str(r, "node").await?;
                    let child = dest.join(&name);
                    unpack_node(r, &child).await?;
                    wire::expect_str(r, ")").await?;
                }
                return Ok(());
            }
            other => return Err(Error::UnknownNodeType(other.to_string())),
        }

        wire::expect_str(r, ")").await?;
        Ok(())
    })
}

// -----------------------------------------------------------------------------
// Platform glue
// -----------------------------------------------------------------------------

#[cfg(unix)]
fn is_executable(meta: &std::fs::Metadata) -> bool {
    use std::os::unix::fs::PermissionsExt;
    meta.permissions().mode() & 0o111 != 0
}

#[cfg(not(unix))]
fn is_executable(_meta: &std::fs::Metadata) -> bool {
    // Windows has no executable bit. Nix stores built on Windows record files
    // as non-executable; the bit is reconstructed on Unix at unpack time.
    false
}

#[cfg(unix)]
fn set_mode(path: &Path, executable: bool) -> Result<(), Error> {
    use std::os::unix::fs::PermissionsExt;
    let mode = if executable { 0o555 } else { 0o444 };
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode))?;
    Ok(())
}

#[cfg(not(unix))]
fn set_mode(_path: &Path, _executable: bool) -> Result<(), Error> {
    Ok(())
}

#[cfg(unix)]
fn symlink(target: &str, dest: &Path) -> Result<(), Error> {
    std::os::unix::fs::symlink(target, dest)?;
    Ok(())
}

#[cfg(windows)]
fn symlink(target: &str, dest: &Path) -> Result<(), Error> {
    // Windows distinguishes file and directory symlinks and needs the target
    // kind up front; NAR does not record it, so assume a file link, which is
    // what store paths overwhelmingly contain.
    std::os::windows::fs::symlink_file(target, dest)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    fn sample_tree() -> Node {
        let mut bin = BTreeMap::new();
        bin.insert(
            "run".to_string(),
            Node::Regular {
                executable: true,
                contents: b"#!/bin/sh\necho hi\n".to_vec(),
            },
        );

        let mut root = BTreeMap::new();
        root.insert("bin".to_string(), Node::Directory { entries: bin });
        root.insert(
            "data.txt".to_string(),
            Node::Regular {
                executable: false,
                contents: b"hello\n".to_vec(),
            },
        );
        root.insert(
            "link".to_string(),
            Node::Symlink {
                target: "data.txt".to_string(),
            },
        );
        Node::Directory { entries: root }
    }

    #[tokio::test]
    async fn nar_roundtrips() {
        let tree = sample_tree();
        let mut buf = Vec::new();
        write_nar(&mut buf, &tree).await.unwrap();

        let mut cur = Cursor::new(buf);
        let back = read_nar(&mut cur).await.unwrap();
        assert_eq!(back, tree);
    }

    #[tokio::test]
    async fn encoding_is_byte_exact_and_aligned() {
        let mut buf = Vec::new();
        write_nar(&mut buf, &sample_tree()).await.unwrap();

        // Every field is 8-byte aligned, so the whole archive must be too.
        assert_eq!(buf.len() % 8, 0);
        // The magic is the first field, length-prefixed.
        assert_eq!(&buf[0..8], &13u64.to_le_bytes());
        assert_eq!(&buf[8..21], NAR_MAGIC.as_bytes());
    }

    #[tokio::test]
    async fn rejects_bad_magic() {
        let mut buf = Vec::new();
        wire::write_str(&mut buf, "tar-archive-9").await.unwrap();
        let mut cur = Cursor::new(buf);
        assert!(matches!(
            read_nar(&mut cur).await.unwrap_err(),
            Error::BadNarMagic(_)
        ));
    }

    #[tokio::test]
    async fn rejects_unsorted_directory_entries() {
        // Hand-roll a NAR whose entries are out of order; a conforming writer
        // cannot produce this, but a malicious peer can.
        let mut buf = Vec::new();
        wire::write_str(&mut buf, NAR_MAGIC).await.unwrap();
        wire::write_str(&mut buf, "(").await.unwrap();
        wire::write_str(&mut buf, "type").await.unwrap();
        wire::write_str(&mut buf, "directory").await.unwrap();
        for name in ["zzz", "aaa"] {
            wire::write_str(&mut buf, "entry").await.unwrap();
            wire::write_str(&mut buf, "(").await.unwrap();
            wire::write_str(&mut buf, "name").await.unwrap();
            wire::write_str(&mut buf, name).await.unwrap();
            wire::write_str(&mut buf, "node").await.unwrap();
            wire::write_str(&mut buf, "(").await.unwrap();
            wire::write_str(&mut buf, "type").await.unwrap();
            wire::write_str(&mut buf, "symlink").await.unwrap();
            wire::write_str(&mut buf, "target").await.unwrap();
            wire::write_str(&mut buf, "x").await.unwrap();
            wire::write_str(&mut buf, ")").await.unwrap();
            wire::write_str(&mut buf, ")").await.unwrap();
        }
        wire::write_str(&mut buf, ")").await.unwrap();

        let mut cur = Cursor::new(buf);
        assert!(matches!(
            read_nar(&mut cur).await.unwrap_err(),
            Error::UnsortedDirectory { .. }
        ));
    }

    #[tokio::test]
    async fn rejects_path_traversal_in_entry_names() {
        for evil in ["..", ".", "a/b", "", "a\\b"] {
            assert!(
                validate_entry_name(evil).is_err(),
                "should reject entry name {evil:?}"
            );
        }
        assert!(validate_entry_name("normal-name.txt").is_ok());
    }

    #[test]
    fn node_stats_walk_the_whole_tree() {
        let tree = sample_tree();
        // "#!/bin/sh\necho hi\n" is 18 bytes, "hello\n" is 6, symlink is 0.
        assert_eq!(tree.content_size(), 24);
        // root + bin + run + data.txt + link
        assert_eq!(tree.node_count(), 5);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn packs_and_unpacks_through_the_filesystem() {
        let src = tempfile::tempdir().unwrap();
        std::fs::create_dir(src.path().join("bin")).unwrap();
        std::fs::write(src.path().join("bin/run"), b"#!/bin/sh\necho hi\n").unwrap();
        set_mode(&src.path().join("bin/run"), true).unwrap();
        std::fs::write(src.path().join("data.txt"), b"hello\n").unwrap();
        std::os::unix::fs::symlink("data.txt", src.path().join("link")).unwrap();

        let packed = pack_path(src.path()).unwrap();
        assert_eq!(packed, sample_tree());

        // Round-trip through the streaming unpacker, then re-pack: the tree
        // must be identical, which is the property the whole format exists for.
        let mut buf = Vec::new();
        write_nar(&mut buf, &packed).await.unwrap();

        let out = tempfile::tempdir().unwrap();
        let dest = out.path().join("restored");
        let mut cur = Cursor::new(buf);
        unpack_nar(&mut cur, &dest).await.unwrap();

        assert_eq!(pack_path(&dest).unwrap(), packed);
    }
}
