// SPDX-License-Identifier: GPL-3.0-only
use super::{
    fixed_base64, EncryptedKey, Envelope, Error, FixedKdfParams, MasterKey, RecoverySecret,
    Repository, CIPHER_SUITE, FORMAT_VERSION, KEY_BYTES, KEY_VERSION, MAX_VERSION,
};
use base64::{engine::general_purpose::STANDARD, Engine};
use chacha20poly1305::{aead::AeadInPlace, KeyInit, Tag, XChaCha20Poly1305, XNonce};
use ed25519_dalek::{Signer, SigningKey};
use hkdf::Hkdf;
use rand::{rngs::OsRng, RngCore};
use sha2::Sha256;
use zeroize::Zeroizing;

pub(crate) const NONCE_BYTES: usize = 24;
pub(crate) const SALT_BYTES: usize = 32;
const TAG_BYTES: usize = 16;
const CIPHERTEXT_BYTES: usize = KEY_BYTES + TAG_BYTES;
const AAD_DOMAIN: &[u8] = b"quicksave:envelope:aad:v2\0";
const WRITE_DOMAIN: &[u8] = b"quicksave:envelope:write:v2\0";
const SIGNING_KEY_DOMAIN: &[u8] = b"quicksave:envelope:signing-key:v2\0";
const WRAP_KEY_DOMAIN: &[u8] = b"quicksave:envelope:wrap-key:v2\0";

pub(crate) fn random_bytes<const N: usize>() -> Result<Zeroizing<[u8; N]>, Error> {
    let mut bytes = Zeroizing::new([0; N]);
    OsRng
        .try_fill_bytes(bytes.as_mut())
        .map_err(|_| Error::CryptoUnavailable)?;
    Ok(bytes)
}

fn frame(out: &mut Vec<u8>, ascii: &str) {
    out.push(ascii.len().try_into().expect("validated ASCII length"));
    out.extend_from_slice(ascii.as_bytes());
}

impl Repository {
    fn context(&self, domain: &[u8]) -> Vec<u8> {
        let mut out = domain.to_vec();
        frame(&mut out, self.bucket_id());
        out.extend_from_slice(&self.generation().to_be_bytes());
        out
    }

    fn aad(&self, version: u64, public_key: &[u8; KEY_BYTES]) -> Vec<u8> {
        let mut out = self.context(AAD_DOMAIN);
        for n in [FORMAT_VERSION, KEY_VERSION, version] {
            out.extend_from_slice(&n.to_be_bytes());
        }
        out.extend_from_slice(public_key);
        out
    }
}

fn derive(ikm: &[u8; KEY_BYTES], salt: Option<&[u8]>, info: &[u8]) -> Zeroizing<[u8; KEY_BYTES]> {
    let mut derived = Zeroizing::new([0; KEY_BYTES]);
    Hkdf::<Sha256>::new(salt, ikm)
        .expand(info, derived.as_mut())
        .expect("fixed HKDF output size");
    derived
}

pub(crate) fn signer(repository: &Repository, master: &MasterKey) -> SigningKey {
    let seed = derive(&master.0, None, &repository.context(SIGNING_KEY_DOMAIN));
    SigningKey::from_bytes(&seed)
}

fn cipher(
    repository: &Repository,
    recovery: &RecoverySecret,
    salt: &[u8; SALT_BYTES],
) -> XChaCha20Poly1305 {
    let key = derive(
        &recovery.0,
        Some(salt),
        &repository.context(WRAP_KEY_DOMAIN),
    );
    XChaCha20Poly1305::new_from_slice(key.as_ref()).expect("fixed AEAD key length")
}

pub(crate) struct SealedKey {
    pub(crate) nonce: [u8; NONCE_BYTES],
    pub(crate) salt: [u8; SALT_BYTES],
    ciphertext: [u8; CIPHERTEXT_BYTES],
}

