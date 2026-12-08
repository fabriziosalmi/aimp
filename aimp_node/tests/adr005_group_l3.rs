//! Verification plan tests for ADR 005 §1–§2:
//! Group Epoch Encryption (HPKE RFC 9180 + ChaCha20Poly1305 AAD) and Scoped L3.

use aimp_node::auth::{
    AuthorizationGate, Capability, CapabilitySet, EpochCertificate, GroupId, ResourceId, Scope,
};
use aimp_node::crdt::{DagNode, MerkleCrdtEngine};
use aimp_node::crypto::{Identity, SecurityFirewall};
use aimp_node::epistemic::{
    Claim, ClaimKind, LogOdds, LogOddsBeliefEngine, Reputation, SemanticFingerprint,
};
use aimp_node::group::{
    EncryptedPayload, GroupCryptoError, GroupEpochKey, GroupKeyBundle, ScopedEpistemicDomain,
};
use aimp_node::semantic_topology::QuantizedEmbedding;
use std::collections::{BTreeMap, BTreeSet};

fn make_claim_with_embedding(
    origin: [u8; 32],
    tick: u64,
    confidence_pct: u8,
    tag: &[u8],
    embedding: QuantizedEmbedding,
) -> Claim {
    let hash = *blake3::hash(tag).as_bytes();
    let mut primary = [0u8; 16];
    primary.copy_from_slice(&hash[..16]);
    Claim {
        id: hash,
        fingerprint: SemanticFingerprint {
            primary,
            secondary: 1,
        },
        origin,
        kind: ClaimKind::Observation {
            sensor_type: 1,
            data: tag.to_vec(),
        },
        confidence: LogOdds::from_percent(confidence_pct),
        evidence_source: *blake3::hash(&[tag, b"-src"].concat()).as_bytes(),
        tick,
        correlation_cell: None,
        embedding: Some(embedding),
        embedding_version: 1,
    }
}

// ---------------------------------------------------------------------------
// ADR 005 Verification 1 & 2:
// - Relay without Read replicates DAG and converges Merkle root without decrypting
// - Two group members decrypt Claims + SimHash and converge to bit-identical beliefs
// ---------------------------------------------------------------------------

