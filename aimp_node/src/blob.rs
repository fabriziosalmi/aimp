//! AIMP v0.6.0 — Content-Addressed Blob Store, Manifests, Pinning & Noise-Framed TCP Fetch (ADR 005 §4)
//!
//! Large encrypted artifacts stay out of the `DagArena` RAM slab and off the
//! 65KB UDP gossip path:
//! - The DAG carries only a small encrypted [`BlobManifest`], optionally pinned
//!   so `MerkleCrdtEngine::compact_history` never evicts it.
//! - Encrypted chunks live in [`BlobStore`] (content-addressed by BLAKE3 hash)
//!   with explicit pinning respected by [`BlobStore::gc_unpinned`].
//! - Peers fetch manifests and chunks over a dedicated **Noise XX framed TCP**
//!   channel ([`BlobTcpServer`] / [`BlobTcpClient`]) reusing `snow` and `tokio`.

use crate::auth::GroupId;
use crate::crypto::Identity;
use crate::group::{EncryptedPayload, GroupCryptoError, GroupEpochKey};
use crate::protocol::{Hash32, NodeId};
use rustc_hash::{FxHashMap, FxHashSet};
use serde::{Deserialize, Serialize};
use snow::{Builder, TransportState};
use std::net::SocketAddr;
use std::sync::Arc;
use thiserror::Error;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::RwLock;

/// Default plaintext chunk size (32 KiB) so each encrypted Noise frame stays well
/// within the 65,535-byte Noise protocol message limit.
pub const DEFAULT_CHUNK_SIZE: usize = 32 * 1024;

/// Maximum Noise message size accepted on the TCP framing layer (Noise spec cap).
const MAX_NOISE_FRAME: usize = 65_535;

const CHUNK_INDEX_DOMAIN: &[u8] = b"aimp.blob_chunk_idx.v1";
const NOISE_PATTERN: &str = "Noise_XX_25519_ChaChaPoly_BLAKE2s";

/// Errors returned by blob storage, manifest verification, and Noise-framed TCP fetch.
#[derive(Error, Debug)]
pub enum BlobError {
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("Group crypto error: {0}")]
    Crypto(#[from] GroupCryptoError),
    #[error("Serialization error: {0}")]
    Serde(String),
    #[error("Noise transport error: {0}")]
    Noise(String),
    #[error("Chunk size must be between 1 and {max} bytes")]
    InvalidChunkSize { max: usize },
    #[error("Missing chunk {0}")]
    MissingChunk(String),
    #[error("Chunk hash mismatch at index {0}")]
    ChunkHashMismatch(usize),
    #[error("Reassembled plaintext hash does not match manifest blob_hash")]
    BlobHashMismatch,
    #[error("Frame exceeds maximum Noise message size ({0} bytes)")]
    FrameTooLarge(usize),
}

/// Encrypted manifest describing a chunked content-addressed blob (ADR 005 §4).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct BlobManifest {
    #[serde(with = "serde_bytes")]
    pub blob_hash: Hash32,
    #[serde(with = "serde_bytes")]
    pub ciphertext_hash: Hash32,
    pub total_size: u64,
    pub chunk_size: u32,
    pub chunk_hashes: Vec<Hash32>,
    pub content_type: String,
    pub pin: bool,
}

fn chunk_context_hash(blob_hash: &Hash32, chunk_index: u32) -> Hash32 {
    let mut h = blake3::Hasher::new();
    h.update(CHUNK_INDEX_DOMAIN);
    h.update(blob_hash);
    h.update(&chunk_index.to_le_bytes());
    *h.finalize().as_bytes()
}

/// Local content-addressed store for encrypted blob chunks and manifests.
#[derive(Default)]
pub struct BlobStore {
    chunks: FxHashMap<Hash32, Vec<u8>>,
    manifests: FxHashMap<Hash32, EncryptedPayload>,
    pinned_chunks: FxHashSet<Hash32>,
    pinned_manifests: FxHashSet<Hash32>,
}

impl BlobStore {
    pub fn new() -> Self {
        Self::default()
    }

