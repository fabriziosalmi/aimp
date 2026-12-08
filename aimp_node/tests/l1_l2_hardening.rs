//! Regression and break-tests for L1/L2 security hardening (C1, C2, C3, H1, H4).

use aimp_node::config;
use aimp_node::crdt::merkle_dag::AiEvidence;
use aimp_node::crdt::{CrdtActor, CrdtHandle, DagNode, PersistentStore, QuorumManager};
use aimp_node::crypto::{Identity, SecurityFirewall};
use aimp_node::network::security::SessionManager;
use aimp_node::network::GossipNetwork;
use aimp_node::protocol::{AimpData, AimpEnvelope, OpCode, Payload};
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
    assert!(responder
        .unwrap(peer, b"not-a-valid-noise-handshake")
        .await
        .is_none());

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
    assert_ne!(
        noise_bytes, raw_seed,
        "Noise static key must not equal raw Ed25519 seed"
    );
    assert_ne!(
        storage_ikm, raw_seed,
        "Storage IKM must not equal raw Ed25519 seed"
    );
    assert_ne!(
        storage_ikm, noise_bytes,
        "Storage IKM must be domain-separated from Noise static key"
    );
}

#[test]
fn persistent_identity_decrypts_store_across_restarts() {
    let dir = std::env::temp_dir().join(format!("aimp-hardening-test-{}", std::process::id()));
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

    let store2 =
        PersistentStore::open(&dir, id_boot2.storage_key_material()).expect("open store boot 2");
    let loaded = store2
        .load_node(&node_hash)
        .expect("decrypt node")
        .expect("node must exist");
    assert_eq!(loaded.origin_pubkey, id_boot1.node_id());
    assert!(loaded.verify_signature());

    let _ = std::fs::remove_dir_all(&dir);
}

// ---------------------------------------------------------------------------
// H2: Unicast Noise XX 3-step handshake + Ping / SyncReq / SyncRes convergence
// ---------------------------------------------------------------------------

