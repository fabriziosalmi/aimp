use crate::config;
use crate::crypto::Identity;
use snow::{Builder, HandshakeState, TransportState};
use std::collections::{HashMap, VecDeque};
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Instant;
use tokio::sync::RwLock;

/// Maximum number of outbound application payloads queued per peer while a
/// Noise XX handshake is in progress.
const MAX_PENDING_PER_PEER: usize = 16;

/// Result of processing an incoming UDP datagram through the Noise layer.
#[derive(Debug)]
pub enum IncomingAction {
    /// Send this Noise handshake reply to the peer, followed by any queued
    /// encrypted transport messages flushed once the handshake completes.
    HandshakeReply {
        reply: Vec<u8>,
        flushed: Vec<Vec<u8>>,
    },
    /// Handshake just completed with no further handshake reply needed; send
    /// any queued encrypted transport messages to the peer.
    HandshakeComplete { flushed: Vec<Vec<u8>> },
    /// Decrypted application payload from an active Noise transport session.
    Message(Vec<u8>),
    /// Packet could not be processed (malformed or invalid session).
    Invalid,
}

/// State machine for a Noise Protocol XX session with a single peer.
pub enum SecureState {
    Handshaking(Box<HandshakeState>),
    Active(TransportState),
    Invalid,
}

/// A Noise Protocol XX session with a specific peer, tracking handshake or transport state.
pub struct SecureSession {
    pub state: SecureState,
    pub peer_addr: SocketAddr,
    /// Last time this session was used (for LRU eviction).
    pub last_used: Instant,
    /// Outbound application payloads queued while the 3-step Noise XX handshake completes.
    pending: VecDeque<Vec<u8>>,
}

/// Manages Noise Protocol XX sessions for all connected peers.
///
/// Sessions are evicted when the count exceeds `SESSION_MAX_COUNT` or
/// when a session has been idle longer than `SESSION_TTL_SECS`.
pub struct SessionManager {
    identity: Arc<Identity>,
    sessions: Arc<RwLock<HashMap<SocketAddr, SecureSession>>>,
}

impl SessionManager {
    pub fn new(identity: Arc<Identity>) -> Self {
        Self {
            identity,
            sessions: Arc::new(RwLock::new(HashMap::new())),
        }
    }

    /// Evict sessions that are expired or over capacity.
    /// Must be called while holding the write lock (sessions passed by ref).
    fn evict_stale(sessions: &mut HashMap<SocketAddr, SecureSession>) {
        let now = Instant::now();
        let ttl = std::time::Duration::from_secs(config::SESSION_TTL_SECS);

        // Remove expired sessions and invalid sessions
        sessions.retain(|_, s| {
            now.duration_since(s.last_used) < ttl && !matches!(s.state, SecureState::Invalid)
        });

        // If still over capacity, remove oldest sessions
        while sessions.len() > config::SESSION_MAX_COUNT {
            let oldest = sessions
                .iter()
                .min_by_key(|(_, s)| s.last_used)
                .map(|(addr, _)| *addr);

            if let Some(addr) = oldest {
                sessions.remove(&addr);
            } else {
                break;
            }
        }
    }

    /// Flush queued application payloads once the session has entered Active transport mode.
    fn flush_pending(session: &mut SecureSession) -> Vec<Vec<u8>> {
        let mut out = Vec::new();
        if let SecureState::Active(ref mut transport) = session.state {
            while let Some(payload) = session.pending.pop_front() {
                let mut buf = vec![0u8; payload.len() + 16];
                if let Ok(n) = transport.write_message(&payload, &mut buf) {
                    buf.truncate(n);
                    out.push(buf);
                }
            }
        }
        out
    }

    /// Prepares an encrypted message for a peer.
    ///
    /// If no session exists, initiates a Noise XX handshake and queues `payload`
    /// to be encrypted and flushed automatically as soon as the handshake finishes.
    pub async fn wrap(&self, peer: SocketAddr, payload: &[u8]) -> (Vec<u8>, bool) {
        let mut sessions = self.sessions.write().await;

        Self::evict_stale(&mut sessions);

        let session = sessions
            .entry(peer)
            .or_insert_with(|| SecureSession::new_initiator(&self.identity, peer));

        session.last_used = Instant::now();

        match &mut session.state {
            SecureState::Active(transport) => {
                let mut buf = vec![0u8; payload.len() + 16];
                if let Ok(n) = transport.write_message(payload, &mut buf) {
                    buf.truncate(n);
                    return (buf, false);
                }
                (vec![], false)
            }
            SecureState::Handshaking(handshake) => {
                if !payload.is_empty() && session.pending.len() < MAX_PENDING_PER_PEER {
                    session.pending.push_back(payload.to_vec());
                }
                if !handshake.is_my_turn() {
                    return (vec![], true);
                }
                let mut buf = vec![0u8; 1024];
                if let Ok(n) = handshake.write_message(&[], &mut buf) {
                    buf.truncate(n);
                    if handshake.is_handshake_finished() {
                        if let SecureState::Handshaking(hs) =
                            std::mem::replace(&mut session.state, SecureState::Invalid)
                        {
                            if let Ok(transport) = (*hs).into_transport_mode() {
                                session.state = SecureState::Active(transport);
                            }
                        }
                    }
                    return (buf, true);
                }
                // Fail closed: never reuse a HandshakeState after a write error.
                session.state = SecureState::Invalid;
                (vec![], true)
            }
            SecureState::Invalid => (vec![], false),
        }
    }

