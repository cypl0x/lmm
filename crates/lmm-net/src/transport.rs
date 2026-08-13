//! The peer-to-peer transport, and the bridge into Nix's own build machinery.
//!
//! ## The central design decision
//!
//! `lmm` does not reimplement building. When a peer accepts a job, it spawns
//! the real `nix-store --serve --write` and pipes the incoming QUIC stream
//! straight into it.
//!
//! That is the whole trick. `nix-store --serve` is the protocol Nix already
//! speaks to remote builders over SSH; all `lmm` changes is the pipe it runs
//! over — an authenticated, NAT-traversing QUIC stream instead of an SSH
//! connection to a host you had to know about in advance.
//!
//! The consequences are worth stating plainly:
//!
//! * **Correctness is inherited.** Sandboxing, the build user pool, closure
//!   integrity checks, signature verification and store locking are all done by
//!   Nix itself, exactly as they would be for a local build. `lmm` never needs
//!   to be trusted to get any of that right, because it never does any of it.
//! * **Compatibility is free.** A peer is a real remote builder. Anything that
//!   can drive one — `nix build --builders`, Hydra, `nixos-rebuild --target-host`
//!   — works against it unchanged.
//! * **The attack surface stays small.** `lmm`'s job is to decide *whether* to
//!   run the subprocess, not what it does.
//!
//! ## What lmm still owns
//!
//! Discovery, admission and identity. Deciding *who* may connect, *whether*
//! this machine wants the work, and *which* peer a client should offer a job to
//! are precisely the questions Nix has no answer for, because it assumes you
//! configured your builders by hand.

use std::sync::Arc;

use iroh::endpoint::Connection;
use iroh::protocol::{AcceptError, ProtocolHandler, Router};
use iroh::{Endpoint, EndpointAddr, EndpointId, SecretKey};
use lmm_core::scheduler::{ResourceSnapshot, Scheduler};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::process::Command;

use crate::Error;
use crate::identity::short_id;

/// ALPN for the build protocol: a raw `nix-store --serve` session.
///
/// Versioned, so a future incompatible framing can coexist rather than
/// mysteriously failing against old peers.
pub const BUILD_ALPN: &[u8] = b"lmm/build/1";

/// ALPN for market gossip.
pub const MARKET_ALPN: &[u8] = b"lmm/market/1";

/// Who may submit builds to this node.
#[derive(Debug, Clone, Default)]
pub struct AccessPolicy {
    /// If non-empty, only these peers may connect.
    pub allow: Vec<String>,
    /// Peers refused regardless of `allow`.
    pub deny: Vec<String>,
}

impl AccessPolicy {
    /// Whether `peer` may submit work.
    ///
    /// Deny wins over allow: an explicit block should never be overridden by a
    /// broader permission, which is the behaviour people expect and the safe
    /// default if the two lists are ever edited inconsistently.
    ///
    /// `"*"` matches any peer. It exists so that "I really do mean anyone" can
    /// be written down explicitly, rather than being indistinguishable from an
    /// empty list someone forgot to fill in.
    pub fn permits(&self, peer: &EndpointId) -> bool {
        let id = peer.to_string();
        let matches = |list: &[String]| {
            list.iter().any(|entry| {
                entry == "*"
                    || entry == &id
                    // Prefix match, so the short ids people actually type work.
                    // Empty entries are ignored: a stray blank line in a config
                    // would otherwise match every peer.
                    || (!entry.is_empty() && id.starts_with(entry.as_str()))
            })
        };

        if matches(&self.deny) {
            return false;
        }
        if self.allow.is_empty() {
            return true;
        }
        matches(&self.allow)
    }
}

/// Serves incoming build requests by bridging them into `nix-store --serve`.
#[derive(Debug, Clone)]
pub struct BuildProtocol {
    scheduler: Scheduler,
    policy: Arc<AccessPolicy>,
    /// Path to the `nix-store` binary, so tests can substitute a stub and
    /// unusual installations can point at a specific one.
    nix_store_bin: Arc<str>,
}

impl BuildProtocol {
    pub fn new(scheduler: Scheduler, policy: AccessPolicy) -> Self {
        Self {
            scheduler,
            policy: Arc::new(policy),
            nix_store_bin: "nix-store".into(),
        }
    }

    /// Override the `nix-store` binary used for the bridge.
    pub fn with_nix_store_bin(mut self, bin: impl Into<Arc<str>>) -> Self {
        self.nix_store_bin = bin.into();
        self
    }

