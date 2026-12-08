//! AIMP v0.6.0 — Scoped Authorization & Audience Certificates (ADR 004 + ADR 005)
//!
//! Authorization is a fail-closed gate evaluated before epistemic belief
//! formation. A signature proves *who* produced an act; an `EpochCertificate`
//! chain rooted at the mesh master key proves *what* that identity was entitled
//! to do (`Read`, `Originate`, `Corroborate`, `Aggregate`, `Delegate`), over
//! *which* `(GroupId, ResourceId)` scopes, and during *which* epochs.
//!
//! ## Core invariants
//! 1. **Gate, not weight**: unauthorized claims are absent from belief formation
//!    (enforced at the type level via [`AuthorizedClaim`]).
//! 2. **Strict attenuation**: delegated certificates may only narrow or preserve
//!    capabilities, scope, constraints, delegation depth, and validity window.
//! 3. **Order independence**: [`AuthorizationGate::snapshot_for_epoch`] is a pure
//!    function of the set of registered certificates, producing identical results
//!    under any arrival permutation (including child-before-parent delivery).
//! 4. **Fail-closed public group**: [`GroupId::PUBLIC`] is rejected unless
//!    explicitly enabled in the gate configuration (ADR 005).

use crate::crypto::Identity;
use crate::epistemic::{Claim, RawEpistemicEdge, Relation};
use crate::protocol::{Hash32, NodeId};
use ed25519_dalek::{Signature, Verifier, VerifyingKey};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use thiserror::Error;

/// Current supported certificate policy version (fail-closed on unknown versions).
pub const SUPPORTED_POLICY_VERSION: u16 = 1;

const CERT_SIG_DOMAIN: &[u8] = b"aimp.epoch_cert.sig.v1";
const BOUNDARY_SIG_DOMAIN: &[u8] = b"aimp.epoch_boundary.sig.v1";
const EDGE_SIG_DOMAIN: &[u8] = b"aimp.epistemic_edge.sig.v1";
const GROUP_ID_DOMAIN: &[u8] = b"aimp.group_id.v1";
const RESOURCE_ID_DOMAIN: &[u8] = b"aimp.resource_id.v1";

/// Errors returned by certificate validation and the authorization gate.
#[derive(Error, Debug, Clone, PartialEq, Eq)]
pub enum AuthError {
    #[error("Unsupported certificate policy version: {0}")]
    UnsupportedPolicyVersion(u16),
    #[error("Certificate validity window must be at least 1 epoch")]
    ZeroValidityWindow,
    #[error("Invalid Ed25519 signature")]
    InvalidSignature,
    #[error("Public group traffic is disabled (opt-in required)")]
    PublicGroupDisabled,
    #[error("Subject is not authorized for {capability:?} on scope in epoch {epoch}")]
    Unauthorized { capability: Capability, epoch: u64 },
    #[error("Constraint violation: {0}")]
    ConstraintViolation(&'static str),
}

/// 32-byte identifier for an audience / encryption group (ADR 005).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct GroupId(#[serde(with = "serde_bytes")] pub [u8; 32]);

impl GroupId {
    /// Well-known public group (unencrypted payloads, opt-in only).
    pub const PUBLIC: Self = Self([0u8; 32]);

    /// Derive a deterministic `GroupId` from a human-readable name.
    pub fn from_name(name: &str) -> Self {
        let mut h = blake3::Hasher::new();
        h.update(GROUP_ID_DOMAIN);
        h.update(name.as_bytes());
        Self(*h.finalize().as_bytes())
    }

    pub fn is_public(&self) -> bool {
        *self == Self::PUBLIC
    }
}

/// 32-byte identifier for a scoped resource within a group (ADR 004).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct ResourceId(#[serde(with = "serde_bytes")] pub [u8; 32]);

impl ResourceId {
    /// Derive a deterministic `ResourceId` from a human-readable name.
    pub fn from_name(name: &str) -> Self {
        let mut h = blake3::Hasher::new();
        h.update(RESOURCE_ID_DOMAIN);
        h.update(name.as_bytes());
        Self(*h.finalize().as_bytes())
    }
}

/// A `(GroupId, ResourceId)` pair targeted by a certificate or act.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct Scope {
    pub group_id: GroupId,
    pub resource: ResourceId,
}

impl Scope {
    pub fn new(group_id: GroupId, resource: ResourceId) -> Self {
        Self { group_id, resource }
    }
}

