use std::collections::HashMap;

use tauri::State;
use tracing::info;

use crate::errors::{AppError, FrontendError};
use crate::models::application_bundle::{
    ProfileReference, ProviderDefinition, SharedStorageProfile, SharedStorageStatus,
    SharedStorageTestResult, StorageProvider,
};
use crate::services::app_context::AppContext;
use crate::services::quicksave_account::{self, AccountView};
use crate::services::remote_exec::RemoteExec;
use crate::services::shared_storage::object_storage::StorageCredential;
use crate::services::shared_storage::provider_profiles::{
    shared_profile_manager, SharedStorageProfileManager,
};
use crate::services::shared_storage::shared_storage_manager::SharedStorageManager;
use crate::services::shared_storage::{bucket_access, faststore};
use crate::services::vast_api::VastApiClient;

fn get_profile_manager() -> std::sync::Arc<SharedStorageProfileManager> {
    shared_profile_manager()
}

// ─── Commands ──────────────────────────────────────────────

#[tauri::command]
pub async fn quicksave_staging_connect(
    app: tauri::AppHandle,
) -> Result<AccountView, FrontendError> {
    faststore::require_available()?;
    Ok(quicksave_account::connect(&app).await?)
}

#[tauri::command]
pub async fn quicksave_staging_status() -> Result<Option<AccountView>, FrontendError> {
    if !faststore::is_available() {
        return Ok(None);
    }
    Ok(quicksave_account::status().await?)
}

#[tauri::command]
pub async fn quicksave_staging_disconnect() -> Result<(), FrontendError> {
    Ok(quicksave_account::disconnect().await?)
}

#[tauri::command]
pub async fn begin_faststore_backup_setup(
    context: State<'_, AppContext>,
    profile_id: String,
) -> Result<serde_json::Value, FrontendError> {
    Ok(faststore::begin(context.inner(), profile_id).await?)
}

#[tauri::command]
pub async fn finish_faststore_backup_setup(
    context: State<'_, AppContext>,
    profile_id: String,
    code: String,
) -> Result<(), FrontendError> {
    Ok(faststore::finish(context.inner(), profile_id, code).await?)
}

#[tauri::command]
pub async fn faststore_key_installed(
    context: State<'_, AppContext>,
    profile_id: String,
) -> Result<bool, FrontendError> {
    faststore::require_available()?;
    let state = context.state.read().await;
    let valid = state
        .shared_storage_profiles
        .iter()
        .any(|p| p.id == profile_id && p.provider == Some(StorageProvider::FastStore));
    drop(state);
    Ok(valid && faststore::local_key(&profile_id).is_ok())
}

#[tauri::command]
pub async fn connect_faststore_repository(
    context: State<'_, AppContext>,
) -> Result<ProfileReference, FrontendError> {
    Ok(faststore::connect(context.inner()).await?)
}

#[tauri::command]
pub async fn list_storage_providers() -> Result<Vec<ProviderDefinition>, FrontendError> {
    let mut providers = get_profile_manager().list_providers();
    if !faststore::is_available() {
        providers.retain(|provider| provider.provider != StorageProvider::FastStore);
    }
    Ok(providers)
}

#[tauri::command]
pub async fn save_static_provider_credentials(
    context: State<'_, AppContext>,
    provider: String,
    credentials_json: String,
    bucket: Option<String>,
    prefix: Option<String>,
    display_name: String,
) -> Result<SharedStorageProfile, FrontendError> {
    let provider = parse_storage_provider(&provider)?;

    let mut raw_fields: HashMap<String, String> = serde_json::from_str(&credentials_json)
        .map_err(|e| AppError::InvalidInput(format!("Invalid credentials payload: {e}")))?;
    let bucket = normalize_destination_bucket(&provider, bucket.as_deref(), &raw_fields)?;
    if let Some(bucket) = bucket.as_ref().filter(|value| !value.trim().is_empty()) {
        raw_fields.insert("bucket".into(), bucket.clone());
    }
    normalize_provider_fields(&provider, &mut raw_fields)?;
    validate_required_provider_fields(&provider, &raw_fields)?;
    let credentials = build_storage_credentials(&provider, &raw_fields)?;
    clear_pending_oauth_sessions(context.inner()).await?;

    let manager = get_profile_manager();
    let profile = manager
        .save_static_credentials(
            context.inner(),
            &provider,
            &credentials,
            &raw_fields,
            bucket.as_deref(),
            prefix.as_deref(),
            &display_name,
        )
        .await?;

    // Save profile reference to app state
    let profile_ref = ProfileReference {
        id: profile.id.clone(),
        display_name: profile.display_name.clone(),
        provider_label: profile.provider_label.clone(),
        provider: Some(provider.clone()),
        bucket: bucket.clone(),
        prefix: prefix.clone(),
        active: true,
        destination_ready: false,
    };

    context
        .update_state(|state| {
            for existing in &mut state.shared_storage_profiles {
                existing.active = false;
            }
            state
                .shared_storage_profiles
                .retain(|existing| existing.id != profile_ref.id);
            state.shared_storage_profiles.push(profile_ref.clone());
        })
        .await?;

    info!("Shared storage profile saved: {}", profile.id);
    Ok(profile)
}

#[tauri::command]
pub async fn check_shared_storage_bucket_access(
    context: State<'_, AppContext>,
    profile_id: String,
) -> Result<Option<&'static str>, FrontendError> {
    Ok(bucket_access::check(context.inner(), &profile_id)
        .await
        .err())
}

#[tauri::command]
pub async fn test_shared_storage_connection(
    context: State<'_, AppContext>,
    profile_id: String,
    prepare_destination: Option<bool>,
) -> Result<SharedStorageTestResult, FrontendError> {
    info!("Testing shared storage connection for profile: {profile_id}");

    let profile = {
        let state = context.state.read().await;
        SharedStorageManager::profile_from_state(&state, Some(&profile_id))?
    };
    if profile.profile.provider == StorageProvider::FastStore {
        return Ok(bucket_access::test_faststore(profile).await);
    }
    if profile.profile.provider == StorageProvider::GoogleDrive {
        return crate::services::shared_storage::drive_destination::verify(
            context.inner(),
            Some(&profile_id),
            prepare_destination.unwrap_or(false),
        )
        .await
        .map_err(Into::into);
    }

    let remote = match build_remote_exec_from_state(context.inner()).await {
        Ok(remote) => remote,
        Err(error) => {
            return Ok(failed_test_result(format!(
                "Select or start a server before testing shared storage: {error}"
            )));
        }
    };
    let active_instance_id = context.state.read().await.instance.instance_id;
    let target_user = if let Some(instance_id) = active_instance_id {
        context.desktop_username_for_instance(instance_id).await
    } else {
        context.config.audio_target_user.clone()
    };

    SharedStorageManager::test_profile_connection(
        context.inner(),
        &remote,
        &target_user,
        Some(&profile_id),
        prepare_destination.unwrap_or(false),
    )
    .await
    .map_err(Into::into)
}

