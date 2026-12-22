// SPDX-License-Identifier: GPL-3.0-only
#![forbid(unsafe_code)]
//! Local managed key recovery. This crate does not define a backup payload format or implement transport.

mod crypto;
mod workflow;

pub use workflow::{enrollment, recover, DraftWrite, KeyVault};

use base64::engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD};
use base64::Engine;
use serde::{Deserialize, Serialize};
use std::fmt;
use zeroize::Zeroizing;

pub const FORMAT_VERSION: u64 = 2;
pub const KEY_VERSION: u64 = 1;
pub const CIPHER_SUITE: &str = "XCHACHA20-POLY1305-HKDF-SHA256-ED25519";
const MAX_VERSION: u64 = 9_007_199_254_740_991;
const RECOVERY_PREFIX: &str = "QS2-";
const KEY_BYTES: usize = 32;

#[derive(Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum Error {
    InvalidScope,
    InvalidVersion,
    InvalidEnvelope,
    UnsupportedProfile,
    InvalidRecoveryCode,
    RecoveryFailed,
    RecoveryConfirmationRequired,
    CommitMismatch,
    CryptoUnavailable,
    VaultUnavailable,
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::InvalidScope => "invalid or mismatched repository scope",
            Self::InvalidVersion => "stale or invalid envelope version",
            Self::InvalidEnvelope => "invalid encrypted envelope",
            Self::UnsupportedProfile => "unsupported managed recovery profile",
            Self::InvalidRecoveryCode => "invalid local recovery code",
            Self::RecoveryFailed => "could not authenticate the key envelope locally",
            Self::RecoveryConfirmationRequired => "re-enter the saved recovery code locally",
            Self::CommitMismatch => "server envelope does not match the prepared write",
            Self::CryptoUnavailable => "local cryptography unavailable",
            Self::VaultUnavailable => "local secure vault unavailable",
        })
    }
}

impl std::error::Error for Error {}

/// The authenticated `/storage/config` bucketId and generation, not a bucket name or local path.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Repository {
    id: String,
    generation: u64,
}

impl Repository {
    pub fn new(bucket_id: &str, generation: u64) -> Result<Self, Error> {
        if !(1..=128).contains(&bucket_id.len())
            || !bucket_id.as_bytes()[0].is_ascii_alphanumeric()
            || !bucket_id
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"._~-".contains(&b))
            || !(1..=MAX_VERSION).contains(&generation)
        {
            return Err(Error::InvalidScope);
        }
        Ok(Self {
            id: bucket_id.to_owned(),
            generation,
        })
    }

    pub fn bucket_id(&self) -> &str {
        &self.id
    }

    pub fn generation(&self) -> u64 {
        self.generation
    }
}

/// Zeroized on drop; deliberately not serializable, cloneable, or printable.
pub struct MasterKey(Zeroizing<[u8; KEY_BYTES]>);

impl MasterKey {
    /// For a trusted local vault adapter. Must be the original uniformly random key, never a password.
    /// The caller owns and must also clear the source buffer.
    pub fn from_vault_bytes(bytes: &[u8; KEY_BYTES]) -> Self {
        Self(Zeroizing::new(*bytes))
    }

    /// Trusted in-process payload engine or OS vault only. Do not put these bytes into an RPC or log.
    pub fn with_local_bytes<T>(&self, use_key: impl FnOnce(&[u8; KEY_BYTES]) -> T) -> T {
        use_key(&self.0)
    }
}

/// A separate, user-held 256-bit random secret. No password or account-reset derivation.
pub struct RecoverySecret(Zeroizing<[u8; KEY_BYTES]>);

impl RecoverySecret {
    pub fn generate() -> Result<Self, Error> {
        Ok(Self(crypto::random_bytes()?))
    }

    /// Input belongs to a trusted local UI. Pass a zeroizing UI buffer and erase it after use.
    pub fn from_code(code: &str) -> Result<Self, Error> {
        let encoded = code
            .strip_prefix(RECOVERY_PREFIX)
            .ok_or(Error::InvalidRecoveryCode)?;
        if encoded.len() != 43 {
            return Err(Error::InvalidRecoveryCode);
        }
        let mut secret = Zeroizing::new([0; KEY_BYTES]);
        if URL_SAFE_NO_PAD
            .decode_slice(encoded, secret.as_mut())
            .map_err(|_| Error::InvalidRecoveryCode)?
            != KEY_BYTES
        {
            return Err(Error::InvalidRecoveryCode);
        }
        Ok(Self(secret))
    }

    /// Provide the printable code only to the local recovery UI. The temporary text is erased on return.
    pub fn with_local_code<T>(&self, display: impl FnOnce(&str) -> T) -> T {
        let mut code = [0; RECOVERY_PREFIX.len() + 43];
        code[..RECOVERY_PREFIX.len()].copy_from_slice(RECOVERY_PREFIX.as_bytes());
        let mut code = Zeroizing::new(code);
        let bytes = &mut code[RECOVERY_PREFIX.len()..];
        URL_SAFE_NO_PAD
            .encode_slice(&self.0[..], bytes)
            .expect("fixed code length");
        display(std::str::from_utf8(code.as_ref()).expect("Base64 is ASCII"))
    }
}

// The API sends exactly {} for this profile; don't silently accept another KDF's parameters.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct FixedKdfParams {}

fn object<'de, D: serde::Deserializer<'de>>(d: D) -> Result<FixedKdfParams, D::Error> {
    let map = std::collections::BTreeMap::<String, serde::de::IgnoredAny>::deserialize(d)?;
    if !map.is_empty() {
        return Err(serde::de::Error::custom("expected empty KDF parameters"));
    }
    Ok(FixedKdfParams {})
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct EncryptedKey {
    generation: u64,
    format_version: u64,
    key_version: u64,
    cipher_suite: String,
    #[serde(deserialize_with = "object")]
    kdf_params: FixedKdfParams,
    nonce_base64: String,
    salt_base64: Option<String>,
    ciphertext_base64: String,
}

/// Public wire response. Extra response fields are ignored. Use `recover` to authenticate it.
#[derive(Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Envelope {
    #[serde(flatten)]
    encrypted: EncryptedKey,
    proof_public_key_base64: Option<String>,
    version: u64,
}

impl Envelope {
    pub(super) fn matches(&self, repo: &Repository, key: &MasterKey) -> bool {
        crypto::SealedKey::from_wire(repo, self)
            .is_ok_and(|(_, public)| public == crypto::signer(repo, key).verifying_key().to_bytes())
    }
}

fn fixed_base64<const N: usize>(value: &str) -> Result<[u8; N], Error> {
    let mut out = [0; N];
    if value.len() != N.div_ceil(3) * 4
        || STANDARD
            .decode_slice(value, &mut out)
            .map_err(|_| Error::InvalidEnvelope)?
            != N
    {
        return Err(Error::InvalidEnvelope);
    }
    Ok(out)
}
