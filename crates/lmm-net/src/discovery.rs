//! Peer discovery by gossip.
//!
//! Peers join a topic derived from the network name and broadcast their
//! advertisement into it. Because the payload is a CRDT update rather than a
//! bare message, receivers merge instead of overwrite — so a peer that missed
//! an update, received one twice, or received two out of order still converges
//! on the same view.
//!
//! That property is what lets discovery be as unreliable as gossip actually is.
//! There is no join sequence to get wrong, no ordering to enforce, and no
//! "authoritative" replica to fall back on: a node that has been listening for
//! one second has a strictly smaller but never *inconsistent* view of the
//! network than one that has been listening for an hour.

use std::sync::Arc;
use std::time::Duration;

use futures::StreamExt;
use iroh::EndpointId;
use iroh_gossip::api::Event;
use iroh_gossip::net::Gossip;
use iroh_gossip::proto::TopicId;
use tokio::sync::Mutex;

use crate::market::Advertisement;
use crate::{Error, Market};

/// Derive the gossip topic for a named network.
///
/// Hashing the name means a private team network needs no coordination and no
/// registry — agreeing on a string is the entire setup. It is emphatically not
/// a secret: anyone who guesses the name joins, so access control is the
/// [`crate::AccessPolicy`]'s job, not the topic's.
pub fn topic_for(network: &str) -> TopicId {
    use sha2::{Digest, Sha256};

    let mut hasher = Sha256::new();
    // Domain-separated so a network name can never collide with some other
    // use of the same hash construction.
    hasher.update(b"lmm/market/v1\0");
    hasher.update(network.as_bytes());

    let digest: [u8; 32] = hasher.finalize().into();
    TopicId::from_bytes(digest)
}

/// A live view of the network, kept current by a background gossip task.
pub struct Discovery {
    market: Arc<Mutex<Market>>,
    /// Aborted on drop, so a dropped `Discovery` stops talking to the network.
    task: tokio::task::JoinHandle<()>,
    broadcast: tokio::sync::mpsc::Sender<Vec<u8>>,
}

impl Discovery {
    /// Join `network` and start exchanging advertisements.
    ///
    /// `bootstrap` peers seed the topic. With none, this node still joins and
    /// is discoverable by anyone who dials it, but will not find others on its
    /// own — gossip needs at least one introduction.
    ///
    /// Takes the [`Gossip`] instance owned by the node rather than making its
    /// own: the router must already be accepting `GOSSIP_ALPN` on that exact
    /// instance, or we would subscribe successfully while staying unreachable.
    pub async fn join(
        gossip: &Gossip,
        network: &str,
        bootstrap: Vec<EndpointId>,
        own_id: String,
    ) -> Result<Self, Error> {
        let topic = topic_for(network);

        let market = Arc::new(Mutex::new(Market::new(own_id)));
        let (tx, mut rx) = tokio::sync::mpsc::channel::<Vec<u8>>(16);

        let subscribed = gossip
            .subscribe(topic, bootstrap)
            .await
            .map_err(|e| Error::Transport(format!("subscribing to gossip topic: {e}")))?;

        let (sender, mut receiver) = subscribed.split();

        let task = {
            let market = market.clone();
            tokio::spawn(async move {
                loop {
                    tokio::select! {
                        // Outgoing: our own advertisement updates.
                        Some(bytes) = rx.recv() => {
                            if let Err(e) = sender.broadcast(bytes.into()).await {
                                tracing::debug!(error = %e, "gossip broadcast failed");
                            }
                        }

                        // Incoming: other peers' CRDT updates.
                        event = receiver.next() => {
                            match event {
                                Some(Ok(Event::Received(msg))) => {
                                    let market = market.lock().await;
                                    // A peer running a newer or broken version
                                    // must not be able to poison our replica;
                                    // a bad update is dropped, not fatal.
                                    if let Err(e) = market.merge(&msg.content) {
                                        tracing::debug!(error = %e, "ignoring unmergeable update");
                                    }
                                }

                                Some(Ok(Event::NeighborUp(id))) => {
                                    tracing::debug!(peer = %id.fmt_short(), "neighbor up");

                                    // Re-broadcast everything we know to the
                                    // new neighbour. Without this, whether two
                                    // peers ever see each other depends on
                                    // whether the overlay happened to be
                                    // formed at the instant each announced —
                                    // a peer that joins a minute later would
                                    // otherwise never learn about one that
                                    // already spoke.
                                    //
                                    // Safe to do unconditionally because the
                                    // payload is a CRDT update: a neighbour
                                    // that already has it merges a no-op.
                                    let state = {
                                        let market = market.lock().await;
                                        market.updates()
                                    };
                                    match state {
                                        Ok(bytes) if !bytes.is_empty() => {
                                            if let Err(e) = sender.broadcast(bytes.into()).await {
                                                tracing::debug!(error = %e, "catch-up broadcast failed");
                                            }
                                        }
                                        Ok(_) => {}
                                        Err(e) => {
                                            tracing::debug!(error = %e, "could not export state");
                                        }
                                    }
                                }

                                Some(Ok(Event::NeighborDown(id))) => {
                                    tracing::debug!(peer = %id.fmt_short(), "neighbor down");
                                }
                                Some(Ok(_)) => {}
                                Some(Err(e)) => {
                                    tracing::debug!(error = %e, "gossip receive error");
                                }
                                None => break,
                            }
                        }

                        else => break,
                    }
                }
                tracing::debug!("gossip task ended");
            })
        };

        Ok(Self {
            market,
            task,
            broadcast: tx,
        })
    }