#[tauri::command]
pub async fn get_shared_storage_profiles(
    context: State<'_, AppContext>,
) -> Result<Vec<ProfileReference>, FrontendError> {
    ensure_active_profile_reference(context.inner()).await?;
    let state = context.load_state().await;
    Ok(state.shared_storage_profiles.clone())
}

#[tauri::command]
pub async fn set_active_shared_storage_profile(
    context: State<'_, AppContext>,
    profile_id: String,
) -> Result<(), FrontendError> {
    let found = {
        let state = context.load_state().await;
        state
            .shared_storage_profiles
            .iter()
            .any(|profile| profile.id == profile_id)
    };
    if !found {
        return Err(
            AppError::NotFound(format!("Shared storage profile {} not found", profile_id)).into(),
        );
    }

    context
        .update_state(|state| {
            for profile in &mut state.shared_storage_profiles {
                profile.active = profile.id == profile_id;
            }
        })
        .await?;
    crate::services::shared_storage::browse::invalidate_context(context.inner());

    Ok(())
}

#[tauri::command]
pub async fn disconnect_shared_storage_profile(
    context: State<'_, AppContext>,
    profile_id: String,
) -> Result<(), FrontendError> {
    let manager = get_profile_manager();

    // Find the profile reference first
    let state = context.load_state().await;
    let profile_ref = state
        .shared_storage_profiles
        .iter()
        .find(|p| p.id == profile_id)
        .cloned();

    if let Some(pref) = profile_ref {
        let profile = SharedStorageProfile {
            id: profile_id.clone(),
            display_name: pref.display_name,
            provider: pref.provider.unwrap_or(StorageProvider::BackblazeB2),
            provider_label: pref.provider_label,
            bucket: pref.bucket.clone(),
            prefix: pref.prefix.clone(),
            credential_vault_reference: format!(
                "secure-store://shared-storage/profile/{profile_id}"
            ),
            repository_id: String::new(),
            status: SharedStorageStatus::NotConfigured,
            last_verified_at: None,
            protected_bundles_count: 0,
            total_stored_bytes: 0,
        };
        manager
            .delete_profile_credentials(context.inner(), &profile)
            .await?;
    }

    context
        .update_state(|state| {
            let was_active = state
                .shared_storage_profiles
                .iter()
                .any(|profile| profile.id == profile_id && profile.active);

            // Delete the profile completely: its UI reference and any
            // remaining credential/session artifacts.
            state
                .shared_storage_credentials
                .profiles
                .remove(&profile_id);
            state
                .shared_storage_profiles
                .retain(|profile| profile.id != profile_id);

            if was_active {
                if let Some(first) = state.shared_storage_profiles.first_mut() {
                    first.active = true;
                }
            }
        })
        .await?;

    info!("Shared storage profile disconnected and deleted: {profile_id}");
    Ok(())
}

fn parse_storage_provider(provider: &str) -> Result<StorageProvider, FrontendError> {
    serde_json::from_value(serde_json::Value::String(provider.trim().to_owned()))
        .map_err(|_| AppError::InvalidInput("Unknown storage provider".into()).into())
}

fn normalize_destination_bucket(
    provider: &StorageProvider,
    bucket: Option<&str>,
    fields: &HashMap<String, String>,
) -> Result<Option<String>, FrontendError> {
    let key = match provider {
        StorageProvider::AzureBlob => "container",
        StorageProvider::DigitalOceanSpaces => "space_name",
        StorageProvider::BackblazeB2
        | StorageProvider::AmazonS3
        | StorageProvider::CloudflareR2
        | StorageProvider::Wasabi
        | StorageProvider::GenericS3
        | StorageProvider::GoogleCloudStorage => "bucket",
        _ => return Ok(None),
    };
    let bucket = bucket.map(str::trim).filter(|value| !value.is_empty());
    let field = fields
        .get(key)
        .map(|value| value.trim())
        .filter(|value| !value.is_empty());
    if bucket
        .zip(field)
        .is_some_and(|(first, second)| first != second)
    {
        return Err(AppError::InvalidInput(format!("Conflicting destination name: {key}")).into());
    }
    let name = bucket
        .or(field)
        .ok_or_else(|| AppError::InvalidInput(format!("Missing required field: {key}")))?;
    if matches!(name, "." | "..")
        || name
            .chars()
            .any(|ch| ch.is_whitespace() || ch.is_control() || matches!(ch, '/' | '\\' | ':'))
    {
        return Err(AppError::InvalidInput(format!("Invalid destination name: {key}")).into());
    }
    Ok(Some(name.to_owned()))
}

fn required_field<'a>(
    raw_fields: &'a HashMap<String, String>,
    key: &str,
) -> Result<&'a str, FrontendError> {
    raw_fields
        .get(key)
        .map(|value| value.trim())
        .filter(|value| !value.is_empty())
        .ok_or_else(|| AppError::InvalidInput(format!("Missing required field: {key}")).into())
}

fn optional_field(raw_fields: &HashMap<String, String>, key: &str) -> Option<String> {
    raw_fields
        .get(key)
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
}

fn optional_secret(raw_fields: &HashMap<String, String>, key: &str) -> Option<String> {
    raw_fields
        .get(key)
        .filter(|value| !value.trim().is_empty())
        .cloned()
}

