//! AIMP v0.6.0 — Group Epoch Encryption (HPKE RFC 9180) & Scoped L3 (ADR 005 §1–§2)
//!
//! L1/L2 transports opaque [`EncryptedPayload`] records bound via AEAD AAD to
//! `(group_id, epoch, origin_pubkey, parents_hash)`. Group Epoch Keys (`GEK`) are
//! distributed asynchronously inside signed [`GroupKeyBundle`] objects using
//! RFC 9180 HPKE (`DHKEM(X25519, HKDF-SHA256)`, `HKDF-SHA256`, `ChaCha20Poly1305`).
//!
//! L3 (`AutoEdgeGenerator`, `KnowledgeGraph`, `ReputationTracker`,
//! `LogOddsBeliefEngine`) executes strictly inside each group's decryption
//! boundary via [`ScopedEpistemicDomain`], so `QuantizedEmbedding` SimHash bits
//! never leak to non-members on the wire.

use crate::auth::{AuthError, AuthorizedClaim, EpochAuthSet, GroupId, Scope};
use crate::crypto::Identity;
use crate::epistemic::{
    BeliefState, Claim, InMemoryReputationTracker, KnowledgeGraph, LogOddsBeliefEngine,
};
use crate::protocol::{Hash32, NodeId};
use crate::semantic_topology::{AutoEdgeConfig, AutoEdgeGenerator};
use chacha20poly1305::{
    aead::{Aead, KeyInit, Payload as AeadPayload},
    ChaCha20Poly1305, Key, Nonce,
};
use ed25519_dalek::{Signature, Verifier, VerifyingKey};
use hpke::{
    aead::ChaCha20Poly1305 as HpkeChaCha, kdf::HkdfSha256 as HpkeHkdf,
    kem::X25519HkdfSha256 as HpkeX25519, Deserializable, Kem as KemTrait, OpModeR, OpModeS,
    Serializable,
};
use rand::rngs::OsRng;
use rand::RngCore;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use thiserror::Error;

const GEK_HPKE_INFO: &[u8] = b"aimp.gek.hpke.v1";
const GEK_BUNDLE_SIG_DOMAIN: &[u8] = b"aimp.gek_bundle.sig.v1";
const PAYLOAD_AAD_DOMAIN: &[u8] = b"aimp.group_payload.aad.v1";

/// Errors returned by group encryption, HPKE key-wrap, and scoped L3 ingestion.
#[derive(Error, Debug, Clone, PartialEq, Eq)]
pub enum GroupCryptoError {
    #[error("Invalid Ed25519 signature on GroupKeyBundle")]
    InvalidBundleSignature,
    #[error("No wrapped key entry for recipient in GroupKeyBundle")]
    RecipientNotFound,
    #[error("HPKE key encapsulation or decapsulation failed")]
    HpkeFailed,
    #[error("AEAD encryption or decryption failed (key or AAD mismatch)")]
    AeadFailed,
    #[error("Ciphertext content_hash mismatch")]
    ContentHashMismatch,
    #[error("No GroupEpochKey installed for group/epoch")]
    MissingGroupKey,
    #[error("Payload deserialization failed")]
    DeserializationFailed,
    #[error("Claim origin does not match authenticated envelope origin_pubkey")]
    OriginMismatch,
    #[error("Scope group_id or epoch does not match encrypted payload")]
    ScopeMismatch,
    #[error("Authorization failed: {0}")]
    Auth(#[from] AuthError),
}

/// 32-byte symmetric Group Epoch Key (`GEK`) used to seal payloads for a
/// single `(GroupId, epoch)`.
#[derive(Clone)]
pub struct GroupEpochKey([u8; 32]);

impl GroupEpochKey {
    /// Generate a fresh random 32-byte `GEK` from the OS CSPRNG.
    pub fn generate() -> Self {
        let mut bytes = [0u8; 32];
        OsRng.fill_bytes(&mut bytes);
        Self(bytes)
    }

    pub fn from_bytes(bytes: [u8; 32]) -> Self {
        Self(bytes)
    }

    pub fn as_bytes(&self) -> &[u8; 32] {
        &self.0
    }
}

/// A single recipient's HPKE-wrapped `GEK` entry inside a [`GroupKeyBundle`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct WrappedGroupKey {
    #[serde(with = "serde_bytes")]
    pub recipient: NodeId,
    #[serde(with = "serde_bytes")]
    pub encapped_key: Vec<u8>,
    #[serde(with = "serde_bytes")]
    pub ciphertext: Vec<u8>,
}

