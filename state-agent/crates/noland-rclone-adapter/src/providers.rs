use crate::{
    AdapterCredential, AdapterError, AdapterInput, ProviderKind, RcloneProviderAdapter,
    RcloneRemoteConfig, Result,
};
use aes::cipher::{BlockEncrypt, KeyInit};
use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
use rand::RngCore;

// Public compatibility key from rclone's obscure format, not a repository key.
const RCLONE_OBSCURE_KEY: [u8; 32] = [
    0x9c, 0x93, 0x5b, 0x48, 0x73, 0x0a, 0x55, 0x4d, 0x6b, 0xfd, 0x7c, 0x63, 0xc8, 0x86, 0xa9, 0x2b,
    0xd3, 0x90, 0x19, 0x8e, 0xb8, 0x12, 0x8a, 0xfb, 0xf4, 0xde, 0x16, 0x2b, 0x8b, 0x95, 0xf6, 0x38,
];

pub fn adapter_for(kind: ProviderKind) -> Box<dyn RcloneProviderAdapter> {
    Box::new(Dispatcher(kind))
}

pub struct Dispatcher(pub ProviderKind);

impl RcloneProviderAdapter for Dispatcher {
    fn backend_type(&self) -> &'static str {
        self.0.backend_type()
    }

    fn create_config(&self, input: &AdapterInput) -> Result<RcloneRemoteConfig> {
        let name = input.remote_name.clone();
        let fields = &input.fields;
        match (self.0, &input.credentials) {
            (
                ProviderKind::BackblazeB2,
                AdapterCredential::BackblazeB2 {
                    key_id,
                    application_key,
                },
            ) => Ok(RcloneRemoteConfig::new(name, "b2")
                .entry("account", key_id)
                .entry("key", application_key)),
            (
                ProviderKind::AmazonS3,
                AdapterCredential::S3 {
                    access_key_id,
                    secret_access_key,
                    session_token,
                },
            ) => {
                let mut cfg = RcloneRemoteConfig::new(name, "s3")
                    .entry("provider", "AWS")
                    .entry("access_key_id", access_key_id)
                    .entry("secret_access_key", secret_access_key)
                    .entry(
                        "region",
                        fields
                            .get("region")
                            .cloned()
                            .unwrap_or_else(|| "us-east-1".into()),
                    );
                if let Some(token) = session_token.as_ref().filter(|v| !v.is_empty()) {
                    cfg = cfg.entry("session_token", token);
                }
                Ok(cfg)
            }
            (
                ProviderKind::CloudflareR2 | ProviderKind::FastStore,
                AdapterCredential::S3 {
                    access_key_id,
                    secret_access_key,
                    session_token,
                },
            ) => {
                let account_id = fields.get("account_id").cloned().ok_or_else(|| {
                    AdapterError::Invalid("Cloudflare R2 account_id is missing.".into())
                })?;
                // Skipping bucket setup requires an explicit target, not the generic root fallback.
                let bucket = input
                    .bucket
                    .as_deref()
                    .or_else(|| fields.get("bucket").map(String::as_str));
                if bucket.is_none_or(|value| value.trim().is_empty() || value.contains('/')) {
                    return Err(AdapterError::Invalid(
                        "Cloudflare R2 requires the name of an existing bucket.".into(),
                    ));
                }
                let mut cfg = RcloneRemoteConfig::new(name, "s3")
                    .entry("provider", "Cloudflare")
                    .entry("access_key_id", access_key_id)
                    .entry("secret_access_key", secret_access_key)
                    .entry("region", "auto")
                    .entry(
                        "endpoint",
                        format!("https://{account_id}.r2.cloudflarestorage.com"),
                    )
                    .entry("no_check_bucket", "true");
                if let Some(token) = session_token.as_ref().filter(|v| !v.is_empty()) {
                    cfg = cfg.entry("session_token", token);
                }
                Ok(cfg)
            }
            (
                ProviderKind::Wasabi,
                AdapterCredential::S3 {
                    access_key_id,
                    secret_access_key,
                    ..
                },
            ) => {
                let region = fields
                    .get("region")
                    .map(String::as_str)
                    .unwrap_or("us-east-1");
                let endpoint = fields
                    .get("endpoint")
                    .map(String::as_str)
                    .filter(|v| !v.trim().is_empty())
                    .or_else(|| wasabi_endpoint(region))
                    .ok_or_else(|| {
                        AdapterError::Invalid(format!(
                            "Unsupported Wasabi region {region:?}; specify an explicit endpoint."
                        ))
                    })?;
                Ok(RcloneRemoteConfig::new(name, "s3")
                    .entry("provider", "Wasabi")
                    .entry("access_key_id", access_key_id)
                    .entry("secret_access_key", secret_access_key)
                    .entry("region", region)
                    .entry("endpoint", endpoint))
            }
            (
                ProviderKind::DigitalOceanSpaces,
                AdapterCredential::S3 {
                    access_key_id,
                    secret_access_key,
                    ..
                },
            ) => {
                let region = fields.get("region").cloned().ok_or_else(|| {
                    AdapterError::Invalid("DigitalOcean Spaces region is missing.".into())
                })?;
                Ok(RcloneRemoteConfig::new(name, "s3")
                    .entry("provider", "DigitalOcean")
                    .entry("access_key_id", access_key_id)
                    .entry("secret_access_key", secret_access_key)
                    .entry("region", &region)
                    .entry("endpoint", format!("{region}.digitaloceanspaces.com")))
            }
            (
                ProviderKind::GenericS3,
                AdapterCredential::S3 {
                    access_key_id,
                    secret_access_key,
                    ..
                },
            ) => {
                let mut cfg = RcloneRemoteConfig::new(name, "s3")
                    .entry("provider", "Other")
                    .entry("access_key_id", access_key_id)
                    .entry("secret_access_key", secret_access_key)
                    .entry(
                        "region",
                        fields
                            .get("region")
                            .cloned()
                            .unwrap_or_else(|| "auto".into()),
                    );
                if let Some(endpoint) = fields.get("endpoint") {
                    cfg = cfg.entry("endpoint", endpoint);
                }
                if let Some(v) = fields.get("force_path_style") {
                    cfg = cfg.entry(
                        "force_path_style",
                        if v == "true" || v == "1" {
                            "true"
                        } else {
                            "false"
                        },
                    );
                }
                Ok(cfg)
            }
            (ProviderKind::GoogleDrive, AdapterCredential::OAuth2 { .. }) => {
                oauth_config(name, "drive", input)
            }
            (ProviderKind::MicrosoftOneDrive, AdapterCredential::OAuth2 { .. }) => {
                let drive_id = required_config_field(fields, "drive_id", "OneDrive drive ID")?;
                let drive_type =
                    required_config_field(fields, "drive_type", "OneDrive drive type")?;
                Ok(oauth_config(name, "onedrive", input)?
                    .entry("drive_id", drive_id)
                    .entry("drive_type", drive_type))
            }
            (ProviderKind::Dropbox, AdapterCredential::OAuth2 { .. }) => {
                oauth_config(name, "dropbox", input)
            }
            (ProviderKind::Box, AdapterCredential::OAuth2 { .. }) => {
                oauth_config(name, "box", input)
            }
            (ProviderKind::GoogleCloudStorage, AdapterCredential::ServiceAccount { json }) => {
                // rclone reads the credentials as a single INI value.
                let credentials: serde_json::Value = serde_json::from_str(json).map_err(|_| {
                    AdapterError::Invalid(
                        "Invalid Google Cloud Storage service account JSON.".into(),
                    )
                })?;
                Ok(RcloneRemoteConfig::new(name, "google cloud storage")
                    .entry("service_account_credentials", credentials.to_string()))
            }
            (
                ProviderKind::AzureBlob,
                AdapterCredential::UsernamePassword { username, password },
            ) => Ok(RcloneRemoteConfig::new(name, "azureblob")
                .entry("account", username)
                .entry("key", password)),
            (ProviderKind::Sftp, AdapterCredential::UsernamePassword { username, password }) => {
                let host = fields
                    .get("host")
                    .cloned()
                    .ok_or_else(|| AdapterError::Invalid("SFTP host is missing.".into()))?;
                let mut cfg = RcloneRemoteConfig::new(name, "sftp")
                    .entry("host", host)
                    .entry("user", username)
                    .entry("pass", obscure_password(password)?);
                if let Some(port) = fields.get("port").filter(|v| !v.trim().is_empty()) {
                    cfg = cfg.entry("port", port);
                }
                if let Some(host_keys) = fields.get("host_keys").filter(|v| !v.trim().is_empty()) {
                    cfg = cfg.entry("host_keys", host_keys);
                }
                Ok(cfg)
            }
            (
                ProviderKind::Sftp,
                AdapterCredential::SshKey {
                    username,
                    private_key,
                    passphrase,
                },
            ) => {
                let host = required_config_field(fields, "host", "SFTP host")?;
                let mut cfg = RcloneRemoteConfig::new(name, "sftp")
                    .entry("host", host)
                    .entry("user", username)
                    .entry(
                        "key_pem",
                        private_key.replace("\r\n", "\\n").replace('\n', "\\n"),
                    );
                if let Some(port) = fields.get("port").filter(|v| !v.trim().is_empty()) {
                    cfg = cfg.entry("port", port);
                }
                if let Some(passphrase) = passphrase.as_ref().filter(|v| !v.is_empty()) {
                    cfg = cfg.entry("key_file_pass", obscure_password(passphrase)?);
                }
                if let Some(host_keys) = fields.get("host_keys").filter(|v| !v.trim().is_empty()) {
                    cfg = cfg.entry("host_keys", host_keys);
                }
                Ok(cfg)
            }
            (ProviderKind::Webdav, AdapterCredential::UsernamePassword { username, password }) => {
                let url = fields
                    .get("url")
                    .cloned()
                    .ok_or_else(|| AdapterError::Invalid("WebDAV URL is missing.".into()))?;
                let vendor = fields
                    .get("vendor")
                    .cloned()
                    .unwrap_or_else(|| "other".into());
                let mut config = RcloneRemoteConfig::new(name, "webdav")
                    .entry("url", url)
                    .entry("vendor", &vendor)
                    .entry("user", username)
                    .entry("pass", obscure_password(password)?);
                if vendor == "nextcloud" {
                    config = config.entry("nextcloud_chunk_size", "64M");
                }
                Ok(config)
            }
            (ProviderKind::Local, AdapterCredential::LocalPath { path }) => {
                Ok(RcloneRemoteConfig::new(name, "local").entry("nounc", path))
            }
            _ => Err(AdapterError::Invalid(format!(
                "Provider {} is not compatible with the stored credential format.",
                self.0.label()
            ))),
        }
    }
}

