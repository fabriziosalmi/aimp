//! Verification plan tests for ADR 004 (Scoped Authorization) and ADR 005 §3
//! (Audience Read capability, X25519 encryption key binding, fail-closed PUBLIC group).

use aimp_node::auth::{
    AuthError, AuthorizationGate, Capability, CapabilitySet, Constraint, EpochBoundary,
    EpochCertificate, GroupId, ResourceId, Scope, SignedEpistemicEdge, SUPPORTED_POLICY_VERSION,
};
use aimp_node::crypto::Identity;
use aimp_node::epistemic::{
    Claim, ClaimKind, InMemoryReputationTracker, KnowledgeGraph, LogOdds, LogOddsBeliefEngine,
    RawEpistemicEdge, Relation, Reputation, ReputationTracker, SemanticFingerprint,
};
use std::collections::BTreeSet;

fn make_claim(origin: [u8; 32], tick: u64, confidence_pct: u8, tag: &[u8]) -> Claim {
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
            data: b"42".to_vec(),
        },
        confidence: LogOdds::from_percent(confidence_pct),
        evidence_source: *blake3::hash(&[tag, b"-src"].concat()).as_bytes(),
        tick,
        correlation_cell: None,
        embedding: None,
        embedding_version: 0,
    }
}

// ---------------------------------------------------------------------------
// ADR 004 Verification 1: K delegated identities with no Originate cert are absent
// ---------------------------------------------------------------------------

#[test]
fn k_reputation_delegated_identities_without_certificate_are_absent_from_belief() {
    let master = Identity::new();
    let group = GroupId::from_name("ops-mesh");
    let res = ResourceId::from_name("temp-sensor-1");
    let scope = Scope::new(group, res);

    let gate = AuthorizationGate::new(master.node_id());
    let snapshot = gate.snapshot_for_epoch(1);

    let mut rep = InMemoryReputationTracker::new();
    rep.set_reputation(&master.node_id(), Reputation::FULL);

    // 10 identities receive reputation via ReputationTracker::delegate, but hold NO EpochCertificate.
    let mut authorized = Vec::new();
    for i in 0..10u8 {
        let id = Identity::new();
        rep.delegate(&master.node_id(), &id.node_id(), Reputation::from_bps(5000));
        let claim = make_claim(id.node_id(), 100, 95, &[b'c', i]);
        let res_auth = snapshot.authorize_claim(claim, scope);
        assert!(matches!(
            res_auth,
            Err(AuthError::Unauthorized {
                capability: Capability::Originate,
                epoch: 1
            })
        ));
        if let Ok(ok_claim) = res_auth {
            authorized.push(ok_claim);
        }
    }

    assert!(authorized.is_empty());
    let graph = KnowledgeGraph::build_from_authorized(&authorized, &[]);
    let engine = LogOddsBeliefEngine::default();
    let belief = engine.compute_authorized(&authorized, &graph, &rep);
    assert!(belief.accepted.is_empty());
    assert!(belief.rejected.is_empty());
    assert!(belief.uncertain.is_empty());
}

// ---------------------------------------------------------------------------
// ADR 004 Verification 2: Out-of-scope maximal-reputation claim is absent, not weight-0
// ---------------------------------------------------------------------------