fn gek_wrap_aad(group_id: &GroupId, epoch: u64, recipient: &NodeId) -> Hash32 {
    let mut h = blake3::Hasher::new();
    h.update(GEK_HPKE_INFO);
    h.update(&group_id.0);
    h.update(&epoch.to_le_bytes());
    h.update(recipient);
    *h.finalize().as_bytes()
}

/// Signed bundle distributing a `(group_id, epoch)` [`GroupEpochKey`] to all
/// authorized group readers via RFC 9180 HPKE (ADR 005 §2).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct GroupKeyBundle {
    pub group_id: GroupId,
    pub epoch: u64,
    #[serde(with = "serde_bytes")]
    pub issuer: NodeId,
    pub entries: Vec<WrappedGroupKey>,
    #[serde(with = "serde_bytes")]
    pub signature: [u8; 64],
}

impl GroupKeyBundle {
    /// Wrap `gek` for every `(recipient_node_id, x25519_pubkey)` in `readers`
    /// and sign the resulting bundle with `issuer_identity`.
    pub fn new_signed(
        issuer_identity: &Identity,
        group_id: GroupId,
        epoch: u64,
        gek: &GroupEpochKey,
        readers: &BTreeMap<NodeId, [u8; 32]>,
    ) -> Result<Self, GroupCryptoError> {
        let mut entries = Vec::with_capacity(readers.len());
        for (recipient, x25519_pk_bytes) in readers {
            let recip_pk = <HpkeX25519 as KemTrait>::PublicKey::from_bytes(x25519_pk_bytes)
                .map_err(|_| GroupCryptoError::HpkeFailed)?;
            let aad = gek_wrap_aad(&group_id, epoch, recipient);
            let (encapped, ct) = hpke::single_shot_seal::<HpkeChaCha, HpkeHkdf, HpkeX25519>(
                &OpModeS::Base,
                &recip_pk,
                GEK_HPKE_INFO,
                gek.as_bytes(),
                &aad,
            )
            .map_err(|_| GroupCryptoError::HpkeFailed)?;

            entries.push(WrappedGroupKey {
                recipient: *recipient,
                encapped_key: encapped.to_bytes().to_vec(),
                ciphertext: ct,
            });
        }

        let mut bundle = Self {
            group_id,
            epoch,
            issuer: issuer_identity.node_id(),
            entries,
            signature: [0u8; 64],
        };
        let digest = bundle.signing_digest();
        bundle.signature = issuer_identity.sign_bytes(&digest);
        Ok(bundle)
    }

    pub fn signing_digest(&self) -> Hash32 {
        let mut h = blake3::Hasher::new();
        h.update(GEK_BUNDLE_SIG_DOMAIN);
        h.update(&self.group_id.0);
        h.update(&self.epoch.to_le_bytes());
        h.update(&self.issuer);
        h.update(&(self.entries.len() as u32).to_le_bytes());
        for e in &self.entries {
            h.update(&e.recipient);
            h.update(&(e.encapped_key.len() as u32).to_le_bytes());
            h.update(&e.encapped_key);
            h.update(&(e.ciphertext.len() as u32).to_le_bytes());
            h.update(&e.ciphertext);
        }
        *h.finalize().as_bytes()
    }

    pub fn verify_signature(&self) -> bool {
        let pk = match VerifyingKey::from_bytes(&self.issuer) {
            Ok(k) => k,
            Err(_) => return false,
        };
        let sig = Signature::from_bytes(&self.signature);
        pk.verify(&self.signing_digest(), &sig).is_ok()
    }