/// Distinct protocol capabilities governed by `EpochCertificate` (ADR 004 + ADR 005).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[repr(u8)]
pub enum Capability {
    /// Decrypt group epoch keys and read group payloads (ADR 005).
    Read = 1 << 0,
    /// Originate claims (`Observation`, `Inference`, `Intent`) over a scope.
    Originate = 1 << 1,
    /// Emit signed `Supports` / `Contradicts` edges over a target scope.
    Corroborate = 1 << 2,
    /// Publish `Summary` claims over L2.
    Aggregate = 1 << 3,
    /// Issue attenuated child certificates to other keys.
    Delegate = 1 << 4,
}

/// Compact deterministic bitset of [`Capability`] flags.
#[derive(
    Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize,
)]
pub struct CapabilitySet(pub u8);

impl CapabilitySet {
    pub const EMPTY: Self = Self(0);
    pub const ALL: Self = Self(
        (Capability::Read as u8)
            | (Capability::Originate as u8)
            | (Capability::Corroborate as u8)
            | (Capability::Aggregate as u8)
            | (Capability::Delegate as u8),
    );

    pub fn from_slice(caps: &[Capability]) -> Self {
        let mut bits = 0u8;
        for c in caps {
            bits |= *c as u8;
        }
        Self(bits)
    }

    pub fn contains(&self, cap: Capability) -> bool {
        (self.0 & (cap as u8)) != 0
    }

    pub fn insert(&mut self, cap: Capability) {
        self.0 |= cap as u8;
    }

    /// Returns true iff every capability in `self` is also present in `parent`.
    pub fn is_subset_of(&self, parent: Self) -> bool {
        (self.0 & !parent.0) == 0
    }
}

/// Closed set of deterministic certificate constraints (ADR 004 §6).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub enum Constraint {
    /// Maximum number of authorized acts per epoch.
    MaxActsPerEpoch(u32),
    /// Maximum topological hops from the issuing authority.
    MaxTopologicalDistance(u8),
    /// Restricts validity to a sub-window `[start_offset, end_offset]` within each epoch.
    EpochSubWindow { start_offset: u64, end_offset: u64 },
}

/// Time-bounded, master-rooted certificate binding an ephemeral signing key and
/// X25519 encryption key to capabilities, scopes, and constraints.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct EpochCertificate {
    /// Ephemeral Ed25519 public key of the authorized subject.
    #[serde(with = "serde_bytes")]
    pub subject: NodeId,
    /// Ephemeral X25519 public key of the subject for HPKE group key-wrap (ADR 005).
    #[serde(with = "serde_bytes")]
    pub encryption_pubkey: [u8; 32],
    /// Ed25519 public key of the issuer (master key or a delegate holding `Delegate`).
    #[serde(with = "serde_bytes")]
    pub issuer: NodeId,
    /// First epoch of validity (inclusive).
    pub epoch: u64,
    /// Number of valid epochs (>= 1). Valid for `[epoch, epoch + valid_epochs - 1]`.
    pub valid_epochs: u64,
    /// Authorized capability bitset.
    pub capabilities: CapabilitySet,
    /// Authorized `(GroupId, ResourceId)` scopes.
    pub scope: BTreeSet<Scope>,
    /// Closed list of typed constraints (accumulated monotonically down delegation chains).
    pub constraints: Vec<Constraint>,
    /// Remaining delegation depth; 0 means may not delegate further.
    pub delegation_depth: u8,
    /// Hash of the issuer's own certificate, or `None` for master-issued root certs.
    pub parent: Option<Hash32>,
    /// Policy version gating constraint semantics (fail-closed on unknown versions).
    pub policy_version: u16,
    /// Ed25519 signature by `issuer` over [`Self::signing_digest`].
    #[serde(with = "serde_bytes")]
    pub signature: [u8; 64],
}

impl EpochCertificate {
    /// Construct and sign an `EpochCertificate` using the issuer's [`Identity`].
    #[allow(clippy::too_many_arguments)]
    pub fn new_signed(
        issuer_identity: &Identity,
        subject: NodeId,
        encryption_pubkey: [u8; 32],
        epoch: u64,
        valid_epochs: u64,
        capabilities: CapabilitySet,
        scope: BTreeSet<Scope>,
        constraints: Vec<Constraint>,
        delegation_depth: u8,
        parent: Option<Hash32>,
    ) -> Self {
        let mut cert = Self {
            subject,
            encryption_pubkey,
            issuer: issuer_identity.node_id(),
            epoch,
            valid_epochs,
            capabilities,
            scope,
            constraints,
            delegation_depth,
            parent,
            policy_version: SUPPORTED_POLICY_VERSION,
            signature: [0u8; 64],
        };
        let digest = cert.signing_digest();
        cert.signature = issuer_identity.sign_bytes(&digest);
        cert
    }

