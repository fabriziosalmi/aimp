# ADR 005: Audience, Group Encryption, and Scoped L3

## Status
Proposed - draft for review before any implementation. Target: v0.6.0 (breaking, paired with ADR 004).

## Context

As of v0.5.1, AIMP provides cryptographic authorship (`DagNode` Ed25519 signatures verified on merge), hop-by-hop transport confidentiality (`Noise_XX_25519_ChaChaPoly_BLAKE2s` over unicast peers), domain-separated at-rest encryption, and correlation-aware epistemic aggregation (L3).

What AIMP still lacks is the concept of **audience** ("who is allowed to read"):

1. **Noise XX is hop-by-hop, not end-to-end.** Any peer participating in gossip or delta-sync decrypts the transport frame and reads the full `DagNode` payload in plaintext, including `AiEvidence.prompt`, `AiEvidence.decision`, and L3 `Claim` fields.
2. **L3 semantics conflict with confidentiality.** `QuantizedEmbedding` (256-bit SimHash in `semantic_topology.rs`) approximates cosine similarity in a canonical latent space. Exposing a SimHash on a public DAG leaks claim meaning by construction (semantic dictionary probing).
3. **Stripping embeddings from encrypted claims inside a global L3 does not work.** Since v0.5.0 (ADR 003, substantiated independence), claims with `embedding: None` are treated as unassessed and bounded at the correlation ceiling. Keeping encrypted claims inside a shared global L3 without embeddings would systematically penalize private claims relative to public ones.
4. **The DAG has no blob/manifest layer or pinning.** `OpCode` only covers `Ping`, `SyncReq`, `SyncRes`, and `Infer`. Storing large payloads directly inside `DagNode` bloats the RAM slab arena, exceeds UDP datagram limits (65,507 bytes), and makes historical material unreachable for sync once `MerkleCrdtEngine::compact_history` prunes nodes beyond `DAG_HISTORY_DEPTH`.
5. **Identity lifecycle is static.** `Identity` has a single long-lived Ed25519 keypair with no rotation or subkeys (beyond the master-to-ephemeral `EpochCertificate` sketched in ADR 004).

## Decision

### 1. L1/L2 is semantically blind; L3 runs per group (`GroupId`)

L1/L2 (Merkle-DAG and gossip) transports only opaque, content-addressed ciphertext plus the minimal causal metadata required for replication and verification:

```text
EncryptedPayload {
    group_id:     GroupId ([u8; 32]),
    epoch:        u64,
    nonce:        [u8; 12],
    ciphertext:   Vec<u8>,   // AEAD-encrypted inner payload (Claim, AiEvidence, Manifest, edges)
    content_hash: Hash32,    // BLAKE3(ciphertext)
}
```

L3 (`KnowledgeGraph`, `AutoEdgeGenerator`, `ReputationTracker`, `LogOddsBeliefEngine`, `SemanticReducer`) executes **inside the decryption boundary of each group**:

- Every `GroupId` maintains an isolated epistemic domain: its own `ReputationTracker`, its own `KnowledgeGraph`, and its own `QuantizedEmbedding` comparisons.
- SimHash embeddings live **inside the encrypted payload** and are only visible to holders of the group epoch key.
- Public claims are modeled as the special well-known group `GroupId::PUBLIC` (`[0u8; 32]`), where payloads are unencrypted and any node may run L3. Processing `GroupId::PUBLIC` is **explicit opt-in** (disabled by default, fail-closed) so a private node never ingests or evaluates public claims by accident.

This resolves the L3 vs confidentiality conflict without weakening ADR 003: substantiated independence operates at full fidelity within each group while leaking zero semantic bits to non-members on the wire.

### 2. Envelope encryption per group epoch (DEK + HPKE X25519 key-wrap)

Each `(group_id, epoch)` pair uses a 32-byte Group Epoch Key (`GEK`) with `ChaCha20Poly1305` (already in `Cargo.toml`):

- **Payload encryption**: each message derives a per-message AEAD key or uses `GEK` with a unique 96-bit nonce (derived from `blake3::derive_key` over `(GEK, origin_pubkey, vclock_tick, content_salt)` or random 96-bit CSPRNG nonce) and AAD binding `(group_id, epoch, origin_pubkey, parents_hash)`.
- **Key distribution (`GroupKeyBundle`)**: at epoch creation or membership change, an authorized group issuer publishes a signed `GroupKeyBundle` object in the DAG containing the `GEK` wrapped individually for each authorized member's X25519 public key using the standard **RFC 9180 `hpke` crate** (`DHKEM(X25519, HKDF-SHA256)`, `HKDF-SHA256`, `ChaCha20Poly1305`) rather than a custom key-wrap construction.
- **Offline-first & asynchronous**: members can encrypt and decrypt while partitioned without interactive rekeying rounds.
- **Member removal (forward confidentiality)**: revoking a member means omitting them from the next epoch's `GroupKeyBundle` (`epoch + 1`). No separate revocation list is needed; past epochs remain readable by prior members, while new epochs are unreadable to removed members.

Sender Keys (Signal-style) were considered and rejected for v0.6.0 because asynchronous member removal requires coordinated rekeying across every active sender.

### 3. Unified authorization and group membership in `EpochCertificate` (extends ADR 004)

Rather than introducing a parallel `GroupMembershipCert` chain, audience membership is unified into ADR 004's `EpochCertificate`:

- Add `Read` to the capability set:
  `capabilities: set of { Read, Originate, Corroborate, Aggregate, Delegate }`
- Bind `group_id` inside `scope` (e.g. `Scope::Group(GroupId)` or `(GroupId, ResourceId)`).
- Bind the subject's ephemeral encryption public key (`encryption_pubkey: [u8; 32]`, X25519) in `EpochCertificate` alongside the signing `subject` key, unifying identity subkeys and key rotation with epoch renewal.
- A group issuer only wraps the `GEK` for subjects holding a valid `EpochCertificate` with `Read` over `group_id` for that epoch.

This keeps a single certificate chain per subject per epoch and preserves ADR 004's property that revocation is non-renewal.

### 4. Separate content-store, DAG manifests, pinning, and chunked unicast fetch

Large artifacts and blobs must not live inside `DagNode` in RAM or travel over 65KB UDP gossip datagrams:

- **DAG carries only small encrypted `Manifest` records**:
  ```text
  BlobManifest {
      blob_hash:       Hash32,      // BLAKE3 of plaintext blob
      ciphertext_hash: Hash32,      // BLAKE3 of encrypted blob
      total_size:      u64,
      chunk_size:      u32,
      chunk_hashes:    Vec<Hash32>, // BLAKE3 of each encrypted chunk
      content_type:    String,
      pin:             bool,
  }
  ```
- **Local content-store**: encrypted chunks are stored in a dedicated content-addressed store (separate `redb` table or filesystem directory) keyed by `chunk_hash`, independent of the `DagArena` RAM slab.
- **Pinning vs `compact_history`**: `MerkleCrdtEngine` gains a `PinSet` (persisted per group). `compact_history` must never evict pinned `DagNode`s from the sync-reachable frontier (or must fall back to `PersistentStore` on `get_vdiff`), and content-store GC must never delete chunks referenced by pinned manifests.
- **Chunked unicast fetch**: bulk transfer uses a dedicated **Noise-framed TCP** channel between authenticated peers (reusing `snow` and `tokio::net::TcpListener`, adding zero new transport/QUIC dependencies) with `FetchManifest(hash)` and `FetchChunk(chunk_hash)` requests. UDP gossip stays dedicated to small control/state messages (`Ping`, `SyncReq`, `SyncRes`).

### 5. Explicit threat model and metadata boundaries

- **Protected**: payload plaintext, `AiEvidence` (`prompt`, `decision`), L3 `Claim` content, `QuantizedEmbedding` (SimHash), and blob contents.
- **Visible to relay/gossip peers**: `origin_pubkey`, `group_id`, `epoch`, `parents` (causal graph structure), packet sizes, and timing.
- Traffic-analysis resistance, anonymous routing (mixnets), and blinded `group_id`s are explicitly out of scope for v0.6.0.
- Threshold secret sharing / Shamir / FROST for the master key and group issuers remains deferred (aligned with ADR 004 `Unresolved 2`).

## Consequences

**Pros**
- Solves end-to-end audience confidentiality without breaking offline-first Merkle-CRDT convergence.
- Resolves the L3 SimHash semantic leak while keeping v0.5.0 substantiated independence intact inside each group.
- Single certificate primitive (`EpochCertificate`) governs identity subkeys, group membership, and epistemic capabilities.
- Keeps UDP gossip fast and bounded while supporting arbitrarily large encrypted blobs with pinning.

**Cons**
- **BREAKING** on wire and storage formats (`DagNode` payload envelope, `EpochCertificate` layout, `GroupKeyBundle`).
- `GroupKeyBundle` size scales linearly O(M) with group membership M per epoch (acceptable for small-to-medium groups; large groups > ~1,000 members would eventually need TreeKEM / MLS).
- Introduces a second transport channel (stream/chunked unicast) for blob fetching alongside UDP gossip.
- Relays can still observe social/causal metadata (`origin_pubkey`, `group_id`, `parents`).

## Unresolved

1. **Epoch boundary coupling with ADR 004 (`Unresolved 1`).** Group key rotation (`epoch -> epoch + 1`) depends on the same epoch boundary model as ADR 004. Resolving stale causal past for ADR 004 directly determines how late-arriving encrypted nodes from `epoch - 1` are accepted or rejected.

## Verification plan

Written as tests before implementation and shown to fail against v0.5.1:

- A relay peer without a `Read` certificate for `group_id` can replicate and merge the `DagNode` (validating its Ed25519 signature and Merkle root convergence) while being unable to decrypt the payload or recover any SimHash bits.
- Two members of `group_id` decrypt the same `Claim` set, run `AutoEdgeGenerator` and `LogOddsBeliefEngine` inside the group's L3 domain, and converge to bit-identical beliefs without leaking embeddings outside the group.
- A member removed before `epoch + 1` cannot decrypt `epoch + 1` payloads even if it receives the `GroupKeyBundle` and all `DagNode`s.
- A node holding only `Read` (without `Originate`) can decrypt group claims but its own originated claims are rejected by the ADR 004 gate.
- A node with default config rejects `GroupId::PUBLIC` claims unless public-group opt-in is explicitly enabled.
- A pinned `BlobManifest` survives `compact_history` beyond `DAG_HISTORY_DEPTH` and remains fetchable over Noise-framed TCP by a newly synced peer.
- Tampering with `group_id`, `epoch`, or `parents` on an encrypted `DagNode` fails AEAD AAD verification even when the attacker holds the `GEK`.