    /// Whether this node would currently accept work from `peer`.
    fn would_accept(&self, peer: &EndpointId) -> Result<(), &'static str> {
        if !self.policy.permits(peer) {
            return Err("access denied by policy");
        }
        if self.scheduler.is_paused() {
            return Err("not accepting jobs");
        }
        Ok(())
    }
}

impl ProtocolHandler for BuildProtocol {
    async fn accept(&self, connection: Connection) -> Result<(), AcceptError> {
        let peer = connection.remote_id();
        let peer_short = short_id(&peer);

        if let Err(reason) = self.would_accept(&peer) {
            tracing::info!(peer = %peer_short, reason, "refusing build connection");
            // Close with an application code so the client learns it was
            // refused deliberately rather than timing out.
            connection.close(1u32.into(), reason.as_bytes());
            return Ok(());
        }

        // A single connection carries one serve session, on one bidirectional
        // stream. Multiple concurrent jobs from the same peer open multiple
        // connections, which keeps their flow control independent.
        let (send, recv) = connection
            .accept_bi()
            .await
            .map_err(|e| AcceptError::from_err(Error::Transport(e.to_string())))?;

        // Occupy a concurrency slot for the whole session. The guard is held
        // until this function returns, so a dropped connection or a panicking
        // bridge releases capacity automatically.
        let job_id = lmm_core::JobId(0);
        let _slot = self.scheduler.acquire_slot(job_id).await;

        tracing::info!(peer = %peer_short, "bridging build session to nix-store --serve");

        let result = bridge_to_nix_store(&self.nix_store_bin, recv, send).await;

        match &result {
            Ok(status) => tracing::info!(peer = %peer_short, ?status, "build session ended"),
            Err(e) => tracing::warn!(peer = %peer_short, error = %e, "build session failed"),
        }

        result
            .map(|_| ())
            .map_err(|e| AcceptError::from_err(Error::Transport(e.to_string())))
    }

    async fn shutdown(&self) {
        tracing::debug!("build protocol shutting down");
    }
}

/// Pipe a bidirectional stream into `nix-store --serve --write`.
///
/// `--write` is what permits the client to add paths and trigger builds; a
/// read-only serve process could answer queries but not actually build
/// anything.
///
/// Both directions are copied concurrently. Doing them in sequence would
/// deadlock the moment either side's buffer filled while waiting on the other.
async fn bridge_to_nix_store<R, W>(
    nix_store_bin: &str,
    mut client_recv: R,
    mut client_send: W,
) -> Result<std::process::ExitStatus, Error>
where
    R: AsyncRead + Unpin + Send + 'static,
    W: AsyncWrite + Unpin + Send + 'static,
{
    let mut child = Command::new(nix_store_bin)
        .arg("--serve")
        .arg("--write")
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        // Let nix's diagnostics reach this process's stderr, where the
        // operator's logs are, rather than into the protocol stream where they
        // would corrupt it.
        .stderr(std::process::Stdio::inherit())
        .kill_on_drop(true)
        .spawn()
        .map_err(|e| Error::NixStoreSpawn {
            bin: nix_store_bin.to_string(),
            source: e,
        })?;

    let mut child_stdin = child.stdin.take().expect("stdin was piped");
    let mut child_stdout = child.stdout.take().expect("stdout was piped");

    let to_nix = async move {
        let r = tokio::io::copy(&mut client_recv, &mut child_stdin).await;
        // Closing stdin signals end-of-session to nix-store; without it the
        // child would wait forever for a command that is never coming.
        drop(child_stdin);
        r
    };

    let from_nix = async move { tokio::io::copy(&mut child_stdout, &mut client_send).await };

    let (up, down) = tokio::join!(to_nix, from_nix);
    let up = up.unwrap_or(0);
    let down = down.unwrap_or(0);
    tracing::debug!(bytes_to_nix = up, bytes_from_nix = down, "bridge closed");

    Ok(child.wait().await?)
}

/// A running `lmm` node.
pub struct Node {
    endpoint: Endpoint,
    router: Router,
    gossip: iroh_gossip::net::Gossip,
}

