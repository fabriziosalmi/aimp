use crate::protocol::envelope::{AimpData, AimpEnvelope, NodeId};
use std::path::Path;
use thiserror::Error;

/// Domain separation context for deriving the Noise X25519 static secret
/// from the 32-byte Ed25519 master seed.
const NOISE_STATIC_KDF_CONTEXT: &str = "aimp v2 noise static x25519 key";

/// Domain separation context for deriving input key material for encrypted
/// at-rest storage (`PersistentStore`) from the 32-byte Ed25519 master seed.
const STORAGE_IKM_KDF_CONTEXT: &str = "aimp v2 persistent store ikm";

fn derive_noise_static_secret(seed: &[u8; 32]) -> x25519_dalek::StaticSecret {
    let derived = blake3::derive_key(NOISE_STATIC_KDF_CONTEXT, seed);
    x25519_dalek::StaticSecret::from(derived)
}

/// Errors that can occur during cryptographic operations.
#[derive(Error, Debug)]
pub enum CryptoError {
    #[error("Serialization failure during signing/verification")]
    SerializationError,
    #[error("Cryptographic verification failed: Data Poisoning detected")]
    InvalidSignature,
    #[error("Invalid NodeId: Could not derive Public Key")]
    InvalidPublicKey,
}

// ============================================================================
// Default backend: ed25519-dalek
// ============================================================================
#[cfg(not(feature = "fast-crypto"))]
mod backend {
    use super::*;
    use ed25519_dalek::{Signer, SigningKey, VerifyingKey};
    use rand::rngs::OsRng;
    use rand::RngCore;

    pub struct Identity {
        signing_key: SigningKey,
        pub verifying_key: VerifyingKey,
        pub noise_static_secret: x25519_dalek::StaticSecret,
        pub noise_static_public: x25519_dalek::PublicKey,
    }

    impl Identity {
        pub fn new() -> Self {
            // A 32-byte seed from the OS, which is what `SigningKey::generate` draws. That
            // function takes a rand_core 0.10 RNG on ed25519-dalek 3, and `rand` here is 0.8.
            let mut seed = [0u8; 32];
            OsRng.fill_bytes(&mut seed);
            Self::from_secret_bytes(seed)
        }

        /// Reconstruct an Identity from a 32-byte Ed25519 secret seed.
        /// Useful for callers that persist the secret to disk and load
        /// it on subsequent boots so the `node_id` (derived public key)
        /// stays stable across restarts.
        pub fn from_secret_bytes(secret: [u8; 32]) -> Self {
            Self::build_from(SigningKey::from_bytes(&secret))
        }

        /// Return the 32-byte raw Ed25519 secret seed. Pair with
        /// [`Self::from_secret_bytes`] to round-trip identity through
        /// disk storage. Treat the returned bytes as confidential —
        /// they are equivalent to the node's signing private key.
        pub fn secret_bytes(&self) -> [u8; 32] {
            self.signing_key.to_bytes()
        }

        fn build_from(signing_key: SigningKey) -> Self {
            let verifying_key = signing_key.verifying_key();
            let secret_bytes = signing_key.to_bytes();
            let noise_static_secret = derive_noise_static_secret(&secret_bytes);
            let noise_static_public = x25519_dalek::PublicKey::from(&noise_static_secret);
            Self {
                signing_key,
                verifying_key,
                noise_static_secret,
                noise_static_public,
            }
        }

        /// Derive domain-separated input key material for encrypted at-rest storage.
        /// Never reuses the raw Ed25519 seed or the Noise static secret.
        pub fn storage_key_material(&self) -> [u8; 32] {
            blake3::derive_key(STORAGE_IKM_KDF_CONTEXT, &self.secret_bytes())
        }

        /// Load a persisted 32-byte Ed25519 seed from `path`, or generate and
        /// persist a new identity with 0600 permissions on Unix.
        pub fn load_or_create<P: AsRef<Path>>(path: P) -> std::io::Result<Self> {
            let path = path.as_ref();
            if path.exists() {
                let bytes = std::fs::read(path)?;
                if bytes.len() != 32 {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::InvalidData,
                        format!("Invalid identity key length: {} (expected 32)", bytes.len()),
                    ));
                }
                let mut seed = [0u8; 32];
                seed.copy_from_slice(&bytes);
                return Ok(Self::from_secret_bytes(seed));
            }

            if let Some(parent) = path.parent() {
                if !parent.as_os_str().is_empty() {
                    std::fs::create_dir_all(parent)?;
                }
            }
            let identity = Self::new();
            let seed = identity.secret_bytes();
            #[cfg(unix)]
            {
                use std::io::Write;
                use std::os::unix::fs::OpenOptionsExt;
                let mut file = std::fs::OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .mode(0o600)
                    .open(path)?;
                file.write_all(&seed)?;
                file.sync_all()?;
            }
            #[cfg(not(unix))]
            {
                std::fs::write(path, &seed)?;
            }
            Ok(identity)
        }

        pub fn node_id(&self) -> NodeId {
            self.verifying_key.to_bytes()
        }

        pub fn sign(&self, data: AimpData) -> Result<AimpEnvelope, CryptoError> {
            let bytes = rmp_serde::to_vec(&data).map_err(|_| CryptoError::SerializationError)?;
            let signature = self.signing_key.sign(&bytes).to_bytes();
            Ok(AimpEnvelope { data, signature })
        }

        pub fn sign_bytes(&self, bytes: &[u8]) -> [u8; 64] {
            self.signing_key.sign(bytes).to_bytes()
        }
    }

    impl Default for Identity {
        fn default() -> Self {
            Self::new()
        }
    }
}

