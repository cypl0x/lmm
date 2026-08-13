//! The market: shared, eventually-consistent knowledge of who offers what.
//!
//! Every peer keeps a replica of the same document — a map from peer id to
//! that peer's current advertisement. Peers exchange updates with whoever they
//! happen to be talking to, and the replicas converge.
//!
//! ## Why a CRDT
//!
//! The obvious alternative is a registry or a coordinator, and both are worse
//! here: a registry is a single point of failure for a network whose entire
//! premise is that it has no centre, and gossiping raw messages means every
//! node has to reason about ordering, duplicates and partial delivery itself.
//!
//! A CRDT makes convergence a property of the data type rather than of the
//! protocol. Two peers who have seen different subsets of updates, in different
//! orders, with arbitrary duplication, still end up with the same map — so
//! `lmm` can gossip opportunistically and never needs a consensus round.
//!
//! ## Why conflicts cannot happen
//!
//! The document is keyed by peer id, and **a peer only ever writes its own
//! key**. Two peers therefore never write the same key, so the CRDT's conflict
//! resolution is never actually load-bearing for advertisements — it is there
//! for the merge, not for arbitration. That is a much stronger guarantee than
//! "last writer wins", because there is no second writer.
//!
//! Staleness is handled separately, by expiry: an advertisement carries the
//! time it was made, and readers ignore entries past a TTL. A peer that
//! vanishes stops refreshing, and drops out of everyone's view without anyone
//! having to agree that it is gone.

use std::collections::BTreeMap;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use lmm_core::Capabilities;
use loro::{ExportMode, LoroDoc, LoroMap, LoroValue};
use serde::{Deserialize, Serialize};

use crate::Error;

/// Name of the CRDT map holding peer advertisements.
const PEERS_CONTAINER: &str = "peers";

/// How long an advertisement stays valid without a refresh.
///
/// Long enough to survive a brief network partition, short enough that a
/// machine that went to sleep stops attracting jobs promptly.
pub const DEFAULT_TTL: Duration = Duration::from_secs(5 * 60);

/// What a peer publishes about itself.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Advertisement {
    /// The peer's iroh endpoint id, as a hex string.
    pub peer_id: String,
    /// Human-friendly label, defaulting to the machine's hostname.
    pub label: String,
    pub capabilities: Capabilities,
    /// Concurrency slots currently free.
    pub free_slots: usize,
    /// Total concurrency slots offered.
    pub total_slots: usize,
    /// Whether the peer is currently accepting work.
    pub accepting: bool,
    /// Seconds since the Unix epoch when this was published.
    pub published_at: u64,
    /// Binary caches this peer can pull from, so a client can prefer a peer
    /// that will not need the closure uploaded to it.
    pub substituters: Vec<String>,
}

impl Advertisement {
    pub fn new(
        peer_id: String,
        label: String,
        capabilities: Capabilities,
        free_slots: usize,
        total_slots: usize,
        accepting: bool,
    ) -> Self {
        Self {
            peer_id,
            label,
            capabilities,
            free_slots,
            total_slots,
            accepting,
            published_at: now_secs(),
            substituters: Vec::new(),
        }
    }

    /// Age of this advertisement.
    ///
    /// Clamped at zero: a peer whose clock runs fast would otherwise appear to
    /// have published in the future, and a negative age must not read as
    /// "extremely fresh".
    pub fn age(&self) -> Duration {
        Duration::from_secs(now_secs().saturating_sub(self.published_at))
    }

    pub fn is_stale(&self, ttl: Duration) -> bool {
        self.age() > ttl
    }

    /// Whether this peer is worth offering a given derivation to.
    pub fn can_take(&self, drv: &lmm_nix::Derivation) -> bool {
        self.accepting && self.free_slots > 0 && self.capabilities.can_build(drv)
    }