    /// Inclusive last epoch of validity, saturating on overflow.
    pub fn end_epoch(&self) -> u64 {
        if self.valid_epochs == 0 {
            return self.epoch;
        }
        self.epoch.saturating_add(self.valid_epochs - 1)
    }

    /// Returns true iff `epoch` falls inside this certificate's validity window.
    pub fn covers_epoch(&self, epoch: u64) -> bool {
        self.valid_epochs >= 1 && epoch >= self.epoch && epoch <= self.end_epoch()
    }

    /// Canonical domain-separated BLAKE3 digest covered by `self.signature`.
    pub fn signing_digest(&self) -> Hash32 {
        let mut h = blake3::Hasher::new();
        h.update(CERT_SIG_DOMAIN);
        h.update(&self.subject);
        h.update(&self.encryption_pubkey);
        h.update(&self.issuer);
        h.update(&self.epoch.to_le_bytes());
        h.update(&self.valid_epochs.to_le_bytes());
        h.update(&[self.capabilities.0]);
        h.update(&(self.scope.len() as u32).to_le_bytes());
        for s in &self.scope {
            h.update(&s.group_id.0);
            h.update(&s.resource.0);
        }
        h.update(&(self.constraints.len() as u32).to_le_bytes());
        for c in &self.constraints {
            match c {
                Constraint::MaxActsPerEpoch(n) => {
                    h.update(&[1u8]);
                    h.update(&n.to_le_bytes());
                }
                Constraint::MaxTopologicalDistance(d) => {
                    h.update(&[2u8, *d]);
                }
                Constraint::EpochSubWindow {
                    start_offset,
                    end_offset,
                } => {
                    h.update(&[3u8]);
                    h.update(&start_offset.to_le_bytes());
                    h.update(&end_offset.to_le_bytes());
                }
            }
        }
        h.update(&[self.delegation_depth]);
        match self.parent {
            Some(p) => {
                h.update(&[1u8]);
                h.update(&p);
            }
            None => {
                h.update(&[0u8]);
            }
        }
        h.update(&self.policy_version.to_le_bytes());
        *h.finalize().as_bytes()
    }

    /// Content hash of the signed certificate (used as `parent` pointer in chains).
    pub fn content_hash(&self) -> Hash32 {
        let mut h = blake3::Hasher::new();
        h.update(&self.signing_digest());
        h.update(&self.signature);
        *h.finalize().as_bytes()
    }

    /// Verify the issuer's Ed25519 signature over [`Self::signing_digest`].
    pub fn verify_signature(&self) -> bool {
        let pk = match VerifyingKey::from_bytes(&self.issuer) {
            Ok(k) => k,
            Err(_) => return false,
        };
        let sig = Signature::from_bytes(&self.signature);
        pk.verify(&self.signing_digest(), &sig).is_ok()
    }
}

/// Master-signed beacon anchoring an epoch boundary in the DAG (ADR 004 §5).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct EpochBoundary {
    pub epoch: u64,
    pub previous_boundary: Option<Hash32>,
    #[serde(with = "serde_bytes")]
    pub issuer: NodeId,
    #[serde(with = "serde_bytes")]
    pub signature: [u8; 64],
}

impl EpochBoundary {
    pub fn new_signed(
        master_identity: &Identity,
        epoch: u64,
        previous_boundary: Option<Hash32>,
    ) -> Self {
        let mut b = Self {
            epoch,
            previous_boundary,
            issuer: master_identity.node_id(),
            signature: [0u8; 64],
        };
        let digest = b.signing_digest();
        b.signature = master_identity.sign_bytes(&digest);
        b
    }

    pub fn signing_digest(&self) -> Hash32 {
        let mut h = blake3::Hasher::new();
        h.update(BOUNDARY_SIG_DOMAIN);
        h.update(&self.epoch.to_le_bytes());
        match self.previous_boundary {
            Some(p) => {
                h.update(&[1u8]);
                h.update(&p);
            }
            None => {
                h.update(&[0u8]);
            }
        }
        h.update(&self.issuer);
        *h.finalize().as_bytes()
    }

