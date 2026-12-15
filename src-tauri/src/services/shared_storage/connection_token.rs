// SPDX-License-Identifier: GPL-3.0-only
//! No Land / QuickSave portable connection contract, version 1.
//! Compact encrypted JWT (RFC 7516, RFC 7518 §4.8). No plaintext JWT fallback.
use aes_kw::KekAes256;
use base64::{engine::general_purpose::URL_SAFE_NO_PAD as B64, Engine};
use ring::{
    aead::{Aad, LessSafeKey, Nonce, UnboundKey, AES_256_GCM},
    pbkdf2::{derive, PBKDF2_HMAC_SHA512},
    rand::{SecureRandom, SystemRandom},
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet},
    num::NonZeroU32,
};
use zeroize::{Zeroize, Zeroizing};

const ALG: &str = "PBES2-HS512+A256KW";
const ROUNDS: u32 = 210_000;
const AUDIENCE: &str = "noland:storage-connections:v1";
pub const MAX_TOKEN: usize = 192 * 1024;
type Result<T> = std::result::Result<T, &'static str>;
const INVALID: &str = "Check the transfer token and passphrase.";
const FAILED: &str = "Could not encrypt the saved connections.";

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Header {
    typ: String,
    alg: String,
    enc: String,
    p2c: u32,
    p2s: String,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Claims {
    aud: String,
    connections: Vec<Connection>,
}

// No local vault references, permissions, unrelated accounts or pending OAuth sessions.
#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Connection {
    pub id: String,
    pub name: String,
    pub provider: String,
    pub bucket: Option<String>,
    pub prefix: Option<String>,
    pub fields: BTreeMap<String, String>,
    pub credentials: Value,
    pub repository_key_hex: String,
}

impl Drop for Connection {
    fn drop(&mut self) {
        self.repository_key_hex.zeroize();
        for field in self.fields.values_mut() {
            field.zeroize();
        }
        if let Some(values) = self
            .credentials
            .get_mut("value")
            .and_then(Value::as_object_mut)
        {
            for value in values.values_mut() {
                if let Value::String(secret) = value {
                    secret.zeroize();
                }
            }
        }
    }
}

// Separate namespace from locally generated profile IDs. Re-export preserves identity.
pub fn portable_id(id: &str) -> String {
    if is_portable_id(id) {
        return id.to_owned();
    }
    format!("token-{}", hex::encode(Sha256::digest(id.as_bytes())))
}

pub fn is_portable_id(id: &str) -> bool {
    id.strip_prefix("token-")
        .is_some_and(|s| s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit()))
}

pub fn looks_like_token(text: &str) -> bool {
    // Match the fixed leading bytes of our protected header, even in a longer message.
    text.contains("eyJ0eXAiOiJKV1QiLCJhbGciOiJQQkVTMi1IUzUxMitBMjU2S1ci")
}

