//! The `nix-store --serve` protocol.
//!
//! This is the protocol Nix already speaks to a remote builder. When you write
//!
//! ```text
//! nix build --builders 'ssh://buildbox x86_64-linux'
//! ```
//!
//! Nix opens an SSH connection, runs `nix-store --serve --write` on the far
//! side, and drives it with the messages below.
//!
//! Implementing it is what lets `lmm` *extend* Nix rather than replace it:
//!
//! * as a **server**, an `lmm serve` peer looks like an ordinary remote builder,
//!   so any Nix client can offload to it;
//! * as a **client**, `lmm` can drive any existing builder — including plain
//!   SSH machines that have never heard of `lmm`.
//!
//! The transport underneath is deliberately left abstract: everything here is
//! generic over [`AsyncRead`] + [`AsyncWrite`], so the same code runs over an
//! SSH pipe, a Unix socket, or an iroh QUIC stream.

use std::collections::BTreeMap;

use tokio::io::{AsyncRead, AsyncWrite, AsyncWriteExt};

use crate::drv::Derivation;
use crate::store_path::StorePath;
use crate::wire::{self, MAX_FIELD_LEN};
use crate::Error;

/// Sent by the client to open a serve connection.
pub const SERVE_MAGIC_1: u64 = 0x390c_9deb;
/// Sent by the server in reply.
pub const SERVE_MAGIC_2: u64 = 0x5452_eecb;

/// Protocol version we implement: major 2, minor 7.
pub const PROTOCOL_VERSION: u64 = (2 << 8) | 7;

/// Cap on collection sizes read off the wire.
const MAX_ITEMS: u64 = 1_000_000;

/// Extract the major version from a protocol word.
pub const fn version_major(v: u64) -> u64 {
    (v >> 8) & 0xff
}

/// Extract the minor version from a protocol word.
pub const fn version_minor(v: u64) -> u64 {
    v & 0xff
}

/// Commands a serve client can issue.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u64)]
pub enum Command {
    QueryValidPaths = 1,
    QueryPathInfos = 2,
    DumpStorePath = 3,
    ImportPaths = 4,
    ExportPaths = 5,
    BuildPaths = 6,
    QueryClosure = 7,
    BuildDerivation = 8,
    AddToStoreNar = 9,
}

impl Command {
    pub fn from_u64(v: u64) -> Option<Self> {
        Some(match v {
            1 => Command::QueryValidPaths,
            2 => Command::QueryPathInfos,
            3 => Command::DumpStorePath,
            4 => Command::ImportPaths,
            5 => Command::ExportPaths,
            6 => Command::BuildPaths,
            7 => Command::QueryClosure,
            8 => Command::BuildDerivation,
            9 => Command::AddToStoreNar,
            _ => return None,
        })
    }
}

/// Outcome of a remote build. Mirrors Nix's `BuildResult::Status`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[repr(u64)]
pub enum BuildStatus {
    Built = 0,
    Substituted = 1,
    AlreadyValid = 2,
    PermanentFailure = 3,
    InputRejected = 4,
    OutputRejected = 5,
    TransientFailure = 6,
    CachedFailure = 7,
    TimedOut = 8,
    MiscFailure = 9,
    DependencyFailed = 10,
    LogLimitExceeded = 11,
    NotDeterministic = 12,
    ResolvesToAlreadyValid = 13,
    NoSubstituters = 14,
}

impl BuildStatus {
    pub fn from_u64(v: u64) -> Self {
        match v {
            0 => Self::Built,
            1 => Self::Substituted,
            2 => Self::AlreadyValid,
            3 => Self::PermanentFailure,
            4 => Self::InputRejected,
            5 => Self::OutputRejected,
            6 => Self::TransientFailure,
            7 => Self::CachedFailure,
            8 => Self::TimedOut,
            9 => Self::MiscFailure,
            10 => Self::DependencyFailed,
            11 => Self::LogLimitExceeded,
            12 => Self::NotDeterministic,
            13 => Self::ResolvesToAlreadyValid,
            14 => Self::NoSubstituters,
            // Unknown codes from a newer peer are treated as a generic
            // failure rather than being misread as success.
            _ => Self::MiscFailure,
        }
    }

