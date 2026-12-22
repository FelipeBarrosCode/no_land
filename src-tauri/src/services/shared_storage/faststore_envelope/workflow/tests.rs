// SPDX-License-Identifier: GPL-3.0-only
use super::*;
use serde_json::{json, Value};

const FIXTURE: &str = include_str!("envelope-recovery-v2.json");

fn code(value: u8) -> RecoverySecret {
    RecoverySecret(zeroize::Zeroizing::new([value; 32]))
}

#[test]
fn code_is_canonical_and_secret_types_stay_local() {
    let secret = RecoverySecret::generate().unwrap();
    secret.with_local_code(|code| {
        assert_eq!(code.len(), 47);
        assert!(RecoverySecret::from_code(code).is_ok());
        let padded = zeroize::Zeroizing::new(format!("{code}="));
        assert!(RecoverySecret::from_code(&padded).is_err());
        let mut noncanonical = zeroize::Zeroizing::new(code[..code.len() - 1].to_owned());
        noncanonical.push('B');
        assert!(RecoverySecret::from_code(&noncanonical).is_err());
    });
    assert!(RecoverySecret::from_code("just a password").is_err());
}

#[test]
fn cross_language_vectors_are_exact_for_enrollment_and_same_master_replacement() {
    let fixture: Value = serde_json::from_str(FIXTURE).unwrap();
    let repository = Repository::new(fixture["repositoryId"].as_str().unwrap(), 3).unwrap();
    for (name, octet, nonce_start, salt_start, expected_version) in [
        ("enrollment", 0x51, 0, 32, 0),
        ("replacement", 0x62, 64, 96, 1),
        ("competitor", 0x73, 128, 160, 1),
    ] {
        let saved = &fixture[name];
        let draft = DraftWrite {
            repository: repository.clone(),
            master: MasterKey::from_vault_bytes(&[0x47; 32]),
            recovery: code(octet),
            forbidden_nonce_salt: None,
            expected_version,
        };
        let pending = draft
            .confirm_with_parameters(
                &code(octet),
                saved["idempotencyKey"].as_str().unwrap().to_owned(),
                std::array::from_fn(|i| nonce_start + i as u8),
                std::array::from_fn(|i| salt_start + i as u8),
            )
            .unwrap();
        let body: Value = serde_json::from_slice(&pending.body().unwrap()).unwrap();
        assert_eq!(body, saved["request"]);
    }
}

#[test]
fn wrong_key_and_copy_version_ciphertext_commitment_tampering_all_fail_locally() {
    let fixture: Value = serde_json::from_str(FIXTURE).unwrap();
    let repository = Repository::new(fixture["repositoryId"].as_str().unwrap(), 3).unwrap();
    let request = fixture["enrollment"]["request"].as_object().unwrap();
    let mut result = request.clone();
    result.remove("expectedVersion");
    result.remove("proofSignatureBase64");
    result.insert("version".into(), json!(1));
    let envelope: Envelope = serde_json::from_value(json!(result)).unwrap();
    assert!(matches!(
        recover(&repository, &envelope, &code(0x50)),
        Err(Error::RecoveryFailed)
    ));
    let another = Repository::new("copied-repository", 3).unwrap();
    assert!(matches!(
        recover(&another, &envelope, &code(0x51)),
        Err(Error::RecoveryFailed)
    ));
    let another_generation = Repository::new(repository.bucket_id(), 4).unwrap();
    assert!(matches!(
        recover(&another_generation, &envelope, &code(0x51)),
        Err(Error::InvalidScope)
    ));
    for (field, value, target) in [
        ("version", json!(2), &repository),
        ("generation", json!(4), &another_generation),
        (
            "ciphertextBase64",
            json!(STANDARD.encode([0; 48])),
            &repository,
        ),
        (
            "proofPublicKeyBase64",
            json!(STANDARD.encode([0; 32])),
            &repository,
        ),
    ] {
        let mut tampered = result.clone();
        tampered.insert(field.to_owned(), value);
        let envelope = serde_json::from_value(json!(tampered)).unwrap();
        assert!(matches!(
            recover(target, &envelope, &code(0x51)),
            Err(Error::RecoveryFailed)
        ));
    }
    let good = recover(&repository, &envelope, &code(0x51)).unwrap();
    assert!(good.with_local_bytes(|key| key == &[0x47; 32]));
}

#[test]
fn recovery_checks_master_commitment_even_if_ciphertext_authenticates() {
    let repository = Repository::new("test-repo", 1).unwrap();
    let master = MasterKey::from_vault_bytes(&[0x47; 32]);
    let other_master = MasterKey::from_vault_bytes(&[0x33; 32]);
    let recovery = code(0x51);
    let other_key = signer(&repository, &other_master)
        .verifying_key()
        .to_bytes();
    let sealed = SealedKey::seal(
        &repository,
        1,
        &master,
        &recovery,
        &other_key,
        [0; NONCE_BYTES],
        [0; SALT_BYTES],
    )
    .unwrap();
    assert!(matches!(
        sealed.open(&repository, 1, &recovery, &other_key),
        Err(Error::RecoveryFailed)
    ));
}