#[test]
fn relay_replicates_without_decrypting_while_members_converge_scoped_l3() {
    let master = Identity::new();
    let alice = Identity::new();
    let bob = Identity::new();
    let relay = Identity::new(); // No Read certificate for the group

    let group = GroupId::from_name("tribe-alpha");
    let scope = Scope::new(group, ResourceId::from_name("intel-feed"));

    let mut gate = AuthorizationGate::new(master.node_id());
    for member in [&alice, &bob] {
        gate.register_certificate(EpochCertificate::new_signed(
            &master,
            member.node_id(),
            *member.noise_static_public.as_bytes(),
            1,
            5,
            CapabilitySet::from_slice(&[Capability::Read, Capability::Originate]),
            BTreeSet::from([scope]),
            vec![],
            0,
            None,
        ))
        .unwrap();
    }

    let auth_e1 = gate.snapshot_for_epoch(1);
    let readers = auth_e1.group_readers(&group);
    assert_eq!(readers.len(), 2);
    assert!(!readers.contains_key(&relay.node_id()));

    // Issue GEK and HPKE bundle for epoch 1
    let gek_e1 = GroupEpochKey::generate();
    let bundle_e1 = GroupKeyBundle::new_signed(&master, group, 1, &gek_e1, &readers).unwrap();
    assert!(bundle_e1.verify_signature());

    // Relay cannot unwrap GEK
    assert_eq!(
        bundle_e1.unwrap_for(&relay).err(),
        Some(GroupCryptoError::RecipientNotFound)
    );

    // Alice and Bob both install the key bundle into their isolated L3 domains
    let mut domain_alice = ScopedEpistemicDomain::default();
    let mut domain_bob = ScopedEpistemicDomain::default();
    let mut domain_relay = ScopedEpistemicDomain::default();
    domain_alice.install_key_bundle(&bundle_e1, &alice).unwrap();
    domain_bob.install_key_bundle(&bundle_e1, &bob).unwrap();
    assert!(domain_relay.install_key_bundle(&bundle_e1, &relay).is_err());

    for d in [&mut domain_alice, &mut domain_bob] {
        d.reputation_mut(group)
            .set_reputation(&alice.node_id(), Reputation::FULL);
        d.reputation_mut(group)
            .set_reputation(&bob.node_id(), Reputation::FULL);
    }

    // Alice and Bob each seal a claim with nearby SimHash embeddings (distance = 2 bits -> Supports edge)
    let emb_a = QuantizedEmbedding::new([0xAAAA_AAAA_AAAA_AAAA, 0, 0, 0]);
    let emb_b = QuantizedEmbedding::new([0xAAAA_AAAA_AAAA_AAA9, 0, 0, 0]); // 1 bit flip
    let claim_a = make_claim_with_embedding(alice.node_id(), 1, 80, b"claim-a", emb_a);
    let claim_b = make_claim_with_embedding(bob.node_id(), 2, 80, b"claim-b", emb_b);

    let parents_hash = [0u8; 32];
    let enc_a =
        EncryptedPayload::seal_claim(&gek_e1, group, 1, &alice.node_id(), &parents_hash, &claim_a)
            .unwrap();
    let enc_b =
        EncryptedPayload::seal_claim(&gek_e1, group, 1, &bob.node_id(), &parents_hash, &claim_b)
            .unwrap();

    // Verify no plaintext or SimHash leaks in the ciphertext
    assert!(
        !enc_a.ciphertext.windows(7).any(|w| w == b"claim-a"),
        "Plaintext tag leaked into ciphertext"
    );

    // Relay can replicate signed DagNodes carrying only content_hash and converge Merkle root
    let mut vc_a = BTreeMap::new();
    vc_a.insert(hex::encode(alice.node_id()), 1);
    let dag_a = DagNode::new_signed(
        smallvec::smallvec![],
        &alice,
        enc_a.content_hash,
        vc_a,
        None,
    );
    assert!(dag_a.verify_signature());

    let mut engine_alice = MerkleCrdtEngine::default();
    let mut engine_relay = MerkleCrdtEngine::default();
    let h_a = dag_a.compute_hash();
    engine_alice.arena.insert(h_a, dag_a.clone());
    engine_alice.heads.insert(h_a);
    engine_alice.invalidate_root();
    engine_relay.arena.insert(h_a, dag_a);
    engine_relay.heads.insert(h_a);
    engine_relay.invalidate_root();
    assert_eq!(
        engine_alice.get_merkle_root(),
        engine_relay.get_merkle_root()
    );

    // Relay cannot ingest the encrypted claim into L3
    assert_eq!(
        domain_relay.ingest_encrypted_claim(
            &enc_a,
            &alice.node_id(),
            &parents_hash,
            scope,
            &auth_e1
        ),
        Err(GroupCryptoError::MissingGroupKey)
    );

    // Both Alice and Bob ingest both encrypted claims and converge to identical L3 beliefs
    for d in [&mut domain_alice, &mut domain_bob] {
        d.ingest_encrypted_claim(&enc_a, &alice.node_id(), &parents_hash, scope, &auth_e1)
            .unwrap();
        d.ingest_encrypted_claim(&enc_b, &bob.node_id(), &parents_hash, scope, &auth_e1)
            .unwrap();
    }

    let engine = LogOddsBeliefEngine::default();
    let belief_alice = domain_alice.compute_group_beliefs(&group, &engine);
    let belief_bob = domain_bob.compute_group_beliefs(&group, &engine);
    assert_eq!(belief_alice.accepted, belief_bob.accepted);
    assert_eq!(belief_alice.rejected, belief_bob.rejected);
    assert_eq!(belief_alice.uncertain, belief_bob.uncertain);
    assert!(
        !belief_alice.accepted.is_empty(),
        "Corroborated SimHash claims inside the group should reach acceptance"
    );
}

// ---------------------------------------------------------------------------
// ADR 005 Verification 3: Removed member cannot decrypt epoch + 1 payloads
// ---------------------------------------------------------------------------