    /// Whether the build produced usable outputs.
    pub fn is_success(self) -> bool {
        matches!(
            self,
            Self::Built | Self::Substituted | Self::AlreadyValid | Self::ResolvesToAlreadyValid
        )
    }

    /// Whether retrying elsewhere could plausibly succeed.
    ///
    /// `lmm` uses this to decide between rescheduling onto another peer and
    /// surfacing the failure to the user.
    pub fn is_transient(self) -> bool {
        matches!(
            self,
            Self::TransientFailure | Self::TimedOut | Self::MiscFailure | Self::NoSubstituters
        )
    }
}

/// Result of a remote build.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct BuildResult {
    pub status: BuildStatus,
    pub error_msg: String,
    pub times_built: u64,
    pub is_non_deterministic: bool,
    /// Unix timestamps; zero when the peer's protocol predates them.
    pub start_time: u64,
    pub stop_time: u64,
    /// Realisations, for content-addressed derivations.
    pub built_outputs: BTreeMap<String, String>,
}

impl BuildResult {
    pub fn failure(status: BuildStatus, msg: impl Into<String>) -> Self {
        Self {
            status,
            error_msg: msg.into(),
            times_built: 0,
            is_non_deterministic: false,
            start_time: 0,
            stop_time: 0,
            built_outputs: BTreeMap::new(),
        }
    }

    /// Wall-clock duration of the build, when the peer reported timestamps.
    pub fn duration_secs(&self) -> Option<u64> {
        (self.stop_time >= self.start_time && self.start_time > 0)
            .then(|| self.stop_time - self.start_time)
    }
}

/// Metadata about a store path — the dependency edges and provenance that a
/// NAR itself does not carry.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct PathInfo {
    pub path: StorePath,
    /// The `.drv` that produced this path, if known.
    pub deriver: Option<StorePath>,
    /// `sha256:<base32>` over the NAR serialisation.
    pub nar_hash: String,
    /// Runtime dependencies, discovered by scanning outputs for store paths.
    pub references: Vec<StorePath>,
    pub nar_size: u64,
    pub sigs: Vec<String>,
    /// Content-address descriptor, for CA derivations.
    pub ca: Option<String>,
}

// -----------------------------------------------------------------------------
// Handshake
// -----------------------------------------------------------------------------

/// Perform the client side of the handshake; returns the negotiated version.
pub async fn handshake_client<S>(stream: &mut S) -> Result<u64, Error>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    wire::write_u64(stream, SERVE_MAGIC_1).await?;
    stream.flush().await?;

    let magic = wire::read_u64(stream).await?;
    if magic != SERVE_MAGIC_2 {
        return Err(Error::Handshake(format!(
            "bad server magic: expected {SERVE_MAGIC_2:#x}, got {magic:#x}"
        )));
    }

    let their_version = wire::read_u64(stream).await?;
    if version_major(their_version) != version_major(PROTOCOL_VERSION) {
        return Err(Error::Handshake(format!(
            "incompatible protocol major version: peer speaks {}.{}, we speak {}.{}",
            version_major(their_version),
            version_minor(their_version),
            version_major(PROTOCOL_VERSION),
            version_minor(PROTOCOL_VERSION),
        )));
    }

    wire::write_u64(stream, PROTOCOL_VERSION).await?;
    stream.flush().await?;

    // Both sides operate at the lower of the two minor versions.
    Ok(their_version.min(PROTOCOL_VERSION))
}

/// Perform the server side of the handshake; returns the negotiated version.
pub async fn handshake_server<S>(stream: &mut S) -> Result<u64, Error>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let magic = wire::read_u64(stream).await?;
    if magic != SERVE_MAGIC_1 {
        return Err(Error::Handshake(format!(
            "bad client magic: expected {SERVE_MAGIC_1:#x}, got {magic:#x}"
        )));
    }

    wire::write_u64(stream, SERVE_MAGIC_2).await?;
    wire::write_u64(stream, PROTOCOL_VERSION).await?;
    stream.flush().await?;

    let their_version = wire::read_u64(stream).await?;
    if version_major(their_version) != version_major(PROTOCOL_VERSION) {
        return Err(Error::Handshake(format!(
            "incompatible protocol major version: peer speaks {}.{}, we speak {}.{}",
            version_major(their_version),
            version_minor(their_version),
            version_major(PROTOCOL_VERSION),
            version_minor(PROTOCOL_VERSION),
        )));
    }

    Ok(their_version.min(PROTOCOL_VERSION))
}

