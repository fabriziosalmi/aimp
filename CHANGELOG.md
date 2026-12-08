# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

## [0.6.0] - 2026-12-08

### Added

- ADR 005: audience, group encryption, and scoped L3 specification (`aimp_node/docs/adr/005-audience-scoped-l3.md`) (#30).
- `aimp_node::auth`: `GroupId` (with fail-closed opt-in `GroupId::PUBLIC`), `ResourceId`, `Scope`, `Capability` (`Read`, `Originate`, `Corroborate`, `Aggregate`, `Delegate`), `CapabilitySet`, closed `Constraint` enum, `EpochCertificate` (binding ephemeral Ed25519 signing key and X25519 `encryption_pubkey`), `EpochBoundary`, `SignedEpistemicEdge`, `AuthorizationGate`, and order-independent `EpochAuthSet` with strict 5-dimension attenuation (#31).
- Type-level authorization gate in `aimp_node::epistemic`: `AuthorizedClaim`, `KnowledgeGraph::build_from_authorized()`, and `LogOddsBeliefEngine::compute_authorized()` (#31).
- `aimp_node::group`: `GroupEpochKey`, signed `GroupKeyBundle` using RFC 9180 HPKE (`hpke` 0.15 with `X25519HkdfSha256`, `HkdfSha256`, `ChaCha20Poly1305`), `EncryptedPayload` with AEAD AAD binding `(group_id, epoch, origin_pubkey, parents_hash)`, and `ScopedEpistemicDomain` isolating keys, reputation, SimHash auto-edges, and belief formation per `GroupId` (#33).
- `aimp_node::blob` and DAG pinning: `MerkleCrdtEngine::pin_node()` / `unpin_node()` / `is_pinned()` preserved across `compact_history()` and `get_vdiff()`, encrypted `BlobManifest`, content-addressed `BlobStore` with `gc_unpinned()`, and Noise XX framed TCP bulk fetch (`BlobTcpServer`, `BlobTcpClient`) (#34).

### Security

- `ed25519-dalek` 3, `x25519-dalek` 3 and `snow` 0.10, so `curve25519-dalek` moves from 4.1.3 to 5.1.0, past RUSTSEC-2026-0620 (wrong scalar multiplication on the AVX-512 backend, which 4.x reaches only when built on nightly). `snow` now builds only the primitives of the one pattern in use, `Noise_XX_25519_ChaChaPoly_BLAKE2s`: its default set adds AES-GCM, whose `aes` 0.9 needs Rust 1.89. `Identity::new()` draws its 32-byte seed from the OS and builds the key with `SigningKey::from_bytes`, which is what `SigningKey::generate` does; on ed25519-dalek 3 that function takes a rand_core 0.10 RNG, and this crate's `rand` is 0.8. Checked against the previous versions for 64 seeds: the same Ed25519 public key (the node id) and the same signatures, each verified by the other version, the same Noise X25519 public key, and a Noise XX handshake with transport messages between snow 0.9 and 0.10 in both directions (#32).

## [0.5.1] - 2026-12-08

### Added

- `DagNode::origin_pubkey`, `DagNode::signing_digest()`, `DagNode::new_signed()`, `DagNode::verify_signature()`, and `MerkleCrdtEngine::append_signed_mutation()` for authenticated DAG replication (#28).
- `Identity::storage_key_material()` and `Identity::load_or_create()` (0600 permissions on Unix) for persistent node identity across restarts (#28).
- `SessionManager::process_incoming()` with `IncomingAction` and bounded per-peer pending queue to drive the full 3-step Noise XX handshake over unicast UDP (#28).
- `GossipNetwork::local_addr()`, `set_peers()`, `add_peer()`, `peers()`, and `send_to()` for unicast Noise peering (#28).
- `CrdtHandle::get_heads()` and `CrdtHandle::get_diff()`, wired to `OpCode::Ping`, `OpCode::SyncReq`, and a 5-second anti-entropy gossip loop in `aimp_node` (#28).
- ADR 004: scoped authorization design draft (`aimp_node/docs/adr/004-scoped-authorization.md`) (#26).

### Fixed

- `CrdtActor::Merge` now rejects unsigned or tampered `DagNode`s before updating the arena, persistent store, or quorum tracker (#28).
- `QuorumManager::observe()` now receives `node.origin_pubkey` instead of `node.signature[..32]`, and `check_equivocation()` scopes checks on signed nodes to the authenticated author's tick so peers cannot frame honest nodes via `vclock` entries (#28).
- `SessionManager` switches from unsupported `BLAKE3` (which panicked in `snow` with `Pattern(UnsupportedHashType)`) to `Noise_XX_25519_ChaChaPoly_BLAKE2s`, and marks sessions `Invalid` on handshake read/write errors (#28).
- `Identity` now derives Noise X25519 static keys and `PersistentStore` IKM via `blake3::derive_key` with distinct domain contexts on both `dalek` and `ring` (`fast-crypto`) backends instead of reusing the raw Ed25519 seed (#28).
- `main.rs` persists `./aimp_state/identity.key` so `aimp.redb` remains decryptable across node restarts (#28).
- Added `--headless` to `deploy/systemd/aimp-node.service` and non-root `USER aimp` to `Dockerfile` (#28).
- Updated `snow` (0.9.7), `serde_json` (1.0.157), `tokio` (1.54.1), `rustix` (1.1.6), `block-buffer` (0.12.2), `event-listener` (5.4.2), and `msgpack` (#27, #28); removed unused `futures` and `serde-big-array` dependencies (#28).

## [0.5.0] - 2026-10-02

### Changed — BREAKING

- **L3 epistemic layer: `correlation_cell: None` is no longer summed at full weight.**
  Until now, an absent correlation cell meant "uncorrelated, therefore independent".
  That equated *unverified* independence with *established* independence, and since
  declaring a cell can only ever reduce a source's weight, withholding it was strictly
  advantageous: measured, concealment paid **70.3x** over honest disclosure.

  Aggregation is now two-level. Independence that can be checked — a distinct embedding
  cluster — still sums at full weight, so genuinely independent evidence raises confidence
  without bound. Independence that is merely asserted is grouped by the best available
  fallback and discounted against other unassessed groups.

  **Migration:** deployments that never set `correlation_cell` and carry no
  `QuantizedEmbedding` will see aggregate confidence fall. This is intended. To recover
  full weight for genuinely independent sources, attach embeddings; correlated sources
  should declare a shared cell.

### Added

- `LogOdds::aggregate_hierarchical` — two-level correlation-aware aggregation.
- `LogOdds::MAX_DECLARED` / `MIN_DECLARED` and `Claim::declared_confidence()` — bound
  self-declared confidence, which was previously unvalidated on the wire.
- `correlation_groups()` — derives correlation groups from exact Hamming clustering
  rather than trusting the declared cell.
- `KnowledgeGraph::propagate_trust_correlated` — correlation discounting on the trust
  propagation path, which the v0.3.0 defense never reached.
- `Identity::from_secret_bytes` / `Identity::secret_bytes` — round-trip the Ed25519 seed
  so an embedder keeps a stable node id across restarts.
- `cli` feature (on by default). The terminal dashboard, argument parsing, HTTP metrics
  endpoint and config loader now sit behind it: library consumers using
  `default-features = false` build 100 crates instead of 192.

### Fixed

- Correlation discounting was absent from `propagate_trust_advanced` and
  `LogOddsBeliefEngine::compute`; 100 correlated sources amplified a conclusion to
  30,908 where the reducer capped the same 100 at 723.
- A self-declared `embedding_version` exempted a claim from the correlation check:
  declaring one version per identity restored the whole pre-fix attack (50,800 vs an
  honest 723). The version is now in no decision key; cluster ids change accordingly
  (domain `aimp.correlation.cluster.v2`) (#21).
- `--all-features` did not compile: the `fast-crypto` (ring) `Identity` backend lacked the
  seed round-trip. Both backends are now pinned to an RFC 8032 vector and CI tests
  `--all-features` (#23).
- Self-declared `confidence` was unbounded (`i32::MAX` accepted from the wire).
- Embeddings were not bound to claim content, allowing forged distinct embeddings to
  manufacture independence.
- `LogOdds::to_percent` overstated every positive confidence by one bracket
  (`from_percent(60) = 405` but `to_percent(405)` returned 70). The negative side was
  correctly aligned, so the error was systematic and one-directional.

### Security

- `prometheus` no longer pulls `protobuf` 2.28 (RUSTSEC-2024-0437): only the text
  exposition is used, so its default features are off (#22).
- Dependency bumps: `ring` 0.17.12, `rand` 0.8.6, `msgpack` 1.2.1, `pynacl` 1.6.2.

### Known limitations

- Embedding determinism is now **safety-critical**: two honest builds producing different
  embeddings for identical content flag each other as inconsistent and both degrade to
  unassessed. Since #21 this holds whatever `embedding_version` they declare, because the
  version no longer partitions the check. Fail-closed, but a new failure mode.
- K independently-delegated identities with distinct evidence sources and no embeddings
  remain indistinguishable from K independent sources by aggregation alone. Tracked in
  issue #10. Closing it needs authorization bound into the epoch certificate (issue #8),
  planned for a later release.

## [0.1.0] - 2026-03-23

### Added

**Core Engine**
- Merkle-CRDT synchronization engine with Actor Model (zero-shared state).
- Slab/Arena allocation with O(1) insertion and SoA layout.
- Durable persistence via redb with ChaCha20Poly1305 encryption at rest.
- HKDF-SHA256 key derivation with domain separation.
- Cached merkle root with invalidation-on-write.
- Mark-and-sweep GC with slab memory reclamation.
- Epoch-based GC tracking integrated into the CRDT actor.
- Property-based testing with `proptest` and saved regression seeds.

**Networking & Security**
- UDP gossip with Noise Protocol XX encrypted sessions (default on).
- Per-peer token bucket rate limiting (integer arithmetic).
- O(1) gossip deduplication via HashSet + VecDeque.
- TTL replay attack detection with circuit breaker.
- Session LRU eviction (TTL + max count).
- Protocol version range negotiation for rolling upgrades.
- Ed25519 identity with zero-trust signature verification.
- BLAKE3 hashing for Merkle-DAG nodes.

**Decision Engine & Consensus**
- Pluggable `DecisionEngine` trait with `RuleEngine` implementation.
- Hot-reload rules from `aimp_rules.json` (no restart needed).
- BFT quorum voting with persistent verified decisions.
- Typed `Payload` enum per opcode (compile-time safety).

**Observability**
- Prometheus counters, gauges, and latency histograms.
- Composite `/health` endpoint with sub-checks and HTTP status codes.
- Structured `SystemEvent` logging with TUI dashboard (ratatui).

**Operations & Deployment**
- Unified `AimpError` type hierarchy.
- Config validation (rejects invalid parameter combinations).
- Graceful shutdown with SIGINT/SIGTERM handling and 5-second timeout.
- Systemd hardened service file with security sandboxing.
- Firecracker microVM rootfs builder for multi-tenant edge gateways.
- Cross-compilation Makefile (ARM64, ARMv7, x86_64 musl static binaries).
- Cargo release profiles (LTO, strip, panic=abort).
- CI/CD: GitHub Actions for lint, test, security audit, docs, cross-compiled releases.

**Ecosystem**
- Python SDK (`aimp-client` package) with `AimpClient`, `AimpIdentity`, `OpCode`.
- CLI tool (`aimp-cli`) with `infer`, `ping`, `health`, `metrics` subcommands.
- Rustdoc published to GitHub Pages.
- TLA+ formal specification with convergence + quorum safety proofs.
- Chaos testing testbed (Python) for signature poisoning and replay attacks.