#[test]
fn removed_member_cannot_decrypt_next_epoch_after_key_rotation() {
    let master = Identity::new();
    let alice = Identity::new();
    let bob_removed = Identity::new();
    let group = GroupId::from_name("rotating-group");
    let scope = Scope::new(group, ResourceId::from_name("ops"));

    let mut gate = AuthorizationGate::new(master.node_id());
    // Alice valid for epochs 1..=2
    gate.register_certificate(EpochCertificate::new_signed(
        &master,
        alice.node_id(),
        *alice.noise_static_public.as_bytes(),
        1,
        2,
        CapabilitySet::from_slice(&[Capability::Read, Capability::Originate]),
        BTreeSet::from([scope]),
        vec![],
        0,
        None,
    ))
    .unwrap();
    // Bob valid ONLY for epoch 1 (non-renewal revokes Bob at epoch 2)
    gate.register_certificate(EpochCertificate::new_signed(
        &master,
        bob_removed.node_id(),
        *bob_removed.noise_static_public.as_bytes(),
        1,
        1,
        CapabilitySet::from_slice(&[Capability::Read]),
        BTreeSet::from([scope]),
        vec![],
        0,
        None,
    ))
    .unwrap();

    // Epoch 1: both Alice and Bob receive GEK_1
    let snap1 = gate.snapshot_for_epoch(1);
    let gek1 = GroupEpochKey::generate();
    let bundle1 =
        GroupKeyBundle::new_signed(&master, group, 1, &gek1, &snap1.group_readers(&group)).unwrap();
    assert!(bundle1.unwrap_for(&alice).is_ok());
    assert!(bundle1.unwrap_for(&bob_removed).is_ok());

    // Epoch 2: only Alice is in group_readers; Bob is omitted from bundle2
    let snap2 = gate.snapshot_for_epoch(2);
    let gek2 = GroupEpochKey::generate();
    let bundle2 =
        GroupKeyBundle::new_signed(&master, group, 2, &gek2, &snap2.group_readers(&group)).unwrap();
    assert!(bundle2.unwrap_for(&alice).is_ok());
    assert_eq!(
        bundle2.unwrap_for(&bob_removed).err(),
        Some(GroupCryptoError::RecipientNotFound)
    );

    // Epoch 2 payload sealed under gek2 cannot be opened with Bob's stale gek1
    let parents_hash = SecurityFirewall::hash(b"parent-1");
    let enc2 = EncryptedPayload::seal(
        &gek2,
        group,
        2,
        &alice.node_id(),
        &parents_hash,
        b"epoch-2-secret",
    )
    .unwrap();
    assert_eq!(
        enc2.open(&gek1, &alice.node_id(), &parents_hash),
        Err(GroupCryptoError::AeadFailed)
    );
    assert_eq!(
        enc2.open(&gek2, &alice.node_id(), &parents_hash).unwrap(),
        b"epoch-2-secret"
    );
}

// ---------------------------------------------------------------------------
// ADR 005 Verification 6: Tampering with group_id, epoch, or parents fails AAD
// ---------------------------------------------------------------------------

#[test]
fn tampering_with_aad_context_fails_even_with_valid_gek() {
    let alice = Identity::new();
    let group_a = GroupId::from_name("group-a");
    let group_b = GroupId::from_name("group-b");
    let gek = GroupEpochKey::generate();
    let parents_hash = SecurityFirewall::hash(b"p1");

    let enc = EncryptedPayload::seal(
        &gek,
        group_a,
        7,
        &alice.node_id(),
        &parents_hash,
        b"confidential-decision",
    )
    .unwrap();

    // Valid context opens cleanly
    assert_eq!(
        enc.open(&gek, &alice.node_id(), &parents_hash).unwrap(),
        b"confidential-decision"
    );

    // Tampered group_id fails AAD
    let mut bad_group = enc.clone();
    bad_group.group_id = group_b;
    assert_eq!(
        bad_group.open(&gek, &alice.node_id(), &parents_hash),
        Err(GroupCryptoError::AeadFailed)
    );

    // Tampered epoch fails AAD
    let mut bad_epoch = enc.clone();
    bad_epoch.epoch = 8;
    assert_eq!(
        bad_epoch.open(&gek, &alice.node_id(), &parents_hash),
        Err(GroupCryptoError::AeadFailed)
    );

    // Tampered parents_hash fails AAD
    let wrong_parents = SecurityFirewall::hash(b"p2");
    assert_eq!(
        enc.open(&gek, &alice.node_id(), &wrong_parents),
        Err(GroupCryptoError::AeadFailed)
    );

    // Tampered origin_pubkey fails AAD
    let bob = Identity::new();
    assert_eq!(
        enc.open(&gek, &bob.node_id(), &parents_hash),
        Err(GroupCryptoError::AeadFailed)
    );
}