    /// Ranking score for peer selection; higher is better.
    ///
    /// Deliberately simple and explainable — a user asking "why did it pick
    /// that machine?" should get an answer they can predict. Capacity
    /// dominates, speed breaks ties, and staleness is a mild penalty since a
    /// slightly old advertisement is still usually accurate.
    pub fn score(&self) -> f64 {
        if !self.accepting || self.free_slots == 0 {
            return 0.0;
        }

        let capacity = self.free_slots as f64;
        let cores = self.capabilities.cpu.logical_cores as f64;
        let memory_gib = self.capabilities.memory.total_gib();

        // Free slots matter most: a busy fast machine finishes later than an
        // idle slower one.
        let mut score = capacity * 10.0;
        score += cores.sqrt();
        score += (memory_gib / 8.0).min(4.0);

        // Prefer fresher information, gently.
        let age_penalty = (self.age().as_secs_f64() / 60.0).min(5.0);
        (score - age_penalty).max(0.0)
    }
}

/// A replica of the shared market document.
///
/// Cheap to clone conceptually but not `Clone`: each `Market` owns a CRDT
/// replica, and sharing one means sharing it behind an `Arc`.
pub struct Market {
    doc: LoroDoc,
    /// This node's own peer id — the only key it is allowed to write.
    own_id: String,
    ttl: Duration,
}

impl Market {
    /// Create an empty replica owned by `own_id`.
    pub fn new(own_id: impl Into<String>) -> Self {
        Self {
            doc: LoroDoc::new(),
            own_id: own_id.into(),
            ttl: DEFAULT_TTL,
        }
    }

    pub fn with_ttl(mut self, ttl: Duration) -> Self {
        self.ttl = ttl;
        self
    }

    pub fn own_id(&self) -> &str {
        &self.own_id
    }

    fn peers_map(&self) -> LoroMap {
        self.doc.get_map(PEERS_CONTAINER)
    }

    /// Publish this node's own advertisement.
    ///
    /// Rejects any attempt to publish under a different peer's id: the
    /// single-writer-per-key invariant is what makes conflicts impossible, so
    /// it is enforced rather than merely documented.
    pub fn publish(&self, ad: &Advertisement) -> Result<(), Error> {
        if ad.peer_id != self.own_id {
            return Err(Error::ForeignAdvertisement {
                own: self.own_id.clone(),
                attempted: ad.peer_id.clone(),
            });
        }
        let json = serde_json::to_string(ad).map_err(Error::Serde)?;
        self.peers_map()
            .insert(&self.own_id, LoroValue::from(json))
            .map_err(|e| Error::Crdt(e.to_string()))?;
        self.doc.commit();
        Ok(())
    }

    /// Withdraw this node's advertisement, e.g. on clean shutdown.
    ///
    /// Peers that miss the withdrawal still expire the entry via TTL, so this
    /// is an optimisation for promptness rather than a correctness requirement.
    pub fn withdraw(&self) -> Result<(), Error> {
        self.peers_map()
            .delete(&self.own_id)
            .map_err(|e| Error::Crdt(e.to_string()))?;
        self.doc.commit();
        Ok(())
    }

    /// Insert advertisements collected elsewhere, bypassing the own-key rule.
    ///
    /// For assembling a read-only view from peers already gathered by a
    /// [`crate::discovery::Discovery`] — the single-writer invariant protects
    /// what a node *publishes* to the network, whereas these entries were
    /// authored by their own peers and are only being copied locally.
    pub fn absorb(&self, ads: &[Advertisement]) {
        let map = self.peers_map();
        for ad in ads {
            let Ok(json) = serde_json::to_string(ad) else {
                continue;
            };
            let _ = map.insert(&ad.peer_id, LoroValue::from(json));
        }
        self.doc.commit();
    }

    /// Every non-stale advertisement, including this node's own.
    pub fn peers(&self) -> Vec<Advertisement> {
        self.all_peers()
            .into_iter()
            .filter(|ad| !ad.is_stale(self.ttl))
            .collect()
    }

    /// Every advertisement, including stale ones.
    pub fn all_peers(&self) -> Vec<Advertisement> {
        let map = self.peers_map();
        let mut out = Vec::new();

        for (_key, value) in map.get_value().into_map().iter().flat_map(|m| m.iter()) {
            let Some(text) = value.as_string() else {
                continue;
            };
            // A malformed entry is skipped rather than failing the whole read:
            // one peer running a newer version must not blind us to the rest
            // of the network.
            match serde_json::from_str::<Advertisement>(text) {
                Ok(ad) => out.push(ad),
                Err(e) => tracing::debug!(error = %e, "skipping unparseable advertisement"),
            }
        }

        out.sort_by(|a, b| a.peer_id.cmp(&b.peer_id));
        out
    }