fn build_storage_credentials(
    provider: &StorageProvider,
    raw_fields: &HashMap<String, String>,
) -> Result<StorageCredential, FrontendError> {
    match provider {
        StorageProvider::FastStore => Err(AppError::InvalidInput(
            "FastStore must be connected with your FastStore account.".into(),
        )
        .into()),
        StorageProvider::BackblazeB2 => Ok(StorageCredential::BackblazeB2 {
            key_id: required_field(raw_fields, "key_id")?.to_string(),
            application_key: required_field(raw_fields, "application_key")?.to_string(),
        }),
        StorageProvider::AmazonS3
        | StorageProvider::CloudflareR2
        | StorageProvider::Wasabi
        | StorageProvider::DigitalOceanSpaces
        | StorageProvider::GenericS3 => Ok(StorageCredential::S3 {
            access_key_id: required_field(raw_fields, "access_key_id")?.to_string(),
            secret_access_key: required_field(raw_fields, "secret_access_key")?.to_string(),
            session_token: optional_field(raw_fields, "session_token"),
        }),
        StorageProvider::GoogleCloudStorage => Ok(StorageCredential::ServiceAccount {
            json: required_field(raw_fields, "service_account_json")?.to_string(),
        }),
        StorageProvider::AzureBlob => Ok(StorageCredential::UsernamePassword {
            username: required_field(raw_fields, "account_name")?.to_string(),
            password: required_field(raw_fields, "account_key")?.to_string(),
        }),
        StorageProvider::Sftp => {
            let username = required_field(raw_fields, "username")?.to_string();
            let password = optional_secret(raw_fields, "password");
            let private_key = optional_secret(raw_fields, "private_key");
            let passphrase = optional_secret(raw_fields, "passphrase");
            match (password, private_key) {
                (Some(password), None) if passphrase.is_none() => {
                    Ok(StorageCredential::UsernamePassword { username, password })
                }
                (None, Some(private_key)) => Ok(StorageCredential::SshKey {
                    username,
                    private_key,
                    passphrase,
                }),
                _ => Err(AppError::InvalidInput(
                    "SFTP requires either a password or a PEM private key; a passphrase is only valid with a private key.".into(),
                ).into()),
            }
        }
        StorageProvider::Webdav => Ok(StorageCredential::UsernamePassword {
            username: required_field(raw_fields, "username")?.to_string(),
            password: required_field(raw_fields, "password")?.to_string(),
        }),
        StorageProvider::GoogleDrive
        | StorageProvider::MicrosoftOneDrive
        | StorageProvider::Dropbox
        | StorageProvider::Box => Err(AppError::InvalidInput(format!(
            "{} must be connected with OAuth in Noland instead of static credentials.",
            provider.label()
        ))
        .into()),
    }
}

fn normalize_provider_fields(
    provider: &StorageProvider,
    raw_fields: &mut HashMap<String, String>,
) -> Result<(), FrontendError> {
    // The form displays the first select option before an onChange is emitted.
    for field in provider.definition().fields {
        if let crate::models::application_bundle::ProviderFieldType::Select { options } =
            field.field_type
        {
            if let Some(default) = options.first() {
                raw_fields
                    .entry(field.key)
                    .or_insert_with(|| default.value.clone());
            }
        }
    }
    if provider != &StorageProvider::Sftp {
        return Ok(());
    }
    let legacy = optional_field(raw_fields, "host_key");
    let current = optional_field(raw_fields, "host_keys");
    if let (Some(legacy), Some(current)) = (&legacy, &current) {
        if legacy != current {
            return Err(AppError::InvalidInput("Conflicting SFTP host key fields".into()).into());
        }
    }
    if let Some(host_keys) = current.or(legacy) {
        // rclone accepts full public keys, not SHA256/MD5 fingerprints. Do not
        // silently ignore the older UI's singular field when a pin was supplied.
        if host_keys.contains(['\r', '\n'])
            || host_keys.split(',').any(|key| {
                let mut parts = key.split_whitespace();
                !parts.next().is_some_and(|kind| {
                    kind.starts_with("ssh-")
                        || kind.starts_with("ecdsa-")
                        || kind.starts_with("sk-")
                }) || parts.next().is_none()
            })
        {
            return Err(AppError::InvalidInput(
                "SFTP host_keys must contain complete SSH public keys, separated by commas, not fingerprints.".into(),
            ).into());
        }
        raw_fields.insert("host_keys".into(), host_keys);
    }
    raw_fields.remove("host_key");
    Ok(())
}

fn validate_required_provider_fields(
    provider: &StorageProvider,
    raw_fields: &HashMap<String, String>,
) -> Result<(), FrontendError> {
    for field in provider.definition().fields {
        if field.required {
            if matches!(field.key.as_str(), "container" | "space_name")
                && optional_field(raw_fields, "bucket").is_some()
            {
                continue;
            }
            required_field(raw_fields, &field.key)?;
        }
    }
    if provider == &StorageProvider::Sftp {
        if let Some(port) = optional_field(raw_fields, "port") {
            if port.parse::<u16>().ok().filter(|port| *port != 0).is_none() {
                return Err(
                    AppError::InvalidInput("SFTP port must be between 1 and 65535".into()).into(),
                );
            }
        }
        // Credential alternatives are validated by the same constructor used to
        // write the existing secure credential store.
        build_storage_credentials(provider, raw_fields)?;
    }
    Ok(())
}

fn failed_test_result(error: String) -> SharedStorageTestResult {
    SharedStorageTestResult {
        authenticated: false,
        can_list: false,
        can_write: false,
        can_read: false,
        can_delete_test_object: false,
        repository_accessible: false,
        latency_ms: None,
        error: Some(error),
    }
}

async fn clear_oauth_session_artifacts(
    context: &AppContext,
    session_id: &str,
) -> Result<(), FrontendError> {
    get_profile_manager()
        .delete_oauth_session_credentials(context, session_id)
        .await?;

    let mut sessions = get_oauth_sessions().write().await;
    sessions.remove(session_id);
    Ok(())
}

async fn clear_pending_oauth_sessions(context: &AppContext) -> Result<(), FrontendError> {
    let session_ids = {
        let sessions = get_oauth_sessions().read().await;
        sessions.keys().cloned().collect::<Vec<_>>()
    };

    if session_ids.is_empty() {
        return Ok(());
    }

    for session_id in &session_ids {
        clear_oauth_session_artifacts(context, session_id).await?;
    }

    Ok(())
}

