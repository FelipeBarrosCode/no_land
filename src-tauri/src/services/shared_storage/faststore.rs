//! FastStore staging is a normal encrypted repository, with native account
//! authorization and renewable, operation-scoped R2 credentials.
use std::collections::HashMap;
use std::time::Duration;

use noland_rclone_adapter::EphemeralRcloneSession;
use serde::Deserialize;
use sha2::{Digest, Sha256};

use crate::errors::{AppError, AppResult};
use crate::models::app_state::SharedStorageProfileSecret;
use crate::models::application_bundle::{ProfileReference, StorageCredential, StorageProvider};
use crate::services::app_context::AppContext;
use crate::services::quicksave_account::{self, RepositoryRequest};
use crate::services::remote_exec::RemoteExec;

use super::agent_runtime::call_agent_raw;
mod setup;
use super::rclone_adapter::mint_ephemeral_session;
use super::shared_storage_manager::ActiveSharedStorageProfile;
pub(crate) use setup::{begin, finish, local_key};

#[derive(Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
struct Repository {
    provider: String,
    #[serde(alias = "bucketName")]
    bucket: String,
    #[serde(alias = "s3Endpoint")]
    endpoint: String,
    region: String,
    bucket_id: String,
    generation: u64,
    configuration_version: u64,
}