// -----------------------------------------------------------------------------
// Derivation encoding
//
// The serve protocol does not send ATerm. It sends a "basic derivation":
// the same recipe minus `inputDrvs`, because a remote builder is handed a
// derivation whose inputs have all already been realised and copied over.
// -----------------------------------------------------------------------------

/// Write a derivation in the protocol's basic-derivation encoding.
pub async fn write_basic_derivation<W: AsyncWrite + Unpin>(
    w: &mut W,
    drv: &Derivation,
) -> Result<(), Error> {
    wire::write_u64(w, drv.outputs.len() as u64).await?;
    for o in &drv.outputs {
        wire::write_str(w, &o.name).await?;
        wire::write_str(w, o.path.as_ref().map(|p| p.as_str()).unwrap_or("")).await?;
        wire::write_str(w, o.hash_algo.as_deref().unwrap_or("")).await?;
        wire::write_str(w, o.hash.as_deref().unwrap_or("")).await?;
    }

    wire::write_u64(w, drv.input_srcs.len() as u64).await?;
    for s in &drv.input_srcs {
        wire::write_str(w, s.as_str()).await?;
    }

    wire::write_str(w, &drv.platform).await?;
    wire::write_str(w, &drv.builder).await?;

    wire::write_u64(w, drv.args.len() as u64).await?;
    for a in &drv.args {
        wire::write_str(w, a).await?;
    }

    wire::write_u64(w, drv.env.len() as u64).await?;
    for (k, v) in &drv.env {
        wire::write_str(w, k).await?;
        wire::write_str(w, v).await?;
    }
    Ok(())
}

/// Read a basic derivation off the wire.
pub async fn read_basic_derivation<R: AsyncRead + Unpin>(r: &mut R) -> Result<Derivation, Error> {
    let n_out = read_count(r).await?;
    let mut outputs = Vec::with_capacity(n_out as usize);
    for _ in 0..n_out {
        let name = wire::read_string(r, MAX_FIELD_LEN).await?;
        let path_raw = wire::read_string(r, MAX_FIELD_LEN).await?;
        let hash_algo = wire::read_string(r, MAX_FIELD_LEN).await?;
        let hash = wire::read_string(r, MAX_FIELD_LEN).await?;
        outputs.push(crate::drv::Output {
            name,
            path: if path_raw.is_empty() {
                None
            } else {
                Some(StorePath::new(path_raw)?)
            },
            hash_algo: (!hash_algo.is_empty()).then_some(hash_algo),
            hash: (!hash.is_empty()).then_some(hash),
        });
    }

    let n_src = read_count(r).await?;
    let mut input_srcs = Vec::with_capacity(n_src as usize);
    for _ in 0..n_src {
        input_srcs.push(StorePath::new(
            wire::read_string(r, MAX_FIELD_LEN).await?,
        )?);
    }

    let platform = wire::read_string(r, MAX_FIELD_LEN).await?;
    let builder = wire::read_string(r, MAX_FIELD_LEN).await?;

    let n_args = read_count(r).await?;
    let mut args = Vec::with_capacity(n_args as usize);
    for _ in 0..n_args {
        args.push(wire::read_string(r, MAX_FIELD_LEN).await?);
    }

    let n_env = read_count(r).await?;
    let mut env = BTreeMap::new();
    for _ in 0..n_env {
        let k = wire::read_string(r, MAX_FIELD_LEN).await?;
        let v = wire::read_string(r, MAX_FIELD_LEN).await?;
        env.insert(k, v);
    }

    Ok(Derivation {
        outputs,
        // A basic derivation carries no inputDrvs by construction.
        input_drvs: BTreeMap::new(),
        input_srcs,
        platform,
        builder,
        args,
        env,
    })
}