#[test]
fn out_of_scope_max_reputation_claim_is_absent_and_does_not_alter_beliefs() {
    let master = Identity::new();
    let honest = Identity::new();
    let outsider = Identity::new();

    let group = GroupId::from_name("telemetry");
    let scope_a = Scope::new(group, ResourceId::from_name("sensor-a"));
    let scope_b = Scope::new(group, ResourceId::from_name("sensor-b"));

    let mut gate = AuthorizationGate::new(master.node_id());

    // Honest is authorized on scope_a; outsider is authorized ONLY on scope_b.
    let cert_honest = EpochCertificate::new_signed(
        &master,
        honest.node_id(),
        *honest.noise_static_public.as_bytes(),
        1,
        5,
        CapabilitySet::from_slice(&[Capability::Read, Capability::Originate]),
        BTreeSet::from([scope_a]),
        vec![],
        0,
        None,
    );
    let cert_outsider = EpochCertificate::new_signed(
        &master,
        outsider.node_id(),
        *outsider.noise_static_public.as_bytes(),
        1,
        5,
        CapabilitySet::from_slice(&[Capability::Read, Capability::Originate]),
        BTreeSet::from([scope_b]),
        vec![],
        0,
        None,
    );
    gate.register_certificate(cert_honest).unwrap();
    gate.register_certificate(cert_outsider).unwrap();

    let snap = gate.snapshot_for_epoch(1);
    let mut rep = InMemoryReputationTracker::new();
    rep.set_reputation(&honest.node_id(), Reputation::FULL);
    rep.set_reputation(&outsider.node_id(), Reputation::FULL);

    let c_honest = make_claim(honest.node_id(), 1, 95, b"honest-a");
    let c_outsider = make_claim(outsider.node_id(), 1, 5, b"outsider-a");

    let auth_honest = snap.authorize_claim(c_honest, scope_a).unwrap();
    assert!(snap.authorize_claim(c_outsider, scope_a).is_err());

    let authorized = vec![auth_honest];
    let graph = KnowledgeGraph::build_from_authorized(&authorized, &[]);
    let engine = LogOddsBeliefEngine::default();
    let belief = engine.compute_authorized(&authorized, &graph, &rep);
    assert_eq!(belief.accepted, vec![0]);
    assert!(belief.rejected.is_empty());
}

// ---------------------------------------------------------------------------
// ADR 004 Verification 3: Back-dating claim.tick into an expired cert window fails
// ---------------------------------------------------------------------------

#[test]
fn backdating_claim_tick_into_expired_certificate_window_has_no_effect() {
    let master = Identity::new();
    let agent = Identity::new();
    let scope = Scope::new(GroupId::from_name("g1"), ResourceId::from_name("r1"));

    let mut gate = AuthorizationGate::new(master.node_id());
    // Certificate valid ONLY for epochs 1..=2.
    let cert = EpochCertificate::new_signed(
        &master,
        agent.node_id(),
        *agent.noise_static_public.as_bytes(),
        1,
        2,
        CapabilitySet::from_slice(&[Capability::Originate]),
        BTreeSet::from([scope]),
        vec![],
        0,
        None,
    );
    gate.register_certificate(cert).unwrap();

    // Epoch boundary beacon advances to epoch 5.
    let boundary = EpochBoundary::new_signed(&master, 5, None);
    assert!(boundary.verify_signature(&master.node_id()));

    // Agent back-dates claim.tick = 1 (inside expired window), evaluated at boundary.epoch = 5.
    let backdated = make_claim(agent.node_id(), 1, 90, b"backdated");
    assert!(gate
        .authorize_claim(backdated, scope, boundary.epoch)
        .is_err());

    // Inside epoch 2, the same certificate authorizes the claim.
    let valid_claim = make_claim(agent.node_id(), 999_999, 90, b"in-window");
    assert!(gate.authorize_claim(valid_claim, scope, 2).is_ok());
}

// ---------------------------------------------------------------------------
// ADR 004 Verification 4: Strict attenuation across all 5 dimensions
// ---------------------------------------------------------------------------

