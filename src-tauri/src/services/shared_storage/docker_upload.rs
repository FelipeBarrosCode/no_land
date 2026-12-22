//! Docker storage transport. Never invokes the KVM/systemd bootstrap.
use super::{
    agent_handoff,
    operation_monitor::{select_existing_operation, ExistingOperation, OperationMatch},
    provider_profiles::shared_profile_manager,
    rclone_adapter::mint_ephemeral_session,
    shared_storage_manager::SharedStorageManager,
};
use crate::{
    errors::{AppError, AppResult},
    models::app_state::{BackupPerformanceMode, SharedStorageObjectEntry},
    services::{
        app_context::{ActiveAgentOperation, AppContext},
        launch_library::DockerLegacyWorkspace,
        remote_exec::RemoteExec,
    },
};
use serde_json::{json, Value};
use std::{path::PathBuf, process::Stdio, sync::atomic::Ordering, time::Duration};
use tokio::io::AsyncWriteExt;

#[derive(Clone)]
pub(super) struct Agent {
    remote: RemoteExec,
    pin: PathBuf,
    rental: u64,
    identity: Option<String>,
}

pub(crate) async fn selected(context: &AppContext, rental: u64) -> bool {
    let state = context.load_state().await;
    selected_in_state(&state, rental)
}

pub(super) fn selected_in_state(
    state: &crate::models::app_state::PersistedAppState,
    rental: u64,
) -> bool {
    state
        .provisioned_servers
        .iter()
        .find(|server| server.instance_id == rental)
        .map(|server| server.execution_backend)
        .unwrap_or_else(|| {
            (state.instance.instance_id == Some(rental))
                .then_some(state.instance.execution_backend)
                .flatten()
        })
        == Some(crate::models::app_state::ExecutionBackend::Docker)
}

pub(super) async fn browse(
    context: &AppContext,
    remote: &RemoteExec,
    rental: u64,
    cloud_params: Option<Value>,
) -> AppResult<Vec<SharedStorageObjectEntry>> {
    let agent = Agent::connect(context, remote, rental).await?;
    if let Some(params) = cloud_params {
        let picker_only = params["picker_only"] == true;
        let catalog = agent.call("ListCloudCatalog", params).await?;
        agent_handoff::parse_agent_catalog(&catalog)?;
        Ok(agent_handoff::project_catalog(&catalog, picker_only))
    } else {
        let apps = agent.call("ListDockerUploadApps", json!({})).await?;
        Ok(inventory_entries(&apps))
    }
}

pub(crate) async fn remote(context: &AppContext, rental: u64) -> AppResult<RemoteExec> {
    let state = context.load_state().await;
    let key = &state.credentials.vast_api_key;
    if key.trim().is_empty() {
        return Err(AppError::Authentication);
    }
    let api = crate::services::vast_api::VastApiClient::new(
        context.http_client.clone(),
        context.config.vast_base_url.clone(),
        key.clone(),
    );
    let owned = api.list_instances().await?;
    let instance = owned
        .iter()
        .find(|row| row.id == rental)
        .ok_or_else(|| AppError::NotFound("Docker rental is not in the current account".into()))?;
    if instance.execution_backend() != Some(crate::models::app_state::ExecutionBackend::Docker)
        || context.load_state().await.credentials.vast_api_key != *key
    {
        return Err(AppError::Cancelled);
    }
    if instance.ssh_port == 0
        || instance.ssh_host.is_empty()
        || instance.ssh_host.starts_with('-')
        || !instance
            .ssh_host
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || b".-:".contains(&c))
    {
        return Err(AppError::InvalidInput(
            "Docker rental SSH endpoint is unavailable".into(),
        ));
    }
    Ok(RemoteExec {
        ssh_user: context.config.ssh_user.clone(),
        ssh_host: instance.ssh_host.clone(),
        ssh_port: instance.ssh_port,
        private_key_path: std::fs::canonicalize(&state.ssh.private_key_path)
            .map_err(|error| {
                AppError::InvalidInput(format!("Managed SSH key is unavailable: {error}"))
            })?
            .to_string_lossy()
            .into_owned(),
        ssh_password: String::new(),
    })
}

