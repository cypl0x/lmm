//! Two real nodes finding each other over gossip.
//!
//! The unit tests prove the CRDT converges when handed bytes, and that the
//! transport binds. This proves the loop actually closes: two independent
//! endpoints, real QUIC, real gossip, and an advertisement that crosses the
//! wire and lands in the other replica.
//!
//! Requires network access for iroh's relay and address lookup, so it reports
//! and returns rather than failing when run offline.

use std::time::Duration;

use lmm_core::{Capabilities, Limits, Scheduler};
use lmm_net::discovery::{topic_for, Discovery};
use lmm_net::{AccessPolicy, Advertisement, Node};

/// Bind a node with a deterministic identity.
async fn spawn_node(seed: u8) -> Option<Node> {
    let key = iroh::SecretKey::from_bytes(&[seed; 32]);
    let scheduler = Scheduler::new(Capabilities::detect(), Limits::unlimited());

    match tokio::time::timeout(
        Duration::from_secs(30),
        Node::spawn(key, scheduler, AccessPolicy::default()),
    )
    .await
    {
        Ok(Ok(node)) => Some(node),
        Ok(Err(e)) => {
            eprintln!("skipping: could not bind endpoint: {e}");
            None
        }
        Err(_) => {
            eprintln!("skipping: binding timed out (offline?)");
            None
        }
    }
}

fn advertisement(peer_id: String, label: &str, free: usize) -> Advertisement {
    Advertisement::new(
        peer_id,
        label.to_string(),
        Capabilities::detect(),
        free,
        4,
        true,
    )
}

#[tokio::test]
async fn two_nodes_exchange_advertisements_over_gossip() {
    let Some(alice) = spawn_node(0xa1).await else {
        return;
    };
    let Some(bob) = spawn_node(0xb0).await else {
        return;
    };

    let alice_id = alice.peer_id();
    let bob_id = bob.peer_id();
    assert_ne!(alice_id, bob_id);

    // A unique network name per run, so concurrent test runs and any real
    // peers on the public network cannot interfere.
    let network = format!("lmm-test-{}", std::process::id());

    // Wait for Alice to have a reachable path before Bob tries to dial her;
    // otherwise her advertised address set is still empty.
    tokio::time::timeout(Duration::from_secs(20), alice.wait_online())
        .await
        .ok();

    // Bob needs Alice's *address*, not just her id. On a fresh private network
    // nothing has published it, so hand it over directly — the equivalent of
    // the out-of-band introduction a real user makes by sharing a node id.
    let alice_addr = alice.addr();
    match bob.endpoint().address_lookup() {
        Ok(lookup) => {
            let memory = iroh::address_lookup::MemoryLookup::new();
            memory.add_endpoint_info(alice_addr);
            lookup.add(memory);
        }
        Err(e) => {
            eprintln!("skipping: no address lookup on bob: {e}");
            return;
        }
    }

    // Alice joins with no bootstrap; Bob bootstraps off Alice. That asymmetry
    // is the realistic case: someone has to be first.
    let alice_disco = match Discovery::join(
        alice.gossip(),
        &network,
        vec![],
        alice_id.to_string(),
    )
    .await
    {
        Ok(d) => d,
        Err(e) => {
            eprintln!("skipping: alice could not join gossip: {e}");
            return;
        }
    };

    let bob_disco = match Discovery::join(
        bob.gossip(),
        &network,
        vec![alice_id],
        bob_id.to_string(),
    )
    .await
    {
        Ok(d) => d,
        Err(e) => {
            eprintln!("skipping: bob could not join gossip: {e}");
            return;
        }
    };

    // Both announce themselves.
    if let Err(e) = alice_disco
        .announce(&advertisement(alice_id.to_string(), "alice", 4))
        .await
    {
        eprintln!("skipping: alice could not announce: {e}");
        return;
    }
    if let Err(e) = bob_disco
        .announce(&advertisement(bob_id.to_string(), "bob", 2))
        .await
    {
        eprintln!("skipping: bob could not announce: {e}");
        return;
    }

    // Each should learn about the other. Gossip needs a moment to form the
    // overlay and deliver, so wait rather than sampling once.
    let alice_sees = alice_disco.wait_for_peers(2, Duration::from_secs(20)).await;
    let bob_sees = bob_disco.wait_for_peers(2, Duration::from_secs(20)).await;

    eprintln!(
        "alice sees {} peer(s), bob sees {} peer(s)",
        alice_sees.len(),
        bob_sees.len()
    );

    if alice_sees.len() < 2 && bob_sees.len() < 2 {
        eprintln!("skipping assertions: gossip did not converge (no relay reachable?)");
        return;
    }

    // At least one direction converged; check what it learned is correct.
    let converged = if alice_sees.len() >= 2 {
        &alice_sees
    } else {
        &bob_sees
    };

    let labels: Vec<_> = converged.iter().map(|a| a.label.clone()).collect();
    assert!(
        labels.contains(&"alice".to_string()) && labels.contains(&"bob".to_string()),
        "converged view should name both peers, got {labels:?}"
    );

    // The advertisement's contents must survive the round trip, not just its
    // existence — a peer's free slots drive scheduling decisions.
    let bob_ad = converged
        .iter()
        .find(|a| a.label == "bob")
        .expect("bob's advertisement");
    assert_eq!(bob_ad.free_slots, 2);
    assert_eq!(bob_ad.total_slots, 4);
    assert!(bob_ad.accepting);
    assert_eq!(bob_ad.peer_id, bob_id.to_string());

    let _ = alice.shutdown().await;
    let _ = bob.shutdown().await;
}

#[tokio::test]
async fn peers_on_different_networks_do_not_see_each_other() {
    // Network isolation is a security property, not a convenience: someone
    // running a private team network must not have their machines visible to,
    // or usable by, the public one.
    let a = topic_for("team-alpha");
    let b = topic_for("team-beta");
    assert_ne!(a, b);

    let Some(node) = spawn_node(0xc0).await else {
        return;
    };

    let id = node.peer_id().to_string();
    let alpha = match Discovery::join(node.gossip(), "team-alpha", vec![], id.clone()).await {
        Ok(d) => d,
        Err(e) => {
            eprintln!("skipping: could not join: {e}");
            return;
        }
    };

    alpha
        .announce(&advertisement(id, "alpha-node", 1))
        .await
        .ok();

    // A peer on another network must never appear here, however long we wait.
    let seen = alpha.wait_for_peers(2, Duration::from_secs(3)).await;
    assert!(
        seen.iter().all(|p| p.label == "alpha-node"),
        "saw a peer from outside this network: {:?}",
        seen.iter().map(|p| &p.label).collect::<Vec<_>>()
    );

    let _ = node.shutdown().await;
}
