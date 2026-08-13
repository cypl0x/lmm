//! Nix wire formats, implemented from the ground up in Rust.
//!
//! This crate is the layer that lets `lmm` speak Nix's own language rather than
//! inventing a parallel one:
//!
//! * [`nar`] — the Nix ARchive format: a canonical, deterministic serialisation
//!   of a directory tree. Holds *what was built*.
//! * [`drv`] — ATerm derivations. Holds *how to build it*.
//! * [`serve`] — the `nix-store --serve` protocol that Nix already uses to talk
//!   to remote builders, so `lmm` peers are usable by unmodified Nix clients.
//! * [`store_path`] — validated `/nix/store/<hash>-<name>` paths.
//! * [`wire`] — the padded-integer/string primitives all of the above share.
//!
//! The division of labour matters, and is easy to get wrong: a NAR contains
//! neither the build recipe nor the dependencies. The recipe is a separate
//! `.drv` store path, and the dependency edges live in path metadata
//! ([`serve::PathInfo`]). Shipping a build to another machine therefore means
//! sending a derivation *plus* the NARs of its input closure — which is exactly
//! what [`serve::ServeClient`] orchestrates.

pub mod drv;
pub mod nar;
pub mod serve;
pub mod store;
pub mod store_path;
pub mod wire;

pub use drv::Derivation;
pub use nar::Node;
pub use store_path::StorePath;

use std::path::PathBuf;

/// Errors produced anywhere in this crate.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),

    #[error("expected token {expected:?}, got {got:?}")]
    UnexpectedToken { expected: String, got: String },

    #[error("string is not valid UTF-8")]
    NotUtf8,

    #[error("path is not valid UTF-8: {0}")]
    NotUtf8Path(PathBuf),

    #[error("field length {len} exceeds maximum {max}")]
    FieldTooLarge { len: u64, max: u64 },

    #[error("string padding contained non-zero bytes")]
    NonZeroPadding,

    #[error("bad NAR magic: expected \"nix-archive-1\", got {0:?}")]
    BadNarMagic(String),

    #[error("unknown NAR node type: {0:?}")]
    UnknownNodeType(String),

    #[error("directory entries out of order: {current:?} follows {previous:?}")]
    UnsortedDirectory { previous: String, current: String },

    #[error("unsafe NAR entry name: {0:?}")]
    UnsafeEntryName(String),

    #[error("file type cannot be represented in a NAR: {0}")]
    UnrepresentableFileType(PathBuf),

    #[error("not a store path: {0:?}")]
    NotAStorePath(String),

    #[error("malformed derivation: {0}")]
    DrvParse(String),

    #[error("local store error: {0}")]
    Store(String),

    #[error("protocol handshake failed: {0}")]
    Handshake(String),

    #[error("remote build failed ({status:?}): {message}")]
    RemoteBuild {
        status: serve::BuildStatus,
        message: String,
    },
}