async fn ensure_active_profile_reference(context: &AppContext) -> Result<(), FrontendError> {
    let needs_update = {
        let state = context.load_state().await;
        !state.shared_storage_profiles.is_empty()
            && !state
                .shared_storage_profiles
                .iter()
                .any(|profile| profile.active)
    };

    if needs_update {
        context
            .update_state(|state| {
                if let Some(first) = state.shared_storage_profiles.first_mut() {
                    first.active = true;
                }
            })
            .await?;
    }

    Ok(())
}

async fn build_remote_exec_from_state(context: &AppContext) -> Result<RemoteExec, AppError> {
    let state = context.load_state().await;
    let private_key_path = state.ssh.private_key_path.clone();
    if private_key_path.trim().is_empty() {
        return Err(AppError::InvalidInput(
            "SSH private key path is empty. Run provisioning first.".to_string(),
        ));
    }

    let instance_id = state.instance.instance_id.ok_or_else(|| {
        AppError::InvalidInput(
            "No active instance selected. Start or select a server first.".to_string(),
        )
    })?;

    let ssh_user = if state.ssh.ssh_username.trim().is_empty() {
        context.config.ssh_user.clone()
    } else {
        state.ssh.ssh_username.clone()
    };
    let ssh_password = state.ssh.ssh_password.clone();

    let api_key = state.credentials.vast_api_key.clone();
    if api_key.trim().is_empty() {
        return Err(AppError::InvalidInput(
            "Vast API key is missing. Add it in Settings first.".to_string(),
        ));
    }
    drop(state);

    let vast = VastApiClient::new(
        context.http_client.clone(),
        context.config.vast_base_url.clone(),
        api_key,
    );
    let instance = vast.get_instance(instance_id).await?;
    let ssh_host = if instance.public_ip.trim().is_empty() {
        instance.ssh_host.clone()
    } else {
        instance.public_ip.clone()
    };
    if ssh_host.trim().is_empty() || instance.ssh_port == 0 {
        return Err(AppError::InvalidInput(format!(
            "Instance {} SSH details are unavailable.",
            instance_id
        )));
    }

    Ok(RemoteExec {
        ssh_user,
        ssh_host,
        ssh_port: instance.ssh_port,
        private_key_path,
        ssh_password,
    })
}

// ─── OAuth flow state ────────────────────────────────────

use tokio::sync::RwLock;

static OAUTH_SESSIONS: std::sync::OnceLock<RwLock<HashMap<String, OAuthPendingSession>>> =
    std::sync::OnceLock::new();

fn get_oauth_sessions() -> &'static RwLock<HashMap<String, OAuthPendingSession>> {
    OAUTH_SESSIONS.get_or_init(|| RwLock::new(HashMap::new()))
}

#[derive(Debug, Clone)]
struct OAuthPendingSession {
    pub provider: StorageProvider,
    pub display_name: String,
    pub code_verifier: String,
    pub state: String,

    pub oauth_fields: HashMap<String, String>,
    pub status: OAuthSessionStatus,
}

#[derive(Debug, Clone, PartialEq)]
enum OAuthSessionStatus {
    Pending,
    Completed,
    Failed(String),
}

// ─── OAuth Commands ──────────────────────────────────────

#[derive(Debug, Clone, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct OAuthBeginResponse {
    pub session_id: String,
    pub authorization_url: String,
    pub provider_label: String,
}

#[derive(Debug, Clone, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct OAuthCompleteResponse {
    pub profile: SharedStorageProfile,
    pub account_email: Option<String>,
}

#[tauri::command]
pub async fn begin_oauth_authorization(
    context: State<'_, AppContext>,
    provider: String,
    display_name: String,
    client_id: String,
    client_secret: Option<String>,
    provider_fields_json: Option<String>,
    locale: Option<String>,
) -> Result<OAuthBeginResponse, FrontendError> {
    clear_pending_oauth_sessions(context.inner()).await?;
    let provider = parse_storage_provider(&provider)?;

    let config = crate::services::shared_storage::oauth_flow::get_oauth_config(
        &provider,
        &client_id,
        client_secret.as_deref(),
    )
    .ok_or_else(|| {
        AppError::InvalidInput(format!("{} does not support OAuth", provider.label()))
    })?;

    let code_verifier = crate::services::shared_storage::oauth_flow::generate_code_verifier();
    let code_challenge =
        crate::services::shared_storage::oauth_flow::derive_code_challenge(&code_verifier);
    let state = crate::services::shared_storage::oauth_flow::generate_state();

    // Pick a random available port between 17700-17900
    let port = 17770u16;
    let redirect_uri = format!("http://127.0.0.1:{port}/callback");
    let session_id = uuid::Uuid::new_v4().to_string();

    let auth_url = config.build_authorization_url(&redirect_uri, &state, &code_challenge);

    {
        let mut sessions = get_oauth_sessions().write().await;
        sessions.insert(
            session_id.clone(),
            OAuthPendingSession {
                provider: provider.clone(),
                display_name: display_name.clone(),
                code_verifier,
                state,

                oauth_fields: {
                    let mut fields = provider_fields_json
                        .as_deref()
                        .filter(|value| !value.trim().is_empty())
                        .map(|value| serde_json::from_str::<HashMap<String, String>>(value))
                        .transpose()
                        .map_err(|error| {
                            AppError::InvalidInput(format!(
                                "Invalid OAuth provider fields payload: {error}"
                            ))
                        })?
                        .unwrap_or_default();
                    fields.insert("client_id".to_string(), client_id.clone());
                    if let Some(secret) = client_secret
                        .clone()
                        .filter(|value| !value.trim().is_empty())
                    {
                        fields.insert("client_secret".to_string(), secret);
                    }
                    fields
                },
                status: OAuthSessionStatus::Pending,
            },
        );
    }

    // Spawn a local HTTP server to receive the callback
    let session_id_clone = session_id.clone();
    let provider_clone = provider.clone();
    let display_name_clone = display_name.clone();
    let config_clone = config.clone();
    let app_context = context.inner().clone();
    let locale_clone = locale.unwrap_or_else(|| "en-US".to_string());
    tokio::spawn(async move {
        if let Err(e) = run_loopback_server(
            app_context,
            port,
            session_id_clone,
            provider_clone,
            display_name_clone,
            config_clone,
            locale_clone,
        )
        .await
        {
            tracing::warn!("OAuth loopback server error: {e}");
        }
    });

    info!("OAuth flow started for {}: {}", provider.label(), auth_url);

    Ok(OAuthBeginResponse {
        session_id,
        authorization_url: auth_url,
        provider_label: provider.label().to_string(),
    })
}