impl Agent {
    pub(super) async fn connect(
        context: &AppContext,
        remote: &RemoteExec,
        rental: u64,
    ) -> AppResult<Self> {
        if !crate::services::docker_play::is_docker(context, rental).await? {
            return Err(AppError::InvalidInput("Rental backend changed".into()));
        }
        let pin = context
            .state_store
            .path()
            .parent()
            .ok_or_else(|| AppError::State("App data unavailable".into()))?
            .join(format!("docker-preflight-{rental}.known-hosts"));
        if !std::fs::metadata(&pin).is_ok_and(|m| m.is_file() && m.len() > 0) {
            return Err(AppError::State(
                "Managed Docker SSH host pin is missing".into(),
            ));
        }
        let mut agent = Self {
            remote: remote.clone(),
            pin,
            rental,
            identity: None,
        };
        let health = agent.call("GetHealth", json!({})).await?;
        agent.identity = Some(
            health["instance_id"]
                .as_str()
                .ok_or_else(|| AppError::State("Storage agent identity missing".into()))?
                .to_owned(),
        );
        Ok(agent)
    }

    pub(super) async fn call(&self, method: &str, params: Value) -> AppResult<Value> {
        let params = super::analytics::bind(method, params);
        let quote = |s: &str| format!("'{}'", s.replace('\'', "'\"'\"'"));
        let script = include_str!("../../../../scripts/runtime/call-container-storage.py");
        let line = format!(
            "{}python3 -I -c {} {}",
            if self.remote.is_root() {
                ""
            } else {
                "sudo -n -- "
            },
            quote(script),
            self.rental
        );
        let mut command = self.remote.pinned_automation_command(&line, &self.pin)?;
        command
            .kill_on_drop(true)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let id = uuid::Uuid::new_v4().to_string();
        let input = serde_json::to_vec(&json!({
            "agentInstanceId": self.identity,
            "request": {"id": id, "method": method, "params": params},
        }))
        .map_err(|e| AppError::Serialization(e.to_string()))?;
        // The bridge verifies health before waiting for the full preview.
        let timeout = Duration::from_secs(if method == "PrepareDeletion" { 990 } else { 90 });
        let started = tokio::time::Instant::now();
        let output = tokio::time::timeout(timeout, async {
            let mut child = command
                .spawn()
                .map_err(|e| AppError::Command(e.to_string()))?;
            let mut stdin = child
                .stdin
                .take()
                .ok_or_else(|| AppError::Command("Missing storage stdin".into()))?;
            stdin
                .write_all(&input)
                .await
                .map_err(|e| AppError::Command(e.to_string()))?;
            drop(stdin);
            child
                .wait_with_output()
                .await
                .map_err(|e| AppError::Command(e.to_string()))
        })
        .await
        .map_err(|_| {
            tracing::error!(
                instance_id = self.rental,
                method,
                timeout_seconds = timeout.as_secs(),
                "Docker storage SSH request timed out"
            );
            AppError::Timeout("Docker storage request timed out".into())
        })??;
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            tracing::error!(
                instance_id = self.rental,
                method,
                exit_code = ?output.status.code(),
                elapsed_ms = started.elapsed().as_millis() as u64,
                stdout_bytes = output.stdout.len(),
                stderr = %stderr.trim(),
                "Docker storage SSH command failed"
            );
            return Err(AppError::Command(format!(
                "Docker storage: {}",
                stderr.trim()
            )));
        }
        let value: Value = serde_json::from_slice(&output.stdout)
            .map_err(|_| AppError::Serialization("Invalid Docker storage response".into()))?;
        if value["id"].as_str() != Some(&id) {
            return Err(AppError::State("Storage response identity changed".into()));
        }
        if let Some(error) = value["error"].as_str() {
            tracing::error!(
                instance_id = self.rental,
                method,
                elapsed_ms = started.elapsed().as_millis() as u64,
                error,
                "Docker storage agent returned an error"
            );
            return Err(AppError::Provisioning(error.to_owned()));
        }
        value
            .get("result")
            .cloned()
            .ok_or_else(|| AppError::State("Storage response missing result".into()))
    }
}

pub(crate) async fn recovery_liveness(
    context: &AppContext,
    remote: &RemoteExec,
    rental: u64,
) -> AppResult<(Value, bool)> {
    let agent = Agent::connect(context, remote, rental).await?;
    let health = agent.call("GetHealth", json!({})).await?;
    let admission = agent
        .call("GetRepositoryAdmissionStatus", json!({}))
        .await?;
    let unlocked = admission
        .get("unlocked")
        .and_then(Value::as_bool)
        .ok_or_else(|| AppError::State("Invalid repository admission probe response.".into()))?;
    Ok((health, unlocked))
}