    pub fn content_hash(&self) -> Hash32 {
        let mut h = blake3::Hasher::new();
        h.update(&self.signing_digest());
        h.update(&self.signature);
        *h.finalize().as_bytes()
    }

    pub fn verify_signature(&self, expected_master: &NodeId) -> bool {
        if &self.issuer != expected_master {
            return false;
        }
        let pk = match VerifyingKey::from_bytes(&self.issuer) {
            Ok(k) => k,
            Err(_) => return false,
        };
        let sig = Signature::from_bytes(&self.signature);
        pk.verify(&self.signing_digest(), &sig).is_ok()
    }
}

/// Wire-level epistemic edge carrying an authenticated author and signature (ADR 004 §3).
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SignedEpistemicEdge {
    pub edge: RawEpistemicEdge,
    #[serde(with = "serde_bytes")]
    pub author: NodeId,
    #[serde(with = "serde_bytes")]
    pub signature: [u8; 64],
}

impl SignedEpistemicEdge {
    pub fn new_signed(author_identity: &Identity, edge: RawEpistemicEdge) -> Self {
        let mut signed = Self {
            edge,
            author: author_identity.node_id(),
            signature: [0u8; 64],
        };
        let digest = signed.signing_digest();
        signed.signature = author_identity.sign_bytes(&digest);
        signed
    }

    pub fn signing_digest(&self) -> Hash32 {
        let mut h = blake3::Hasher::new();
        h.update(EDGE_SIG_DOMAIN);
        h.update(&self.author);
        h.update(&self.edge.from_hash);
        h.update(&self.edge.from_fingerprint.primary);
        h.update(&self.edge.from_fingerprint.secondary.to_le_bytes());
        h.update(&self.edge.to_hash);
        h.update(&self.edge.to_fingerprint.primary);
        h.update(&self.edge.to_fingerprint.secondary.to_le_bytes());
        let rel_tag: u8 = match self.edge.relation {
            Relation::Supports => 1,
            Relation::Contradicts => 2,
            Relation::DerivedFrom => 3,
            Relation::SharedSource => 4,
        };
        h.update(&[rel_tag]);
        h.update(&self.edge.strength.bps().to_le_bytes());
        *h.finalize().as_bytes()
    }

    pub fn verify_signature(&self) -> bool {
        let pk = match VerifyingKey::from_bytes(&self.author) {
            Ok(k) => k,
            Err(_) => return false,
        };
        let sig = Signature::from_bytes(&self.signature);
        pk.verify(&self.signing_digest(), &sig).is_ok()
    }
}

/// Type-level proof that a [`Claim`] passed the [`AuthorizationGate`] for a
/// specific [`Scope`] and epoch (ADR 004 §8).
///
/// Fields are private so an `AuthorizedClaim` can only be constructed by
/// [`EpochAuthSet::authorize_claim`] or [`AuthorizationGate::authorize_claim`].
#[derive(Clone, Debug)]
pub struct AuthorizedClaim {
    claim: Claim,
    scope: Scope,
    epoch: u64,
    cert_hash: Hash32,
}

impl AuthorizedClaim {
    pub fn claim(&self) -> &Claim {
        &self.claim
    }

    pub fn into_claim(self) -> Claim {
        self.claim
    }

    pub fn scope(&self) -> Scope {
        self.scope
    }

    pub fn epoch(&self) -> u64 {
        self.epoch
    }

    pub fn cert_hash(&self) -> Hash32 {
        self.cert_hash
    }
}

/// Checks whether `child` preserves or tightens every constraint in `parent`.
fn constraints_attenuated(parent: &[Constraint], child: &[Constraint]) -> bool {
    for p in parent {
        let satisfied = match *p {
            Constraint::MaxActsPerEpoch(p_max) => child
                .iter()
                .any(|c| matches!(*c, Constraint::MaxActsPerEpoch(c_max) if c_max <= p_max)),
            Constraint::MaxTopologicalDistance(p_dist) => child.iter().any(
                |c| matches!(*c, Constraint::MaxTopologicalDistance(c_dist) if c_dist <= p_dist),
            ),
            Constraint::EpochSubWindow {
                start_offset: p_start,
                end_offset: p_end,
            } => child.iter().any(|c| {
                matches!(
                    *c,
                    Constraint::EpochSubWindow {
                        start_offset: c_start,
                        end_offset: c_end
                    } if c_start >= p_start && c_end <= p_end && c_start <= c_end
                )
            }),
        };
        if !satisfied {
            return false;
        }
    }
    true
}