#[tauri::command]
pub async fn cancel_oauth_authorization(
    context: State<'_, AppContext>,
    session_id: String,
) -> Result<(), FrontendError> {
    clear_oauth_session_artifacts(context.inner(), &session_id).await
}

#[tauri::command]
pub async fn complete_oauth_authorization(
    context: State<'_, AppContext>,
    session_id: String,
) -> Result<OAuthCompleteResponse, FrontendError> {
    // Check session status
    let session_snapshot = {
        let sessions = get_oauth_sessions().read().await;
        sessions.get(&session_id).cloned()
    };
    let session_status = session_snapshot.as_ref().map(|s| s.status.clone());

    match session_status {
        Some(OAuthSessionStatus::Pending) => {
            return Err(AppError::InvalidInput(
                "OAuth flow still in progress. Complete authorization in your browser.".to_string(),
            )
            .into());
        }
        Some(OAuthSessionStatus::Failed(reason)) => {
            clear_oauth_session_artifacts(context.inner(), &session_id).await?;
            return Err(AppError::Provisioning(format!(
                "Authorization failed: {}. Please try again.",
                reason
            ))
            .into());
        }
        Some(OAuthSessionStatus::Completed) | None => {
            // Session completed (or was never in our map — maybe from a previous run)
            // Try to retrieve stored credentials
        }
    }

    info!("Looking up OAuth credentials in persisted state for session {session_id}");

    let manager = get_profile_manager();
    let credentials = match manager
        .retrieve_oauth_session_credentials(context.inner(), &session_id)
        .await?
    {
        Some(value) => value,
        None => {
            tracing::warn!(
                "No OAuth credentials found in persisted state for session {session_id}"
            );
            clear_oauth_session_artifacts(context.inner(), &session_id).await?;
            return Err(FrontendError::from(AppError::NotFound(
                "No credentials found for this session. Stale authorization data was cleared; start a new authorization now.".to_string(),
            )));
        }
    };

    let session = match session_snapshot {
        Some(session) => session,
        None => {
            clear_oauth_session_artifacts(context.inner(), &session_id).await?;
            return Err(FrontendError::from(AppError::NotFound(
                "No OAuth session metadata found. Stale authorization data was cleared; start authorization again.".to_string(),
            )));
        }
    };

    let provider = session.provider.clone();
    let profile = manager
        .save_oauth_credentials(
            context.inner(),
            &provider,
            &credentials,
            &session.oauth_fields,
            &session.display_name,
        )
        .await?;

    clear_oauth_session_artifacts(context.inner(), &session_id).await?;

    info!("OAuth profile created successfully for session {session_id}");

    // Persist profile reference to app state
    let profile_ref = ProfileReference {
        id: profile.id.clone(),
        display_name: profile.display_name.clone(),
        provider_label: profile.provider_label.clone(),
        provider: Some(provider),
        bucket: None,
        prefix: session
            .oauth_fields
            .get("folder")
            .cloned()
            .or_else(|| session.oauth_fields.get("remote_path").cloned()),
        active: true,
        destination_ready: false,
    };
    context
        .update_state(|state| {
            for existing in &mut state.shared_storage_profiles {
                existing.active = false;
            }
            state
                .shared_storage_profiles
                .retain(|existing| existing.id != profile_ref.id);
            state.shared_storage_profiles.push(profile_ref.clone());
        })
        .await?;

    Ok(OAuthCompleteResponse {
        profile,
        account_email: None,
    })
}

struct OAuthLocalizedText {
    lang: &'static str,
    state_mismatch: &'static str,
    session_not_found: &'static str,
    authorization_denied: &'static str,
    no_code: &'static str,
    no_refresh_token: &'static str,
    token_exchange_failed: &'static str,
    success_title: &'static str,
    success_body: &'static str,
    success_close: &'static str,
    failed_title: &'static str,
    incomplete_title: &'static str,
    retry_close: &'static str,
}

