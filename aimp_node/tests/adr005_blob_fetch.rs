//! Verification plan tests for ADR 005 §4:
//! PinSet vs compact_history, BlobStore GC pinning, and Noise-framed TCP chunked fetch.

use aimp_node::auth::GroupId;
use aimp_node::blob::{BlobStore, BlobTcpClient, BlobTcpServer, DEFAULT_CHUNK_SIZE};
use aimp_node::config;
use aimp_node::crdt::MerkleCrdtEngine;
use aimp_node::crypto::{Identity, SecurityFirewall};
use aimp_node::group::GroupEpochKey;
use std::collections::BTreeMap;
use std::sync::Arc;
use tokio::net::TcpListener;
use tokio::sync::RwLock;

// ---------------------------------------------------------------------------
// ADR 005 Verification: Pinned BlobManifest DAG node survives compact_history
// ---------------------------------------------------------------------------

#[test]
fn pinned_manifest_dag_node_survives_compact_history_beyond_depth() {
    let id = Identity::new();
    let mut engine = MerkleCrdtEngine::with_gc_threshold(None, 50);

    // Append and pin a manifest DAG node at tick 1
    let mut vc = BTreeMap::new();
    vc.insert(hex::encode(id.node_id()), 1);
    let pinned_hash = engine.append_signed_mutation(
        &id,
        SecurityFirewall::hash(b"pinned-manifest"),
        vc.clone(),
        None,
    );
    engine.pin_node(pinned_hash);
    assert!(engine.is_pinned(&pinned_hash));

    // Append an unpinned node at tick 2
    vc.insert(hex::encode(id.node_id()), 2);
    let unpinned_hash = engine.append_signed_mutation(
        &id,
        SecurityFirewall::hash(b"ephemeral-node"),
        vc.clone(),
        None,
    );

    // Push DAG well past DAG_HISTORY_DEPTH (100) so GC runs multiple times
    let total = config::DAG_HISTORY_DEPTH + 60;
    for i in 3..=(total as u64) {
        vc.insert(hex::encode(id.node_id()), i);
        engine.append_signed_mutation(
            &id,
            SecurityFirewall::hash(&i.to_le_bytes()),
            vc.clone(),
            None,
        );
    }
    engine.compact_history();

    assert!(
        engine.arena.contains(&pinned_hash),
        "Pinned manifest node must survive compact_history beyond DAG_HISTORY_DEPTH"
    );
    assert!(
        !engine.arena.contains(&unpinned_hash),
        "Unpinned historical node beyond DAG_HISTORY_DEPTH should be pruned"
    );

    // A newly syncing peer still receives the pinned manifest node in get_vdiff
    let diff = engine.get_vdiff(vec![]);
    assert!(
        diff.iter().any(|n| n.compute_hash() == pinned_hash),
        "Pinned manifest node must remain reachable via get_vdiff"
    );
}

// ---------------------------------------------------------------------------
// BlobStore GC preserves pinned chunks and prunes unpinned chunks
// ---------------------------------------------------------------------------

#[test]
fn blob_store_gc_preserves_pinned_and_prunes_unpinned() {
    let alice = Identity::new();
    let group = GroupId::from_name("media-archive");
    let gek = GroupEpochKey::generate();
    let parents_hash = [0u8; 32];

    let mut store = BlobStore::new();
    let (pinned_manifest, _) = store
        .seal_and_store_blob(
            &gek,
            group,
            1,
            &alice.node_id(),
            &parents_hash,
            &vec![0xABu8; 70_000],
            DEFAULT_CHUNK_SIZE,
            "application/octet-stream",
            true,
        )
        .unwrap();
    let (unpinned_manifest, _) = store
        .seal_and_store_blob(
            &gek,
            group,
            1,
            &alice.node_id(),
            &parents_hash,
            &vec![0xCDu8; 70_000],
            DEFAULT_CHUNK_SIZE,
            "application/octet-stream",
            false,
        )
        .unwrap();

    let pruned = store.gc_unpinned();
    assert!(pruned > unpinned_manifest.chunk_hashes.len());

    // Pinned blob reassembles cleanly; unpinned blob is gone
    let opened = store
        .reassemble_and_open(&pinned_manifest, &gek, &alice.node_id())
        .unwrap();
    assert_eq!(opened.len(), 70_000);
    assert!(store
        .reassemble_and_open(&unpinned_manifest, &gek, &alice.node_id())
        .is_err());
}

// ---------------------------------------------------------------------------
// ADR 005 Verification: Noise-framed TCP chunked fetch for >100KB encrypted blob
// ---------------------------------------------------------------------------

#[tokio::test]
async fn noise_framed_tcp_fetches_multi_chunk_encrypted_blob_end_to_end() {
    let server_id = Arc::new(Identity::new());
    let client_id = Identity::new();
    let outsider_gek = GroupEpochKey::generate();

    let group = GroupId::from_name("bulk-sync");
    let gek = GroupEpochKey::generate();
    let parents_hash = SecurityFirewall::hash(b"manifest-parent");

    // 110 KiB payload (> 65KB UDP limit, split into 4 chunks of 32 KiB)
    let original: Vec<u8> = (0..110_000usize).map(|i| (i % 251) as u8).collect();

    let mut server_store = BlobStore::new();
    let (manifest, enc_manifest) = server_store
        .seal_and_store_blob(
            &gek,
            group,
            3,
            &server_id.node_id(),
            &parents_hash,
            &original,
            DEFAULT_CHUNK_SIZE,
            "application/pdf",
            true,
        )
        .unwrap();
    assert_eq!(manifest.chunk_hashes.len(), 4);
    let manifest_hash = enc_manifest.content_hash;

    let store_arc = Arc::new(RwLock::new(server_store));
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();

    let server_task = tokio::spawn(BlobTcpServer::serve(listener, server_id.clone(), store_arc));

    // Client connects over Noise XX TCP, fetches manifest and all 4 chunks
    let mut client = BlobTcpClient::connect(addr, &client_id)
        .await
        .expect("Noise XX TCP connect");

    let fetched_enc_manifest = client
        .fetch_manifest(manifest_hash)
        .await
        .expect("fetch manifest")
        .expect("manifest must exist");

    // Outsider without GEK cannot open fetched manifest
    assert!(BlobStore::open_manifest(
        &fetched_enc_manifest,
        &outsider_gek,
        &server_id.node_id(),
        &parents_hash
    )
    .is_err());

    let fetched_manifest = BlobStore::open_manifest(
        &fetched_enc_manifest,
        &gek,
        &server_id.node_id(),
        &parents_hash,
    )
    .expect("open manifest with GEK");
    assert_eq!(fetched_manifest, manifest);

    let mut client_store = BlobStore::new();
    let recovered = client
        .fetch_and_open_blob(
            &fetched_manifest,
            &mut client_store,
            &gek,
            &server_id.node_id(),
        )
        .await
        .expect("fetch and decrypt all chunks");

    assert_eq!(recovered, original);
    assert_eq!(client_store.chunk_count(), 4);

    server_task.abort();
}