impl SealedKey {
    pub(crate) fn seal(
        repository: &Repository,
        version: u64,
        master: &MasterKey,
        recovery: &RecoverySecret,
        public_key: &[u8; KEY_BYTES],
        nonce: [u8; NONCE_BYTES],
        salt: [u8; SALT_BYTES],
    ) -> Result<Self, Error> {
        let mut body = Zeroizing::new([0; KEY_BYTES]);
        body.copy_from_slice(master.0.as_ref());
        let tag = cipher(repository, recovery, &salt)
            .encrypt_in_place_detached(
                XNonce::from_slice(&nonce),
                &repository.aad(version, public_key),
                body.as_mut(),
            )
            .map_err(|_| Error::CryptoUnavailable)?;
        let mut ciphertext = [0; CIPHERTEXT_BYTES];
        ciphertext[..KEY_BYTES].copy_from_slice(body.as_ref());
        ciphertext[KEY_BYTES..].copy_from_slice(&tag);
        Ok(Self {
            nonce,
            salt,
            ciphertext,
        })
    }

    pub(crate) fn open(
        &self,
        repository: &Repository,
        version: u64,
        recovery: &RecoverySecret,
        public_key: &[u8; KEY_BYTES],
    ) -> Result<MasterKey, Error> {
        let mut master = Zeroizing::new([0; KEY_BYTES]);
        let (body, tag) = self.ciphertext.split_at(KEY_BYTES);
        master.copy_from_slice(body);
        cipher(repository, recovery, &self.salt)
            .decrypt_in_place_detached(
                XNonce::from_slice(&self.nonce),
                &repository.aad(version, public_key),
                master.as_mut(),
                Tag::from_slice(tag),
            )
            .map_err(|_| Error::RecoveryFailed)?;
        let master = MasterKey(master);
        if signer(repository, &master).verifying_key().as_bytes() != public_key {
            return Err(Error::RecoveryFailed);
        }
        Ok(master)
    }

    pub(crate) fn sign(
        &self,
        repository: &Repository,
        expected: u64,
        idempotency_key: &str,
        signer: &SigningKey,
    ) -> String {
        let mut message = WRITE_DOMAIN.to_vec();
        message.extend_from_slice(&repository.aad(expected + 1, signer.verifying_key().as_bytes()));
        message.extend_from_slice(&expected.to_be_bytes());
        frame(&mut message, idempotency_key);
        message.extend_from_slice(&self.nonce);
        message.extend_from_slice(&self.salt);
        message.extend_from_slice(&self.ciphertext);
        STANDARD.encode(signer.sign(&message).to_bytes())
    }

    pub(crate) fn to_wire(&self, repository: &Repository) -> EncryptedKey {
        EncryptedKey {
            generation: repository.generation(),
            format_version: FORMAT_VERSION,
            key_version: KEY_VERSION,
            cipher_suite: CIPHER_SUITE.to_owned(),
            kdf_params: FixedKdfParams {},
            nonce_base64: STANDARD.encode(self.nonce),
            salt_base64: Some(STANDARD.encode(self.salt)),
            ciphertext_base64: STANDARD.encode(self.ciphertext),
        }
    }

    pub(crate) fn from_wire(
        repository: &Repository,
        envelope: &Envelope,
    ) -> Result<(Self, [u8; KEY_BYTES]), Error> {
        let wire = &envelope.encrypted;
        if wire.format_version != FORMAT_VERSION
            || wire.key_version != KEY_VERSION
            || wire.cipher_suite != CIPHER_SUITE
        {
            return Err(Error::UnsupportedProfile);
        }
        if wire.generation != repository.generation() {
            return Err(Error::InvalidScope);
        }
        if !(1..=MAX_VERSION).contains(&envelope.version) {
            return Err(Error::InvalidVersion);
        }
        let public_key = envelope
            .proof_public_key_base64
            .as_deref()
            .ok_or(Error::InvalidEnvelope)?;
        Ok((
            Self {
                nonce: fixed_base64(&wire.nonce_base64)?,
                salt: fixed_base64(wire.salt_base64.as_deref().ok_or(Error::InvalidEnvelope)?)?,
                ciphertext: fixed_base64(&wire.ciphertext_base64)?,
            },
            fixed_base64(public_key)?,
        ))
    }
}