/// Pure, order-independent authorization snapshot for a single epoch.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EpochAuthSet {
    epoch: u64,
    allow_public_group: bool,
    /// Validated certificates grouped by subject, ordered deterministically by cert hash.
    by_subject: BTreeMap<NodeId, BTreeMap<Hash32, EpochCertificate>>,
}

impl EpochAuthSet {
    pub fn epoch(&self) -> u64 {
        self.epoch
    }

    /// Number of distinct authorized subjects in this epoch snapshot.
    pub fn subject_count(&self) -> usize {
        self.by_subject.len()
    }

    /// Return the set of validated certificate hashes in this snapshot (deterministic).
    pub fn valid_cert_hashes(&self) -> BTreeSet<Hash32> {
        self.by_subject
            .values()
            .flat_map(|m| m.keys().copied())
            .collect()
    }

    /// Check whether `subject` holds `Read` over `group_id` in this epoch.
    pub fn can_read(&self, subject: &NodeId, group_id: &GroupId) -> bool {
        if group_id.is_public() {
            return self.allow_public_group;
        }
        let Some(certs) = self.by_subject.get(subject) else {
            return false;
        };
        certs.values().any(|c| {
            c.capabilities.contains(Capability::Read)
                && c.scope.iter().any(|s| &s.group_id == group_id)
        })
    }

    /// Find a validated certificate authorizing `subject` for `capability` on `scope`.
    fn find_cert_for(
        &self,
        subject: &NodeId,
        capability: Capability,
        scope: Scope,
    ) -> Option<Hash32> {
        let certs = self.by_subject.get(subject)?;
        certs.iter().find_map(|(hash, c)| {
            if c.capabilities.contains(capability) && c.scope.contains(&scope) {
                Some(*hash)
            } else {
                None
            }
        })
    }

    /// Gate a [`Claim`] for belief formation in `self.epoch` (ignoring `claim.tick`).
    pub fn authorize_claim(
        &self,
        claim: Claim,
        scope: Scope,
    ) -> Result<AuthorizedClaim, AuthError> {
        if scope.group_id.is_public() && !self.allow_public_group {
            return Err(AuthError::PublicGroupDisabled);
        }
        let cert_hash = self
            .find_cert_for(&claim.origin, Capability::Originate, scope)
            .ok_or(AuthError::Unauthorized {
                capability: Capability::Originate,
                epoch: self.epoch,
            })?;
        Ok(AuthorizedClaim {
            claim,
            scope,
            epoch: self.epoch,
            cert_hash,
        })
    }

    /// Gate a wire-received [`SignedEpistemicEdge`] for `target_scope` in `self.epoch`.
    ///
    /// Structural relations (`DerivedFrom`, `SharedSource`) require only a valid
    /// signature; `Supports` and `Contradicts` require `Capability::Corroborate`.
    pub fn authorize_edge(
        &self,
        signed: SignedEpistemicEdge,
        target_scope: Scope,
    ) -> Result<RawEpistemicEdge, AuthError> {
        if target_scope.group_id.is_public() && !self.allow_public_group {
            return Err(AuthError::PublicGroupDisabled);
        }
        if !signed.verify_signature() {
            return Err(AuthError::InvalidSignature);
        }
        match signed.edge.relation {
            Relation::Supports | Relation::Contradicts => {
                if self
                    .find_cert_for(&signed.author, Capability::Corroborate, target_scope)
                    .is_none()
                {
                    return Err(AuthError::Unauthorized {
                        capability: Capability::Corroborate,
                        epoch: self.epoch,
                    });
                }
            }
            Relation::DerivedFrom | Relation::SharedSource => {}
        }
        Ok(signed.edge)
    }

    /// Return the X25519 encryption public keys of all subjects holding `Read`
    /// over `group_id` in this epoch (sorted deterministically by `NodeId`).
    pub fn group_readers(&self, group_id: &GroupId) -> BTreeMap<NodeId, [u8; 32]> {
        let mut readers = BTreeMap::new();
        if group_id.is_public() && !self.allow_public_group {
            return readers;
        }
        for (subject, certs) in &self.by_subject {
            if let Some(cert) = certs.values().find(|c| {
                c.capabilities.contains(Capability::Read)
                    && c.scope.iter().any(|s| &s.group_id == group_id)
            }) {
                readers.insert(*subject, cert.encryption_pubkey);
            }
        }
        readers
    }
}