    /// Look up one peer, ignoring staleness.
    pub fn peer(&self, peer_id: &str) -> Option<Advertisement> {
        self.all_peers().into_iter().find(|a| a.peer_id == peer_id)
    }

    /// Peers able to build `drv`, best first.
    ///
    /// This is the scheduling query: it filters to peers that can actually take
    /// the work, then ranks them. Peers that cannot are omitted entirely rather
    /// than ranked zero, so callers cannot accidentally dispatch to one.
    pub fn candidates_for(&self, drv: &lmm_nix::Derivation) -> Vec<Advertisement> {
        let mut out: Vec<_> = self
            .peers()
            .into_iter()
            .filter(|ad| ad.peer_id != self.own_id && ad.can_take(drv))
            .collect();

        out.sort_by(|a, b| {
            b.score()
                .partial_cmp(&a.score())
                .unwrap_or(std::cmp::Ordering::Equal)
                // Tie-break on id so ordering is deterministic across replicas;
                // otherwise two peers could disagree about the "best" choice.
                .then_with(|| a.peer_id.cmp(&b.peer_id))
        });
        out
    }

    /// Serialise the full state, for a peer joining or resyncing.
    pub fn snapshot(&self) -> Result<Vec<u8>, Error> {
        self.doc
            .export(ExportMode::Snapshot)
            .map_err(|e| Error::Crdt(e.to_string()))
    }

    /// Serialise all updates, for incremental gossip.
    pub fn updates(&self) -> Result<Vec<u8>, Error> {
        self.doc
            .export(ExportMode::all_updates())
            .map_err(|e| Error::Crdt(e.to_string()))
    }

    /// Merge another replica's snapshot or updates.
    ///
    /// Idempotent and order-independent — that is the whole point of the CRDT,
    /// and it is what lets gossip be lossy and duplicative without harm.
    pub fn merge(&self, bytes: &[u8]) -> Result<(), Error> {
        self.doc
            .import(bytes)
            .map_err(|e| Error::Crdt(e.to_string()))?;
        Ok(())
    }

    /// Drop stale entries from the local replica.
    ///
    /// Purely a local storage concern; correctness already comes from readers
    /// filtering on TTL.
    pub fn evict_stale(&self) -> Result<usize, Error> {
        let map = self.peers_map();
        let stale: Vec<_> = self
            .all_peers()
            .into_iter()
            .filter(|ad| ad.is_stale(self.ttl) && ad.peer_id != self.own_id)
            .map(|ad| ad.peer_id)
            .collect();

        for id in &stale {
            map.delete(id).map_err(|e| Error::Crdt(e.to_string()))?;
        }
        if !stale.is_empty() {
            self.doc.commit();
        }
        Ok(stale.len())
    }