fn validate(profiles: &[Connection]) -> Result<()> {
    let mut seen = BTreeSet::new();
    if !(1..=256).contains(&profiles.len()) {
        return Err(INVALID);
    }
    for p in profiles {
        let allowed: &[&str] = match p.provider.as_str() {
            "backblaze_b2" | "azure_blob" => &[],
            "amazon_s3" | "digital_ocean_spaces" => &["region"],
            "cloudflare_r2" => &["account_id"],
            "generic_s3" => &["region", "endpoint", "force_path_style"],
            "wasabi" => &["region", "endpoint"],
            "google_cloud_storage" => &["project_number"],
            "google_drive" | "box" | "dropbox" => &["client_id", "client_secret", "folder"],
            "microsoft_one_drive" => &[
                "client_id",
                "client_secret",
                "drive_id",
                "drive_type",
                "folder",
            ],
            "sftp" => &["host", "port", "host_keys", "remote_path"],
            "webdav" => &["url", "vendor", "remote_path"],
            _ => return Err(INVALID),
        };
        for (key, value) in &p.fields {
            if !(allowed.contains(&key.as_str())
                || matches!(
                    key.as_str(),
                    "bucket"
                        | "container"
                        | "space_name"
                        | "performance_profile"
                        | "upload_concurrency"
                        | "download_concurrency"
                ))
                || value.contains(['\0', '\r', '\n'])
                || (matches!(key.as_str(), "url" | "endpoint")
                    && (!value.starts_with("https://") || value.contains('@')))
            {
                return Err(INVALID);
            }
        }
        if !is_portable_id(&p.id)
            || !seen.insert(&p.id)
            || p.name.trim().is_empty()
            || p.name.len() > 512
            || p.name.chars().any(char::is_control)
            || p.repository_key_hex.len() != 64
            || !p.repository_key_hex.bytes().all(|b| b.is_ascii_hexdigit())
            || p.fields.len() > 64
            || !p.credentials["value"].is_object()
            || p.bucket.as_deref().is_some_and(|s| {
                s.is_empty()
                    || s.len() > 1024
                    || s.contains(['/', '\\', ':'])
                    || matches!(s, "." | "..")
                    || s.chars().any(char::is_whitespace)
            })
            || p.prefix.as_deref().is_some_and(|s| {
                s.len() > 4096
                    || s.contains(['\\', ':'])
                    || s.chars().any(char::is_control)
                    || s.split('/').any(|v| matches!(v, "." | ".."))
            })
        {
            return Err(INVALID);
        }
    }
    Ok(())
}

fn wrapping_key(passphrase: &str, salt: &[u8]) -> Result<KekAes256> {
    if !(12..=256).contains(&passphrase.trim().chars().count())
        || passphrase.len() > 1024
        || passphrase.chars().any(char::is_control)
        || salt.len() != 16
    {
        return Err(INVALID);
    }
    let input = [ALG.as_bytes(), &[0], salt].concat();
    let mut bytes = Zeroizing::new([0u8; 32]);
    derive(
        PBKDF2_HMAC_SHA512,
        NonZeroU32::new(ROUNDS).unwrap(),
        &input,
        passphrase.as_bytes(),
        bytes.as_mut(),
    );
    Ok(KekAes256::from(*bytes))
}

fn content_key(bytes: &[u8]) -> Result<LessSafeKey> {
    UnboundKey::new(&AES_256_GCM, bytes)
        .map(LessSafeKey::new)
        .map_err(|_| INVALID)
}

pub fn seal(connections: Vec<Connection>, passphrase: &str) -> Result<String> {
    if connections.is_empty() {
        return Err("No portable connections are saved.");
    }
    validate(&connections)?;
    let mut payload = Zeroizing::new(Vec::new());
    // Bound serialization even when many large credentials are present.
    struct Limited<'a>(&'a mut Vec<u8>);
    impl std::io::Write for Limited<'_> {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            if buf.len() > MAX_TOKEN - self.0.len() {
                return Err(std::io::ErrorKind::InvalidData.into());
            }
            self.0.extend_from_slice(buf);
            Ok(buf.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    let too_large = "The saved connections exceed the transfer token size limit.";
    serde_json::to_writer(
        Limited(&mut payload),
        &Claims {
            aud: AUDIENCE.into(),
            connections,
        },
    )
    .map_err(|_| too_large)?;
    let rng = SystemRandom::new();
    let mut cek = Zeroizing::new([0u8; 32]);
    let mut salt = [0; 16];
    let mut iv = [0; 12];
    rng.fill(cek.as_mut()).map_err(|_| FAILED)?;
    rng.fill(&mut salt).map_err(|_| FAILED)?;
    rng.fill(&mut iv).map_err(|_| FAILED)?;
    let mut wrapped = [0; 40];
    wrapping_key(passphrase, &salt)?
        .wrap(cek.as_ref(), &mut wrapped)
        .map_err(|_| FAILED)?;
    let header = B64.encode(
        serde_json::to_vec(&Header {
            typ: "JWT".into(),
            alg: ALG.into(),
            enc: "A256GCM".into(),
            p2c: ROUNDS,
            p2s: B64.encode(salt),
        })
        .map_err(|_| FAILED)?,
    );
    let tag = content_key(cek.as_ref())?
        .seal_in_place_separate_tag(
            Nonce::assume_unique_for_key(iv),
            Aad::from(header.as_bytes()),
            &mut payload,
        )
        .map_err(|_| FAILED)?;
    let token = [
        header,
        B64.encode(wrapped),
        B64.encode(iv),
        B64.encode(&*payload),
        B64.encode(tag.as_ref()),
    ]
    .join(".");
    if token.len() > MAX_TOKEN {
        return Err(too_large);
    }
    debug_assert!(looks_like_token(&token));
    Ok(token)
}