    /// Chunk `plaintext`, seal each chunk and the [`BlobManifest`] under `gek`,
    /// store all encrypted chunks and the encrypted manifest, and pin them when
    /// `pin` is true.
    #[allow(clippy::too_many_arguments)]
    pub fn seal_and_store_blob(
        &mut self,
        gek: &GroupEpochKey,
        group_id: GroupId,
        epoch: u64,
        origin_pubkey: &NodeId,
        parents_hash: &Hash32,
        plaintext: &[u8],
        chunk_size: usize,
        content_type: impl Into<String>,
        pin: bool,
    ) -> Result<(BlobManifest, EncryptedPayload), BlobError> {
        // Leave headroom for EncryptedPayload metadata + AEAD tag + RPC wrapper inside 65,535-byte Noise frame.
        const MAX_CHUNK: usize = 48 * 1024;
        if chunk_size == 0 || chunk_size > MAX_CHUNK {
            return Err(BlobError::InvalidChunkSize { max: MAX_CHUNK });
        }

        let blob_hash = *blake3::hash(plaintext).as_bytes();
        let mut chunk_hashes = Vec::new();
        let mut ct_hasher = blake3::Hasher::new();

        let slices: Vec<&[u8]> = if plaintext.is_empty() {
            vec![&[]]
        } else {
            plaintext.chunks(chunk_size).collect()
        };

        for (idx, chunk) in slices.into_iter().enumerate() {
            let ctx = chunk_context_hash(&blob_hash, idx as u32);
            let enc_chunk =
                EncryptedPayload::seal(gek, group_id, epoch, origin_pubkey, &ctx, chunk)?;
            let serialized =
                rmp_serde::to_vec(&enc_chunk).map_err(|e| BlobError::Serde(e.to_string()))?;
            let ch = *blake3::hash(&serialized).as_bytes();
            ct_hasher.update(&ch);
            self.chunks.insert(ch, serialized);
            if pin {
                self.pinned_chunks.insert(ch);
            }
            chunk_hashes.push(ch);
        }

        let manifest = BlobManifest {
            blob_hash,
            ciphertext_hash: *ct_hasher.finalize().as_bytes(),
            total_size: plaintext.len() as u64,
            chunk_size: chunk_size as u32,
            chunk_hashes,
            content_type: content_type.into(),
            pin,
        };

        let manifest_bytes =
            rmp_serde::to_vec(&manifest).map_err(|e| BlobError::Serde(e.to_string()))?;
        let enc_manifest = EncryptedPayload::seal(
            gek,
            group_id,
            epoch,
            origin_pubkey,
            parents_hash,
            &manifest_bytes,
        )?;
        let manifest_hash = enc_manifest.content_hash;
        self.manifests.insert(manifest_hash, enc_manifest.clone());
        if pin {
            self.pinned_manifests.insert(manifest_hash);
        }

        Ok((manifest, enc_manifest))
    }

    pub fn put_chunk(&mut self, serialized_chunk: Vec<u8>, pin: bool) -> Hash32 {
        let hash = *blake3::hash(&serialized_chunk).as_bytes();
        self.chunks.insert(hash, serialized_chunk);
        if pin {
            self.pinned_chunks.insert(hash);
        }
        hash
    }

    pub fn get_chunk(&self, hash: &Hash32) -> Option<Vec<u8>> {
        self.chunks.get(hash).cloned()
    }

    pub fn put_manifest(&mut self, manifest: EncryptedPayload, pin: bool) -> Hash32 {
        let hash = manifest.content_hash;
        self.manifests.insert(hash, manifest);
        if pin {
            self.pinned_manifests.insert(hash);
        }
        hash
    }

    pub fn get_manifest(&self, hash: &Hash32) -> Option<EncryptedPayload> {
        self.manifests.get(hash).cloned()
    }

    pub fn chunk_count(&self) -> usize {
        self.chunks.len()
    }

    pub fn manifest_count(&self) -> usize {
        self.manifests.len()
    }