    /// Aggregate view of the network, for `lmm status`.
    pub fn summary(&self) -> MarketSummary {
        let peers = self.peers();
        let mut systems: BTreeMap<String, usize> = BTreeMap::new();
        let mut free_slots = 0;
        let mut total_slots = 0;
        let mut accepting = 0;

        for ad in &peers {
            *systems.entry(ad.capabilities.system.clone()).or_default() += 1;
            free_slots += ad.free_slots;
            total_slots += ad.total_slots;
            if ad.accepting {
                accepting += 1;
            }
        }

        MarketSummary {
            peer_count: peers.len(),
            accepting_count: accepting,
            free_slots,
            total_slots,
            systems,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MarketSummary {
    pub peer_count: usize,
    pub accepting_count: usize,
    pub free_slots: usize,
    pub total_slots: usize,
    /// How many peers offer each system double.
    pub systems: BTreeMap<String, usize>,
}

fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use lmm_core::capabilities::{CpuInfo, MemoryInfo, StoreInfo};

    fn caps(system: &str, cores: usize, features: &[&str]) -> Capabilities {
        Capabilities {
            system: system.into(),
            extra_platforms: vec![],
            features: features.iter().map(|s| s.to_string()).collect(),
            cpu: CpuInfo {
                logical_cores: cores,
                physical_cores: Some(cores / 2),
                model: "Test".into(),
                arch: "x86_64".into(),
                frequency_mhz: None,
            },
            memory: MemoryInfo {
                total_bytes: (cores as u64) * (2 << 30),
                available_bytes: (cores as u64) * (1 << 30),
            },
            gpus: vec![],
            store: StoreInfo {
                store_dir: "/nix/store".into(),
                free_bytes: Some(500 << 30),
            },
            nix_version: Some("2.34.8".into()),
        }
    }

    fn ad(id: &str, system: &str, cores: usize, free: usize, features: &[&str]) -> Advertisement {
        Advertisement::new(
            id.into(),
            format!("host-{id}"),
            caps(system, cores, features),
            free,
            4,
            true,
        )
    }

    fn drv(platform: &str, features: &str) -> lmm_nix::Derivation {
        let env = if features.is_empty() {
            String::new()
        } else {
            format!(r#"("requiredSystemFeatures","{features}")"#)
        };
        lmm_nix::Derivation::parse(&format!(
            r#"Derive([("out","/nix/store/1p0y7ivvw1hf6lg1s0v2j1zshdc4y0ky-x","","")],[],[],"{platform}","/bin/sh",[],[{env}])"#
        ))
        .unwrap()
    }

    #[test]
    fn publishes_and_reads_back_its_own_advertisement() {
        let m = Market::new("alice");
        m.publish(&ad("alice", "x86_64-linux", 16, 4, &[])).unwrap();

        let peers = m.peers();
        assert_eq!(peers.len(), 1);
        assert_eq!(peers[0].peer_id, "alice");
        assert_eq!(peers[0].label, "host-alice");
    }

    #[test]
    fn refuses_to_publish_under_another_peers_identity() {
        // The single-writer-per-key invariant is what removes conflicts, so it
        // must be enforced rather than assumed.
        let m = Market::new("alice");
        let err = m
            .publish(&ad("mallory", "x86_64-linux", 16, 4, &[]))
            .unwrap_err();
        assert!(
            matches!(err, Error::ForeignAdvertisement { .. }),
            "got {err:?}"
        );
        assert!(m.peers().is_empty());
    }

    #[test]
    fn replicas_converge_after_exchanging_updates() {
        let alice = Market::new("alice");
        let bob = Market::new("bob");

        alice
            .publish(&ad("alice", "x86_64-linux", 16, 4, &[]))
            .unwrap();
        bob.publish(&ad("bob", "aarch64-darwin", 8, 2, &[]))
            .unwrap();

        // Exchange in both directions.
        bob.merge(&alice.updates().unwrap()).unwrap();
        alice.merge(&bob.updates().unwrap()).unwrap();

        let a: Vec<_> = alice.peers().iter().map(|p| p.peer_id.clone()).collect();
        let b: Vec<_> = bob.peers().iter().map(|p| p.peer_id.clone()).collect();

        assert_eq!(a, vec!["alice", "bob"]);
        assert_eq!(a, b, "replicas diverged");
    }

    #[test]
    fn merging_is_idempotent_and_order_independent() {
        // Gossip is lossy and duplicative; convergence must not depend on
        // delivering each update exactly once or in any particular order.
        let alice = Market::new("alice");
        let bob = Market::new("bob");
        let carol = Market::new("carol");

        alice
            .publish(&ad("alice", "x86_64-linux", 16, 4, &[]))
            .unwrap();
        bob.publish(&ad("bob", "x86_64-linux", 8, 2, &[])).unwrap();
        carol
            .publish(&ad("carol", "aarch64-linux", 4, 1, &[]))
            .unwrap();

        let ua = alice.updates().unwrap();
        let ub = bob.updates().unwrap();
        let uc = carol.updates().unwrap();

        // One replica receives them in one order, with duplicates.
        let x = Market::new("x");
        x.merge(&ua).unwrap();
        x.merge(&ub).unwrap();
        x.merge(&ua).unwrap();
        x.merge(&uc).unwrap();
        x.merge(&ub).unwrap();

        // Another receives them in the opposite order.
        let y = Market::new("y");
        y.merge(&uc).unwrap();
        y.merge(&ub).unwrap();
        y.merge(&ua).unwrap();

        let xs: Vec<_> = x.peers().iter().map(|p| p.peer_id.clone()).collect();
        let ys: Vec<_> = y.peers().iter().map(|p| p.peer_id.clone()).collect();
        assert_eq!(xs, ys);
        assert_eq!(xs, vec!["alice", "bob", "carol"]);
    }

    #[test]
    fn a_snapshot_brings_a_new_replica_fully_up_to_date() {
        let alice = Market::new("alice");
        alice
            .publish(&ad("alice", "x86_64-linux", 16, 4, &[]))
            .unwrap();
        alice
            .merge(&{
                let bob = Market::new("bob");
                bob.publish(&ad("bob", "x86_64-linux", 8, 2, &[])).unwrap();
                bob.updates().unwrap()
            })
            .unwrap();

        // A peer joining late gets everything from one snapshot.
        let newcomer = Market::new("newcomer");
        newcomer.merge(&alice.snapshot().unwrap()).unwrap();

        assert_eq!(newcomer.peers().len(), 2);
    }

    #[test]
    fn republishing_updates_in_place_rather_than_accumulating() {
        let m = Market::new("alice");
        m.publish(&ad("alice", "x86_64-linux", 16, 4, &[])).unwrap();

        let mut updated = ad("alice", "x86_64-linux", 16, 0, &[]);
        updated.accepting = false;
        m.publish(&updated).unwrap();

        let peers = m.peers();
        assert_eq!(peers.len(), 1, "republish should replace, not append");
        assert_eq!(peers[0].free_slots, 0);
        assert!(!peers[0].accepting);
    }

    #[test]
    fn withdrawal_removes_the_peer() {
        let m = Market::new("alice");
        m.publish(&ad("alice", "x86_64-linux", 16, 4, &[])).unwrap();
        assert_eq!(m.peers().len(), 1);

        m.withdraw().unwrap();
        assert!(m.peers().is_empty());
    }

    #[test]
    fn stale_advertisements_are_hidden_and_evictable() {
        let m = Market::new("me").with_ttl(Duration::from_secs(60));

        let mut old = ad("ghost", "x86_64-linux", 16, 4, &[]);
        old.published_at = now_secs() - 3600;

        // Inject directly: publish() would reject a foreign id.
        m.peers_map()
            .insert(
                "ghost",
                LoroValue::from(serde_json::to_string(&old).unwrap()),
            )
            .unwrap();
        m.doc.commit();

        assert_eq!(m.all_peers().len(), 1, "still present in the replica");
        assert!(m.peers().is_empty(), "but hidden from readers");

        assert_eq!(m.evict_stale().unwrap(), 1);
        assert!(m.all_peers().is_empty());
    }

    #[test]
    fn future_timestamps_do_not_read_as_infinitely_fresh() {
        // A peer with a fast clock must not be able to make its advertisement
        // immortal by publishing in the future.
        let mut future = ad("skewed", "x86_64-linux", 16, 4, &[]);
        future.published_at = now_secs() + 10_000;
        assert_eq!(future.age(), Duration::ZERO);
        assert!(!future.is_stale(DEFAULT_TTL));
    }

    #[test]
    fn candidates_exclude_peers_that_cannot_do_the_work() {
        let m = Market::new("me");
        for a in [
            ad("linux-big", "x86_64-linux", 32, 4, &["big-parallel"]),
            ad("linux-small", "x86_64-linux", 4, 1, &[]),
            ad("darwin", "aarch64-darwin", 8, 4, &[]),
        ] {
            m.peers_map()
                .insert(
                    &a.peer_id,
                    LoroValue::from(serde_json::to_string(&a).unwrap()),
                )
                .unwrap();
        }
        m.doc.commit();

        // Wrong platform is excluded entirely.
        let ids: Vec<_> = m
            .candidates_for(&drv("x86_64-linux", ""))
            .iter()
            .map(|a| a.peer_id.clone())
            .collect();
        assert_eq!(ids, vec!["linux-big", "linux-small"]);

        // Missing feature excludes the small machine too.
        let ids: Vec<_> = m
            .candidates_for(&drv("x86_64-linux", "big-parallel"))
            .iter()
            .map(|a| a.peer_id.clone())
            .collect();
        assert_eq!(ids, vec!["linux-big"]);

        // Nothing at all can build this.
        assert!(m.candidates_for(&drv("riscv64-linux", "")).is_empty());
    }

    #[test]
    fn candidates_never_include_ourselves() {
        let m = Market::new("me");
        m.publish(&ad("me", "x86_64-linux", 16, 4, &[])).unwrap();
        // Offloading to ourselves is not offloading.
        assert!(m.candidates_for(&drv("x86_64-linux", "")).is_empty());
    }

    #[test]
    fn ranking_prefers_free_capacity_over_raw_speed() {
        let idle_small = ad("idle", "x86_64-linux", 4, 4, &[]);
        let busy_huge = ad("busy", "x86_64-linux", 64, 1, &[]);

        // A busy 64-core box will finish this job later than an idle 4-core one.
        assert!(
            idle_small.score() > busy_huge.score(),
            "idle {} should outrank busy {}",
            idle_small.score(),
            busy_huge.score()
        );
    }

    #[test]
    fn a_peer_that_is_full_or_paused_scores_zero() {
        let mut full = ad("full", "x86_64-linux", 32, 0, &[]);
        assert_eq!(full.score(), 0.0);

        full.free_slots = 4;
        full.accepting = false;
        assert_eq!(full.score(), 0.0);
    }

    #[test]
    fn candidate_order_is_deterministic_across_replicas() {
        // Two identically-specced peers must be ranked in the same order
        // everywhere, or different clients would disagree about the best pick.
        let build = || {
            let m = Market::new("me");
            for a in [
                ad("bbb", "x86_64-linux", 16, 2, &[]),
                ad("aaa", "x86_64-linux", 16, 2, &[]),
            ] {
                m.peers_map()
                    .insert(
                        &a.peer_id,
                        LoroValue::from(serde_json::to_string(&a).unwrap()),
                    )
                    .unwrap();
            }
            m.doc.commit();
            m
        };

        let ids = |m: &Market| -> Vec<String> {
            m.candidates_for(&drv("x86_64-linux", ""))
                .iter()
                .map(|a| a.peer_id.clone())
                .collect()
        };

        assert_eq!(ids(&build()), vec!["aaa", "bbb"]);
        assert_eq!(ids(&build()), ids(&build()));
    }

    #[test]
    fn a_corrupt_entry_does_not_hide_the_rest_of_the_network() {
        let m = Market::new("me");
        m.peers_map()
            .insert("broken", LoroValue::from("{not json"))
            .unwrap();
        let good = ad("good", "x86_64-linux", 16, 4, &[]);
        m.peers_map()
            .insert(
                "good",
                LoroValue::from(serde_json::to_string(&good).unwrap()),
            )
            .unwrap();
        m.doc.commit();

        let peers = m.peers();
        assert_eq!(peers.len(), 1);
        assert_eq!(peers[0].peer_id, "good");
    }

    #[test]
    fn summary_aggregates_the_network() {
        let m = Market::new("me");
        for a in [
            ad("a", "x86_64-linux", 16, 2, &[]),
            ad("b", "x86_64-linux", 8, 1, &[]),
            ad("c", "aarch64-darwin", 8, 0, &[]),
        ] {
            m.peers_map()
                .insert(
                    &a.peer_id,
                    LoroValue::from(serde_json::to_string(&a).unwrap()),
                )
                .unwrap();
        }
        m.doc.commit();

        let s = m.summary();
        assert_eq!(s.peer_count, 3);
        assert_eq!(s.free_slots, 3);
        assert_eq!(s.total_slots, 12);
        assert_eq!(s.systems.get("x86_64-linux"), Some(&2));
        assert_eq!(s.systems.get("aarch64-darwin"), Some(&1));
    }
}