fn required_config_field(
    fields: &std::collections::BTreeMap<String, String>,
    key: &str,
    label: &str,
) -> Result<String> {
    fields
        .get(key)
        .map(|value| value.trim())
        .filter(|value| !value.is_empty())
        .map(str::to_string)
        .ok_or_else(|| AdapterError::Invalid(format!("{label} is missing.")))
}

/// rclone-compatible obscuring, not encryption. The config stays operation-scoped.
fn obscure_password(password: &str) -> Result<String> {
    let mut iv = [0u8; 16];
    rand::rngs::OsRng.fill_bytes(&mut iv);
    obscure_password_with_iv(password, iv)
}

fn obscure_password_with_iv(password: &str, iv: [u8; 16]) -> Result<String> {
    let cipher = aes::Aes256::new_from_slice(&RCLONE_OBSCURE_KEY).map_err(|error| {
        AdapterError::Invalid(format!("Initialize rclone password encoder: {error}"))
    })?;
    let mut output = Vec::with_capacity(iv.len() + password.len());
    output.extend_from_slice(&iv);
    let mut counter = u128::from_be_bytes(iv);
    for chunk in password.as_bytes().chunks(16) {
        let mut stream_block = aes::cipher::Block::<aes::Aes256>::from(counter.to_be_bytes());
        cipher.encrypt_block(&mut stream_block);
        output.extend(
            chunk
                .iter()
                .zip(stream_block.iter())
                .map(|(plain, key)| plain ^ key),
        );
        counter = counter.wrapping_add(1);
    }
    Ok(URL_SAFE_NO_PAD.encode(output))
}