#[test]
fn delegate_cannot_widen_certificate_in_any_dimension() {
    let master = Identity::new();
    let delegate = Identity::new();
    let leaf = Identity::new();

    let g1 = GroupId::from_name("g1");
    let s1 = Scope::new(g1, ResourceId::from_name("r1"));
    let s2 = Scope::new(g1, ResourceId::from_name("r2"));

    let parent = EpochCertificate::new_signed(
        &master,
        delegate.node_id(),
        *delegate.noise_static_public.as_bytes(),
        10,
        5, // epochs 10..=14
        CapabilitySet::from_slice(&[
            Capability::Read,
            Capability::Originate,
            Capability::Delegate,
        ]),
        BTreeSet::from([s1]),
        vec![Constraint::MaxActsPerEpoch(10)],
        2,
        None,
    );
    let parent_hash = parent.content_hash();

    // 1. Widening capabilities (adding Corroborate) -> rejected in snapshot
    let wide_caps = EpochCertificate::new_signed(
        &delegate,
        leaf.node_id(),
        *leaf.noise_static_public.as_bytes(),
        10,
        5,
        CapabilitySet::from_slice(&[Capability::Originate, Capability::Corroborate]),
        BTreeSet::from([s1]),
        vec![Constraint::MaxActsPerEpoch(5)],
        1,
        Some(parent_hash),
    );

    // 2. Widening scope (adding s2) -> rejected
    let wide_scope = EpochCertificate::new_signed(
        &delegate,
        leaf.node_id(),
        *leaf.noise_static_public.as_bytes(),
        10,
        5,
        CapabilitySet::from_slice(&[Capability::Originate]),
        BTreeSet::from([s1, s2]),
        vec![Constraint::MaxActsPerEpoch(5)],
        1,
        Some(parent_hash),
    );

    // 3. Relaxing constraint (MaxActsPerEpoch 20 > 10) -> rejected
    let wide_constraint = EpochCertificate::new_signed(
        &delegate,
        leaf.node_id(),
        *leaf.noise_static_public.as_bytes(),
        10,
        5,
        CapabilitySet::from_slice(&[Capability::Originate]),
        BTreeSet::from([s1]),
        vec![Constraint::MaxActsPerEpoch(20)],
        1,
        Some(parent_hash),
    );

    // 4. Not decrementing delegation_depth (2 >= 2) -> rejected
    let wide_depth = EpochCertificate::new_signed(
        &delegate,
        leaf.node_id(),
        *leaf.noise_static_public.as_bytes(),
        10,
        5,
        CapabilitySet::from_slice(&[Capability::Originate]),
        BTreeSet::from([s1]),
        vec![Constraint::MaxActsPerEpoch(5)],
        2,
        Some(parent_hash),
    );

    // 5. Widening validity window (10..=15 > 10..=14) -> rejected
    let wide_window = EpochCertificate::new_signed(
        &delegate,
        leaf.node_id(),
        *leaf.noise_static_public.as_bytes(),
        10,
        6,
        CapabilitySet::from_slice(&[Capability::Originate]),
        BTreeSet::from([s1]),
        vec![Constraint::MaxActsPerEpoch(5)],
        1,
        Some(parent_hash),
    );

    for bad in [
        wide_caps,
        wide_scope,
        wide_constraint,
        wide_depth,
        wide_window,
    ] {
        let mut gate = AuthorizationGate::new(master.node_id());
        gate.register_certificate(parent.clone()).unwrap();
        gate.register_certificate(bad).unwrap();
        let snap = gate.snapshot_for_epoch(10);
        let claim = make_claim(leaf.node_id(), 1, 90, b"leaf-bad");
        assert!(snap.authorize_claim(claim, s1).is_err());
    }

    // Properly attenuated child succeeds!
    let good_child = EpochCertificate::new_signed(
        &delegate,
        leaf.node_id(),
        *leaf.noise_static_public.as_bytes(),
        11,
        3, // 11..=13 inside 10..=14
        CapabilitySet::from_slice(&[Capability::Originate]),
        BTreeSet::from([s1]),
        vec![Constraint::MaxActsPerEpoch(5)],
        1,
        Some(parent_hash),
    );
    let mut gate = AuthorizationGate::new(master.node_id());
    gate.register_certificate(parent).unwrap();
    gate.register_certificate(good_child).unwrap();
    let claim = make_claim(leaf.node_id(), 1, 90, b"leaf-good");
    assert!(gate.authorize_claim(claim, s1, 12).is_ok());
}