fn oauth_localized_text(locale: &str) -> OAuthLocalizedText {
    match locale.split(['-', '_']).next().unwrap_or("en").to_ascii_lowercase().as_str() {
        "pt" => OAuthLocalizedText { lang: "pt-BR", state_mismatch: "Incompatibilidade de estado — tente novamente.", session_not_found: "Sessão não encontrada — tente novamente.", authorization_denied: "Autorização negada", no_code: "Nenhum código de autorização foi recebido.", no_refresh_token: "não forneceu um token de atualização. Revogue a autorização existente do Noland e reconecte para manter as transferências em segundo plano autorizadas.", token_exchange_failed: "A troca do token falhou", success_title: "Autorização concluída", success_body: "Você autorizou o Noland com sucesso.", success_close: "Feche esta janela e volte ao Noland para concluir a configuração.", failed_title: "Falha na autorização", incomplete_title: "Autorização não concluída", retry_close: "Feche esta janela e tente novamente no Noland." },
        "es" => OAuthLocalizedText { lang: "es", state_mismatch: "El estado no coincide. Inténtalo de nuevo.", session_not_found: "No se encontró la sesión. Inténtalo de nuevo.", authorization_denied: "Autorización denegada", no_code: "No se recibió ningún código de autorización.", no_refresh_token: "no proporcionó un token de actualización. Revoca la autorización existente de Noland y vuelve a conectarte para mantener autorizadas las transferencias en segundo plano.", token_exchange_failed: "Error al intercambiar el token", success_title: "Autorización completada", success_body: "Has autorizado Noland correctamente.", success_close: "Cierra esta ventana y vuelve a Noland para completar la configuración.", failed_title: "Error de autorización", incomplete_title: "Autorización incompleta", retry_close: "Cierra esta ventana e inténtalo de nuevo en Noland." },
        "fr" => OAuthLocalizedText { lang: "fr", state_mismatch: "L’état ne correspond pas. Réessayez.", session_not_found: "Session introuvable. Réessayez.", authorization_denied: "Autorisation refusée", no_code: "Aucun code d’autorisation reçu.", no_refresh_token: "n’a fourni aucun jeton d’actualisation. Révoquez l’autorisation existante de Noland, puis reconnectez-vous afin que les transferts en arrière-plan restent autorisés.", token_exchange_failed: "Échec de l’échange du jeton", success_title: "Autorisation terminée", success_body: "Vous avez autorisé Noland.", success_close: "Fermez cette fenêtre et revenez dans Noland pour terminer la configuration.", failed_title: "Échec de l’autorisation", incomplete_title: "Autorisation incomplète", retry_close: "Fermez cette fenêtre et réessayez dans Noland." },
        "de" => OAuthLocalizedText { lang: "de", state_mismatch: "Der Status stimmt nicht überein. Versuchen Sie es erneut.", session_not_found: "Sitzung nicht gefunden. Versuchen Sie es erneut.", authorization_denied: "Autorisierung abgelehnt", no_code: "Es wurde kein Autorisierungscode empfangen.", no_refresh_token: "hat kein Aktualisierungstoken bereitgestellt. Widerrufen Sie die bestehende Noland-Autorisierung und stellen Sie die Verbindung erneut her, damit Hintergrundübertragungen autorisiert bleiben.", token_exchange_failed: "Token-Austausch fehlgeschlagen", success_title: "Autorisierung abgeschlossen", success_body: "Noland wurde erfolgreich autorisiert.", success_close: "Schließen Sie dieses Fenster und kehren Sie zu Noland zurück, um die Einrichtung abzuschließen.", failed_title: "Autorisierung fehlgeschlagen", incomplete_title: "Autorisierung unvollständig", retry_close: "Schließen Sie dieses Fenster und versuchen Sie es in Noland erneut." },
        "it" => OAuthLocalizedText { lang: "it", state_mismatch: "Lo stato non corrisponde. Riprova.", session_not_found: "Sessione non trovata. Riprova.", authorization_denied: "Autorizzazione negata", no_code: "Nessun codice di autorizzazione ricevuto.", no_refresh_token: "non ha fornito un token di aggiornamento. Revoca l’autorizzazione esistente di Noland e riconnettiti per mantenere autorizzati i trasferimenti in background.", token_exchange_failed: "Scambio del token non riuscito", success_title: "Autorizzazione completata", success_body: "Noland è stato autorizzato correttamente.", success_close: "Chiudi questa finestra e torna a Noland per completare la configurazione.", failed_title: "Autorizzazione non riuscita", incomplete_title: "Autorizzazione incompleta", retry_close: "Chiudi questa finestra e riprova in Noland." },
        "ja" => OAuthLocalizedText { lang: "ja", state_mismatch: "状態が一致しません。もう一度お試しください。", session_not_found: "セッションが見つかりません。もう一度お試しください。", authorization_denied: "認証が拒否されました", no_code: "認証コードを受信できませんでした。", no_refresh_token: "から更新トークンが提供されませんでした。Noland の既存の認証を取り消して再接続し、バックグラウンド転送の認証を維持してください。", token_exchange_failed: "トークンの交換に失敗しました", success_title: "認証が完了しました", success_body: "Noland を正常に認証しました。", success_close: "このウィンドウを閉じ、Noland に戻って設定を完了してください。", failed_title: "認証に失敗しました", incomplete_title: "認証が完了していません", retry_close: "このウィンドウを閉じ、Noland でもう一度お試しください。" },
        "ko" => OAuthLocalizedText { lang: "ko", state_mismatch: "상태가 일치하지 않습니다. 다시 시도하세요.", session_not_found: "세션을 찾을 수 없습니다. 다시 시도하세요.", authorization_denied: "인증이 거부되었습니다", no_code: "인증 코드를 받지 못했습니다.", no_refresh_token: "에서 새로 고침 토큰을 제공하지 않았습니다. Noland의 기존 인증을 취소한 후 다시 연결하여 백그라운드 전송 인증을 유지하세요.", token_exchange_failed: "토큰 교환 실패", success_title: "인증 완료", success_body: "Noland 인증을 완료했습니다.", success_close: "이 창을 닫고 Noland로 돌아가 설정을 완료하세요.", failed_title: "인증 실패", incomplete_title: "인증 미완료", retry_close: "이 창을 닫고 Noland에서 다시 시도하세요." },
        "zh" => OAuthLocalizedText { lang: "zh-CN", state_mismatch: "状态不匹配，请重试。", session_not_found: "未找到会话，请重试。", authorization_denied: "授权被拒绝", no_code: "未收到授权代码。", no_refresh_token: "未提供刷新令牌。请撤销 Noland 的现有授权并重新连接，以保持后台传输获得授权。", token_exchange_failed: "令牌交换失败", success_title: "授权完成", success_body: "你已成功授权 Noland。", success_close: "请关闭此窗口并返回 Noland 完成设置。", failed_title: "授权失败", incomplete_title: "授权未完成", retry_close: "请关闭此窗口并在 Noland 中重试。" },
        _ => OAuthLocalizedText { lang: "en", state_mismatch: "State mismatch — please try again.", session_not_found: "Session not found — please try again.", authorization_denied: "Authorization denied", no_code: "No authorization code received.", no_refresh_token: "did not provide a refresh token. Revoke Noland's existing authorization and reconnect so background transfers remain authorized.", token_exchange_failed: "Token exchange failed", success_title: "Authorization Complete", success_body: "You've successfully authorized Noland.", success_close: "You can close this window and return to Noland to complete setup.", failed_title: "Authorization Failed", incomplete_title: "Authorization Incomplete", retry_close: "You can close this window and try again in Noland." },
    }
}