    /// Verify the bundle signature and HPKE-unwrap the `GEK` for `recipient_identity`.
    pub fn unwrap_for(
        &self,
        recipient_identity: &Identity,
    ) -> Result<GroupEpochKey, GroupCryptoError> {
        if !self.verify_signature() {
            return Err(GroupCryptoError::InvalidBundleSignature);
        }
        let my_id = recipient_identity.node_id();
        let entry = self
            .entries
            .iter()
            .find(|e| e.recipient == my_id)
            .ok_or(GroupCryptoError::RecipientNotFound)?;

        let sk_bytes = recipient_identity.noise_static_secret.to_bytes();
        let sk = <HpkeX25519 as KemTrait>::PrivateKey::from_bytes(&sk_bytes)
            .map_err(|_| GroupCryptoError::HpkeFailed)?;
        let encapped = <HpkeX25519 as KemTrait>::EncappedKey::from_bytes(&entry.encapped_key)
            .map_err(|_| GroupCryptoError::HpkeFailed)?;
        let aad = gek_wrap_aad(&self.group_id, self.epoch, &my_id);

        let pt = hpke::single_shot_open::<HpkeChaCha, HpkeHkdf, HpkeX25519>(
            &OpModeR::Base,
            &sk,
            &encapped,
            GEK_HPKE_INFO,
            &entry.ciphertext,
            &aad,
        )
        .map_err(|_| GroupCryptoError::HpkeFailed)?;

        if pt.len() != 32 {
            return Err(GroupCryptoError::HpkeFailed);
        }
        let mut gek = [0u8; 32];
        gek.copy_from_slice(&pt);
        Ok(GroupEpochKey::from_bytes(gek))
    }
}

fn payload_aad(
    group_id: &GroupId,
    epoch: u64,
    origin_pubkey: &NodeId,
    parents_hash: &Hash32,
) -> Hash32 {
    let mut h = blake3::Hasher::new();
    h.update(PAYLOAD_AAD_DOMAIN);
    h.update(&group_id.0);
    h.update(&epoch.to_le_bytes());
    h.update(origin_pubkey);
    h.update(parents_hash);
    *h.finalize().as_bytes()
}

/// Opaque, content-addressed encrypted payload carried by L1/L2 (ADR 005 §1).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct EncryptedPayload {
    pub group_id: GroupId,
    pub epoch: u64,
    #[serde(with = "serde_bytes")]
    pub nonce: [u8; 12],
    #[serde(with = "serde_bytes")]
    pub ciphertext: Vec<u8>,
    #[serde(with = "serde_bytes")]
    pub content_hash: Hash32,
}

impl EncryptedPayload {
    /// Seal `plaintext` under `gek` with AAD binding `(group_id, epoch, origin_pubkey, parents_hash)`.
    pub fn seal(
        gek: &GroupEpochKey,
        group_id: GroupId,
        epoch: u64,
        origin_pubkey: &NodeId,
        parents_hash: &Hash32,
        plaintext: &[u8],
    ) -> Result<Self, GroupCryptoError> {
        let mut nonce_bytes = [0u8; 12];
        OsRng.fill_bytes(&mut nonce_bytes);
        let cipher = ChaCha20Poly1305::new(Key::from_slice(gek.as_bytes()));
        let aad = payload_aad(&group_id, epoch, origin_pubkey, parents_hash);
        let ciphertext = cipher
            .encrypt(
                Nonce::from_slice(&nonce_bytes),
                AeadPayload {
                    msg: plaintext,
                    aad: &aad,
                },
            )
            .map_err(|_| GroupCryptoError::AeadFailed)?;
        let content_hash = *blake3::hash(&ciphertext).as_bytes();
        Ok(Self {
            group_id,
            epoch,
            nonce: nonce_bytes,
            ciphertext,
            content_hash,
        })
    }

    /// Verify `content_hash` and AEAD-open `self.ciphertext` using `gek` and the
    /// authenticated causal context `(origin_pubkey, parents_hash)`.
    pub fn open(
        &self,
        gek: &GroupEpochKey,
        origin_pubkey: &NodeId,
        parents_hash: &Hash32,
    ) -> Result<Vec<u8>, GroupCryptoError> {
        let expected_hash = *blake3::hash(&self.ciphertext).as_bytes();
        if expected_hash != self.content_hash {
            return Err(GroupCryptoError::ContentHashMismatch);
        }
        let cipher = ChaCha20Poly1305::new(Key::from_slice(gek.as_bytes()));
        let aad = payload_aad(&self.group_id, self.epoch, origin_pubkey, parents_hash);
        cipher
            .decrypt(
                Nonce::from_slice(&self.nonce),
                AeadPayload {
                    msg: &self.ciphertext,
                    aad: &aad,
                },
            )
            .map_err(|_| GroupCryptoError::AeadFailed)
    }

    /// Convenience: serialize and seal an L3 [`Claim`] (including its SimHash embedding).
    pub fn seal_claim(
        gek: &GroupEpochKey,
        group_id: GroupId,
        epoch: u64,
        origin_pubkey: &NodeId,
        parents_hash: &Hash32,
        claim: &Claim,
    ) -> Result<Self, GroupCryptoError> {
        let bytes =
            rmp_serde::to_vec(claim).map_err(|_| GroupCryptoError::DeserializationFailed)?;
        Self::seal(gek, group_id, epoch, origin_pubkey, parents_hash, &bytes)
    }
}