    /// Garbage-collect all unpinned chunks and manifests while preserving pinned items.
    pub fn gc_unpinned(&mut self) -> usize {
        let before = self.chunks.len() + self.manifests.len();
        self.chunks.retain(|h, _| self.pinned_chunks.contains(h));
        self.manifests
            .retain(|h, _| self.pinned_manifests.contains(h));
        let after = self.chunks.len() + self.manifests.len();
        before.saturating_sub(after)
    }

    /// Open an encrypted manifest stored in this store or received over the wire.
    pub fn open_manifest(
        enc_manifest: &EncryptedPayload,
        gek: &GroupEpochKey,
        origin_pubkey: &NodeId,
        parents_hash: &Hash32,
    ) -> Result<BlobManifest, BlobError> {
        let bytes = enc_manifest.open(gek, origin_pubkey, parents_hash)?;
        rmp_serde::from_slice(&bytes).map_err(|e| BlobError::Serde(e.to_string()))
    }

    /// Verify and decrypt every chunk referenced by `manifest` and verify `blob_hash`.
    pub fn reassemble_and_open(
        &self,
        manifest: &BlobManifest,
        gek: &GroupEpochKey,
        origin_pubkey: &NodeId,
    ) -> Result<Vec<u8>, BlobError> {
        let mut plaintext = Vec::with_capacity(manifest.total_size as usize);
        for (idx, chunk_hash) in manifest.chunk_hashes.iter().enumerate() {
            let raw = self
                .chunks
                .get(chunk_hash)
                .ok_or_else(|| BlobError::MissingChunk(hex::encode(chunk_hash)))?;
            if blake3::hash(raw).as_bytes() != chunk_hash {
                return Err(BlobError::ChunkHashMismatch(idx));
            }
            let enc_chunk: EncryptedPayload =
                rmp_serde::from_slice(raw).map_err(|e| BlobError::Serde(e.to_string()))?;
            let ctx = chunk_context_hash(&manifest.blob_hash, idx as u32);
            let pt = enc_chunk.open(gek, origin_pubkey, &ctx)?;
            plaintext.extend_from_slice(&pt);
        }
        if *blake3::hash(&plaintext).as_bytes() != manifest.blob_hash {
            return Err(BlobError::BlobHashMismatch);
        }
        Ok(plaintext)
    }
}

// ---------------------------------------------------------------------------
// Noise-framed TCP chunked fetch channel (ADR 005 §4, Q1 = Noise-framed TCP)
// ---------------------------------------------------------------------------