pub fn open(token: &str, passphrase: &str) -> Result<Vec<Connection>> {
    if token.len() > MAX_TOKEN {
        return Err(INVALID);
    }
    let mut parts = token.split('.');
    let header = parts.next().ok_or(INVALID)?;
    if header.len() > 512 {
        return Err(INVALID);
    }
    let h: Header =
        serde_json::from_slice(&B64.decode(header).map_err(|_| INVALID)?).map_err(|_| INVALID)?;
    if h.typ != "JWT" || h.alg != ALG || h.enc != "A256GCM" || h.p2c != ROUNDS {
        return Err(INVALID);
    }
    let salt = B64.decode(h.p2s).map_err(|_| INVALID)?;
    let mut decode = || {
        B64.decode(parts.next().ok_or(INVALID)?)
            .map_err(|_| INVALID)
    };
    let wrapped = decode()?;
    let iv: [u8; 12] = decode()?.try_into().map_err(|_| INVALID)?;
    let mut data = Zeroizing::new(decode()?);
    let tag = decode()?;
    if parts.next().is_some() || wrapped.len() != 40 || tag.len() != 16 {
        return Err(INVALID);
    }
    data.extend_from_slice(&tag);
    let mut cek = Zeroizing::new([0u8; 32]);
    wrapping_key(passphrase, &salt)?
        .unwrap(&wrapped, cek.as_mut())
        .map_err(|_| INVALID)?;
    let plain = content_key(cek.as_ref())?
        .open_in_place(
            Nonce::assume_unique_for_key(iv),
            Aad::from(header.as_bytes()),
            &mut data,
        )
        .map_err(|_| INVALID)?;
    let claims: Claims = serde_json::from_slice(plain).map_err(|_| INVALID)?;
    if claims.aud != AUDIENCE {
        return Err(INVALID);
    }
    validate(&claims.connections)?;
    Ok(claims.connections)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn authenticated_compact_jwe_rejects_wrong_password_tamper_and_cost_changes() {
        let pass = "synthetic passphrase";
        let profile = Connection {
            id: portable_id("fixture"),
            name: "Test storage".into(),
            provider: "backblaze_b2".into(),
            bucket: Some("bucket".into()),
            prefix: None,
            fields: BTreeMap::new(),
            credentials: serde_json::json!({"type":"backblaze_b2","value":{"key_id":"synthetic","application_key":"fixture-secret"}}),
            repository_key_hex: "73".repeat(32),
        };
        let token = seal(vec![profile], pass).unwrap();
        assert!(looks_like_token(&token));
        assert!(!token.contains("fixture-secret"));
        assert_eq!(
            open(&token, pass).unwrap()[0].repository_key_hex,
            "73".repeat(32)
        );
        assert!(open(&token, "wrong passphrase").is_err());
        let mut parts: Vec<_> = token.split('.').map(str::to_owned).collect();
        assert_eq!(parts.len(), 5);
        let mut payload = B64.decode(&parts[3]).unwrap();
        payload[0] ^= 1;
        parts[3] = B64.encode(payload);
        assert!(open(&parts.join("."), pass).is_err());
        let mut header: Header = serde_json::from_slice(&B64.decode(&parts[0]).unwrap()).unwrap();
        header.p2c = u32::MAX;
        parts[0] = B64.encode(serde_json::to_vec(&header).unwrap());
        assert!(open(&parts.join("."), pass).is_err());
        assert!(open(&"x".repeat(MAX_TOKEN + 1), pass).is_err());
    }
}