/// Group-isolated L3 epistemic runtime (ADR 005 §1).
///
/// Each [`GroupId`] maintains its own reputation table, decrypted authorized
/// claims, SimHash auto-edges, and belief formation state.
pub struct ScopedEpistemicDomain {
    keys: BTreeMap<(GroupId, u64), GroupEpochKey>,
    reputations: BTreeMap<GroupId, InMemoryReputationTracker>,
    claims: BTreeMap<GroupId, Vec<AuthorizedClaim>>,
    edge_config: AutoEdgeConfig,
}

impl Default for ScopedEpistemicDomain {
    fn default() -> Self {
        Self::new(AutoEdgeConfig::default())
    }
}

impl ScopedEpistemicDomain {
    pub fn new(edge_config: AutoEdgeConfig) -> Self {
        Self {
            keys: BTreeMap::new(),
            reputations: BTreeMap::new(),
            claims: BTreeMap::new(),
            edge_config,
        }
    }

    /// Unwrap and install a `(group_id, epoch)` key from a signed [`GroupKeyBundle`].
    pub fn install_key_bundle(
        &mut self,
        bundle: &GroupKeyBundle,
        my_identity: &Identity,
    ) -> Result<(), GroupCryptoError> {
        let gek = bundle.unwrap_for(my_identity)?;
        self.keys.insert((bundle.group_id, bundle.epoch), gek);
        Ok(())
    }

    /// Access or create the isolated reputation tracker for `group_id`.
    pub fn reputation_mut(&mut self, group_id: GroupId) -> &mut InMemoryReputationTracker {
        self.reputations.entry(group_id).or_default()
    }

    /// Number of decrypted, gate-authorized claims currently held for `group_id`.
    pub fn claim_count(&self, group_id: &GroupId) -> usize {
        self.claims.get(group_id).map(|v| v.len()).unwrap_or(0)
    }

    /// Decrypt an [`EncryptedPayload`] using the installed `GEK`, verify author
    /// consistency, pass the inner [`Claim`] through the ADR 004 `auth_set` gate,
    /// and store it in `scope.group_id`'s isolated L3 domain.
    pub fn ingest_encrypted_claim(
        &mut self,
        payload: &EncryptedPayload,
        origin_pubkey: &NodeId,
        parents_hash: &Hash32,
        scope: Scope,
        auth_set: &EpochAuthSet,
    ) -> Result<(), GroupCryptoError> {
        if scope.group_id != payload.group_id || auth_set.epoch() != payload.epoch {
            return Err(GroupCryptoError::ScopeMismatch);
        }
        let gek = self
            .keys
            .get(&(payload.group_id, payload.epoch))
            .ok_or(GroupCryptoError::MissingGroupKey)?;

        let plaintext = payload.open(gek, origin_pubkey, parents_hash)?;
        let claim: Claim = rmp_serde::from_slice(&plaintext)
            .map_err(|_| GroupCryptoError::DeserializationFailed)?;
        if &claim.origin != origin_pubkey {
            return Err(GroupCryptoError::OriginMismatch);
        }

        let authorized = auth_set.authorize_claim(claim, scope)?;
        self.claims
            .entry(payload.group_id)
            .or_default()
            .push(authorized);
        Ok(())
    }

    /// Run SimHash `AutoEdgeGenerator` and `LogOddsBeliefEngine` exclusively
    /// within `group_id`'s decrypted domain and isolated reputation table.
    pub fn compute_group_beliefs(
        &self,
        group_id: &GroupId,
        engine: &LogOddsBeliefEngine,
    ) -> BeliefState {
        let Some(auth_claims) = self.claims.get(group_id) else {
            return BeliefState::default();
        };
        let raw_claims: Vec<Claim> = auth_claims.iter().map(|a| a.claim().clone()).collect();
        let generator = AutoEdgeGenerator::new(self.edge_config.clone());
        let auto_edges = generator.generate_edges(&raw_claims);
        let graph = KnowledgeGraph::build_from_authorized(auth_claims, &auto_edges);
        let default_rep = InMemoryReputationTracker::new();
        let rep = self.reputations.get(group_id).unwrap_or(&default_rep);
        engine.compute_authorized(auth_claims, &graph, rep)
    }
}