pub(crate) async fn list(
    context: &AppContext,
    remote: &RemoteExec,
    rental: u64,
) -> AppResult<Vec<SharedStorageObjectEntry>> {
    let agent = Agent::connect(context, remote, rental).await?;
    let apps = agent.call("ListDockerUploadApps", json!({})).await?;
    Ok(inventory_entries(&apps))
}

pub(crate) async fn launch_app_records(
    context: &AppContext,
    remote: &RemoteExec,
    rental: u64,
) -> AppResult<Vec<agent_handoff::AgentAppRecord>> {
    let agent = Agent::connect(context, remote, rental).await?;
    agent_handoff::parse_agent_apps(&agent.call("ListApps", json!({})).await?)
}

pub(crate) async fn launch_catalog_records(
    context: &AppContext,
    remote: &RemoteExec,
    rental: u64,
) -> AppResult<Option<Vec<agent_handoff::AgentCatalogAppRecord>>> {
    let (epoch, params) = {
        let state = context.state.read().await;
        let mut profiles = state
            .shared_storage_profiles
            .iter()
            .filter(|profile| profile.active);
        let Some(profile) = profiles.next() else {
            return Ok(None);
        };
        if profiles.next().is_some() {
            return Err(AppError::InvalidInput(
                "Select one active Shared Storage profile.".into(),
            ));
        }
        let active = SharedStorageManager::profile_from_state(&state, Some(&profile.id))?;
        let mut key = super::provider_profiles::repository_key_from_state(&state, &profile.id)?;
        let encoded = hex::encode(key);
        key.fill(0);
        (
            context.storage_catalog_epoch.load(Ordering::SeqCst),
            agent_handoff::catalog_browse_params(&active, &encoded)?,
        )
    };
    let agent = Agent::connect(context, remote, rental).await?;
    if context.storage_catalog_epoch.load(Ordering::SeqCst) != epoch {
        return Err(AppError::Cancelled);
    }
    let catalog = agent.call("ListCloudCatalog", params).await?;
    if context.storage_catalog_epoch.load(Ordering::SeqCst) != epoch {
        return Err(AppError::Cancelled);
    }
    Ok(Some(agent_handoff::parse_agent_catalog(&catalog)?))
}

pub(crate) async fn refresh_launch_inventory(
    context: &AppContext,
    remote: &RemoteExec,
    rental: u64,
) -> AppResult<()> {
    Agent::connect(context, remote, rental)
        .await?
        .call("RefreshIndex", json!({}))
        .await?;
    Ok(())
}

pub(crate) async fn launch_app_recent_operations(
    context: &AppContext,
    remote: &RemoteExec,
    rental: u64,
    app_id: &str,
) -> AppResult<Value> {
    Agent::connect(context, remote, rental)
        .await?
        .call(
            "ListRecentOperations",
            json!({"app_id": app_id, "limit": 100}),
        )
        .await
}

fn inventory_entries(apps: &Value) -> Vec<SharedStorageObjectEntry> {
    apps.as_array()
        .into_iter()
        .flatten()
        .filter_map(|app| {
            let id = app["app_id"].as_str()?;
            Some(SharedStorageObjectEntry {
                path: format!("/apps/{id}"),
                name: app["display_name"].as_str().unwrap_or(id).to_owned(),
                parent_path: "/".into(),
                is_dir: false,
                upload_unavailable_reason: if app["upload_ready"].as_bool() == Some(true) {
                    None
                } else {
                    Some(
                        app["upload_unavailable_reason"]
                            .as_str()
                            .unwrap_or("Application paths need mapping before upload")
                            .trim_start_matches("invalid argument: ")
                            .to_owned(),
                    )
                },
            })
        })
        .collect()
}

fn selection(paths: &[String]) -> AppResult<Vec<String>> {
    let mut ids = Vec::new();
    for path in paths {
        let id = path
            .strip_prefix("/apps/")
            .unwrap_or("")
            .trim_end_matches('/');
        if id.is_empty() || id == "*" || id == "Applications" || id.contains('/') {
            return Err(AppError::InvalidInput(
                "Select specific applications to upload from Docker".into(),
            ));
        }
        if !ids.iter().any(|known| known == id) {
            ids.push(id.to_owned());
        }
    }
    if ids.is_empty() {
        return Err(AppError::InvalidInput(
            "Select an application to upload".into(),
        ));
    }
    Ok(ids)
}