impl Repository {
    fn validate(&self) -> AppResult<String> {
        let id = uuid::Uuid::parse_str(&self.bucket_id)
            .map_err(|_| AppError::State("Invalid FastStore bucket ID.".into()))?;
        let account_id = self
            .endpoint
            .strip_prefix("https://")
            .and_then(|host| host.strip_suffix(".r2.cloudflarestorage.com"))
            .filter(|id| {
                id.len() == 32
                    && id
                        .bytes()
                        .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
            });
        if self.provider != "cloudflare-r2"
            || id.is_nil()
            || id.to_string() != self.bucket_id
            || self.bucket != format!("qs-staging-{}", id.simple())
            || self.generation == 0
            || self.configuration_version == 0
            || self.region != "auto"
            || account_id.is_none()
        {
            return Err(AppError::State(
                "FastStore repository identity did not match this account.".into(),
            ));
        }
        Ok(account_id.expect("validated").to_owned())
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Grant {
    #[serde(flatten)]
    repository: Repository,
    allowed_operations: Vec<String>,
    server_time: String,
    credentials: Credentials,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Credentials {
    access_key_id: String,
    secret_access_key: String,
    session_token: String,
    expires_at: String,
}

async fn grant_for(account: &str, device: &str, backup: bool, restore: bool) -> AppResult<Grant> {
    let request = if backup {
        RepositoryRequest::BackupCredentials
    } else if restore {
        RepositoryRequest::RestoreCredentials
    } else {
        RepositoryRequest::ReadCredentials
    };
    let response = quicksave_account::repository_request(account, device, request).await?;
    quicksave_account::read_json(response, "repository credentials").await
}

impl Grant {
    fn validate(&self, expected: &Repository, now: i64, backup: bool) -> AppResult<i64> {
        let operations = if backup {
            quicksave_account::BACKUP_OPERATIONS
        } else {
            &["get", "head", "list"]
        };
        let invalid = || {
            AppError::State("FastStore returned invalid or expired repository credentials.".into())
        };
        let parse = |s: &str| {
            chrono::DateTime::parse_from_rfc3339(s)
                .map(|v| v.timestamp())
                .map_err(|_| invalid())
        };
        let expires = parse(&self.credentials.expires_at)?;
        let server = parse(&self.server_time)?;
        if &self.repository != expected
            || self.allowed_operations.len() != operations.len()
            || !operations
                .iter()
                .all(|op| self.allowed_operations.iter().any(|value| value == *op))
            || (server - now).abs() > 60
            || expires <= now + 60
            || expires > server + if backup { 300 } else { 900 }
            || [
                &self.credentials.access_key_id,
                &self.credentials.secret_access_key,
                &self.credentials.session_token,
            ]
            .iter()
            .any(|value| value.is_empty() || value.chars().any(char::is_control))
        {
            return Err(invalid());
        }
        Ok(expires)
    }
}

pub(crate) const fn is_available() -> bool {
    cfg!(debug_assertions) && tauri::is_dev()
}

pub(crate) fn require_available() -> AppResult<()> {
    if !is_available() {
        return Err(AppError::InvalidInput(
            "Select a supported storage provider in Settings.".into(),
        ));
    }
    Ok(())
}

pub async fn connect(context: &AppContext) -> AppResult<ProfileReference> {
    require_available()?;
    let account = quicksave_account::status()
        .await?
        .ok_or_else(|| AppError::State("Sign in to FastStore first.".into()))?;
    let response = quicksave_account::repository_request(
        &account.id,
        &account.device_id,
        RepositoryRequest::Configuration,
    )
    .await?;
    let repository: Repository = quicksave_account::read_json(response, "repository").await?;
    let account_id = repository.validate()?;
    let grant = grant_for(&account.id, &account.device_id, false, false).await?;
    grant.validate(&repository, chrono::Utc::now().timestamp(), false)?;
    drop(grant);
    let id = format!(
        "faststore-{}",
        hex::encode(Sha256::digest(
            format!(
                "{}:{}:{}",
                account.id, repository.bucket_id, repository.generation
            )
            .as_bytes()
        ))
    );
    let mut profile = ProfileReference {
        id: id.clone(),
        display_name: "FastStore".into(),
        provider_label: "FastStore".into(),
        provider: Some(StorageProvider::FastStore),
        bucket: Some(repository.bucket),
        prefix: None,
        active: true,
        destination_ready: true,
    };
    let fields = HashMap::from([
        ("account_id".into(), account_id),
        ("faststore_user_id".into(), account.id),
        ("faststore_device_id".into(), account.device_id),
        ("faststore_bucket_id".into(), repository.bucket_id),
        (
            "faststore_generation".into(),
            repository.generation.to_string(),
        ),
        (
            "faststore_config_version".into(),
            repository.configuration_version.to_string(),
        ),
    ]);
    // Only account/repository references are persisted. A grant is minted into
    // memory whenever browsing or starting an operation, never saved to state.
    let secret = SharedStorageProfileSecret {
        credentials: StorageCredential::S3 {
            access_key_id: String::new(),
            secret_access_key: String::new(),
            session_token: None,
        },
        provider_fields: fields,
        repository_key_hex: String::new(),
    };
    context
        .update_state(|state| {
            profile.active = state
                .shared_storage_profiles
                .iter()
                .find(|existing| existing.id == id)
                .map(|existing| existing.active)
                .unwrap_or_else(|| {
                    !state
                        .shared_storage_profiles
                        .iter()
                        .any(|existing| existing.active)
                });
            state
                .shared_storage_profiles
                .retain(|existing| existing.id != id);
            state.shared_storage_profiles.push(profile.clone());
            state
                .shared_storage_credentials
                .profiles
                .insert(id.clone(), secret.clone());
        })
        .await?;
    super::browse::invalidate_context(context);
    Ok(profile)
}

pub async fn authorize(active: &mut ActiveSharedStorageProfile, read_only: bool) -> AppResult<()> {
    if active.profile.provider != StorageProvider::FastStore {
        return Ok(());
    }
    require_available()?;
    let field = |name: &str| {
        active.provider_fields.get(name).cloned().ok_or_else(|| {
            AppError::State("Reconnect the FastStore repository in Settings.".into())
        })
    };
    let account = field("faststore_user_id")?;
    let device = field("faststore_device_id")?;
    if !read_only {
        setup::verify(active).await?;
    }
    let reconnect = || AppError::State("Reconnect the FastStore repository in Settings.".into());
    if active.profile.prefix.is_some() {
        return Err(reconnect());
    }
    let expected = Repository {
        provider: "cloudflare-r2".into(),
        region: "auto".into(),
        endpoint: format!("https://{}.r2.cloudflarestorage.com", field("account_id")?),
        bucket: active.profile.bucket.clone().ok_or_else(reconnect)?,
        bucket_id: field("faststore_bucket_id")?,
        generation: field("faststore_generation")?
            .parse()
            .map_err(|_| reconnect())?,
        configuration_version: field("faststore_config_version")?
            .parse()
            .map_err(|_| reconnect())?,
    };
    expected.validate()?;
    let restore = read_only && active.provider_fields.get("faststore_intent").is_some_and(|v| v == "restore");
    let grant = grant_for(&account, &device, !read_only, restore).await?;
    let expires = grant.validate(&expected, chrono::Utc::now().timestamp(), !read_only)?;
    active.provider_fields.insert(
        "faststore_intent".into(),
        if restore { "restore" } else if read_only { "read" } else { "backup" }.into(),
    );
    active.credentials = StorageCredential::S3 {
        access_key_id: grant.credentials.access_key_id,
        secret_access_key: grant.credentials.secret_access_key,
        session_token: Some(grant.credentials.session_token),
    };
    active
        .provider_fields
        .insert("faststore_expires_at".into(), expires.to_string());
    Ok(())
}

/// Keep native OAuth on this desktop. The agent only receives new temporary R2
/// secrets, and only updates live executions with an unchanged repository.
pub async fn renew_while_running(
    remote: &RemoteExec,
    active: &ActiveSharedStorageProfile,
    session: &EphemeralRcloneSession,
) -> AppResult<()> {
    renew_with(Transport::Vm(remote.clone()), active, session).await
}

pub(super) async fn renew_docker_while_running(
    agent: &super::docker_upload::Agent,
    active: &ActiveSharedStorageProfile,
    session: &EphemeralRcloneSession,
) -> AppResult<()> {
    renew_with(Transport::Docker(agent.clone()), active, session).await
}

#[derive(Clone)]
enum Transport {
    Vm(RemoteExec),
    Docker(super::docker_upload::Agent),
}

impl Transport {
    async fn call(&self, method: &str, params: serde_json::Value) -> AppResult<serde_json::Value> {
        match self {
            Self::Vm(remote) => call_agent_raw(remote, method, params).await,
            Self::Docker(agent) => agent.call(method, params).await,
        }
    }
}

async fn renew_with(
    transport: Transport,
    active: &ActiveSharedStorageProfile,
    session: &EphemeralRcloneSession,
) -> AppResult<()> {
    if active.profile.provider != StorageProvider::FastStore {
        return Ok(());
    }
    let health = transport.call("GetHealth", serde_json::json!({})).await?;
    if health["storage_session_renewal_supported"] != true {
        return Err(AppError::State(
            "Update this rental's storage helper before using FastStore.".into(),
        ));
    }
    let mut active = active.clone();
    let operation = session.operation_id.clone();
    let read_only = active
        .provider_fields
        .get("faststore_intent")
        .map(String::as_str)
        != Some("backup");
    tokio::spawn(async move {
        let mut observed = false;
        let mut misses = 0;
        // Existing transfers can outlive their UI monitor; stop on actual
        // session disappearance, never on a missing progress response.
        for _ in 0..1440 {
            tokio::time::sleep(Duration::from_secs(45)).await;
            if let Ok(health) = transport.call("GetHealth", serde_json::json!({})).await {
                if health["active_operations"] == 0 {
                    misses += 1;
                    if observed || misses >= 3 {
                        break;
                    }
                    continue;
                }
            }
            if authorize(&mut active, read_only).await.is_err() {
                continue;
            }
            let Ok(session) = mint_ephemeral_session(
                &active.profile.provider,
                &active.credentials,
                &active.provider_fields,
                active.profile.bucket.as_deref(),
                active.profile.prefix.as_deref(),
                &active.remote_name,
                &operation,
            ) else {
                break;
            };
            let result = transport
                .call(
                    "RenewStorageSession",
                    serde_json::json!({ "session": session }),
                )
                .await;
            if let Ok(result) = result {
                if result["renewed"].as_u64().is_some_and(|count| count > 0) {
                    observed = true;
                    misses = 0;
                } else if result["renewed"] == 0 {
                    misses += 1;
                    if observed || misses >= 3 {
                        break;
                    }
                }
            }
        }
    });
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn managed_config_and_grant_bind_the_same_repository() {
        let id = uuid::Uuid::new_v4();
        let bucket = format!("qs-staging-{}", id.simple());
        let endpoint = format!("https://{}.r2.cloudflarestorage.com", "a".repeat(32));
        let mut config: Repository = serde_json::from_value(serde_json::json!({
            "provider":"cloudflare-r2","bucketId":id.to_string(),"bucketName":bucket,
            "s3Endpoint":endpoint,"region":"auto","generation":1,"configurationVersion":2
        }))
        .unwrap();
        config.validate().unwrap();
        let mut grant: Grant = serde_json::from_value(serde_json::json!({
            "provider":"cloudflare-r2","bucketId":id.to_string(),"bucket":bucket,"endpoint":endpoint,
            "region":"auto","generation":1,"configurationVersion":2,"allowedOperations":["get","head","list"],
            "serverTime":"2026-01-01T00:00:00Z","credentials":{"expiresAt":"2026-01-01T00:15:00Z",
            "accessKeyId":"test","secretAccessKey":"test","sessionToken":"test"}
        })).unwrap();
        let now = 1767225600;
        assert_eq!(grant.validate(&config, now, false).unwrap(), now + 900);
        assert!(grant.validate(&config, now + 900, false).is_err());
        assert!(grant.validate(&config, now, true).is_err());
        grant.allowed_operations = quicksave_account::BACKUP_OPERATIONS
            .iter()
            .map(|s| s.to_string())
            .collect();
        grant.credentials.expires_at = "2026-01-01T00:05:00Z".into();
        assert_eq!(grant.validate(&config, now, true).unwrap(), now + 300);
        assert!(grant.validate(&config, now, false).is_err());
        grant.allowed_operations.pop();
        assert!(grant.validate(&config, now, true).is_err());
        grant.allowed_operations = vec!["get".into(), "head".into(), "list".into()];
        grant.allowed_operations.push("put".into());
        assert!(grant.validate(&config, now, false).is_err());
        grant.allowed_operations.pop();
        config.generation += 1;
        assert!(grant.validate(&config, now, false).is_err());
        config.generation -= 1;
        config.bucket_id = uuid::Uuid::new_v4().to_string();
        assert!(config.validate().is_err());
        assert!(grant.validate(&config, now, false).is_err());
        config.bucket_id = id.to_string();
        config.endpoint.push_str(".example.invalid");
        assert!(config.validate().is_err());
    }
}