fn wasabi_endpoint(region: &str) -> Option<&'static str> {
    // https://docs.wasabi.com/docs/service-urls-for-wasabis-storage-regions.md
    Some(match region {
        "us-east-1" => "https://s3.wasabisys.com",
        "us-east-2" => "https://s3.us-east-2.wasabisys.com",
        "us-west-1" => "https://s3.us-west-1.wasabisys.com",
        "eu-central-1" => "https://s3.eu-central-1.wasabisys.com",
        "ap-northeast-1" => "https://s3.ap-northeast-1.wasabisys.com",
        _ => return None,
    })
}

fn oauth_config(name: String, backend: &str, input: &AdapterInput) -> Result<RcloneRemoteConfig> {
    let AdapterCredential::OAuth2 {
        access_token,
        refresh_token,
        expires_at,
    } = &input.credentials
    else {
        return Err(AdapterError::Invalid("OAuth credentials required".into()));
    };
    let mut cfg = RcloneRemoteConfig::new(name, backend);
    if let Some(client_id) = input
        .fields
        .get("client_id")
        .filter(|v| !v.trim().is_empty())
    {
        cfg = cfg.entry("client_id", client_id);
    }
    if let Some(client_secret) = input
        .fields
        .get("client_secret")
        .filter(|v| !v.trim().is_empty())
    {
        cfg = cfg.entry("client_secret", client_secret);
    }
    cfg = cfg.entry(
        "token",
        oauth_token_json(access_token, refresh_token.as_deref(), *expires_at),
    );
    Ok(cfg)
}

