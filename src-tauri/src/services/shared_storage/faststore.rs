//! FastStore staging is a normal encrypted repository, with native account
//! authorization and renewable, prefix-scoped R2 credentials on the rental.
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
use super::provider_profiles::ensure_repository_key;
use super::rclone_adapter::mint_ephemeral_session;
use super::shared_storage_manager::ActiveSharedStorageProfile;

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Repository {
    provider: String,
    bucket: String,
    prefix: String,
    endpoint: String,
    region: String,
    repository_id: String,
    generation: u64,
}

impl Repository {
    fn validate(&self, account: &str) -> AppResult<String> {
        let prefix = format!(
            "repositories/{}/v1",
            hex::encode(Sha256::digest(account.as_bytes()))
        );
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
            || self.bucket != "faststore-staging-transfers"
            || self.prefix != prefix
            || self.repository_id != prefix
            || self.generation != 1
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
    intent: String,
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
    let account_id = repository.validate(&account.id)?;
    let key = ensure_repository_key(context).await?;
    let id = format!(
        "faststore-{}",
        hex::encode(Sha256::digest(account.id.as_bytes()))
    );
    let mut profile = ProfileReference {
        id: id.clone(),
        display_name: "FastStore".into(),
        provider_label: "FastStore".into(),
        provider: Some(StorageProvider::FastStore),
        bucket: Some(repository.bucket),
        prefix: Some(repository.prefix),
        active: true,
        destination_ready: true,
    };
    let fields = HashMap::from([
        ("account_id".into(), account_id),
        ("faststore_user_id".into(), account.id),
        ("faststore_device_id".into(), account.device_id),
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
        repository_key_hex: key,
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
    let response = quicksave_account::repository_request(
        &account,
        &device,
        RepositoryRequest::Credentials { read_only },
    )
    .await?;
    let grant: Grant = quicksave_account::read_json(response, "repository credentials").await?;
    let account_id = grant.repository.validate(&account)?;
    let invalid =
        || AppError::State("FastStore returned invalid or expired repository credentials.".into());
    let expires = chrono::DateTime::parse_from_rfc3339(&grant.credentials.expires_at)
        .map_err(|_| invalid())?
        .timestamp();
    let server = chrono::DateTime::parse_from_rfc3339(&grant.server_time)
        .map_err(|_| invalid())?
        .timestamp();
    let now = chrono::Utc::now().timestamp();
    if Some(grant.repository.bucket.as_str()) != active.profile.bucket.as_deref()
        || Some(grant.repository.prefix.as_str()) != active.profile.prefix.as_deref()
        || active.provider_fields.get("account_id") != Some(&account_id)
        || grant.intent != if read_only { "read" } else { "transfer" }
        || (server - now).abs() > 60
        || expires <= now + 60
        || expires > server + 900
        || [
            &grant.credentials.access_key_id,
            &grant.credentials.secret_access_key,
            &grant.credentials.session_token,
        ]
        .iter()
        .any(|value| value.is_empty() || value.chars().any(char::is_control))
    {
        return Err(invalid());
    }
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
    tokio::spawn(async move {
        let mut observed = false;
        let mut misses = 0;
        // Existing transfers can outlive their UI monitor; stop on actual
        // session disappearance, never on a missing progress response.
        for _ in 0..1440 {
            tokio::time::sleep(Duration::from_secs(60)).await;
            if authorize(&mut active, false).await.is_err() {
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
                    if observed || misses >= 10 {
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

    fn repository(account: &str) -> Repository {
        let prefix = format!(
            "repositories/{}/v1",
            hex::encode(Sha256::digest(account.as_bytes()))
        );
        Repository {
            provider: "cloudflare-r2".into(),
            bucket: "faststore-staging-transfers".into(),
            repository_id: prefix.clone(),
            prefix,
            endpoint: format!("https://{}.r2.cloudflarestorage.com", "a".repeat(32)),
            region: "auto".into(),
            generation: 1,
        }
    }

    #[test]
    fn repository_binding_rejects_other_accounts_and_endpoint_substitution() {
        let mut config = repository("account-a");
        assert!(config.validate("account-a").is_ok());
        assert!(config.validate("account-b").is_err());
        config.endpoint.push_str(".example.invalid");
        assert!(config.validate("account-a").is_err());
        config = repository("account-a");
        config.prefix = config.prefix.replace("/v1", "/v10");
        assert!(config.validate("account-a").is_err());
        config = repository("account-a");
        config.bucket = "another-bucket".into();
        assert!(config.validate("account-a").is_err());
    }
}