async fn run_loopback_server(
    context: AppContext,
    port: u16,
    session_id: String,
    provider: StorageProvider,
    _display_name: String,
    oauth_config: crate::services::shared_storage::oauth_flow::OAuthProviderConfig,
    locale: String,
) -> Result<(), String> {
    use tokio::io::AsyncReadExt;
    use tokio::io::AsyncWriteExt;
    use tokio::net::TcpListener;

    let addr = format!("127.0.0.1:{port}");
    let listener = TcpListener::bind(&addr)
        .await
        .map_err(|e| format!("Bind failed: {e}"))?;

    tracing::info!("OAuth loopback server listening on {addr}");

    // Accept one connection
    let (mut socket, _) = listener
        .accept()
        .await
        .map_err(|e| format!("Accept failed: {e}"))?;

    let mut buf = [0u8; 4096];
    let n = socket
        .read(&mut buf)
        .await
        .map_err(|e| format!("Read failed: {e}"))?;
    let request = String::from_utf8_lossy(&buf[..n]);

    // Extract the code and state from the callback URL
    let first_line = request.lines().next().unwrap_or("");
    let path = first_line.split_whitespace().nth(1).unwrap_or("");

    let code = extract_query_param(path, "code");
    let returned_state = extract_query_param(path, "state");
    let error = extract_query_param(path, "error");
    let had_callback_error = error.is_some();

    // Process the OAuth completion FIRST, then respond to the browser with the
    // real outcome.  Previously the browser was told "Authorization Complete"
    // before the token exchange finished, so a failed exchange still showed a
    // success page and the user clicked "Complete Authorization" only to be
    // bounced back to the start.
    let mut outcome_ok = false;
    let mut outcome_message = String::new();
    let copy = oauth_localized_text(&locale);

    if let Some(auth_code) = code {
        let stored_state = {
            let sessions = get_oauth_sessions().read().await;
            sessions.get(&session_id).map(|s| {
                (
                    s.state.clone(),
                    s.code_verifier.clone(),
                    s.display_name.clone(),
                )
            })
        };

        if let Some((expected_state, code_verifier, _display_name)) = stored_state {
            if returned_state.as_deref() != Some(&expected_state) {
                tracing::warn!("OAuth state mismatch for session {session_id}");
                outcome_message = copy.state_mismatch.to_string();
                {
                    let mut sessions = get_oauth_sessions().write().await;
                    if let Some(s) = sessions.get_mut(&session_id) {
                        s.status = OAuthSessionStatus::Failed(outcome_message.clone());
                    }
                }
            } else {
                // Exchange code for tokens
                let redirect_uri = format!("http://127.0.0.1:{port}/callback");
                match crate::services::shared_storage::oauth_flow::exchange_code(
                    &oauth_config,
                    &auth_code,
                    &code_verifier,
                    &redirect_uri,
                )
                .await
                {
                    Ok(token) => {
                        let refresh_token = token
                            .refresh_token
                            .clone()
                            .filter(|value| !value.trim().is_empty());
                        if refresh_token.is_none() {
                            outcome_message =
                                format!("{} {}", provider.label(), copy.no_refresh_token);
                            let mut sessions = get_oauth_sessions().write().await;
                            if let Some(s) = sessions.get_mut(&session_id) {
                                s.status = OAuthSessionStatus::Failed(outcome_message.clone());
                            }
                        } else {
                            match finish_oauth_session(
                                &context,
                                &session_id,
                                &provider,
                                token,
                                refresh_token,
                            )
                            .await
                            {
                                Ok(()) => outcome_ok = true,
                                Err(error) => {
                                    outcome_message = error.clone();
                                    let mut sessions = get_oauth_sessions().write().await;
                                    if let Some(session) = sessions.get_mut(&session_id) {
                                        session.status = OAuthSessionStatus::Failed(error);
                                    }
                                }
                            }
                        }
                    }
                    Err(e) => {
                        tracing::warn!("OAuth token exchange failed for {session_id}: {e}");
                        outcome_message = format!("{}: {e}", copy.token_exchange_failed);
                        // Mark session as failed
                        {
                            let mut sessions = get_oauth_sessions().write().await;
                            if let Some(s) = sessions.get_mut(&session_id) {
                                s.status = OAuthSessionStatus::Failed(e.clone());
                            }
                        }
                    }
                }
            }
        } else {
            outcome_message = copy.session_not_found.to_string();
        }
    } else if let Some(err) = error {
        outcome_message = format!("{}: {err}", copy.authorization_denied);
        // Mark session as failed
        {
            let mut sessions = get_oauth_sessions().write().await;
            if let Some(s) = sessions.get_mut(&session_id) {
                s.status = OAuthSessionStatus::Failed(outcome_message.clone());
            }
        }
        tracing::warn!("OAuth authorization denied for session {session_id}");
    } else {
        outcome_message = copy.no_code.to_string();
    }

    // NOW respond to the browser with the accurate outcome
    let response_body: String = if outcome_ok {
        format!("<html lang='{}'><body style='font-family:sans-serif;max-width:500px;margin:50px auto;text-align:center'><h1 style='color:#2e7d32'>{}</h1><p>{}</p><p>{}</p></body></html>", copy.lang, copy.success_title, copy.success_body, copy.success_close)
    } else {
        let title = if had_callback_error {
            copy.failed_title
        } else {
            copy.incomplete_title
        };
        format!("<html lang='{}'><body style='font-family:sans-serif;max-width:500px;margin:50px auto;text-align:center'><h1 style='color:#d32f2f'>{}</h1><p>{}</p><p>{}</p></body></html>", copy.lang, title, html_escape(&outcome_message), copy.retry_close)
    };

    let response = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
        response_body.len(),
        response_body
    );
    let _ = socket.write_all(response.as_bytes()).await;
    let _ = socket.shutdown().await;

    Ok(())
}

async fn finish_oauth_session(
    context: &AppContext,
    session_id: &str,
    provider: &StorageProvider,
    token: crate::services::shared_storage::oauth_flow::OAuthTokenResponse,
    refresh_token: Option<String>,
) -> Result<(), String> {
    let drive = if provider == &StorageProvider::MicrosoftOneDrive {
        Some(
            crate::services::shared_storage::oauth_flow::discover_onedrive_drive(
                &token.access_token,
            )
            .await?,
        )
    } else {
        None
    };
    let credentials = StorageCredential::OAuth2 {
        access_token: token.access_token,
        refresh_token,
        expires_at: chrono::Utc::now().timestamp() + token.expires_in.unwrap_or(3600),
    };
    get_profile_manager()
        .store_oauth_session_credentials(context, session_id, &credentials)
        .await
        .map_err(|_| "Could not persist OAuth session credentials".to_string())?;

    let mut sessions = get_oauth_sessions().write().await;
    let Some(session) = sessions.get_mut(session_id) else {
        drop(sessions);
        get_profile_manager()
            .delete_oauth_session_credentials(context, session_id)
            .await
            .map_err(|_| "Could not clear cancelled OAuth session credentials".to_string())?;
        return Err("OAuth session was cancelled; authorize again.".into());
    };
    if let Some((drive_id, drive_type)) = drive {
        session.oauth_fields.insert("drive_id".into(), drive_id);
        session.oauth_fields.insert("drive_type".into(), drive_type);
    }
    // Completion is visible only after both drive metadata and credentials are
    // available. complete_oauth_authorization persists these provider fields in
    // the existing secure profile store.
    session.status = OAuthSessionStatus::Completed;
    Ok(())
}

