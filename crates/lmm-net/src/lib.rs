//! Peer-to-peer transport and shared market state for `lmm`.
//!
//! * [`identity`] — the node's ed25519 keypair, which is its name, address and
//!   authentication all at once.
//! * [`market`] — a CRDT replica of who offers what, so discovery needs no
//!   registry and no consensus round.
//! * [`transport`] — iroh QUIC, and the bridge that hands accepted sessions to
//!   the real `nix-store --serve`.

pub mod discovery;
pub mod dispatch;
pub mod identity;
pub mod market;
pub mod transport;

pub use market::{Advertisement, Market, MarketSummary};

/// A peer's identity on the network. Re-exported so downstream crates need
/// not depend on iroh directly.
pub use iroh::EndpointId;
pub use transport::{AccessPolicy, BUILD_ALPN, BuildProtocol, MARKET_ALPN, Node};

/// Errors from the networking layer.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),

    #[error("identity error: {0}")]
    Identity(String),

    #[error("transport error: {0}")]
    Transport(String),

    #[error("crdt error: {0}")]
    Crdt(String),

    #[error("serialisation error: {0}")]
    Serde(#[from] serde_json::Error),

    #[error("cannot spawn {bin:?}: {source}")]
    NixStoreSpawn {
        bin: String,
        #[source]
        source: std::io::Error,
    },

    /// A node may only publish advertisements under its own identity.
    #[error("refusing to publish advertisement for {attempted}: this node is {own}")]
    ForeignAdvertisement { own: String, attempted: String },

    #[error("remote build failed ({status:?}): {message}")]
    RemoteBuildFailed {
        status: lmm_nix::serve::BuildStatus,
        message: String,
    },

    #[error("could not import {path} into the local store: {message}")]
    Import { path: String, message: String },

    #[error("nix error: {0}")]
    Nix(#[from] lmm_nix::Error),
}