    /// Publish or refresh this node's advertisement.
    ///
    /// Broadcasts the full CRDT state rather than a delta. Advertisements are
    /// small and the set of peers is not large, so the bandwidth is irrelevant
    /// next to the benefit: a peer that joined after our last update still
    /// learns everything from the next one it hears, with no catch-up protocol.
    pub async fn announce(&self, ad: &Advertisement) -> Result<(), Error> {
        let bytes = {
            let market = self.market.lock().await;
            market.publish(ad)?;
            market.updates()?
        };

        self.broadcast
            .send(bytes)
            .await
            .map_err(|_| Error::Transport("gossip task is gone".into()))?;
        Ok(())
    }

    /// Current non-stale peers.
    pub async fn peers(&self) -> Vec<Advertisement> {
        self.market.lock().await.peers()
    }

    /// Peers able to build `drv`, best first.
    pub async fn candidates_for(&self, drv: &lmm_nix::Derivation) -> Vec<Advertisement> {
        self.market.lock().await.candidates_for(drv)
    }

    /// Wait until at least `n` peers are known, or `timeout` elapses.
    ///
    /// Returns what was found either way. Discovery is best-effort by nature,
    /// so a timeout is a normal outcome and not an error — a machine with no
    /// peers should get an empty list promptly, not an exception.
    pub async fn wait_for_peers(&self, n: usize, timeout: Duration) -> Vec<Advertisement> {
        let deadline = tokio::time::Instant::now() + timeout;

        loop {
            let peers = self.peers().await;
            if peers.len() >= n || tokio::time::Instant::now() >= deadline {
                return peers;
            }
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
    }

    /// Drop stale entries from the local replica.
    pub async fn evict_stale(&self) -> Result<usize, Error> {
        self.market.lock().await.evict_stale()
    }
}

/// Find peers on the local network with mDNS, and feed them to gossip.
///
/// Gossip cannot bootstrap itself: a node with no known peer has nobody to ask.
/// On a LAN that would mean every machine needs a hand-configured bootstrap id,
/// which is exactly the friction this project exists to remove — two laptops on
/// the same wifi should find each other with no configuration at all.
///
/// mDNS closes that gap for the local case. Peers off the LAN still need either
/// a configured bootstrap peer or a shared one that both can reach.
pub struct LocalDiscovery {
    lookup: iroh_mdns_address_lookup::MdnsAddressLookup,
}

impl LocalDiscovery {
    /// Start advertising on, and listening to, the local network.
    ///
    /// The service name is derived from the lmm network name, so machines on
    /// different named networks do not surface each other even when they share
    /// a LAN.
    pub fn start(endpoint: &iroh::Endpoint, network: &str) -> Result<Self, Error> {
        let lookup = iroh_mdns_address_lookup::MdnsAddressLookup::builder()
            .service_name(mdns_service_name(network))
            .build(endpoint.id())
            .map_err(|e| Error::Transport(format!("starting mDNS discovery: {e}")))?;

        endpoint
            .address_lookup()
            .map_err(|e| Error::Transport(e.to_string()))?
            .add(lookup.clone());

        Ok(Self { lookup })
    }