fn oauth_token_json(access_token: &str, refresh_token: Option<&str>, expires_at: i64) -> String {
    let expiry = chrono::DateTime::<chrono::Utc>::from_timestamp(expires_at, 0)
        .unwrap_or_else(chrono::Utc::now)
        .to_rfc3339();
    let mut value = serde_json::json!({
        "access_token": access_token,
        "token_type": "Bearer",
        "expiry": expiry,
    });
    if let Some(refresh) = refresh_token {
        value["refresh_token"] = serde_json::Value::String(refresh.to_string());
    }
    value.to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{session_from_input, TokenMode};
    use std::collections::BTreeMap;

    #[test]
    fn password_encoding_matches_upstream_rclone_vectors() {
        // https://github.com/rclone/rclone/blob/master/fs/config/obscure/obscure_test.go
        assert_eq!(
            obscure_password_with_iv("", [b'a'; 16]).unwrap(),
            "YWFhYWFhYWFhYWFhYWFhYQ"
        );
        assert_eq!(
            obscure_password_with_iv("potato", [b'a'; 16]).unwrap(),
            "YWFhYWFhYWFhYWFhYWFhYXMaGgIlEQ"
        );
        assert_eq!(
            obscure_password_with_iv("potato", [b'b'; 16]).unwrap(),
            "YmJiYmJiYmJiYmJiYmJiYp3gcEWbAw"
        );
    }

    #[test]
    fn sftp_preserves_absolute_root_and_obscures_passwords() {
        let mut input = AdapterInput {
            provider: ProviderKind::Sftp,
            remote_name: "sftp".into(),
            credentials: AdapterCredential::UsernamePassword {
                username: "user".into(),
                password: "test-password".into(),
            },
            fields: BTreeMap::from([
                ("host".into(), "example.test".into()),
                ("remote_path".into(), "/srv/backups".into()),
            ]),
            bucket: None,
            prefix: None,
        };
        for (root, expected) in [
            ("/srv/backups/", "/srv/backups"),
            ("srv/backups/", "srv/backups"),
            ("/", "/"),
            ("///", "/"),
            ("", ""),
        ] {
            for use_prefix in [false, true] {
                input.prefix = use_prefix.then(|| root.into());
                input.fields.insert(
                    "remote_path".into(),
                    if use_prefix { "ignored" } else { root }.into(),
                );
                let session = session_from_input(&input, "test", TokenMode::Operation).unwrap();
                assert_eq!(session.root, expected);
                assert!(!session.config_ini.contains("test-password"));
                assert!(session.config_ini.contains("pass = "));
            }
        }
    }

    #[test]
    fn onedrive_requires_drive_identity_for_noninteractive_transfers() {
        let mut input = AdapterInput {
            provider: ProviderKind::MicrosoftOneDrive,
            remote_name: "drive".into(),
            credentials: AdapterCredential::OAuth2 {
                access_token: "test-token".into(),
                refresh_token: None,
                expires_at: 1_900_000_000,
            },
            fields: BTreeMap::new(),
            bucket: None,
            prefix: None,
        };
        assert!(session_from_input(&input, "test", TokenMode::Operation).is_err());
        input.fields.insert("drive_id".into(), "test-drive".into());
        assert!(session_from_input(&input, "test", TokenMode::Operation).is_err());
        input.fields.insert("drive_type".into(), " ".into());
        assert!(session_from_input(&input, "test", TokenMode::Operation).is_err());
        input.fields.insert("drive_type".into(), "personal".into());
        let session = session_from_input(&input, "test", TokenMode::Operation).unwrap();
        assert!(session.config_ini.contains("drive_id = test-drive"));
        assert!(session.config_ini.contains("drive_type = personal"));
    }

    fn b2_input() -> AdapterInput {
        AdapterInput {
            provider: ProviderKind::BackblazeB2,
            remote_name: "noland_b2".into(),
            credentials: AdapterCredential::BackblazeB2 {
                key_id: "kid".into(),
                application_key: "secret".into(),
            },
            fields: BTreeMap::from([("bucket".into(), "noland-backups".into())]),
            bucket: Some("noland-backups".into()),
            prefix: Some("repos".into()),
        }
    }

    #[test]
    fn b2_config_and_bucket_root() {
        let session = session_from_input(&b2_input(), "op-1", TokenMode::Ephemeral).unwrap();
        assert!(session.config_ini.contains("type = b2"));
        assert!(session.config_ini.contains("account = kid"));
        assert_eq!(session.backend_type, "b2");
        assert_eq!(session.root, "noland-backups/repos");
        assert_eq!(session.provider, "backblaze_b2");
    }

    fn s3_input(provider: ProviderKind, session_token: Option<&str>) -> AdapterInput {
        AdapterInput {
            provider,
            remote_name: "noland_s3".into(),
            credentials: AdapterCredential::S3 {
                access_key_id: "ak".into(),
                secret_access_key: "sk".into(),
                session_token: session_token.map(str::to_string),
            },
            fields: BTreeMap::new(),
            bucket: Some("test-bucket".into()),
            prefix: None,
        }
    }

    #[test]
    fn faststore_preserves_the_r2_transport_and_bucket_root() {
        let mut input = s3_input(ProviderKind::FastStore, Some("test-token"));
        input.fields.insert("account_id".into(), "acct".into());
        input.prefix = Some("repository".into());
        let managed = session_from_input(&input, "op", TokenMode::Ephemeral).unwrap();
        input.provider = ProviderKind::CloudflareR2;
        let r2 = session_from_input(&input, "op", TokenMode::Ephemeral).unwrap();
        assert_eq!(managed.provider, "faststore");
        assert_eq!(managed.root, "test-bucket/repository");
        assert_eq!(managed.config_ini, r2.config_ini);
        assert_eq!(managed.root, r2.root);
    }

    #[test]
    fn r2_config_skips_bucket_setup_and_preserves_nonempty_session_tokens() {
        for token in [None, Some(""), Some("test-token")] {
            let mut input = s3_input(ProviderKind::CloudflareR2, token);
            input.fields.insert("account_id".into(), "acct".into());
            let session = session_from_input(&input, "op", TokenMode::Ephemeral).unwrap();
            let entries: BTreeMap<_, _> = session
                .config_ini
                .lines()
                .filter_map(|line| line.split_once(" = "))
                .collect();
            assert_eq!(entries["type"], "s3");
            assert_eq!(entries["provider"], "Cloudflare");
            assert_eq!(entries["region"], "auto");
            assert_eq!(entries["endpoint"], "https://acct.r2.cloudflarestorage.com");
            assert_eq!(entries["no_check_bucket"], "true");
            assert_eq!(
                entries.get("session_token").copied(),
                token.filter(|v| !v.is_empty())
            );
            assert_eq!(session.root, "test-bucket");
        }
    }

    #[test]
    fn r2_requires_an_explicit_bucket_instead_of_using_the_default() {
        let mut input = s3_input(ProviderKind::CloudflareR2, None);
        input.fields.insert("account_id".into(), "acct".into());
        input.prefix = Some("/repos/".into());
        for bucket in [
            None,
            Some(""),
            Some(" "),
            Some("/"),
            Some("test-bucket/repos"),
        ] {
            input.bucket = bucket.map(str::to_string);
            let err = session_from_input(&input, "op", TokenMode::Operation).unwrap_err();
            assert_eq!(
                err.to_string(),
                "Cloudflare R2 requires the name of an existing bucket."
            );
        }

        input.bucket = None;
        input.fields.insert("bucket".into(), " ".into());
        assert!(session_from_input(&input, "op", TokenMode::Operation).is_err());
        input.fields.insert("bucket".into(), "field-bucket".into());
        let session = session_from_input(&input, "op", TokenMode::Operation).unwrap();
        assert_eq!(session.root, "field-bucket/repos");
    }

    #[test]
    fn aws_config_keeps_existing_bucket_and_session_token_behavior() {
        let mut input = s3_input(ProviderKind::AmazonS3, Some("test-token"));
        input.bucket = None;
        let session = session_from_input(&input, "op", TokenMode::Operation).unwrap();
        let entries: BTreeMap<_, _> = session
            .config_ini
            .lines()
            .filter_map(|line| line.split_once(" = "))
            .collect();
        assert_eq!(entries["type"], "s3");
        assert_eq!(entries["provider"], "AWS");
        assert_eq!(entries["region"], "us-east-1");
        assert_eq!(entries["session_token"], "test-token");
        assert!(!entries.contains_key("no_check_bucket"));
        assert_eq!(session.root, "noland");
    }

    fn wasabi_input(region: Option<&str>, endpoint: Option<&str>) -> AdapterInput {
        AdapterInput {
            provider: ProviderKind::Wasabi,
            remote_name: "noland_wasabi".into(),
            credentials: AdapterCredential::S3 {
                access_key_id: "ak".into(),
                secret_access_key: "sk".into(),
                session_token: None,
            },
            fields: [("region", region), ("endpoint", endpoint)]
                .into_iter()
                .filter_map(|(key, value)| value.map(|value| (key.into(), value.into())))
                .collect(),
            bucket: Some("b".into()),
            prefix: None,
        }
    }

    #[test]
    fn wasabi_uses_documented_https_endpoints() {
        for (region, endpoint) in [
            (None, "https://s3.wasabisys.com"),
            (Some("us-east-1"), "https://s3.wasabisys.com"),
            (Some("us-east-2"), "https://s3.us-east-2.wasabisys.com"),
            (Some("us-west-1"), "https://s3.us-west-1.wasabisys.com"),
            (
                Some("eu-central-1"),
                "https://s3.eu-central-1.wasabisys.com",
            ),
            (
                Some("ap-northeast-1"),
                "https://s3.ap-northeast-1.wasabisys.com",
            ),
        ] {
            let input = wasabi_input(region, None);
            let session = session_from_input(&input, "op", TokenMode::Ephemeral).unwrap();
            let region = region.unwrap_or("us-east-1");
            assert_eq!(
                session.config_ini,
                format!(
                    "[noland_wasabi]\n\
                     type = s3\n\
                     provider = Wasabi\n\
                     access_key_id = ak\n\
                     secret_access_key = sk\n\
                     region = {region}\n\
                     endpoint = {endpoint}\n"
                )
            );
        }
    }

    #[test]
    fn wasabi_preserves_explicit_endpoint_overrides() {
        for (region, endpoint) in [
            ("us-east-1", "s3.us-east-1.wasabisys.com"),
            ("custom-region", "https://storage.example.test"),
        ] {
            let input = wasabi_input(Some(region), Some(endpoint));
            let session = session_from_input(&input, "op", TokenMode::Ephemeral).unwrap();
            assert_eq!(
                session
                    .config_ini
                    .lines()
                    .find_map(|line| line.strip_prefix("endpoint = ")),
                Some(endpoint)
            );
        }
    }

    #[test]
    fn wasabi_unknown_region_requires_an_explicit_endpoint() {
        for endpoint in [None, Some(" ")] {
            let input = wasabi_input(Some("unknown-region"), endpoint);
            let error = session_from_input(&input, "op", TokenMode::Ephemeral).unwrap_err();
            assert_eq!(
                error.to_string(),
                "Unsupported Wasabi region \"unknown-region\"; specify an explicit endpoint."
            );
        }
    }

    fn gcs_input(json: &str) -> AdapterInput {
        AdapterInput {
            provider: ProviderKind::GoogleCloudStorage,
            remote_name: "noland_gcs".into(),
            credentials: AdapterCredential::ServiceAccount { json: json.into() },
            fields: BTreeMap::new(),
            bucket: Some("b".into()),
            prefix: None,
        }
    }

    #[test]
    fn gcs_service_account_json_is_a_single_ini_scalar() {
        let input = gcs_input(
            r#"{
                "private_key": "test key line one\nline two\n",
                "type": "service_account"
            }"#,
        );
        let session = session_from_input(&input, "op", TokenMode::Ephemeral).unwrap();
        assert_eq!(
            session.config_ini,
            concat!(
                "[noland_gcs]\n",
                "type = google cloud storage\n",
                r#"service_account_credentials = {"private_key":"test key line one\nline two\n","type":"service_account"}"#,
                "\n"
            )
        );
    }

    #[test]
    fn invalid_gcs_json_does_not_expose_credentials() {
        let input = gcs_input(r#"{"private_key": "do-not-echo","#);
        let error = session_from_input(&input, "op", TokenMode::Ephemeral).unwrap_err();
        assert_eq!(
            error.to_string(),
            "Invalid Google Cloud Storage service account JSON."
        );
    }

    #[test]
    fn drive_ephemeral_omits_refresh_token() {
        let input = AdapterInput {
            provider: ProviderKind::GoogleDrive,
            remote_name: "noland_drive".into(),
            credentials: AdapterCredential::OAuth2 {
                access_token: "ya29.access".into(),
                refresh_token: Some("1//refresh".into()),
                expires_at: 1_700_000_000,
            },
            fields: BTreeMap::from([("folder".into(), "Noland Shared Storage".into())]),
            bucket: None,
            prefix: None,
        };
        let ephemeral = session_from_input(&input, "op", TokenMode::Ephemeral).unwrap();
        assert!(ephemeral.config_ini.contains("type = drive"));
        assert!(ephemeral.config_ini.contains("ya29.access"));
        assert!(ephemeral.config_ini.contains("\"token_type\":\"Bearer\""));
        assert!(
            !ephemeral.config_ini.contains("1//refresh"),
            "ephemeral session must not contain the refresh token"
        );
        assert_eq!(ephemeral.root, "Noland Shared Storage");

        let operation = session_from_input(&input, "op", TokenMode::Operation).unwrap();
        assert!(operation.config_ini.contains("1//refresh"));
        assert!(TokenMode::Operation.is_ephemeral());

        let durable = session_from_input(&input, "op", TokenMode::Durable).unwrap();
        assert!(durable.config_ini.contains("1//refresh"));
        assert!(!TokenMode::Durable.is_ephemeral());
    }

    #[test]
    fn local_backend_for_tests() {
        let input = AdapterInput {
            provider: ProviderKind::Local,
            remote_name: "noland_local".into(),
            credentials: AdapterCredential::LocalPath {
                path: "/tmp/cloud".into(),
            },
            fields: BTreeMap::new(),
            bucket: None,
            prefix: Some("Noland Shared Storage".into()),
        };
        let session = session_from_input(&input, "op", TokenMode::Ephemeral).unwrap();
        assert!(session.config_ini.contains("type = local"));
        assert_eq!(session.backend_type, "local");
    }

    #[test]
    fn nextcloud_webdav_uses_larger_upload_chunks() {
        let input = AdapterInput {
            provider: ProviderKind::Webdav,
            remote_name: "noland_webdav".into(),
            credentials: AdapterCredential::UsernamePassword {
                username: "user".into(),
                password: "secret".into(),
            },
            fields: BTreeMap::from([
                ("url".into(), "https://cloud.example.test/dav".into()),
                ("vendor".into(), "nextcloud".into()),
            ]),
            bucket: None,
            prefix: None,
        };
        let session = session_from_input(&input, "op", TokenMode::Ephemeral).unwrap();
        assert!(session.config_ini.contains("nextcloud_chunk_size = 64M"));
    }
}
