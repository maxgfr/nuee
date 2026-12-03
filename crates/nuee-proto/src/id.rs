//! Identities, content hashes, domain-separated signatures and admission proofs.

use core::fmt;
use core::str::FromStr;

use std::sync::Arc;

use pqbox::{Suite, sign};
use serde::{Deserialize, Serialize};

use crate::bounded::BoundedBytes;

pub use iroh_base::{EndpointId, PublicKey, SecretKey};

/// The pqbox suite of every key, sealed box and signature nuee makes: `pqbox-max`
/// (ML-KEM-1024 + ECDH P-384, ML-DSA-87 + ECDSA P-384).
pub const SUITE: Suite = Suite::Max;

/// Domain of manifest signatures.
pub const DOMAIN_MANIFEST: &[u8] = b"nuee/v1/manifest";
/// Domain of task result signatures.
pub const DOMAIN_RESULT: &[u8] = b"nuee/v1/result";
/// Domain of replication order signatures.
pub const DOMAIN_PIN: &[u8] = b"nuee/v1/pin";
/// Domain of group roster signatures.
pub const DOMAIN_ROSTER: &[u8] = b"nuee/v1/roster";
/// Domain of a member's signature over a short-lived key acting for it.
pub const DOMAIN_DELEGATE: &[u8] = b"nuee/v1/delegate";

/// Admission proof label on `nuee/job/0`.
pub const PROOF_HELLO: &[u8] = b"nuee/v1/hello";
/// Admission proof label on `nuee/pin/0`.
pub const PROOF_PIN: &[u8] = b"nuee/v1/pin-hello";
/// Admission proof label on `nuee/tcp/0`.
pub const PROOF_TCP: &[u8] = b"nuee/v1/tcp-hello";
/// Admission proof label on `nuee/http/0`.
pub const PROOF_HTTP: &[u8] = b"nuee/v1/http-hello";

/// BLAKE3 digest of some content.
#[derive(Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Default, Serialize, Deserialize)]
pub struct Hash(pub [u8; 32]);

impl Hash {
    /// Hashes `bytes` with BLAKE3 (through pqbox).
    pub fn of(bytes: &[u8]) -> Self {
        Self(pqbox::hash::blake3(bytes))
    }
    /// Borrows the digest bytes.
    pub fn as_bytes(&self) -> &[u8; 32] {
        &self.0
    }
}

impl fmt::Display for Hash {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&data_encoding::HEXLOWER.encode(&self.0))
    }
}

impl fmt::Debug for Hash {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Hash({self})")
    }
}

/// A string is not 64 hex characters.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("expected 64 hex characters")]
pub struct HashParseError;

impl FromStr for Hash {
    type Err = HashParseError;
    fn from_str(s: &str) -> Result<Self, HashParseError> {
        let bytes = data_encoding::HEXLOWER_PERMISSIVE
            .decode(s.as_bytes())
            .map_err(|_| HashParseError)?;
        let arr: [u8; 32] = bytes.try_into().map_err(|_| HashParseError)?;
        Ok(Self(arr))
    }
}

/// The system CSPRNG, as pqbox takes it (pqbox is sans-IO and never draws randomness itself).
pub fn rng() -> getrandom04::rand_core::UnwrapErr<getrandom04::SysRng> {
    getrandom04::rand_core::UnwrapErr(getrandom04::SysRng)
}

/// Expands `secret` into a pqbox secret key of `len` raw bytes with HKDF-SHA-256 (salt `label`,
/// info a big-endian counter). The counter moves on only while `parse` refuses the bytes, which
/// happens when the P-384 half is not a valid scalar (a probability near 2^-190).
pub fn derive_key<T>(
    secret: &[u8],
    label: &[u8],
    len: usize,
    parse: impl Fn(&[u8]) -> pqbox::Result<T>,
) -> T {
    for counter in 0u32..=u32::MAX {
        let raw = pqbox::kdf::hkdf_sha256(secret, label, &counter.to_be_bytes(), len)
            .unwrap_or_else(|e| unreachable!("a short HKDF output is refused: {e}"));
        if let Ok(key) = parse(&raw) {
            return key;
        }
    }
    unreachable!("no valid key in 2^32 HKDF outputs")
}

/// Label of the signing key a node derives from its endpoint secret.
pub const KEY_NODE: &[u8] = b"nuee/v1/node-sign-key";
/// Label of the signing key a group derives from its group secret.
pub const KEY_GROUP: &[u8] = b"nuee/v1/group-sign-key";

/// Largest encoded verification key read from the wire (a `pqbox-max` one is 2,695 bytes).
const MAX_KEY_BYTES: usize = 4096;
/// Largest encoded signature read from the wire (a `pqbox-max` one is 4,729 bytes).
const MAX_SIG_BYTES: usize = 8192;

/// Fingerprint of a signing key: pqbox's SHA3-256 fingerprint of its public key. Links and
/// rosters name signers by it, and every signature is checked against the key it names.
#[derive(Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Default, Serialize, Deserialize)]
pub struct KeyId(pub [u8; 32]);