#[derive(Debug, Serialize, Deserialize)]
enum BlobRpcReq {
    FetchManifest(#[serde(with = "serde_bytes")] Hash32),
    FetchChunk(#[serde(with = "serde_bytes")] Hash32),
}

#[derive(Debug, Serialize, Deserialize)]
enum BlobRpcRes {
    Manifest(Option<EncryptedPayload>),
    Chunk(Option<Vec<u8>>),
}

async fn write_raw_frame(stream: &mut TcpStream, data: &[u8]) -> Result<(), BlobError> {
    if data.len() > MAX_NOISE_FRAME {
        return Err(BlobError::FrameTooLarge(data.len()));
    }
    let len = (data.len() as u32).to_be_bytes();
    stream.write_all(&len).await?;
    stream.write_all(data).await?;
    Ok(())
}

async fn read_raw_frame(stream: &mut TcpStream) -> Result<Vec<u8>, BlobError> {
    let mut len_buf = [0u8; 4];
    stream.read_exact(&mut len_buf).await?;
    let len = u32::from_be_bytes(len_buf) as usize;
    if len > MAX_NOISE_FRAME {
        return Err(BlobError::FrameTooLarge(len));
    }
    let mut buf = vec![0u8; len];
    stream.read_exact(&mut buf).await?;
    Ok(buf)
}

async fn write_noise_msg(
    stream: &mut TcpStream,
    transport: &mut TransportState,
    plaintext: &[u8],
) -> Result<(), BlobError> {
    if plaintext.len() + 16 > MAX_NOISE_FRAME {
        return Err(BlobError::FrameTooLarge(plaintext.len() + 16));
    }
    let mut out = vec![0u8; plaintext.len() + 16];
    let n = transport
        .write_message(plaintext, &mut out)
        .map_err(|e| BlobError::Noise(e.to_string()))?;
    out.truncate(n);
    write_raw_frame(stream, &out).await
}

async fn read_noise_msg(
    stream: &mut TcpStream,
    transport: &mut TransportState,
) -> Result<Vec<u8>, BlobError> {
    let frame = read_raw_frame(stream).await?;
    let mut out = vec![0u8; frame.len()];
    let n = transport
        .read_message(&frame, &mut out)
        .map_err(|e| BlobError::Noise(e.to_string()))?;
    out.truncate(n);
    Ok(out)
}

/// Noise-XX authenticated TCP server serving encrypted manifests and chunks from [`BlobStore`].
pub struct BlobTcpServer;

impl BlobTcpServer {
    /// Handle a single incoming TCP connection: complete Noise XX responder handshake,
    /// then serve `FetchManifest` / `FetchChunk` requests until EOF.
    pub async fn handle_connection(
        mut stream: TcpStream,
        identity: Arc<Identity>,
        store: Arc<RwLock<BlobStore>>,
    ) -> Result<(), BlobError> {
        let static_key = identity.noise_static_secret.to_bytes();
        let mut hs = Builder::new(NOISE_PATTERN.parse().unwrap())
            .local_private_key(&static_key)
            .and_then(|b| b.build_responder())
            .map_err(|e| BlobError::Noise(e.to_string()))?;

        // Noise XX 3-step responder: read msg1 -> write msg2 -> read msg3
        let mut buf = vec![0u8; 1024];
        let msg1 = read_raw_frame(&mut stream).await?;
        hs.read_message(&msg1, &mut buf)
            .map_err(|e| BlobError::Noise(e.to_string()))?;
        let n = hs
            .write_message(&[], &mut buf)
            .map_err(|e| BlobError::Noise(e.to_string()))?;
        write_raw_frame(&mut stream, &buf[..n]).await?;
        let msg3 = read_raw_frame(&mut stream).await?;
        hs.read_message(&msg3, &mut buf)
            .map_err(|e| BlobError::Noise(e.to_string()))?;

        let mut transport = hs
            .into_transport_mode()
            .map_err(|e| BlobError::Noise(e.to_string()))?;

        loop {
            let req_bytes = match read_noise_msg(&mut stream, &mut transport).await {
                Ok(b) => b,
                Err(BlobError::Io(e)) if e.kind() == std::io::ErrorKind::UnexpectedEof => {
                    return Ok(());
                }
                Err(e) => return Err(e),
            };
            let req: BlobRpcReq =
                rmp_serde::from_slice(&req_bytes).map_err(|e| BlobError::Serde(e.to_string()))?;
            let res = {
                let guard = store.read().await;
                match req {
                    BlobRpcReq::FetchManifest(h) => BlobRpcRes::Manifest(guard.get_manifest(&h)),
                    BlobRpcReq::FetchChunk(h) => BlobRpcRes::Chunk(guard.get_chunk(&h)),
                }
            };
            let res_bytes = rmp_serde::to_vec(&res).map_err(|e| BlobError::Serde(e.to_string()))?;
            write_noise_msg(&mut stream, &mut transport, &res_bytes).await?;
        }
    }

    /// Accept connections on `listener` and spawn a Noise-framed handler per peer.
    pub async fn serve(
        listener: TcpListener,
        identity: Arc<Identity>,
        store: Arc<RwLock<BlobStore>>,
    ) -> std::io::Result<()> {
        loop {
            let (stream, _) = listener.accept().await?;
            let id = identity.clone();
            let st = store.clone();
            tokio::spawn(async move {
                let _ = Self::handle_connection(stream, id, st).await;
            });
        }
    }
}

/// Noise-XX authenticated TCP client for fetching encrypted manifests and chunks.
pub struct BlobTcpClient {
    stream: TcpStream,
    transport: TransportState,
}

impl BlobTcpClient {
    /// Connect to `addr` and complete the 3-step Noise XX initiator handshake.
    pub async fn connect(addr: SocketAddr, identity: &Identity) -> Result<Self, BlobError> {
        let mut stream = TcpStream::connect(addr).await?;
        let static_key = identity.noise_static_secret.to_bytes();
        let mut hs = Builder::new(NOISE_PATTERN.parse().unwrap())
            .local_private_key(&static_key)
            .and_then(|b| b.build_initiator())
            .map_err(|e| BlobError::Noise(e.to_string()))?;

        // Noise XX 3-step initiator: write msg1 -> read msg2 -> write msg3
        let mut buf = vec![0u8; 1024];
        let n1 = hs
            .write_message(&[], &mut buf)
            .map_err(|e| BlobError::Noise(e.to_string()))?;
        write_raw_frame(&mut stream, &buf[..n1]).await?;
        let msg2 = read_raw_frame(&mut stream).await?;
        hs.read_message(&msg2, &mut buf)
            .map_err(|e| BlobError::Noise(e.to_string()))?;
        let n3 = hs
            .write_message(&[], &mut buf)
            .map_err(|e| BlobError::Noise(e.to_string()))?;
        write_raw_frame(&mut stream, &buf[..n3]).await?;

        let transport = hs
            .into_transport_mode()
            .map_err(|e| BlobError::Noise(e.to_string()))?;

        Ok(Self { stream, transport })
    }

    pub async fn fetch_manifest(
        &mut self,
        manifest_hash: Hash32,
    ) -> Result<Option<EncryptedPayload>, BlobError> {
        let req = rmp_serde::to_vec(&BlobRpcReq::FetchManifest(manifest_hash))
            .map_err(|e| BlobError::Serde(e.to_string()))?;
        write_noise_msg(&mut self.stream, &mut self.transport, &req).await?;
        let res_bytes = read_noise_msg(&mut self.stream, &mut self.transport).await?;
        match rmp_serde::from_slice::<BlobRpcRes>(&res_bytes)
            .map_err(|e| BlobError::Serde(e.to_string()))?
        {
            BlobRpcRes::Manifest(m) => Ok(m),
            _ => Err(BlobError::Serde("unexpected RPC response variant".into())),
        }
    }

    pub async fn fetch_chunk(&mut self, chunk_hash: Hash32) -> Result<Option<Vec<u8>>, BlobError> {
        let req = rmp_serde::to_vec(&BlobRpcReq::FetchChunk(chunk_hash))
            .map_err(|e| BlobError::Serde(e.to_string()))?;
        write_noise_msg(&mut self.stream, &mut self.transport, &req).await?;
        let res_bytes = read_noise_msg(&mut self.stream, &mut self.transport).await?;
        match rmp_serde::from_slice::<BlobRpcRes>(&res_bytes)
            .map_err(|e| BlobError::Serde(e.to_string()))?
        {
            BlobRpcRes::Chunk(c) => Ok(c),
            _ => Err(BlobError::Serde("unexpected RPC response variant".into())),
        }
    }

    /// Fetch all chunks referenced by `manifest` into `local_store`, verify hashes,
    /// and reassemble/decrypt the full plaintext using `gek`.
    pub async fn fetch_and_open_blob(
        &mut self,
        manifest: &BlobManifest,
        local_store: &mut BlobStore,
        gek: &GroupEpochKey,
        origin_pubkey: &NodeId,
    ) -> Result<Vec<u8>, BlobError> {
        for (idx, chunk_hash) in manifest.chunk_hashes.iter().enumerate() {
            let chunk = self
                .fetch_chunk(*chunk_hash)
                .await?
                .ok_or_else(|| BlobError::MissingChunk(hex::encode(chunk_hash)))?;
            if blake3::hash(&chunk).as_bytes() != chunk_hash {
                return Err(BlobError::ChunkHashMismatch(idx));
            }
            local_store.put_chunk(chunk, manifest.pin);
        }
        local_store.reassemble_and_open(manifest, gek, origin_pubkey)
    }
}