/// Rooted certificate store and epoch-snapshot evaluator.
pub struct AuthorizationGate {
    master_pubkey: NodeId,
    allow_public_group: bool,
    /// All syntactically valid, signature-verified certificates keyed by content hash.
    certs: BTreeMap<Hash32, EpochCertificate>,
}

impl AuthorizationGate {
    /// Create a fail-closed authorization gate (`allow_public_group = false`).
    pub fn new(master_pubkey: NodeId) -> Self {
        Self {
            master_pubkey,
            allow_public_group: false,
            certs: BTreeMap::new(),
        }
    }

    /// Explicit opt-in for processing [`GroupId::PUBLIC`] traffic (ADR 005 Q3).
    pub fn with_public_group(mut self, allow: bool) -> Self {
        self.allow_public_group = allow;
        self
    }

    /// Register a certificate into the gate pool.
    ///
    /// Performs local checks (policy version, non-zero validity, issuer signature)
    /// and stores the certificate regardless of whether its parent has arrived yet,
    /// guaranteeing arrival-order independence when [`Self::snapshot_for_epoch`] runs.
    pub fn register_certificate(&mut self, cert: EpochCertificate) -> Result<Hash32, AuthError> {
        if cert.policy_version != SUPPORTED_POLICY_VERSION {
            return Err(AuthError::UnsupportedPolicyVersion(cert.policy_version));
        }
        if cert.valid_epochs == 0 {
            return Err(AuthError::ZeroValidityWindow);
        }
        if !cert.verify_signature() {
            return Err(AuthError::InvalidSignature);
        }
        let hash = cert.content_hash();
        self.certs.insert(hash, cert);
        Ok(hash)
    }

    /// Validate a certificate chain rooted at `self.master_pubkey` with strict attenuation.
    fn is_chain_valid(&self, cert_hash: Hash32, visited: &mut BTreeSet<Hash32>) -> bool {
        if !visited.insert(cert_hash) {
            return false; // Cycle guard
        }
        let Some(cert) = self.certs.get(&cert_hash) else {
            return false;
        };
        if cert.policy_version != SUPPORTED_POLICY_VERSION || cert.valid_epochs == 0 {
            return false;
        }
        match cert.parent {
            None => cert.issuer == self.master_pubkey,
            Some(parent_hash) => {
                if !self.is_chain_valid(parent_hash, visited) {
                    return false;
                }
                let Some(parent) = self.certs.get(&parent_hash) else {
                    return false;
                };
                // Strict attenuation rules (ADR 004 §4)
                cert.issuer == parent.subject
                    && parent.capabilities.contains(Capability::Delegate)
                    && cert.capabilities.is_subset_of(parent.capabilities)
                    && cert.scope.is_subset(&parent.scope)
                    && cert.delegation_depth < parent.delegation_depth
                    && cert.epoch >= parent.epoch
                    && cert.end_epoch() <= parent.end_epoch()
                    && constraints_attenuated(&parent.constraints, &cert.constraints)
            }
        }
    }

    /// Compute the deterministic, order-independent authorization set for `epoch`.
    pub fn snapshot_for_epoch(&self, epoch: u64) -> EpochAuthSet {
        let mut by_subject: BTreeMap<NodeId, BTreeMap<Hash32, EpochCertificate>> = BTreeMap::new();
        for (&hash, cert) in &self.certs {
            if !cert.covers_epoch(epoch) {
                continue;
            }
            let mut visited = BTreeSet::new();
            if self.is_chain_valid(hash, &mut visited) {
                by_subject
                    .entry(cert.subject)
                    .or_default()
                    .insert(hash, cert.clone());
            }
        }
        EpochAuthSet {
            epoch,
            allow_public_group: self.allow_public_group,
            by_subject,
        }
    }

    /// Convenience: gate a claim directly for `eval_epoch`.
    pub fn authorize_claim(
        &self,
        claim: Claim,
        scope: Scope,
        eval_epoch: u64,
    ) -> Result<AuthorizedClaim, AuthError> {
        self.snapshot_for_epoch(eval_epoch)
            .authorize_claim(claim, scope)
    }

    /// Convenience: gate a signed edge directly for `eval_epoch`.
    pub fn authorize_edge(
        &self,
        signed: SignedEpistemicEdge,
        target_scope: Scope,
        eval_epoch: u64,
    ) -> Result<RawEpistemicEdge, AuthError> {
        self.snapshot_for_epoch(eval_epoch)
            .authorize_edge(signed, target_scope)
    }
}