pub(crate) async fn upload(
    context: &AppContext,
    remote: &RemoteExec,
    rental: u64,
    paths: &[String],
    _performance: BackupPerformanceMode,
) -> AppResult<String> {
    let _invalidate = super::browse::BrowseMutationGuard::new(context);
    let ids = selection(paths)?;
    let agent = Agent::connect(context, remote, rental).await?;
    verify_destination(context).await?;
    let epoch = context.storage_catalog_epoch.load(Ordering::SeqCst);
    for id in &ids {
        agent
            .call(
                "GetUploadPreparation",
                json!({"app_id": id, "mode": "complete_application"}),
            )
            .await?;
    }
    for app_id in ids {
        if context.storage_catalog_epoch.load(Ordering::SeqCst) != epoch {
            return Err(AppError::Cancelled);
        }
        let active = SharedStorageManager::resolve_for_transfer(context, None, true).await?;
        active.require_destination_ready()?;
        let session = mint_ephemeral_session(
            &active.profile.provider,
            &active.credentials,
            &active.provider_fields,
            active.profile.bucket.as_deref(),
            active.profile.prefix.as_deref(),
            &active.remote_name,
            &uuid::Uuid::new_v4().to_string(),
        )?;
        let key = shared_profile_manager()
            .retrieve_repository_key(context, &active.profile)
            .await?;
        super::faststore::renew_docker_while_running(&agent, &active, &session).await?;
        if context.storage_catalog_epoch.load(Ordering::SeqCst) != epoch {
            return Err(AppError::Cancelled);
        }
        let queued = agent.call("StartBackup", json!({
            "app_id": app_id, "mode": "complete_application", "performance_mode": BackupPerformanceMode::Fast,
            "session": session, "master_key_hex": hex::encode(key),
        })).await?;
        let id = queued["operation_id"]
            .as_str()
            .ok_or_else(|| AppError::State("Docker upload returned no operation ID".into()))?
            .to_owned();
        context
            .retain_agent_operation(ActiveAgentOperation {
                instance_id: rental,
                operation_id: id.clone(),
                kind: "backup".into(),
            })
            .await;
        let outcome = tokio::time::timeout(Duration::from_secs(2 * 60 * 60), async {
            loop {
                if context.storage_catalog_epoch.load(Ordering::SeqCst) != epoch {
                    let _ = agent
                        .call("CancelOperation", json!({"operation_id": id}))
                        .await;
                    return Err(AppError::Cancelled);
                }
                let status = agent
                    .call("GetOperationStatus", json!({"operation_id": id}))
                    .await?;
                agent_handoff::emit_operation_progress(context, rental, "backup", &id, &status);
                match status["state"].as_str() {
                    Some("COMPLETED") => return Ok(()),
                    Some("FAILED" | "INTERRUPTED") => {
                        return Err(AppError::Provisioning(
                            status["last_error"]
                                .as_str()
                                .unwrap_or("Docker upload failed")
                                .to_owned(),
                        ))
                    }
                    Some("CANCELLED") => return Err(AppError::Cancelled),
                    _ => tokio::time::sleep(Duration::from_secs(1)).await,
                }
            }
        })
        .await;
        if !matches!(&outcome, Ok(Ok(()))) {
            let _ = agent
                .call("CancelOperation", json!({"operation_id": id}))
                .await;
        }
        context.clear_agent_operation(rental, &id).await;
        outcome.map_err(|_| AppError::Timeout("Docker upload timed out".into()))??;
    }
    Ok("Selected applications synchronized and uploaded".into())
}

async fn verify_destination(context: &AppContext) -> AppResult<()> {
    verify_profile_destination(context, None).await
}

pub(super) async fn deletion_credentials(context: &AppContext, agent: &Agent) -> AppResult<Value> {
    let active = SharedStorageManager::resolve_active_profile(context).await?;
    if !matches!(
        active.profile.provider,
        crate::models::application_bundle::StorageProvider::GoogleDrive
            | crate::models::application_bundle::StorageProvider::FastStore
    ) {
        return Err(AppError::InvalidInput(
            "Docker cloud deletion requires an active Google Drive or FastStore profile.".into(),
        ));
    }
    let epoch = context.storage_catalog_epoch.load(Ordering::SeqCst);
    verify_profile_destination(context, Some(&active.profile.id)).await?;
    let params = profile_credentials(context, Some(&active.profile.id), Some(agent), true).await?;
    if context.storage_catalog_epoch.load(Ordering::SeqCst) != epoch {
        return Err(AppError::Cancelled);
    }
    Ok(params)
}