async fn read_count<R: AsyncRead + Unpin>(r: &mut R) -> Result<u64, Error> {
    let n = wire::read_u64(r).await?;
    if n > MAX_ITEMS {
        return Err(Error::FieldTooLarge {
            len: n,
            max: MAX_ITEMS,
        });
    }
    Ok(n)
}

// -----------------------------------------------------------------------------
// Client
// -----------------------------------------------------------------------------

/// A client for the serve protocol.
///
/// Drives any peer that speaks `nix-store --serve`, whether that is a real
/// `nix-store` behind SSH or another `lmm` node behind a QUIC stream.
pub struct ServeClient<S> {
    stream: S,
    version: u64,
}

impl<S> ServeClient<S>
where
    S: AsyncRead + AsyncWrite + Unpin + Send,
{
    /// Open a connection, performing the handshake.
    pub async fn connect(mut stream: S) -> Result<Self, Error> {
        let version = handshake_client(&mut stream).await?;
        Ok(Self { stream, version })
    }

    /// The negotiated protocol version.
    pub fn version(&self) -> u64 {
        self.version
    }

    /// Recover the underlying stream.
    pub fn into_inner(self) -> S {
        self.stream
    }

    async fn send_command(&mut self, cmd: Command) -> Result<(), Error> {
        wire::write_u64(&mut self.stream, cmd as u64).await
    }

    /// Ask which of `paths` the peer already has.
    ///
    /// This is the first thing to do before shipping a closure: it is how `lmm`
    /// avoids sending NARs the builder already holds.
    pub async fn query_valid_paths(
        &mut self,
        lock: bool,
        substitute: bool,
        paths: &[StorePath],
    ) -> Result<Vec<StorePath>, Error> {
        self.send_command(Command::QueryValidPaths).await?;
        wire::write_bool(&mut self.stream, lock).await?;

        // `substitute` tells the builder it may fetch missing paths from its
        // own binary caches instead of making us upload them — a large win when
        // the peer is near a cache and we are not.
        if version_minor(self.version) >= 3 {
            wire::write_bool(&mut self.stream, substitute).await?;
        }

        wire::write_u64(&mut self.stream, paths.len() as u64).await?;
        for p in paths {
            wire::write_str(&mut self.stream, p.as_str()).await?;
        }
        self.stream.flush().await?;

        let n = read_count(&mut self.stream).await?;
        let mut out = Vec::with_capacity(n as usize);
        for _ in 0..n {
            out.push(StorePath::new(
                wire::read_string(&mut self.stream, MAX_FIELD_LEN).await?,
            )?);
        }
        Ok(out)
    }

    /// Fetch metadata (references, NAR hash, size, signatures) for paths.
    pub async fn query_path_infos(
        &mut self,
        paths: &[StorePath],
    ) -> Result<Vec<PathInfo>, Error> {
        self.send_command(Command::QueryPathInfos).await?;
        wire::write_u64(&mut self.stream, paths.len() as u64).await?;
        for p in paths {
            wire::write_str(&mut self.stream, p.as_str()).await?;
        }
        self.stream.flush().await?;

        let mut infos = Vec::new();
        loop {
            // The peer streams infos until it sends an empty path as a
            // terminator, rather than a leading count.
            let path = wire::read_string(&mut self.stream, MAX_FIELD_LEN).await?;
            if path.is_empty() {
                break;
            }
            let path = StorePath::new(path)?;

            let deriver = wire::read_string(&mut self.stream, MAX_FIELD_LEN).await?;
            let references = self.read_path_list().await?;
            // `downloadSize` is always zero from a serve peer; read and drop.
            let _download_size = wire::read_u64(&mut self.stream).await?;
            let nar_size = wire::read_u64(&mut self.stream).await?;

            let (nar_hash, sigs, ca) = if version_minor(self.version) >= 4 {
                let hash = wire::read_string(&mut self.stream, MAX_FIELD_LEN).await?;
                let sigs = wire::read_string_list(&mut self.stream, MAX_ITEMS).await?;
                let ca = wire::read_string(&mut self.stream, MAX_FIELD_LEN).await?;
                (hash, sigs, (!ca.is_empty()).then_some(ca))
            } else {
                (String::new(), Vec::new(), None)
            };

            infos.push(PathInfo {
                path,
                deriver: (!deriver.is_empty())
                    .then(|| StorePath::new(deriver))
                    .transpose()?,
                nar_hash,
                references,
                nar_size,
                sigs,
                ca,
            });
        }
        Ok(infos)
    }

    /// Compute the closure of `paths` on the peer.
    pub async fn query_closure(
        &mut self,
        include_outputs: bool,
        paths: &[StorePath],
    ) -> Result<Vec<StorePath>, Error> {
        self.send_command(Command::QueryClosure).await?;
        wire::write_bool(&mut self.stream, include_outputs).await?;
        wire::write_u64(&mut self.stream, paths.len() as u64).await?;
        for p in paths {
            wire::write_str(&mut self.stream, p.as_str()).await?;
        }
        self.stream.flush().await?;
        self.read_path_list().await
    }

    /// Build a derivation on the peer.
    ///
    /// The derivation's entire input closure must already be present there —
    /// use [`Self::query_valid_paths`] to find the gap and ship it first.
    pub async fn build_derivation(
        &mut self,
        drv_path: &StorePath,
        drv: &Derivation,
        opts: &BuildOptions,
    ) -> Result<BuildResult, Error> {
        self.send_command(Command::BuildDerivation).await?;
        wire::write_str(&mut self.stream, drv_path.as_str()).await?;
        write_basic_derivation(&mut self.stream, drv).await?;

        wire::write_u64(&mut self.stream, opts.build_timeout_secs).await?;
        if version_minor(self.version) >= 2 {
            wire::write_u64(&mut self.stream, opts.max_log_size).await?;
        }
        if version_minor(self.version) >= 3 {
            wire::write_u64(&mut self.stream, opts.n_repeats).await?;
            wire::write_bool(&mut self.stream, opts.enforce_determinism).await?;
        }
        if version_minor(self.version) >= 7 {
            wire::write_bool(&mut self.stream, opts.keep_failed).await?;
        }
        self.stream.flush().await?;

        self.read_build_result().await
    }

    /// Realise already-present derivations on the peer.
    pub async fn build_paths(&mut self, paths: &[StorePath]) -> Result<(), Error> {
        self.send_command(Command::BuildPaths).await?;
        wire::write_u64(&mut self.stream, paths.len() as u64).await?;
        for p in paths {
            wire::write_str(&mut self.stream, p.as_str()).await?;
        }
        self.stream.flush().await?;

        let status = wire::read_u64(&mut self.stream).await?;
        if status != 0 {
            let msg = wire::read_string(&mut self.stream, MAX_FIELD_LEN).await?;
            return Err(Error::RemoteBuild {
                status: BuildStatus::from_u64(status),
                message: msg,
            });
        }
        Ok(())
    }

    /// Upload a store path to the peer, NAR and metadata together.
    ///
    /// This is how a missing input reaches a builder. The metadata is not
    /// decoration: `references` is what lets the remote store record the
    /// dependency edges a NAR does not carry, and `sigs` is what lets it decide
    /// whether to trust the path at all.
    pub async fn add_to_store_nar<R>(
        &mut self,
        info: &PathInfo,
        registration_time: u64,
        ultimate: bool,
        nar: &mut R,
        nar_size: u64,
    ) -> Result<(), Error>
    where
        R: AsyncRead + Unpin + Send,
    {
        self.send_command(Command::AddToStoreNar).await?;

        wire::write_str(&mut self.stream, info.path.as_str()).await?;
        wire::write_str(
            &mut self.stream,
            info.deriver.as_ref().map(|d| d.as_str()).unwrap_or(""),
        )
        .await?;
        wire::write_str(&mut self.stream, &info.nar_hash).await?;

        wire::write_u64(&mut self.stream, info.references.len() as u64).await?;
        for r in &info.references {
            wire::write_str(&mut self.stream, r.as_str()).await?;
        }

        wire::write_u64(&mut self.stream, registration_time).await?;
        wire::write_u64(&mut self.stream, nar_size).await?;
        wire::write_bool(&mut self.stream, ultimate).await?;
        wire::write_string_list(&mut self.stream, &info.sigs).await?;
        wire::write_str(&mut self.stream, info.ca.as_deref().unwrap_or("")).await?;

        // The NAR body follows the header directly, streamed rather than
        // buffered: store paths routinely run to hundreds of megabytes.
        tokio::io::copy(nar, &mut self.stream).await?;
        self.stream.flush().await?;

        let status = wire::read_u64(&mut self.stream).await?;
        if status != 0 {
            let msg = wire::read_string(&mut self.stream, MAX_FIELD_LEN).await?;
            return Err(Error::RemoteBuild {
                status: BuildStatus::from_u64(status),
                message: msg,
            });
        }
        Ok(())
    }

    /// Download a store path's NAR from the peer into `sink`.
    ///
    /// This is how build outputs come home. The NAR arrives as a bare stream
    /// with no length prefix, so the reader must be the NAR parser itself,
    /// which knows where the archive ends.
    pub async fn dump_store_path<W>(
        &mut self,
        path: &StorePath,
        sink: &mut W,
    ) -> Result<(), Error>
    where
        W: AsyncWrite + Unpin + Send,
    {
        self.send_command(Command::DumpStorePath).await?;
        wire::write_str(&mut self.stream, path.as_str()).await?;
        self.stream.flush().await?;

        // Parse and re-emit, so we consume exactly one archive and leave the
        // connection positioned for the next command.
        let node = crate::nar::read_nar(&mut self.stream).await?;
        crate::nar::write_nar(sink, &node).await?;
        Ok(())
    }

    async fn read_build_result(&mut self) -> Result<BuildResult, Error> {
        let status = BuildStatus::from_u64(wire::read_u64(&mut self.stream).await?);
        let error_msg = wire::read_string(&mut self.stream, MAX_FIELD_LEN).await?;

        let mut result = BuildResult {
            status,
            error_msg,
            times_built: 0,
            is_non_deterministic: false,
            start_time: 0,
            stop_time: 0,
            built_outputs: BTreeMap::new(),
        };

        if version_minor(self.version) >= 3 {
            result.times_built = wire::read_u64(&mut self.stream).await?;
            result.is_non_deterministic = wire::read_bool(&mut self.stream).await?;
            result.start_time = wire::read_u64(&mut self.stream).await?;
            result.stop_time = wire::read_u64(&mut self.stream).await?;
        }
        if version_minor(self.version) >= 6 {
            let n = read_count(&mut self.stream).await?;
            for _ in 0..n {
                let k = wire::read_string(&mut self.stream, MAX_FIELD_LEN).await?;
                let v = wire::read_string(&mut self.stream, MAX_FIELD_LEN).await?;
                result.built_outputs.insert(k, v);
            }
        }
        Ok(result)
    }

    async fn read_path_list(&mut self) -> Result<Vec<StorePath>, Error> {
        let n = read_count(&mut self.stream).await?;
        let mut out = Vec::with_capacity(n as usize);
        for _ in 0..n {
            out.push(StorePath::new(
                wire::read_string(&mut self.stream, MAX_FIELD_LEN).await?,
            )?);
        }
        Ok(out)
    }
}