// ============================================================================
// Fast backend: ring (BoringSSL assembly)
// ============================================================================
#[cfg(feature = "fast-crypto")]
mod backend {
    use super::*;
    use ring::signature::KeyPair;

    pub struct Identity {
        key_pair: ring::signature::Ed25519KeyPair,
        // ring never hands the seed back out of a key pair, so keep it to
        // support `secret_bytes`, matching the dalek backend's surface.
        seed: [u8; 32],
        public_key_bytes: [u8; 32],
        pub noise_static_secret: x25519_dalek::StaticSecret,
        pub noise_static_public: x25519_dalek::PublicKey,
    }

    impl Identity {
        pub fn new() -> Self {
            use ring::rand::SecureRandom;
            let rng = ring::rand::SystemRandom::new();
            let mut seed = [0u8; 32];
            rng.fill(&mut seed).unwrap();
            Self::from_secret_bytes(seed)
        }

        /// Reconstruct an Identity from a 32-byte Ed25519 secret seed.
        /// Same seed, same `node_id` and Noise key as the dalek backend.
        pub fn from_secret_bytes(secret: [u8; 32]) -> Self {
            let key_pair = ring::signature::Ed25519KeyPair::from_seed_unchecked(&secret)
                .expect("any 32-byte string is a valid Ed25519 seed");

            let mut public_key_bytes = [0u8; 32];
            public_key_bytes.copy_from_slice(key_pair.public_key().as_ref());

            let noise_static_secret = derive_noise_static_secret(&secret);
            let noise_static_public = x25519_dalek::PublicKey::from(&noise_static_secret);

            Self {
                key_pair,
                seed: secret,
                public_key_bytes,
                noise_static_secret,
                noise_static_public,
            }
        }

        /// Derive domain-separated input key material for encrypted at-rest storage.
        /// Never reuses the raw Ed25519 seed or the Noise static secret.
        pub fn storage_key_material(&self) -> [u8; 32] {
            blake3::derive_key(STORAGE_IKM_KDF_CONTEXT, &self.seed)
        }

        /// Load a persisted 32-byte Ed25519 seed from `path`, or generate and
        /// persist a new identity with 0600 permissions on Unix.
        pub fn load_or_create<P: AsRef<Path>>(path: P) -> std::io::Result<Self> {
            let path = path.as_ref();
            if path.exists() {
                let bytes = std::fs::read(path)?;
                if bytes.len() != 32 {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::InvalidData,
                        format!("Invalid identity key length: {} (expected 32)", bytes.len()),
                    ));
                }
                let mut seed = [0u8; 32];
                seed.copy_from_slice(&bytes);
                return Ok(Self::from_secret_bytes(seed));
            }

            if let Some(parent) = path.parent() {
                if !parent.as_os_str().is_empty() {
                    std::fs::create_dir_all(parent)?;
                }
            }
            let identity = Self::new();
            let seed = identity.secret_bytes();
            #[cfg(unix)]
            {
                use std::io::Write;
                use std::os::unix::fs::OpenOptionsExt;
                let mut file = std::fs::OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .mode(0o600)
                    .open(path)?;
                file.write_all(&seed)?;
                file.sync_all()?;
            }
            #[cfg(not(unix))]
            {
                std::fs::write(path, &seed)?;
            }
            Ok(identity)
        }

        /// Return the 32-byte raw Ed25519 secret seed. Treat it as
        /// confidential: it is the node's signing private key.
        pub fn secret_bytes(&self) -> [u8; 32] {
            self.seed
        }

        pub fn node_id(&self) -> NodeId {
            self.public_key_bytes
        }

        pub fn sign(&self, data: AimpData) -> Result<AimpEnvelope, CryptoError> {
            let bytes = rmp_serde::to_vec(&data).map_err(|_| CryptoError::SerializationError)?;
            let ring_sig = self.key_pair.sign(&bytes);
            let mut signature = [0u8; 64];
            signature.copy_from_slice(ring_sig.as_ref());
            Ok(AimpEnvelope { data, signature })
        }

        pub fn sign_bytes(&self, bytes: &[u8]) -> [u8; 64] {
            let ring_sig = self.key_pair.sign(bytes);
            let mut signature = [0u8; 64];
            signature.copy_from_slice(ring_sig.as_ref());
            signature
        }
    }

    impl Default for Identity {
        fn default() -> Self {
            Self::new()
        }
    }
}

pub use backend::Identity;