async fn verify_profile_destination(
    context: &AppContext,
    profile_id: Option<&str>,
) -> AppResult<()> {
    let active = SharedStorageManager::resolve_profile(context, profile_id).await?;
    if active.profile.provider == crate::models::application_bundle::StorageProvider::GoogleDrive {
        let result =
            super::drive_destination::verify(context, Some(&active.profile.id), false).await?;
        if !result.repository_accessible {
            return Err(AppError::InvalidInput(
                result
                    .error
                    .unwrap_or_else(|| "Storage folders are missing".into()),
            ));
        }
    } else {
        active.require_destination_ready()?;
    }
    Ok(())
}

async fn credentials(context: &AppContext) -> AppResult<Value> {
    profile_credentials(context, None, None, false).await
}

async fn profile_credentials(
    context: &AppContext,
    profile_id: Option<&str>,
    agent: Option<&Agent>,
    write: bool,
) -> AppResult<Value> {
    let active = if agent.is_some() {
        SharedStorageManager::resolve_for_transfer(context, profile_id, write).await?
    } else {
        SharedStorageManager::resolve_profile(context, profile_id).await?
    };
    let session = mint_ephemeral_session(
        &active.profile.provider,
        &active.credentials,
        &active.provider_fields,
        active.profile.bucket.as_deref(),
        active.profile.prefix.as_deref(),
        &active.remote_name,
        &uuid::Uuid::new_v4().to_string(),
    )?;
    if let Some(agent) = agent {
        super::faststore::renew_docker_while_running(agent, &active, &session).await?;
    }
    let key = shared_profile_manager()
        .retrieve_repository_key(context, &active.profile)
        .await?;
    let mut params = json!({
        "session": session,
        "master_key_hex": hex::encode(key),
    });
    if profile_id.is_some() {
        params["client_storage_identity"] = agent_handoff::operation_storage_identity(&session);
    }
    Ok(params)
}

pub(crate) async fn catalog(
    context: &AppContext,
    remote: &RemoteExec,
    rental: u64,
) -> AppResult<Vec<SharedStorageObjectEntry>> {
    let agent = Agent::connect(context, remote, rental).await?;
    verify_destination(context).await?;
    let epoch = context.storage_catalog_epoch.load(Ordering::SeqCst);
    let value = agent
        .call("ListCloudCatalog", credentials(context).await?)
        .await?;
    if context.storage_catalog_epoch.load(Ordering::SeqCst) != epoch {
        return Err(AppError::Cancelled);
    }
    Ok(agent_handoff::catalog_to_entries(&value))
}

pub(crate) async fn restore(
    context: &AppContext,
    remote: &RemoteExec,
    rental: u64,
    paths: &[String],
) -> AppResult<String> {
    if paths.is_empty() {
        return Err(AppError::InvalidInput(
            "Select a backup bundle to sync.".into(),
        ));
    }
    let mut selections = paths
        .iter()
        .map(|p| super::shared_storage_manager::parse_catalog_selection(p))
        .collect::<AppResult<Vec<_>>>()?;
    selections.sort();
    selections.dedup();
    restore_bundles(context, remote, rental, selections, None).await
}

