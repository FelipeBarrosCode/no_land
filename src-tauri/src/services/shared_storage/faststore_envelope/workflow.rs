// SPDX-License-Identifier: GPL-3.0-only
use super::crypto::{random_bytes, signer, SealedKey, NONCE_BYTES, SALT_BYTES};
use super::{EncryptedKey, Envelope, Error, MasterKey, RecoverySecret, Repository};
use base64::{
    engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD},
    Engine,
};
use serde::Serialize;

/// Use the OS credential store. Namespace entries by the trusted service and account in addition
/// to Repository. Never implement this with a plaintext file or a synced cross-device vault.
pub trait KeyVault {
    fn load(&self, repository: &Repository) -> Result<Option<MasterKey>, Error>;
    /// Atomically create or confirm the same key; refuse to overwrite a different local key.
    fn store(&mut self, repository: &Repository, key: &MasterKey) -> Result<(), Error>;
}

/// The code has just been generated and needs to be saved and re-entered by the user. Call only
/// for a confirmed absent envelope on a new repository; a failed GET is not absence.
pub struct DraftWrite {
    repository: Repository,
    master: MasterKey,
    recovery: RecoverySecret,
    forbidden_nonce_salt: Option<([u8; NONCE_BYTES], [u8; SALT_BYTES])>,
    expected_version: u64,
}

pub fn enrollment(repository: Repository) -> Result<DraftWrite, Error> {
    Ok(DraftWrite {
        repository,
        master: MasterKey(random_bytes()?),
        recovery: RecoverySecret::generate()?,
        forbidden_nonce_salt: None,
        expected_version: 0,
    })
}

impl DraftWrite {
    pub fn with_local_code<T>(&self, display: impl FnOnce(&str) -> T) -> T {
        self.recovery.with_local_code(display)
    }

    /// The native UI supplies the independently re-entered code, not an automatic copy of the
    /// displayed string. A failed confirmation does not consume the draft or produce a PUT body.
    pub fn confirm(&self, reentered: &RecoverySecret) -> Result<PendingWrite, Error> {
        let nonce: [u8; NONCE_BYTES] = *random_bytes()?;
        let salt: [u8; SALT_BYTES] = *random_bytes()?;
        if self
            .forbidden_nonce_salt
            .is_some_and(|(n, s)| n == nonce || s == salt)
        {
            return Err(Error::CryptoUnavailable);
        }
        let key = URL_SAFE_NO_PAD.encode(&random_bytes::<24>()?[..]);
        self.confirm_with_parameters(reentered, key, nonce, salt)
    }

    // Kept private: the public workflow never takes caller-provided nonces/keys for new writes.
    fn confirm_with_parameters(
        &self,
        reentered: &RecoverySecret,
        idempotency_key: String,
        nonce: [u8; NONCE_BYTES],
        salt: [u8; SALT_BYTES],
    ) -> Result<PendingWrite, Error> {
        let signer = signer(&self.repository, &self.master);
        let public_key = signer.verifying_key().to_bytes();
        let version = self.expected_version + 1;
        let sealed = SealedKey::seal(
            &self.repository,
            version,
            &self.master,
            &self.recovery,
            &public_key,
            nonce,
            salt,
        )?;
        // Authenticate the actual ciphertext with the re-entered code, before any network or backup.
        sealed
            .open(&self.repository, version, reentered, &public_key)
            .map_err(|_| Error::RecoveryConfirmationRequired)?;
        let signature = sealed.sign(
            &self.repository,
            self.expected_version,
            &idempotency_key,
            &signer,
        );
        let public_key_base64 = STANDARD.encode(public_key);
        let request = WriteBody {
            encrypted: sealed.to_wire(&self.repository),
            expected_version: self.expected_version,
            proof_public_key_base64: (self.expected_version == 0)
                .then_some(public_key_base64.clone()),
            proof_signature_base64: signature,
        };
        Ok(PendingWrite {
            repository: self.repository.clone(),
            idempotency_key,
            request,
            public_key_base64,
        })
    }
}

/// Only ciphertext and public metadata can be serialized for the PUT request.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct WriteBody {
    #[serde(flatten)]
    encrypted: EncryptedKey,
    expected_version: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    proof_public_key_base64: Option<String>,
    proof_signature_base64: String,
}

/// Keep this exact body and Idempotency-Key together on a retry. It contains no plaintext secrets.
pub struct PendingWrite {
    repository: Repository,
    idempotency_key: String,
    request: WriteBody,
    public_key_base64: String,
}

impl PendingWrite {
    pub fn idempotency_key(&self) -> &str {
        &self.idempotency_key
    }

    pub fn body(&self) -> Result<Vec<u8>, Error> {
        serde_json::to_vec(&self.request).map_err(|_| Error::InvalidEnvelope)
    }

    /// Match the successful PUT response (or an authenticated GET after a lost response) before
    /// accepting the new code, unlocking backup, or storing the local master. A losing attempt
    /// must not be resubmitted with the winner's version or silently accepted as the winner.
    pub fn accept(
        &self,
        committed: &Envelope,
        confirmed_code: &RecoverySecret,
        vault: &mut impl KeyVault,
    ) -> Result<MasterKey, Error> {
        if committed.version != self.request.expected_version + 1
            || committed.encrypted != self.request.encrypted
            || committed.proof_public_key_base64.as_deref() != Some(self.public_key_base64.as_str())
        {
            return Err(Error::CommitMismatch);
        }
        recover_to_vault(&self.repository, committed, confirmed_code, vault)
    }
}

/// A newly authorized device uses the recovery code here, even if account MFA/password recovery succeeded.
pub fn recover(
    repository: &Repository,
    envelope: &Envelope,
    recovery: &RecoverySecret,
) -> Result<MasterKey, Error> {
    let (sealed, public_key) = SealedKey::from_wire(repository, envelope)?;
    sealed.open(repository, envelope.version, recovery, &public_key)
}

pub fn recover_to_vault(
    repository: &Repository,
    envelope: &Envelope,
    recovery: &RecoverySecret,
    vault: &mut impl KeyVault,
) -> Result<MasterKey, Error> {
    let master = recover(repository, envelope, recovery)?;
    vault.store(repository, &master)?;
    Ok(master)
}

#[cfg(test)]
mod tests;