/// Knobs for a remote build.
#[derive(Debug, Clone)]
pub struct BuildOptions {
    pub build_timeout_secs: u64,
    pub max_log_size: u64,
    /// Build this many extra times to check reproducibility.
    pub n_repeats: u64,
    /// Fail the build if repeated runs disagree.
    pub enforce_determinism: bool,
    /// Keep the build directory around on failure, for debugging.
    pub keep_failed: bool,
}

impl Default for BuildOptions {
    fn default() -> Self {
        Self {
            // Zero means "no limit", matching Nix's own default.
            build_timeout_secs: 0,
            max_log_size: 0,
            n_repeats: 0,
            enforce_determinism: false,
            keep_failed: false,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::duplex;

    #[test]
    fn version_word_splits_correctly() {
        assert_eq!(version_major(PROTOCOL_VERSION), 2);
        assert_eq!(version_minor(PROTOCOL_VERSION), 7);
    }

    #[test]
    fn build_status_classifies_outcomes() {
        assert!(BuildStatus::Built.is_success());
        assert!(BuildStatus::AlreadyValid.is_success());
        assert!(!BuildStatus::PermanentFailure.is_success());

        assert!(BuildStatus::TimedOut.is_transient());
        // A permanent failure means the derivation is broken, not the builder;
        // rescheduling it elsewhere would just waste another machine's time.
        assert!(!BuildStatus::PermanentFailure.is_transient());

        // An unknown code from a future Nix must not read as success.
        assert!(!BuildStatus::from_u64(9999).is_success());
    }

    #[test]
    fn command_codes_round_trip() {
        for c in [
            Command::QueryValidPaths,
            Command::BuildDerivation,
            Command::AddToStoreNar,
        ] {
            assert_eq!(Command::from_u64(c as u64), Some(c));
        }
        assert_eq!(Command::from_u64(0), None);
        assert_eq!(Command::from_u64(42), None);
    }

    #[tokio::test]
    async fn handshake_negotiates_between_both_sides() {
        let (client_io, server_io) = duplex(4096);

        let server = tokio::spawn(async move {
            let mut io = server_io;
            handshake_server(&mut io).await
        });

        let mut io = client_io;
        let client_version = handshake_client(&mut io).await.unwrap();
        let server_version = server.await.unwrap().unwrap();

        assert_eq!(client_version, PROTOCOL_VERSION);
        assert_eq!(server_version, PROTOCOL_VERSION);
    }

    #[tokio::test]
    async fn handshake_rejects_wrong_magic() {
        let (client_io, server_io) = duplex(4096);

        tokio::spawn(async move {
            let mut io = client_io;
            // Send a plausible-looking but wrong magic number.
            wire::write_u64(&mut io, 0xdead_beef).await.unwrap();
            io.flush().await.unwrap();
            // Hold the stream open so the server sees bad data, not EOF.
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        });

        let mut io = server_io;
        let err = handshake_server(&mut io).await.unwrap_err();
        assert!(matches!(err, Error::Handshake(_)), "got {err:?}");
    }

    #[tokio::test]
    async fn basic_derivation_round_trips() {
        let src = r#"Derive([("out","/nix/store/1p0y7ivvw1hf6lg1s0v2j1zshdc4y0ky-hello","","")],[],["/nix/store/hh9gs0nvsqjfhbvwnr08fpd0kzsb2jfz-builder.sh"],"x86_64-linux","/bin/sh",["-e"],[("name","hello")])"#;
        let drv = Derivation::parse(src).unwrap();

        let mut buf = Vec::new();
        write_basic_derivation(&mut buf, &drv).await.unwrap();

        let mut cur = std::io::Cursor::new(buf);
        let back = read_basic_derivation(&mut cur).await.unwrap();

        // Everything but inputDrvs survives; the basic encoding drops those by
        // design, since a remote builder receives pre-realised inputs.
        assert_eq!(back.outputs, drv.outputs);
        assert_eq!(back.input_srcs, drv.input_srcs);
        assert_eq!(back.platform, drv.platform);
        assert_eq!(back.builder, drv.builder);
        assert_eq!(back.args, drv.args);
        assert_eq!(back.env, drv.env);
        assert!(back.input_drvs.is_empty());
    }

    #[tokio::test]
    async fn oversized_collection_counts_are_rejected() {
        let mut buf = Vec::new();
        wire::write_u64(&mut buf, u64::MAX).await.unwrap();
        let mut cur = std::io::Cursor::new(buf);
        assert!(matches!(
            read_count(&mut cur).await.unwrap_err(),
            Error::FieldTooLarge { .. }
        ));
    }

    #[test]
    fn build_result_reports_duration() {
        let mut r = BuildResult::failure(BuildStatus::Built, "");
        assert_eq!(r.duration_secs(), None);
        r.start_time = 1000;
        r.stop_time = 1042;
        assert_eq!(r.duration_secs(), Some(42));
    }
}