impl KeyId {
    /// Borrows the fingerprint bytes.
    pub fn as_bytes(&self) -> &[u8; 32] {
        &self.0
    }
}

impl fmt::Display for KeyId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&data_encoding::HEXLOWER.encode(&self.0))
    }
}

impl fmt::Debug for KeyId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "KeyId({self})")
    }
}

impl FromStr for KeyId {
    type Err = HashParseError;
    fn from_str(s: &str) -> Result<Self, HashParseError> {
        s.parse::<Hash>().map(|h| Self(h.0))
    }
}

/// A key or signature read from the wire is not a valid `pqbox-max` object.
#[derive(Debug, Clone, thiserror::Error)]
#[error("invalid pqbox object: {0}")]
pub struct KeyError(pub pqbox::Error);

/// A `pqbox-max` composite verification key (ML-DSA-87 + ECDSA P-384).
#[derive(Clone)]
pub struct VerifyKey(Arc<sign::PublicKey>);

impl VerifyKey {
    /// The fingerprint naming this key.
    pub fn id(&self) -> KeyId {
        KeyId(*self.0.fingerprint())
    }

    /// The serialized key (pqbox format, with its header).
    pub fn to_bytes(&self) -> Vec<u8> {
        self.0.to_bytes()
    }

    /// Parses a serialized key; only `pqbox-max` keys are accepted.
    pub fn from_bytes(bytes: &[u8]) -> Result<Self, KeyError> {
        sign::PublicKey::from_bytes(bytes)
            .map(|k| Self(Arc::new(k)))
            .map_err(KeyError)
    }

    /// Checks a signature over `domain || msg` made by this key.
    pub fn verify(&self, domain: &[u8], msg: &[u8], sig: &Signature) -> bool {
        self.0.verify(&[domain, msg].concat(), &sig.0).is_ok()
    }
}

impl PartialEq for VerifyKey {
    fn eq(&self, other: &Self) -> bool {
        self.0.fingerprint() == other.0.fingerprint()
    }
}

impl Eq for VerifyKey {}

impl fmt::Debug for VerifyKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "VerifyKey({})", self.id())
    }
}

impl Serialize for VerifyKey {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.serialize_bytes(&self.to_bytes())
    }
}

impl<'de> Deserialize<'de> for VerifyKey {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let bytes = BoundedBytes::<MAX_KEY_BYTES>::deserialize(d)?;
        Self::from_bytes(&bytes).map_err(serde::de::Error::custom)
    }
}

/// A `pqbox-max` composite signature (ML-DSA-87 + ECDSA P-384): it verifies only if both
/// component signatures do.
#[derive(Clone, PartialEq, Eq)]
pub struct Signature(sign::Signature);

impl Signature {
    /// The serialized signature (pqbox format, with its header).
    pub fn to_bytes(&self) -> Vec<u8> {
        self.0.to_bytes()
    }

    /// Parses a serialized signature; only `pqbox-max` signatures are accepted.
    pub fn from_bytes(bytes: &[u8]) -> Result<Self, KeyError> {
        sign::Signature::from_bytes(bytes)
            .map(Self)
            .map_err(KeyError)
    }
}

impl fmt::Debug for Signature {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Signature({} bytes)", self.0.as_raw().len())
    }
}

impl Serialize for Signature {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.serialize_bytes(&self.to_bytes())
    }
}

impl<'de> Deserialize<'de> for Signature {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let bytes = BoundedBytes::<MAX_SIG_BYTES>::deserialize(d)?;
        Self::from_bytes(&bytes).map_err(serde::de::Error::custom)
    }
}

/// A `pqbox-max` composite signing key. Cloning shares the key; it is wiped when the last
/// clone is dropped.
#[derive(Clone)]
pub struct SigningKey(Arc<sign::SecretKey>);

impl SigningKey {
    /// The signing key derived from a 32-byte `secret` under `label` ([`KEY_NODE`],
    /// [`KEY_GROUP`]), with HKDF-SHA-256. The same secret always gives the same key.
    pub fn derive(secret: &[u8; 32], label: &[u8]) -> Self {
        let key = derive_key(secret, label, sign::secret_key_len(SUITE), |raw| {
            sign::SecretKey::from_raw(SUITE, raw)
        });
        Self(Arc::new(key))
    }

    /// The matching verification key.
    pub fn verify_key(&self) -> VerifyKey {
        VerifyKey(Arc::new(self.0.public_key().clone()))
    }

    /// The fingerprint naming this key.
    pub fn id(&self) -> KeyId {
        KeyId(*self.0.public_key().fingerprint())
    }

    /// Signs `domain || msg` (hedged: fresh randomness from the system source).
    pub fn sign(&self, domain: &[u8], msg: &[u8]) -> Signature {
        let sig = self
            .0
            .sign(&[domain, msg].concat(), &mut rng())
            .unwrap_or_else(|e| unreachable!("pqbox signing has no reachable failure: {e}"));
        Signature(sig)
    }
}