// ---------------------------------------------------------------------------
// ADR 004 Verification 5: Unattributed / unauthorized Supports edge rejected
// ---------------------------------------------------------------------------

#[test]
fn unauthorized_or_tampered_supports_edge_is_rejected() {
    let master = Identity::new();
    let verifier = Identity::new();
    let reader_only = Identity::new();
    let scope = Scope::new(GroupId::from_name("g1"), ResourceId::from_name("r1"));

    let mut gate = AuthorizationGate::new(master.node_id());
    gate.register_certificate(EpochCertificate::new_signed(
        &master,
        verifier.node_id(),
        *verifier.noise_static_public.as_bytes(),
        1,
        5,
        CapabilitySet::from_slice(&[Capability::Corroborate]),
        BTreeSet::from([scope]),
        vec![],
        0,
        None,
    ))
    .unwrap();
    gate.register_certificate(EpochCertificate::new_signed(
        &master,
        reader_only.node_id(),
        *reader_only.noise_static_public.as_bytes(),
        1,
        5,
        CapabilitySet::from_slice(&[Capability::Read]),
        BTreeSet::from([scope]),
        vec![],
        0,
        None,
    ))
    .unwrap();

    let raw_edge = RawEpistemicEdge {
        from_hash: [1u8; 32],
        from_fingerprint: SemanticFingerprint {
            primary: [1u8; 16],
            secondary: 1,
        },
        to_hash: [2u8; 32],
        to_fingerprint: SemanticFingerprint {
            primary: [2u8; 16],
            secondary: 1,
        },
        relation: Relation::Supports,
        strength: Reputation::from_bps(8000),
    };

    // Reader-only cannot corroborate
    let bad_author_edge = SignedEpistemicEdge::new_signed(&reader_only, raw_edge.clone());
    assert!(matches!(
        gate.authorize_edge(bad_author_edge, scope, 1),
        Err(AuthError::Unauthorized {
            capability: Capability::Corroborate,
            epoch: 1
        })
    ));

    // Tampered signature is rejected
    let mut tampered = SignedEpistemicEdge::new_signed(&verifier, raw_edge.clone());
    tampered.edge.strength = Reputation::from_bps(1000);
    assert_eq!(
        gate.authorize_edge(tampered, scope, 1).unwrap_err(),
        AuthError::InvalidSignature
    );

    // Valid signed edge by Corroborate holder succeeds
    let valid_edge = SignedEpistemicEdge::new_signed(&verifier, raw_edge);
    assert!(gate.authorize_edge(valid_edge, scope, 1).is_ok());
}

// ---------------------------------------------------------------------------
// ADR 004 Verification 6: Arrival-order independence (permutation test)
// ---------------------------------------------------------------------------

#[test]
fn authorization_set_is_identical_under_any_certificate_arrival_order() {
    let master = Identity::new();
    let mid = Identity::new();
    let leaf = Identity::new();
    let scope = Scope::new(
        GroupId::from_name("g-perm"),
        ResourceId::from_name("r-perm"),
    );

    let c_mid = EpochCertificate::new_signed(
        &master,
        mid.node_id(),
        *mid.noise_static_public.as_bytes(),
        1,
        10,
        CapabilitySet::from_slice(&[
            Capability::Read,
            Capability::Originate,
            Capability::Delegate,
        ]),
        BTreeSet::from([scope]),
        vec![],
        2,
        None,
    );
    let c_leaf = EpochCertificate::new_signed(
        &mid,
        leaf.node_id(),
        *leaf.noise_static_public.as_bytes(),
        1,
        10,
        CapabilitySet::from_slice(&[Capability::Read, Capability::Originate]),
        BTreeSet::from([scope]),
        vec![],
        1,
        Some(c_mid.content_hash()),
    );

    // Order A: parent then child
    let mut gate_a = AuthorizationGate::new(master.node_id());
    gate_a.register_certificate(c_mid.clone()).unwrap();
    gate_a.register_certificate(c_leaf.clone()).unwrap();

    // Order B: child BEFORE parent
    let mut gate_b = AuthorizationGate::new(master.node_id());
    gate_b.register_certificate(c_leaf).unwrap();
    gate_b.register_certificate(c_mid).unwrap();

    let snap_a = gate_a.snapshot_for_epoch(5);
    let snap_b = gate_b.snapshot_for_epoch(5);
    assert_eq!(snap_a, snap_b);
    assert_eq!(snap_a.subject_count(), 2);
}