pub(crate) async fn restore_bundles(
    context: &AppContext,
    remote: &RemoteExec,
    rental: u64,
    selections: Vec<(String, String)>,
    profile_id: Option<&str>,
) -> AppResult<String> {
    let _invalidate = super::browse::BrowseMutationGuard::new(context);
    let agent = Agent::connect(context, remote, rental).await?;
    verify_profile_destination(context, profile_id).await?;
    let epoch = {
        let state = context.state.read().await;
        if let Some(profile_id) = profile_id {
            let mut active = state
                .shared_storage_profiles
                .iter()
                .filter(|profile| profile.active);
            if !active
                .next()
                .is_some_and(|profile| profile.id == profile_id)
                || active.next().is_some()
            {
                return Err(AppError::Cancelled);
            }
        }
        context.storage_catalog_epoch.load(Ordering::SeqCst)
    };
    let mut registration_errors = Vec::new();
    for (app, bundle) in selections {
        let mut params = profile_credentials(context, profile_id, Some(&agent), false).await?;
        params["app_id"] = json!(app);
        params["bundle_id"] = json!(bundle);
        params["mode"] = json!("complete_application");
        if context.storage_catalog_epoch.load(Ordering::SeqCst) != epoch {
            return Err(AppError::Cancelled);
        }
        let id = if profile_id.is_some() {
            start_or_resume_library_restore(&agent, &app, &bundle, params).await?
        } else {
            let queued = agent.call("StartRestore", params).await?;
            queued["operation_id"]
                .as_str()
                .ok_or_else(|| AppError::State("Docker restore returned no operation ID".into()))?
                .to_owned()
        };
        context
            .retain_agent_operation(ActiveAgentOperation {
                instance_id: rental,
                operation_id: id.clone(),
                kind: "restore".into(),
            })
            .await;
        let outcome = tokio::time::timeout(Duration::from_secs(2 * 60 * 60), async {
            loop {
                if context.storage_catalog_epoch.load(Ordering::SeqCst) != epoch {
                    return Err(AppError::Cancelled);
                }
                let status = agent
                    .call("GetOperationStatus", json!({"operation_id": id}))
                    .await?;
                agent_handoff::emit_operation_progress(context, rental, "restore", &id, &status);
                match status["state"].as_str() {
                    Some("COMPLETED") => return Ok(status),
                    Some("FAILED" | "INTERRUPTED" | "ROLLED_BACK") => {
                        return Err(AppError::Provisioning(
                            status["last_error"]
                                .as_str()
                                .unwrap_or("Docker restore failed")
                                .to_owned(),
                        ))
                    }
                    Some("CANCELLED") => return Err(AppError::Cancelled),
                    _ => tokio::time::sleep(Duration::from_secs(1)).await,
                }
            }
        })
        .await;
        if !matches!(&outcome, Ok(Ok(_))) {
            let _ = agent
                .call("CancelOperation", json!({"operation_id": id}))
                .await;
        }
        context.clear_agent_operation(rental, &id).await;
        let status =
            outcome.map_err(|_| AppError::Timeout("Docker restore timed out".into()))??;
        // Restore and Play already handles registration, including old completed
        // restores. Download Games needs the same import without launching.
        if profile_id.is_none() {
            let registration = register_downloaded_workspace(
                context, remote, rental, &app, &bundle, &status, epoch,
            )
            .await;
            match registration {
                Ok(()) => {}
                Err(AppError::Cancelled) => return Err(AppError::Cancelled),
                Err(error) => registration_errors.push(format!("{app}: {error}")),
            }
        }
    }
    if !registration_errors.is_empty() {
        return Err(AppError::Provisioning(format!(
            "Files were restored, but No Land Runtime could not register: {}",
            registration_errors.join("; ")
        )));
    }
    Ok("Selected backup bundles synced to the Docker desktop".into())
}

async fn register_downloaded_workspace(
    context: &AppContext,
    remote: &RemoteExec,
    rental: u64,
    app: &str,
    bundle: &str,
    status: &Value,
    epoch: u64,
) -> AppResult<()> {
    let details = &status["progress"]["detail_json"];
    let workspace = match details.get("runtime_import") {
        Some(Value::Null) => None,
        Some(import) => {
            if details["bundle_id"].as_str() != Some(bundle)
                || status["app_id"].as_str() != Some(app)
            {
                return Err(AppError::State(
                    "Runtime import belongs to a different restore".into(),
                ));
            }
            let workspace = import["display_name"].as_str().and_then(|name| {
                DockerLegacyWorkspace::from_backup(app, name, import["source_executable"].as_str()?)
            });
            Some(
                workspace
                    .ok_or_else(|| AppError::State("Invalid runtime import metadata".into()))?,
            )
        }
        // Older agents don't include the manifest's import information. Their
        // catalog only exposes the latest app identity; never guess for an older bundle.
        None => launch_catalog_records(context, remote, rental)
            .await
            .unwrap_or_default()
            .and_then(|records| {
                records.into_iter().find(|record| {
                    record.app_id == app
                        && record.latest_complete_bundle_id.as_deref() == Some(bundle)
                })
            })
            .and_then(|record| DockerLegacyWorkspace::from_catalog(&record)),
    };
    if context.storage_catalog_epoch.load(Ordering::SeqCst) != epoch {
        return Err(AppError::Cancelled);
    }
    if let Some(workspace) = workspace {
        if !workspace.register(context, remote, rental).await? {
            return Err(AppError::State(
                "Restored runtime workspace was not found".into(),
            ));
        }
    }
    Ok(())
}

