//! Docker storage transport. Never invokes the KVM/systemd bootstrap.
use super::{
    agent_handoff, provider_profiles::shared_profile_manager,
    rclone_adapter::mint_ephemeral_session, shared_storage_manager::SharedStorageManager,
};
use crate::{
    errors::{AppError, AppResult},
    models::app_state::{BackupPerformanceMode, SharedStorageObjectEntry},
    services::{
        app_context::{ActiveAgentOperation, AppContext},
        remote_exec::RemoteExec,
    },
};
use serde_json::{json, Value};
use std::{path::PathBuf, process::Stdio, sync::atomic::Ordering, time::Duration};
use tokio::io::AsyncWriteExt;

struct Agent {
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
        let catalog = agent.call("ListCloudCatalog", params).await?;
        agent_handoff::parse_agent_catalog(&catalog)?;
        Ok(agent_handoff::catalog_to_entries(&catalog))
    } else {
        let apps = agent.call("ListDockerUploadApps", json!({})).await?;
        Ok(inventory_entries(&apps))
    }
}

pub(crate) async fn remote(context: &AppContext, rental: u64) -> AppResult<RemoteExec> {
    crate::services::runtime_backend::require_docker_test_build()?;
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
    async fn connect(context: &AppContext, remote: &RemoteExec, rental: u64) -> AppResult<Self> {
        crate::services::runtime_backend::require_docker_test_build()?;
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

    async fn call(&self, method: &str, params: Value) -> AppResult<Value> {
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
        let output = tokio::time::timeout(Duration::from_secs(90), async {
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
        .map_err(|_| AppError::Timeout("Docker storage request timed out".into()))??;
        if !output.status.success() {
            return Err(AppError::Command(format!(
                "Docker storage: {}",
                String::from_utf8_lossy(&output.stderr).trim()
            )));
        }
        let value: Value = serde_json::from_slice(&output.stdout)
            .map_err(|_| AppError::Serialization("Invalid Docker storage response".into()))?;
        if value["id"].as_str() != Some(&id) {
            return Err(AppError::State("Storage response identity changed".into()));
        }
        if let Some(error) = value["error"].as_str() {
            return Err(AppError::Provisioning(error.to_owned()));
        }
        value
            .get("result")
            .cloned()
            .ok_or_else(|| AppError::State("Storage response missing result".into()))
    }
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
        let active = SharedStorageManager::resolve_active_profile(context).await?;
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
    let active = SharedStorageManager::resolve_active_profile(context).await?;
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
    let active = SharedStorageManager::resolve_active_profile(context).await?;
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
    Ok(json!({"session": session, "master_key_hex": hex::encode(key)}))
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
    let _invalidate = super::browse::BrowseMutationGuard::new(context);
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
    let agent = Agent::connect(context, remote, rental).await?;
    verify_destination(context).await?;
    let epoch = context.storage_catalog_epoch.load(Ordering::SeqCst);
    for (app, bundle) in selections {
        let mut params = credentials(context).await?;
        params["app_id"] = json!(app);
        params["bundle_id"] = json!(bundle);
        params["mode"] = json!("complete_application");
        if context.storage_catalog_epoch.load(Ordering::SeqCst) != epoch {
            return Err(AppError::Cancelled);
        }
        let queued = agent.call("StartRestore", params).await?;
        let id = queued["operation_id"]
            .as_str()
            .ok_or_else(|| AppError::State("Docker restore returned no operation ID".into()))?
            .to_owned();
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
                    Some("COMPLETED") => return Ok(()),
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
        if !matches!(&outcome, Ok(Ok(()))) {
            let _ = agent
                .call("CancelOperation", json!({"operation_id": id}))
                .await;
        }
        context.clear_agent_operation(rental, &id).await;
        outcome.map_err(|_| AppError::Timeout("Docker restore timed out".into()))??;
    }
    Ok("Selected backup bundles synced to the Docker desktop".into())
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