// ---------------------------------------------------------------------------
// ADR 005 §3 & Q3: Read-only vs Originate, group_readers, PUBLIC opt-in, unknown policy fail-closed
// ---------------------------------------------------------------------------

#[test]
fn read_only_cannot_originate_and_public_group_is_opt_in_only() {
    let master = Identity::new();
    let reader = Identity::new();
    let private_group = GroupId::from_name("secret-tribe");
    let private_scope = Scope::new(private_group, ResourceId::from_name("feed"));
    let public_scope = Scope::new(GroupId::PUBLIC, ResourceId::from_name("feed"));

    let mut gate = AuthorizationGate::new(master.node_id());
    let cert_read = EpochCertificate::new_signed(
        &master,
        reader.node_id(),
        *reader.noise_static_public.as_bytes(),
        1,
        5,
        CapabilitySet::from_slice(&[Capability::Read]),
        BTreeSet::from([private_scope]),
        vec![],
        0,
        None,
    );
    let cert_public = EpochCertificate::new_signed(
        &master,
        reader.node_id(),
        *reader.noise_static_public.as_bytes(),
        1,
        5,
        CapabilitySet::from_slice(&[Capability::Read, Capability::Originate]),
        BTreeSet::from([public_scope]),
        vec![],
        0,
        None,
    );
    gate.register_certificate(cert_read).unwrap();
    gate.register_certificate(cert_public).unwrap();

    // Default gate: reader can read private_group and appears in group_readers with its X25519 key
    let snap = gate.snapshot_for_epoch(1);
    assert!(snap.can_read(&reader.node_id(), &private_group));
    let readers = snap.group_readers(&private_group);
    assert_eq!(
        readers.get(&reader.node_id()),
        Some(reader.noise_static_public.as_bytes())
    );

    // Reader cannot originate on private_scope
    let c_priv = make_claim(reader.node_id(), 1, 90, b"priv");
    assert!(snap.authorize_claim(c_priv, private_scope).is_err());

    // Default gate rejects GroupId::PUBLIC even with a valid certificate (fail-closed)
    assert!(!snap.can_read(&reader.node_id(), &GroupId::PUBLIC));
    let c_pub = make_claim(reader.node_id(), 1, 90, b"pub");
    assert_eq!(
        snap.authorize_claim(c_pub.clone(), public_scope)
            .unwrap_err(),
        AuthError::PublicGroupDisabled
    );

    // Opt-in gate admits GroupId::PUBLIC
    let gate_pub = gate.with_public_group(true);
    let snap_pub = gate_pub.snapshot_for_epoch(1);
    assert!(snap_pub.can_read(&reader.node_id(), &GroupId::PUBLIC));
    assert!(snap_pub.authorize_claim(c_pub, public_scope).is_ok());

    // Unknown policy_version fails closed on registration
    let mut future_cert = EpochCertificate::new_signed(
        &master,
        reader.node_id(),
        *reader.noise_static_public.as_bytes(),
        1,
        5,
        CapabilitySet::from_slice(&[Capability::Read]),
        BTreeSet::from([private_scope]),
        vec![],
        0,
        None,
    );
    future_cert.policy_version = SUPPORTED_POLICY_VERSION + 1;
    let mut gate2 = AuthorizationGate::new(master.node_id());
    assert_eq!(
        gate2.register_certificate(future_cert),
        Err(AuthError::UnsupportedPolicyVersion(
            SUPPORTED_POLICY_VERSION + 1
        ))
    );
}