async fn start_or_resume_library_restore(
    agent: &Agent,
    app_id: &str,
    bundle_id: &str,
    mut params: Value,
) -> AppResult<String> {
    let recent = agent
        .call(
            "ListRecentOperations",
            json!({
                "app_id": app_id, "limit": 100, "projection": "matching",
            }),
        )
        .await?;
    let operations = recent["operations"]
        .as_array()
        .ok_or_else(|| AppError::State("Docker restore history is unavailable".into()))?;
    let request = OperationMatch {
        kind: "restore",
        app_id,
        bundle_id: Some(bundle_id),
        mode: "complete_application",
        storage_identity: &params["client_storage_identity"],
        regenerable_caches: "include",
    };
    match select_existing_operation(operations, &request, None) {
        Some(ExistingOperation::Running(id) | ExistingOperation::Tracked(id)) => Ok(id),
        Some(ExistingOperation::Interrupted(id)) => {
            agent
                .call(
                    "RetryOperation",
                    json!({
                        "operation_id": id,
                        "session": params["session"],
                        "master_key_hex": params["master_key_hex"],
                    }),
                )
                .await?;
            Ok(id)
        }
        Some(ExistingOperation::UnboundRunning(id)) => Err(AppError::State(format!(
            "Restore {id} is already running. Wait for it or recover it from Shared Storage."
        ))),
        None => {
            // An active restore for a different backup/profile must not be
            // replaced just because it didn't match the selected restore.
            if operations.iter().any(|operation| {
                operation["kind"].as_str() == Some("restore")
                    && operation["running"].as_bool() == Some(true)
            }) {
                return Err(AppError::State(
                    "Another restore is running for this application.".into(),
                ));
            }
            let id = uuid::Uuid::new_v4().to_string();
            params["client_operation_id"] = json!(id);
            let queued = agent.call("StartRestore", params).await?;
            if queued["operation_id"].as_str() != Some(id.as_str()) {
                return Err(AppError::State(
                    "Docker restore returned a different operation ID.".into(),
                ));
            }
            Ok(id)
        }
    }
}

pub(crate) async fn cancel(
    context: &AppContext,
    remote: &RemoteExec,
    rental: u64,
    id: &str,
) -> AppResult<String> {
    Agent::connect(context, remote, rental)
        .await?
        .call("CancelOperation", json!({"operation_id": id}))
        .await?;
    Ok("Cancellation requested".into())
}

pub(crate) async fn operation_status(
    context: &AppContext,
    remote: &RemoteExec,
    rental: u64,
    operation: &str,
) -> AppResult<Value> {
    Agent::connect(context, remote, rental)
        .await?
        .call(
            "GetOperationStatus",
            json!({"operation_id": operation, "projection": "progress"}),
        )
        .await
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn docker_inventory_keeps_unmapped_and_runtime_apps_without_wildcard() {
        let rows = inventory_entries(&json!([
            {"app_id":"desktop:game","display_name":"Game","upload_ready":true},
            {"app_id":"desktop:firefox","display_name":"Firefox","upload_ready":false,
             "upload_unavailable_reason":"Paths need mapping"},
            {"app_id":"noland:runtime:123","display_name":"Registered Game","upload_ready":false,
             "upload_unavailable_reason":"Runtime portability required"},
        ]));
        assert_eq!(rows.len(), 3);
        assert!(rows[0].upload_unavailable_reason.is_none());
        assert_eq!(
            rows[1].upload_unavailable_reason.as_deref(),
            Some("Paths need mapping")
        );
        assert!(rows
            .iter()
            .any(|row| row.path == "/apps/noland:runtime:123"));
        assert!(rows.iter().all(|row| row.path != "/apps/*"));
    }
    #[test]
    fn docker_upload_requires_exact_app_selection() {
        for paths in [
            vec![],
            vec!["/apps/".into()],
            vec!["/apps/*".into()],
            vec!["/apps/Applications".into()],
            vec!["/catalog/game".into()],
        ] {
            assert!(selection(&paths).is_err());
        }
        assert_eq!(
            selection(&["/apps/desktop:game".into(), "/apps/desktop:game/".into()]).unwrap(),
            vec!["desktop:game"]
        );
    }
}