fn html_escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

fn extract_query_param(path: &str, param: &str) -> Option<String> {
    let query_start = path.find('?')?;
    let query = &path[query_start + 1..];
    for pair in query.split('&') {
        let mut parts = pair.splitn(2, '=');
        let key = parts.next()?;
        let value = parts.next().unwrap_or("");
        if key == param {
            return Some(urlencoding::decode(value).ok()?.into_owned());
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn static_s3_fields_accept_separate_bucket_and_displayed_default_region() {
        let mut fields = HashMap::from([
            ("bucket".into(), "synthetic-bucket".into()),
            ("access_key_id".into(), "synthetic-id".into()),
            ("secret_access_key".into(), "synthetic-secret".into()),
        ]);
        normalize_provider_fields(&StorageProvider::AmazonS3, &mut fields).unwrap();
        validate_required_provider_fields(&StorageProvider::AmazonS3, &fields).unwrap();
        assert_eq!(fields["region"], "us-east-1");
        assert!(matches!(
            build_storage_credentials(&StorageProvider::AmazonS3, &fields).unwrap(),
            StorageCredential::S3 { .. }
        ));
    }

    #[test]
    fn provider_names_are_deserialized_as_data_not_json_fragments() {
        for definition in crate::services::shared_storage::object_storage::list_all_providers() {
            let value = serde_json::to_value(&definition.provider).unwrap();
            let name = value.as_str().unwrap();
            assert_eq!(parse_storage_provider(name).unwrap(), definition.provider);
            assert_eq!(
                parse_storage_provider(&format!("  {name}  ")).unwrap(),
                definition.provider
            );
        }
        for name in ["", "sftp\"", "\"sftp\"", "sftp\\n", "unknown_provider"] {
            assert!(parse_storage_provider(name).is_err());
        }
    }

    fn sftp_fields() -> HashMap<String, String> {
        HashMap::from([
            ("host".into(), "synthetic.example".into()),
            ("username".into(), "synthetic-user".into()),
            ("remote_path".into(), "/synthetic-backups".into()),
        ])
    }

    #[test]
    fn sftp_accepts_either_credential_mode_and_preserves_secret_bytes() {
        let mut fields = sftp_fields();
        assert!(build_storage_credentials(&StorageProvider::Sftp, &fields).is_err());
        fields.insert("password".into(), " synthetic password ".into());
        validate_required_provider_fields(&StorageProvider::Sftp, &fields).unwrap();
        let StorageCredential::UsernamePassword { password, .. } =
            build_storage_credentials(&StorageProvider::Sftp, &fields).unwrap()
        else {
            panic!("password credential expected")
        };
        assert_eq!(password, " synthetic password ");
        fields.insert(
            "private_key".into(),
            "-----BEGIN PRIVATE KEY-----\nsynthetic-only\n-----END PRIVATE KEY-----\n".into(),
        );
        assert!(build_storage_credentials(&StorageProvider::Sftp, &fields).is_err());
        fields.remove("password");
        fields.insert("passphrase".into(), " synthetic passphrase ".into());
        validate_required_provider_fields(&StorageProvider::Sftp, &fields).unwrap();
        let StorageCredential::SshKey {
            private_key,
            passphrase,
            ..
        } = build_storage_credentials(&StorageProvider::Sftp, &fields).unwrap()
        else {
            panic!("key credential expected")
        };
        assert_eq!(&private_key, fields.get("private_key").unwrap());
        assert_eq!(passphrase.as_deref(), Some(" synthetic passphrase "));
        fields.remove("private_key");
        fields.insert("password".into(), "synthetic-password".into());
        assert!(build_storage_credentials(&StorageProvider::Sftp, &fields).is_err());
    }

    #[test]
    fn sftp_public_key_pins_use_adapter_field_and_reject_fingerprint_only_input() {
        let mut fields = sftp_fields();
        fields.insert("host_key".into(), "ssh-ed25519 SYNTHETIC_PUBLIC_KEY".into());
        normalize_provider_fields(&StorageProvider::Sftp, &mut fields).unwrap();
        assert!(!fields.contains_key("host_key"));
        assert_eq!(fields["host_keys"], "ssh-ed25519 SYNTHETIC_PUBLIC_KEY");
        fields.insert(
            "host_key".into(),
            "ssh-ed25519 DIFFERENT_SYNTHETIC_KEY".into(),
        );
        assert!(normalize_provider_fields(&StorageProvider::Sftp, &mut fields).is_err());
        fields.remove("host_key");
        for invalid in [
            "SHA256:synthetic",
            "MD5:synthetic",
            "ssh-ed25519",
            "ssh-ed25519 synthetic\nextra = value",
        ] {
            fields.insert("host_keys".into(), invalid.into());
            assert!(normalize_provider_fields(&StorageProvider::Sftp, &mut fields).is_err());
        }
    }

    #[test]
    fn sftp_requires_destination_and_valid_port_and_oauth_rejects_static_secrets() {
        let mut fields = sftp_fields();
        fields.insert("password".into(), "synthetic-password".into());
        for port in ["0", "65536", "invalid"] {
            fields.insert("port".into(), port.into());
            assert!(validate_required_provider_fields(&StorageProvider::Sftp, &fields).is_err());
        }
        fields.insert("port".into(), "2222".into());
        validate_required_provider_fields(&StorageProvider::Sftp, &fields).unwrap();
        fields.remove("host");
        assert!(validate_required_provider_fields(&StorageProvider::Sftp, &fields).is_err());
        for provider in [
            StorageProvider::GoogleDrive,
            StorageProvider::MicrosoftOneDrive,
            StorageProvider::Dropbox,
            StorageProvider::Box,
        ] {
            assert!(build_storage_credentials(&provider, &fields).is_err());
        }
    }
}