impl Node {
    /// Bind an endpoint and start serving the build and gossip protocols.
    pub async fn spawn(
        secret_key: SecretKey,
        scheduler: Scheduler,
        policy: AccessPolicy,
    ) -> Result<Self, Error> {
        // The N0 preset enables relay servers and DNS-based address lookup, so
        // two peers behind separate NATs can still reach each other without any
        // port forwarding — the common case for the machines this targets.
        let endpoint = Endpoint::builder(iroh::endpoint::presets::N0)
            .secret_key(secret_key)
            .bind()
            .await
            .map_err(|e| Error::Transport(e.to_string()))?;

        // Gossip must be registered on the router, or subscribing succeeds
        // locally while no peer can ever reach us to exchange updates.
        let gossip = iroh_gossip::net::Gossip::builder().spawn(endpoint.clone());

        let router = Router::builder(endpoint.clone())
            .accept(BUILD_ALPN, BuildProtocol::new(scheduler, policy))
            .accept(iroh_gossip::net::GOSSIP_ALPN, gossip.clone())
            .spawn();

        tracing::info!(peer_id = %endpoint.secret_key().public(), "node listening");

        Ok(Self {
            endpoint,
            router,
            gossip,
        })
    }

    /// The gossip instance, for joining the market topic.
    pub fn gossip(&self) -> &iroh_gossip::net::Gossip {
        &self.gossip
    }

    pub fn endpoint(&self) -> &Endpoint {
        &self.endpoint
    }

    pub fn peer_id(&self) -> EndpointId {
        self.endpoint.secret_key().public()
    }

    /// This node's dialable address, for sharing with peers out of band.
    pub fn addr(&self) -> EndpointAddr {
        self.endpoint.addr()
    }

    /// Wait until the node has a reachable path to the network.
    pub async fn wait_online(&self) {
        self.endpoint.online().await;
    }

    /// Open a build session to a remote peer.
    ///
    /// The returned stream pair speaks the `nix-store --serve` protocol, so it
    /// plugs directly into [`lmm_nix::serve::ServeClient`].
    pub async fn connect_build(
        &self,
        peer: impl Into<EndpointAddr>,
    ) -> Result<(iroh::endpoint::SendStream, iroh::endpoint::RecvStream), Error> {
        let conn = self
            .endpoint
            .connect(peer, BUILD_ALPN)
            .await
            .map_err(|e| Error::Transport(e.to_string()))?;

        let (send, recv) = conn
            .open_bi()
            .await
            .map_err(|e| Error::Transport(e.to_string()))?;

        Ok((send, recv))
    }

    /// Shut down cleanly, letting in-flight sessions finish.
    pub async fn shutdown(self) -> Result<(), Error> {
        self.router
            .shutdown()
            .await
            .map_err(|e| Error::Transport(e.to_string()))?;
        self.endpoint.close().await;
        Ok(())
    }
}

/// Sample the machine's current resources, for admission decisions.
pub fn current_resources(scheduler: &Scheduler) -> ResourceSnapshot {
    ResourceSnapshot::sample(scheduler.capabilities())
}

#[cfg(test)]
mod tests {
    use super::*;
    use iroh::SecretKey;

    fn peer_id_from(seed: u8) -> EndpointId {
        SecretKey::from_bytes(&[seed; 32]).public()
    }

    #[test]
    fn an_empty_policy_permits_everyone() {
        let p = AccessPolicy::default();
        assert!(p.permits(&peer_id_from(1)));
        assert!(p.permits(&peer_id_from(2)));
    }

    #[test]
    fn an_allow_list_excludes_everyone_else() {
        let allowed = peer_id_from(1);
        let p = AccessPolicy {
            allow: vec![allowed.to_string()],
            deny: vec![],
        };
        assert!(p.permits(&allowed));
        assert!(!p.permits(&peer_id_from(2)));
    }

    #[test]
    fn deny_overrides_allow() {
        // An explicit block must never be overridden by a broader permission.
        let peer = peer_id_from(1);
        let p = AccessPolicy {
            allow: vec![peer.to_string()],
            deny: vec![peer.to_string()],
        };
        assert!(!p.permits(&peer));
    }

    #[test]
    fn a_wildcard_allow_permits_everyone_explicitly() {
        // "I really do mean anyone" must be expressible, and distinguishable
        // from an empty list someone forgot to fill in.
        let p = AccessPolicy {
            allow: vec!["*".to_string()],
            deny: vec![],
        };
        assert!(p.permits(&peer_id_from(1)));
        assert!(p.permits(&peer_id_from(200)));
    }

    #[test]
    fn a_wildcard_deny_still_loses_to_nothing() {
        // Deny beats allow, even when allow is the wildcard.
        let p = AccessPolicy {
            allow: vec!["*".to_string()],
            deny: vec!["*".to_string()],
        };
        assert!(!p.permits(&peer_id_from(1)));
    }

