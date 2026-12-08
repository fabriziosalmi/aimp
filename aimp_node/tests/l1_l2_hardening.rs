//! Regression and break-tests for L1/L2 security hardening (C1, C2, C3, H1, H4).

use aimp_node::crdt::merkle_dag::AiEvidence;
use aimp_node::crdt::{CrdtActor, CrdtHandle, DagNode, PersistentStore, QuorumManager};
use aimp_node::crypto::{Identity, SecurityFirewall};
use aimp_node::network::security::SessionManager;
use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::sync::Arc;
use tokio::sync::mpsc;

fn make_evidence(prompt: &str, decision: &str) -> AiEvidence {
    AiEvidence {
        prompt: prompt.to_string(),
        decision: decision.to_string(),
        model_hash: [7u8; 32],
        timestamp: 1_700_000_000,
    }
}

// ---------------------------------------------------------------------------
// C1: DagNode signature verification on CrdtActor::Merge
// ---------------------------------------------------------------------------

#[tokio::test]
async fn forged_or_tampered_dag_nodes_are_rejected_on_merge() {
    let (tx, rx) = mpsc::channel(32);
    let handle = CrdtHandle::new(tx);
    let actor = CrdtActor::new(rx, None, None, 2, 1000);
    let actor_task = tokio::spawn(actor.run());

    let alice = Identity::new();
    let mut vc = BTreeMap::new();
    vc.insert(hex::encode(alice.node_id()), 1);

    // 1. Unsigned / zero-signature node must be rejected.
    let unsigned = DagNode {
        parents: smallvec::smallvec![],
        origin_pubkey: alice.node_id(),
        signature: [0u8; 64],
        data_hash: SecurityFirewall::hash(b"forged"),
        vclock: vc.clone(),
        evidence: Some(make_evidence("p1", "CRITICAL")),
    };
    assert_eq!(handle.merge_nodes(vec![unsigned]).await, 0);

    // 2. Validly signed node is accepted.
    let valid = DagNode::new_signed(
        smallvec::smallvec![],
        &alice,
        SecurityFirewall::hash(b"legit"),
        vc.clone(),
        Some(make_evidence("p1", "NORMAL")),
    );
    assert!(valid.verify_signature());
    assert_eq!(handle.merge_nodes(vec![valid.clone()]).await, 1);

    // 3. Tampering with any field (e.g. data_hash or evidence) breaks verification and is rejected.
    let mut tampered_hash = valid.clone();
    tampered_hash.data_hash = SecurityFirewall::hash(b"tampered");
    assert!(!tampered_hash.verify_signature());
    assert_eq!(handle.merge_nodes(vec![tampered_hash]).await, 0);

    let mut tampered_evidence = valid;
    tampered_evidence.evidence = Some(make_evidence("p1", "CRITICAL"));
    assert!(!tampered_evidence.verify_signature());
    assert_eq!(handle.merge_nodes(vec![tampered_evidence]).await, 0);

    drop(handle);
    let _ = actor_task.await;
}

// ---------------------------------------------------------------------------
// C2: QuorumManager isolates equivocating signed nodes and resists framing
// ---------------------------------------------------------------------------

#[test]
fn equivocating_node_cannot_frame_honest_peer_and_is_blocked_from_voting() {
    let mut quorum = QuorumManager::new(1);
    let alice = Identity::new();
    let mallory = Identity::new();

    // Alice publishes tick 1 honestly.
    let mut vc_alice = BTreeMap::new();
    vc_alice.insert(hex::encode(alice.node_id()), 1);
    let alice_node = DagNode::new_signed(
        smallvec::smallvec![],
        &alice,
        SecurityFirewall::hash(b"alice-v1"),
        vc_alice,
        None,
    );
    assert!(quorum
        .check_equivocation(&alice_node, alice_node.compute_hash())
        .is_none());

    // Mallory tries to frame Alice by putting Alice's key at tick 1 inside Mallory's signed node.
    let mut vc_frame = BTreeMap::new();
    vc_frame.insert(hex::encode(alice.node_id()), 1);
    vc_frame.insert(hex::encode(mallory.node_id()), 1);
    let mallory_frame = DagNode::new_signed(
        smallvec::smallvec![],
        &mallory,
        SecurityFirewall::hash(b"mallory-frame"),
        vc_frame,
        None,
    );
    assert!(quorum
        .check_equivocation(&mallory_frame, mallory_frame.compute_hash())
        .is_none());
    assert!(
        !quorum.is_denied_node(&alice.node_id()),
        "Mallory must not be able to frame Alice via vclock entries"
    );

    // Now Mallory equivocates at Mallory's own tick 1.
    let mut vc_mallory_dup = BTreeMap::new();
    vc_mallory_dup.insert(hex::encode(mallory.node_id()), 1);
    let mallory_conflict = DagNode::new_signed(
        smallvec::smallvec![],
        &mallory,
        SecurityFirewall::hash(b"mallory-conflict"),
        vc_mallory_dup,
        None,
    );
    let proof = quorum.check_equivocation(&mallory_conflict, mallory_conflict.compute_hash());
    assert!(proof.is_some());
    assert!(quorum.is_denied_node(&mallory.node_id()));

    // Mallory's vote is rejected even with threshold=1; Alice's vote still counts.
    let ev = make_evidence("sensor-1", "OK");
    assert!(!quorum.observe(mallory.node_id(), &ev));
    assert_eq!(quorum.get_support_count("sensor-1", "OK"), 0);
    assert!(quorum.observe(alice.node_id(), &ev));
    assert!(quorum.is_verified("sensor-1"));
}