impl fmt::Debug for SigningKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "SigningKey({}, ..)", self.id())
    }
}

/// An endpoint identity with the `pqbox-max` signing key derived from its secret
/// ([`KEY_NODE`]). The endpoint key (Ed25519) only authenticates iroh connections; every
/// signature nuee makes and checks is the pqbox one.
#[derive(Clone)]
pub struct NodeKey {
    secret: SecretKey,
    signing: SigningKey,
}

impl NodeKey {
    /// The identity of `secret`, deriving its signing key.
    pub fn new(secret: SecretKey) -> Self {
        let signing = SigningKey::derive(&secret.to_bytes(), KEY_NODE);
        Self { secret, signing }
    }

    /// The identity of the 32-byte endpoint secret `bytes`.
    pub fn from_bytes(bytes: &[u8; 32]) -> Self {
        Self::new(SecretKey::from_bytes(bytes))
    }

    /// The endpoint secret.
    pub fn secret(&self) -> &SecretKey {
        &self.secret
    }

    /// The endpoint identity.
    pub fn public(&self) -> EndpointId {
        self.secret.public()
    }

    /// Fingerprint of the signing key.
    pub fn key_id(&self) -> KeyId {
        self.signing.id()
    }

    /// Verification key of the signing key.
    pub fn verify_key(&self) -> VerifyKey {
        self.signing.verify_key()
    }
}

impl fmt::Debug for NodeKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "NodeKey({}, {})", self.public(), self.signing.id())
    }
}

/// Something that signs on behalf of an endpoint identity.
pub trait Signer {
    /// Identity whose key produces the signatures.
    fn id(&self) -> EndpointId;
    /// The `pqbox-max` signing key.
    fn signing_key(&self) -> &SigningKey;
    /// Signs `domain || msg`.
    fn sign(&self, domain: &[u8], msg: &[u8]) -> Signature {
        self.signing_key().sign(domain, msg)
    }
    /// The verification key of the signatures.
    fn verify_key(&self) -> VerifyKey {
        self.signing_key().verify_key()
    }
    /// The fingerprint of the signing key.
    fn key_id(&self) -> KeyId {
        self.signing_key().id()
    }
}

impl Signer for NodeKey {
    fn id(&self) -> EndpointId {
        self.public()
    }
    fn signing_key(&self) -> &SigningKey {
        &self.signing
    }
}

/// Signs `domain || msg` with `signer`.
pub fn sign_domain(signer: &dyn Signer, domain: &[u8], msg: &[u8]) -> Signature {
    signer.sign(domain, msg)
}

/// Checks a signature over `domain || msg` made by `key`.
pub fn verify_domain(key: &VerifyKey, domain: &[u8], msg: &[u8], sig: &Signature) -> bool {
    key.verify(domain, msg, sig)
}

/// The system random source failed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("random source unavailable: {0}")]
pub struct RandomError(pub getrandom04::Error);

/// Draws a fresh 16-byte secret from the system random source.
pub fn new_secret16() -> Result<[u8; 16], RandomError> {
    let mut out = [0u8; 16];
    getrandom04::fill(&mut out).map_err(RandomError)?;
    Ok(out)
}

fn proof_message(label: &[u8], a: &EndpointId, b: &EndpointId) -> Vec<u8> {
    [label, a.as_bytes(), b.as_bytes()].concat()
}

/// Admission proof `HMAC-SHA256(secret, label || a || b)` (pqbox HMAC-SHA-256).
pub fn proof(label: &[u8], secret: &[u8], a: &EndpointId, b: &EndpointId) -> [u8; 32] {
    pqbox::kdf::hmac_sha256(secret, &proof_message(label, a, b))
        .unwrap_or_else(|_| unreachable!("HMAC accepts keys of any length"))
}

/// Checks an admission proof in constant time.
pub fn check_proof(
    label: &[u8],
    secret: &[u8],
    a: &EndpointId,
    b: &EndpointId,
    candidate: &[u8; 32],
) -> bool {
    pqbox::kdf::hmac_sha256_verify(secret, &proof_message(label, a, b), candidate)
}

/// Bytes signed by a worker for a result: `lease LE || output_hash`.
pub fn result_message(lease: u64, output_hash: &Hash) -> [u8; 40] {
    let mut out = [0u8; 40];
    out[..8].copy_from_slice(&lease.to_le_bytes());
    out[8..].copy_from_slice(&output_hash.0);
    out
}

/// Signs a task result for `lease`.
pub fn sign_result(signer: &dyn Signer, lease: u64, output_hash: &Hash) -> Signature {
    signer.sign(DOMAIN_RESULT, &result_message(lease, output_hash))
}

/// Checks a task result signature made by `worker`.
pub fn verify_result(worker: &VerifyKey, lease: u64, output_hash: &Hash, sig: &Signature) -> bool {
    verify_domain(
        worker,
        DOMAIN_RESULT,
        &result_message(lease, output_hash),
        sig,
    )
}