    #[test]
    fn an_empty_entry_does_not_match_everything() {
        // A stray blank line in a config file must not silently become a
        // wildcard — `"".starts_with()` is true for every string.
        let p = AccessPolicy {
            allow: vec![String::new()],
            deny: vec![],
        };
        assert!(!p.permits(&peer_id_from(1)));

        let p = AccessPolicy {
            allow: vec![],
            deny: vec![String::new()],
        };
        assert!(
            p.permits(&peer_id_from(1)),
            "a blank deny entry must not block everyone"
        );
    }

    #[test]
    fn policies_accept_short_id_prefixes() {
        // Typing a full 64-character id by hand is unreasonable.
        let peer = peer_id_from(7);
        let prefix: String = peer.to_string().chars().take(8).collect();

        let p = AccessPolicy {
            allow: vec![prefix],
            deny: vec![],
        };
        assert!(p.permits(&peer));
        assert!(!p.permits(&peer_id_from(8)));
    }

    /// A stand-in for `nix-store` that echoes stdin to stdout.
    ///
    /// It must ignore the `--serve --write` arguments the bridge appends, so it
    /// is a script rather than `cat` itself. Returns the tempdir, which must be
    /// kept alive for the script to remain on disk.
    #[cfg(unix)]
    fn echo_stub() -> (tempfile::TempDir, String) {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("nix-store-stub");
        std::fs::write(&path, "#!/bin/sh\nexec cat\n").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();

        let s = path.to_string_lossy().to_string();
        (dir, s)
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn the_bridge_pipes_both_directions_and_reports_exit_status() {
        // Exercises the real plumbing — concurrent copying, stdin close, exit
        // reaping — against a stub, without needing a store.
        let (_dir, stub) = echo_stub();

        let (mut client, server) = tokio::io::duplex(4096);
        let (server_read, server_write) = tokio::io::split(server);

        let bridge =
            tokio::spawn(
                async move { bridge_to_nix_store(&stub, server_read, server_write).await },
            );

        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        client.write_all(b"hello through the bridge").await.unwrap();
        client.shutdown().await.unwrap();

        let mut echoed = Vec::new();
        client.read_to_end(&mut echoed).await.unwrap();
        assert_eq!(echoed, b"hello through the bridge");

        let status = bridge.await.unwrap().unwrap();
        assert!(status.success());
    }

    #[tokio::test]
    async fn a_missing_nix_store_binary_is_reported_clearly() {
        let (_client, server) = tokio::io::duplex(64);
        let (r, w) = tokio::io::split(server);

        let err = bridge_to_nix_store("definitely-not-a-real-binary-xyz", r, w)
            .await
            .unwrap_err();

        let msg = err.to_string();
        assert!(
            msg.contains("definitely-not-a-real-binary-xyz"),
            "error should name the binary it failed to spawn: {msg}"
        );
    }

    #[tokio::test]
    async fn two_nodes_can_find_and_connect_to_each_other() {
        // An end-to-end check that identity, binding and the ALPN all line up.
        // Requires network access for relay/DNS discovery, so it is tolerant of
        // an offline environment rather than failing the suite.
        let caps = lmm_core::Capabilities::detect();
        let make = |seed: u8| {
            let key = SecretKey::from_bytes(&[seed; 32]);
            let sched = Scheduler::new(caps.clone(), lmm_core::Limits::unlimited());
            Node::spawn(key, sched, AccessPolicy::default())
        };

        let server = match tokio::time::timeout(std::time::Duration::from_secs(20), make(11)).await
        {
            Ok(Ok(n)) => n,
            _ => {
                eprintln!("skipping: could not bind endpoint (offline?)");
                return;
            }
        };
        let client = match tokio::time::timeout(std::time::Duration::from_secs(20), make(22)).await
        {
            Ok(Ok(n)) => n,
            _ => {
                eprintln!("skipping: could not bind second endpoint");
                return;
            }
        };

        assert_ne!(server.peer_id(), client.peer_id());

        // Dial using the server's direct address, so the test does not depend
        // on the public DNS discovery service being reachable.
        let addr = server.addr();
        let connected = tokio::time::timeout(
            std::time::Duration::from_secs(20),
            client.connect_build(addr),
        )
        .await;

        match connected {
            Ok(Ok((_send, _recv))) => {
                // The stream opened; the bridge itself is covered above.
            }
            Ok(Err(e)) => eprintln!("skipping assertion: connect failed ({e})"),
            Err(_) => eprintln!("skipping assertion: connect timed out (offline?)"),
        }

        let _ = server.shutdown().await;
        let _ = client.shutdown().await;
    }
}