// ---------------------------------------------------------------------------
// C3: Noise HandshakeState fails closed on malformed handshake packet
// ---------------------------------------------------------------------------

#[tokio::test]
async fn noise_handshake_error_invalidates_session_fail_closed() {
    let responder_id = Arc::new(Identity::new());
    let initiator_id = Arc::new(Identity::new());

    let responder = SessionManager::new(responder_id);
    let initiator = SessionManager::new(initiator_id);
    let peer: SocketAddr = "127.0.0.1:4242".parse().unwrap();

    // Feed garbage handshake payload to responder: must return None and mark session Invalid.
    assert!(responder.unwrap(peer, b"not-a-valid-noise-handshake").await.is_none());

    // Subsequent valid initiator handshake message for the same peer cannot reuse
    // the poisoned HandshakeState while the session is marked Invalid.
    let (msg1, is_hs) = initiator.wrap(peer, b"hello").await;
    assert!(is_hs);
    assert!(!msg1.is_empty());
    // Note: evict_stale clears Invalid sessions on the next call, starting a fresh
    // clean HandshakeState rather than reusing the corrupted one.
    let res = responder.unwrap(peer, &msg1).await;
    assert!(
        res.is_some(),
        "Invalidated session should be evicted and replaced with a clean HandshakeState"
    );
}

// ---------------------------------------------------------------------------
// H1 & H4: Persistent identity survives restart + domain-separated keys
// ---------------------------------------------------------------------------

#[test]
fn identity_domain_separates_ed25519_noise_and_storage_keys() {
    let seed = [0x42u8; 32];
    let id1 = Identity::from_secret_bytes(seed);
    let id2 = Identity::from_secret_bytes(seed);

    // Deterministic across reconstructions
    assert_eq!(id1.node_id(), id2.node_id());
    assert_eq!(
        id1.noise_static_public.as_bytes(),
        id2.noise_static_public.as_bytes()
    );
    assert_eq!(id1.storage_key_material(), id2.storage_key_material());

    // Domain separated: none of the three secrets are equal to each other
    let raw_seed = id1.secret_bytes();
    let noise_bytes = id1.noise_static_secret.to_bytes();
    let storage_ikm = id1.storage_key_material();
    assert_ne!(noise_bytes, raw_seed, "Noise static key must not equal raw Ed25519 seed");
    assert_ne!(storage_ikm, raw_seed, "Storage IKM must not equal raw Ed25519 seed");
    assert_ne!(
        storage_ikm, noise_bytes,
        "Storage IKM must be domain-separated from Noise static key"
    );
}

#[test]
fn persistent_identity_decrypts_store_across_restarts() {
    let dir = std::env::temp_dir().join(format!(
        "aimp-hardening-test-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    let key_path = dir.join("identity.key");

    // First boot: generate identity, persist node
    let id_boot1 = Identity::load_or_create(&key_path).expect("create identity");
    let mut vc = BTreeMap::new();
    vc.insert(hex::encode(id_boot1.node_id()), 1);
    let node = DagNode::new_signed(
        smallvec::smallvec![],
        &id_boot1,
        SecurityFirewall::hash(b"persisted-payload"),
        vc,
        Some(make_evidence("boot-prompt", "OK")),
    );
    let node_hash = node.compute_hash();

    {
        let store = PersistentStore::open(&dir, id_boot1.storage_key_material())
            .expect("open store boot 1");
        store.save_node(&node_hash, &node).expect("save node");
    }

    // Second boot: reload identity from disk, decrypt and verify stored node
    let id_boot2 = Identity::load_or_create(&key_path).expect("reload identity");
    assert_eq!(id_boot1.node_id(), id_boot2.node_id());
    assert_eq!(
        id_boot1.storage_key_material(),
        id_boot2.storage_key_material()
    );

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&key_path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600, "identity.key must have 0600 permissions");
    }

    let store2 = PersistentStore::open(&dir, id_boot2.storage_key_material())
        .expect("open store boot 2");
    let loaded = store2
        .load_node(&node_hash)
        .expect("decrypt node")
        .expect("node must exist");
    assert_eq!(loaded.origin_pubkey, id_boot1.node_id());
    assert!(loaded.verify_signature());

    let _ = std::fs::remove_dir_all(&dir);
}