#[tokio::test]
async fn unicast_noise_xx_handshake_and_delta_sync_end_to_end() {
    let id_a = Arc::new(Identity::new());
    let id_b = Arc::new(Identity::new());

    // Two real UDP GossipNetworks with Noise XX required
    let mut net_a = GossipNetwork::new(0, id_a.clone(), None, true, 100, 200)
        .await
        .expect("bind net_a");
    let mut net_b = GossipNetwork::new(0, id_b.clone(), None, true, 100, 200)
        .await
        .expect("bind net_b");

    let addr_a: SocketAddr = format!("127.0.0.1:{}", net_a.local_addr().unwrap().port())
        .parse()
        .unwrap();
    let addr_b: SocketAddr = format!("127.0.0.1:{}", net_b.local_addr().unwrap().port())
        .parse()
        .unwrap();

    net_a.set_peers(vec![addr_b]).await;
    net_b.set_peers(vec![addr_a]).await;

    let mut tx_a = net_a.clone_for_tx();
    let tx_b = net_b.clone_for_tx();

    // Two real CrdtActors
    let (crdt_tx_a, crdt_rx_a) = mpsc::channel(32);
    let crdt_a = CrdtHandle::new(crdt_tx_a);
    let actor_a = tokio::spawn(CrdtActor::new(crdt_rx_a, None, None, 2, 1000).run());

    let (crdt_tx_b, crdt_rx_b) = mpsc::channel(32);
    let crdt_b = CrdtHandle::new(crdt_tx_b);
    let actor_b = tokio::spawn(CrdtActor::new(crdt_rx_b, None, None, 2, 1000).run());

    // Node A commits a signed mutation
    let mut vc_a = BTreeMap::new();
    vc_a.insert(hex::encode(id_a.node_id()), 1);
    crdt_a
        .append_signed_mutation(
            id_a.clone(),
            SecurityFirewall::hash(b"hello-over-noise-xx"),
            vc_a,
            Some(make_evidence("sync-test", "OK")),
        )
        .await;
    let root_a = crdt_a.get_merkle_root().await;
    assert_ne!(root_a, [0u8; 32]);
    assert_eq!(crdt_b.get_merkle_root().await, [0u8; 32]);

    // Spawn network listeners
    let (env_tx_a, mut env_rx_a) = mpsc::channel::<(AimpEnvelope, SocketAddr)>(32);
    let (env_tx_b, mut env_rx_b) = mpsc::channel::<(AimpEnvelope, SocketAddr)>(32);
    let listen_a = tokio::spawn(async move { net_a.listen(env_tx_a).await });
    let listen_b = tokio::spawn(async move { net_b.listen(env_tx_b).await });

    // Step 1: Node A broadcasts Ping(root_a) to its unicast peer (addr_b).
    // This triggers the 3-step Noise XX handshake and automatically flushes the encrypted Ping.
    tx_a.broadcast(AimpData {
        v: config::PROTOCOL_VERSION,
        op: OpCode::Ping,
        ttl: 2,
        origin_pubkey: id_a.node_id(),
        vclock: BTreeMap::new(),
        payload: Payload::PingRoot(root_a).encode(),
    })
    .await
    .expect("broadcast ping");

    // Step 2: Node B receives decrypted Ping(root_a), sends SyncReq(heads_b) to addr_a.
    let (ping_env, from_a) =
        tokio::time::timeout(std::time::Duration::from_secs(3), env_rx_b.recv())
            .await
            .expect("timed out waiting for Ping over Noise XX")
            .expect("channel closed");
    assert_eq!(ping_env.data.op, OpCode::Ping);
    assert_eq!(ping_env.data.origin_pubkey, id_a.node_id());
    match Payload::decode(ping_env.data.op, &ping_env.data.payload) {
        Payload::PingRoot(r) => assert_eq!(r, root_a),
        other => panic!("expected PingRoot, got {:?}", other),
    }

    let heads_b = crdt_b.get_heads().await;
    tx_b.send_to(
        from_a,
        AimpData {
            v: config::PROTOCOL_VERSION,
            op: OpCode::SyncReq,
            ttl: 2,
            origin_pubkey: id_b.node_id(),
            vclock: BTreeMap::new(),
            payload: Payload::SyncRequest(heads_b).encode(),
        },
    )
    .await
    .expect("send SyncReq");

    // Step 3: Node A receives SyncReq, responds with SyncRes(deltas) over active Noise transport.
    let (req_env, from_b) =
        tokio::time::timeout(std::time::Duration::from_secs(3), env_rx_a.recv())
            .await
            .expect("timed out waiting for SyncReq over Noise XX")
            .expect("channel closed");
    assert_eq!(req_env.data.op, OpCode::SyncReq);
    let remote_heads = match Payload::decode(req_env.data.op, &req_env.data.payload) {
        Payload::SyncRequest(h) => h,
        other => panic!("expected SyncRequest, got {:?}", other),
    };
    let deltas = crdt_a.get_diff(remote_heads).await;
    assert_eq!(deltas.len(), 1);

    tx_a.send_to(
        from_b,
        AimpData {
            v: config::PROTOCOL_VERSION,
            op: OpCode::SyncRes,
            ttl: 2,
            origin_pubkey: id_a.node_id(),
            vclock: BTreeMap::new(),
            payload: Payload::SyncResponse(deltas).encode(),
        },
    )
    .await
    .expect("send SyncRes");

    // Step 4: Node B receives SyncRes, merges signed DagNode, and converges to root_a.
    let (res_env, _) = tokio::time::timeout(std::time::Duration::from_secs(3), env_rx_b.recv())
        .await
        .expect("timed out waiting for SyncRes over Noise XX")
        .expect("channel closed");
    assert_eq!(res_env.data.op, OpCode::SyncRes);
    let nodes = match Payload::decode(res_env.data.op, &res_env.data.payload) {
        Payload::SyncResponse(n) => n,
        other => panic!("expected SyncResponse, got {:?}", other),
    };
    let added = crdt_b.merge_nodes(nodes).await;
    assert_eq!(added, 1);
    assert_eq!(
        crdt_b.get_merkle_root().await,
        root_a,
        "Node B must converge to Node A's Merkle root after unicast Noise XX delta-sync"
    );

    listen_a.abort();
    listen_b.abort();
    drop(crdt_a);
    drop(crdt_b);
    let _ = actor_a.await;
    let _ = actor_b.await;
}