    /// Process an incoming datagram from `peer`, driving the 3-step Noise XX
    /// handshake to completion and flushing queued messages when Active.
    pub async fn process_incoming(&self, peer: SocketAddr, payload: &[u8]) -> IncomingAction {
        let mut sessions = self.sessions.write().await;

        Self::evict_stale(&mut sessions);

        let session = sessions
            .entry(peer)
            .or_insert_with(|| SecureSession::new_responder(&self.identity, peer));

        session.last_used = Instant::now();

        match &mut session.state {
            SecureState::Handshaking(handshake) => {
                if handshake.is_my_turn() {
                    session.state = SecureState::Invalid;
                    return IncomingAction::Invalid;
                }
                let mut buf = vec![0u8; 1024];
                if handshake.read_message(payload, &mut buf).is_err() {
                    // Fail closed: invalidate and drop the session on any handshake
                    // read error so a poisoned HandshakeState can never be reused.
                    session.state = SecureState::Invalid;
                    return IncomingAction::Invalid;
                }

                if handshake.is_handshake_finished() {
                    if let SecureState::Handshaking(hs) =
                        std::mem::replace(&mut session.state, SecureState::Invalid)
                    {
                        if let Ok(transport) = (*hs).into_transport_mode() {
                            session.state = SecureState::Active(transport);
                            let flushed = Self::flush_pending(session);
                            return IncomingAction::HandshakeComplete { flushed };
                        }
                    }
                    return IncomingAction::Invalid;
                }

                // Handshake not yet finished and now it is our turn to reply.
                let mut reply = vec![0u8; 1024];
                if let Ok(n) = handshake.write_message(&[], &mut reply) {
                    reply.truncate(n);
                    let mut flushed = Vec::new();
                    if handshake.is_handshake_finished() {
                        if let SecureState::Handshaking(hs) =
                            std::mem::replace(&mut session.state, SecureState::Invalid)
                        {
                            if let Ok(transport) = (*hs).into_transport_mode() {
                                session.state = SecureState::Active(transport);
                                flushed = Self::flush_pending(session);
                            }
                        }
                    }
                    return IncomingAction::HandshakeReply { reply, flushed };
                }

                session.state = SecureState::Invalid;
                IncomingAction::Invalid
            }
            SecureState::Active(transport) => {
                let mut buf = vec![0u8; payload.len()];
                if let Ok(n) = transport.read_message(payload, &mut buf) {
                    buf.truncate(n);
                    return IncomingAction::Message(buf);
                }
                IncomingAction::Invalid
            }
            SecureState::Invalid => IncomingAction::Invalid,
        }
    }

    /// Processes an incoming message from a peer.
    /// Returns Some(decrypted_payload) if it was a data message or a successful handshake step.
    pub async fn unwrap(&self, peer: SocketAddr, payload: &[u8]) -> Option<Vec<u8>> {
        match self.process_incoming(peer, payload).await {
            IncomingAction::Message(m) => Some(m),
            IncomingAction::HandshakeReply { .. } | IncomingAction::HandshakeComplete { .. } => {
                Some(Vec::new())
            }
            IncomingAction::Invalid => None,
        }
    }
}

impl SecureSession {
    pub fn new_initiator(identity: &Identity, peer_addr: SocketAddr) -> Self {
        let builder = Builder::new("Noise_XX_25519_ChaChaPoly_BLAKE2s".parse().unwrap());
        let static_key = identity.noise_static_secret.to_bytes();
        let handshake = builder
            .local_private_key(&static_key)
            .and_then(|b| b.build_initiator())
            .unwrap();

        Self {
            state: SecureState::Handshaking(Box::new(handshake)),
            peer_addr,
            last_used: Instant::now(),
            pending: VecDeque::new(),
        }
    }

    pub fn new_responder(identity: &Identity, peer_addr: SocketAddr) -> Self {
        let builder = Builder::new("Noise_XX_25519_ChaChaPoly_BLAKE2s".parse().unwrap());
        let static_key = identity.noise_static_secret.to_bytes();
        let handshake = builder
            .local_private_key(&static_key)
            .and_then(|b| b.build_responder())
            .unwrap();

        Self {
            state: SecureState::Handshaking(Box::new(handshake)),
            peer_addr,
            last_used: Instant::now(),
            pending: VecDeque::new(),
        }
    }
}