    /// Collect peers seen on the LAN within `timeout`.
    ///
    /// Stops early once `want` peers are found, so the common case of "one
    /// build machine on my desk" does not pay the full wait.
    pub async fn peers(&self, want: usize, timeout: Duration) -> Vec<EndpointId> {
        use futures::StreamExt;

        let mut found = Vec::new();
        let mut events = self.lookup.subscribe().await;
        let deadline = tokio::time::Instant::now() + timeout;

        loop {
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            if remaining.is_zero() || found.len() >= want {
                break;
            }

            match tokio::time::timeout(remaining, events.next()).await {
                Ok(Some(iroh_mdns_address_lookup::DiscoveryEvent::Discovered {
                    endpoint_info,
                    ..
                })) => {
                    let id = endpoint_info.endpoint_id;
                    if !found.contains(&id) {
                        tracing::debug!(peer = %id.fmt_short(), "discovered on the local network");
                        found.push(id);
                    }
                }
                // Expiry is handled by the market's own TTL; nothing to do.
                Ok(Some(_)) => {}
                Ok(None) => break,
                Err(_) => break,
            }
        }

        found
    }
}

/// mDNS service name for a named lmm network.
///
/// Kept short and DNS-label-safe: mDNS service names have length and character
/// limits that an arbitrary user-supplied network name would violate.
fn mdns_service_name(network: &str) -> String {
    use sha2::{Digest, Sha256};

    if network == "public" {
        return "lmm".to_string();
    }

    // Hash rather than sanitise, so two distinct names cannot collapse into
    // the same service by having their illegal characters stripped.
    let digest = Sha256::digest(network.as_bytes());
    let tag = data_encoding::HEXLOWER.encode(&digest[..4]);
    format!("lmm-{tag}")
}

impl Drop for Discovery {
    fn drop(&mut self) {
        // Stop talking to the network as soon as the handle goes away, rather
        // than leaking a task that keeps announcing a node nobody is running.
        self.task.abort();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_network_name_maps_to_a_stable_topic() {
        // Two peers configured with the same name must land on the same topic
        // across machines, versions and restarts.
        let a = topic_for("public");
        let b = topic_for("public");
        assert_eq!(a, b);

        // And different names must not collide.
        assert_ne!(topic_for("public"), topic_for("team-a"));
        assert_ne!(topic_for("team-a"), topic_for("team-b"));
    }

    #[test]
    fn topic_derivation_is_domain_separated() {
        // The topic must not be a bare SHA-256 of the name, or it could collide
        // with an unrelated protocol that hashes the same strings.
        use sha2::{Digest, Sha256};
        let naive: [u8; 32] = Sha256::digest(b"public").into();
        assert_ne!(topic_for("public").as_bytes(), &naive);
    }

    #[test]
    fn mdns_service_names_are_short_and_distinct() {
        // mDNS service names have length and character limits an arbitrary
        // user-supplied network name would violate.
        assert_eq!(mdns_service_name("public"), "lmm");

        let a = mdns_service_name("team-alpha");
        let b = mdns_service_name("team-beta");
        assert_ne!(a, b);
        assert!(a.len() <= 15, "too long for a DNS label: {a}");
        assert!(
            a.chars().all(|c| c.is_ascii_alphanumeric() || c == '-'),
            "not DNS-safe: {a}"
        );
    }

    #[test]
    fn network_names_that_sanitise_alike_stay_distinct() {
        // Stripping illegal characters would collapse these into one service;
        // hashing keeps them apart.
        assert_ne!(mdns_service_name("a b"), mdns_service_name("a_b"));
        assert_ne!(mdns_service_name("tëam"), mdns_service_name("team"));
    }

    #[test]
    fn empty_and_unicode_network_names_are_handled() {
        // Nothing should panic on unusual configuration.
        let _ = topic_for("");
        let _ = topic_for("日本語のネットワーク");
        assert_ne!(topic_for(""), topic_for("x"));
    }
}
