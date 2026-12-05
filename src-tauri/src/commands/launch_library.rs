use std::{
    collections::HashMap,
    panic::AssertUnwindSafe,
    sync::{atomic::Ordering, OnceLock},
};

use futures_util::FutureExt;
use serde_json::{json, Value};
use tauri::{AppHandle, Manager, State};
use tokio::sync::RwLock;
use uuid::Uuid;

use crate::{
    errors::{AppError, FrontendError},
    models::{
        app_state::PersistedAppState,
        launch_library::{
            LaunchCloudCatalogState, LaunchLibraryResponse, LaunchSoftwareJob, LaunchTargetState,
            SoftwareArtworkResult,
        },
    },
    moonlight::composition::MoonlightManager,
    services::{
        app_config::IgdbConfig,
        app_context::AppContext,
        instance_lifecycle::{InstanceActionGuard, InstanceLifecycleService},
        launch_library::{
            check_launch_target, docker_launch_library, launch_remote_software,
            load_launch_entries, load_launch_library, merge_catalog_items,
            prepare_docker_software_launch, LaunchLibraryEntry,
        },
        remote_exec::RemoteExec,
        shared_storage::{
            agent_runtime::call_agent_raw,
            local_catalog::{self, CatalogReadRequest},
            shared_storage_manager::SharedStorageManager,
        },
        software_artwork::SoftwareArtworkService,
    },
};

const FINISHED_LAUNCH_JOB_LIMIT: usize = 200;
static LAUNCH_SOFTWARE_JOBS: OnceLock<RwLock<HashMap<String, LaunchSoftwareJob>>> = OnceLock::new();

fn launch_jobs() -> &'static RwLock<HashMap<String, LaunchSoftwareJob>> {
    LAUNCH_SOFTWARE_JOBS.get_or_init(|| RwLock::new(HashMap::new()))
}

#[tauri::command]
pub async fn get_instance_launch_library(
    instance_id: u64,
    context: State<'_, AppContext>,
) -> Result<LaunchLibraryResponse, FrontendError> {
    // Keep this entry point source-compatible with MCP and older callers.
    read_instance_launch_library(
        instance_id,
        context.inner(),
        CatalogReadRequest::untracked(),
    )
    .await
}

#[tauri::command]
pub fn register_instance_launch_library_read(request_id: String) -> Result<(), FrontendError> {
    Ok(local_catalog::register_read(&request_id)?)
}

#[tauri::command]
pub fn cancel_instance_launch_library_read(request_id: String) -> Result<(), FrontendError> {
    Ok(local_catalog::cancel_read(&request_id)?)
}

#[tauri::command]
pub async fn get_instance_launch_library_for_request(
    instance_id: u64,
    request_id: String,
    context: State<'_, AppContext>,
) -> Result<LaunchLibraryResponse, FrontendError> {
    let request = CatalogReadRequest::claim(&request_id)?;
    read_instance_launch_library(instance_id, context.inner(), request).await
}

async fn read_instance_launch_library(
    instance_id: u64,
    context: &AppContext,
    request: CatalogReadRequest,
) -> Result<LaunchLibraryResponse, FrontendError> {
    request.check()?;
    let epoch = context.storage_catalog_epoch.load(Ordering::SeqCst);
    let check = || -> Result<(), FrontendError> {
        request.check()?;
        if context.quit_rental_cleanup.load(Ordering::SeqCst)
            || context.storage_catalog_epoch.load(Ordering::SeqCst) != epoch
        {
            return Err(AppError::Cancelled.into());
        }
        Ok(())
    };
    check()?;
    // The backend lookup is read-only, but its shared helper observes a cancel
    // flag. Bind that lookup to this read, not a previous provisioning stop.
    let mut routing_context = context.clone();
    routing_context.cancel_requested = request.cancellation_flag();
    let is_docker = tokio::select! {
        result = super::docker_play_instance(&routing_context, instance_id) => result?,
        _ = request.cancelled() => return Err(AppError::Cancelled.into()),
    };
    check()?;
    let response = if is_docker {
        Box::pin(docker_launch_library(context, instance_id, &request)).await?
    } else {
        crate::services::runtime_backend::require_streaming_backend(context, instance_id).await?;
        check()?;
        let target_user = context.config.audio_target_user.clone();
        let launch_pc_available = launch_pc_available(context, instance_id).await;
        check()?;
        let load = async {
            let remote = super::build_remote_exec_for_instance(context, instance_id).await?;
            load_launch_library(
                context,
                &remote,
                &target_user,
                instance_id,
                launch_pc_available,
            )
            .await
        };
        let result = tokio::select! {
            result = load => result,
            _ = request.cancelled() => return Err(AppError::Cancelled.into()),
        };
        check()?;
        match result {
            Ok(mut response) if response.cloud_catalog_state == LaunchCloudCatalogState::Failed => {
                let catalog =
                    local_catalog::read_launch_catalog(context, instance_id, &request).await?;
                if matches!(
                    catalog.cloud_catalog_state,
                    LaunchCloudCatalogState::Available | LaunchCloudCatalogState::Empty
                ) {
                    response.cloud_catalog_state = catalog.cloud_catalog_state;
                    response.items = merge_catalog_items(response.items, catalog.items);
                } else {
                    response.catalog_unavailable_reason = catalog.catalog_unavailable_reason;
                }
                response
            }
            Ok(response) => response,
            Err(error) => {
                tracing::warn!(instance_id, %error, "KVM launch library unavailable; reading the profile catalog locally");
                let mut response =
                    local_catalog::read_launch_catalog(context, instance_id, &request).await?;
                response.launch_pc_available = launch_pc_available;
                response.inventory_unavailable_reason =
                    Some("Software on this KVM rental could not be checked.".into());
                response
            }
        }
    };
    check()?;
    Ok(response)
}

#[tauri::command]
pub async fn launch_instance_software(
    app: AppHandle,
    instance_id: u64,
    app_id: String,
    allow_restore: Option<bool>,
    context: State<'_, AppContext>,
    moonlight: State<'_, MoonlightManager>,
) -> Result<LaunchSoftwareJob, FrontendError> {
    let app_id = app_id.trim().to_string();
    if app_id.is_empty() {
        return Err(AppError::InvalidInput("Choose an application to launch.".into()).into());
    }
    let epoch = context.storage_catalog_epoch.load(Ordering::SeqCst);
    let is_docker = super::docker_play_instance(context.inner(), instance_id).await?;
    if is_docker {
        crate::services::runtime_backend::require_docker_test_build()?;
    } else {
        crate::services::runtime_backend::require_streaming_backend(context.inner(), instance_id)
            .await?;
    }
    let action =
        InstanceLifecycleService::begin_action(context.inner(), instance_id, "library launch")
            .await?;
    let allow_restore = allow_restore.unwrap_or(true);
    let job = LaunchSoftwareJob {
        job_id: Uuid::new_v4().to_string(),
        instance_id,
        app_id,
        status: "queued".to_string(),
        restore_performed: false,
        stream_started: false,
        message: "Preparing software launch".to_string(),
        error: None,
        started_at: chrono::Utc::now().to_rfc3339(),
        finished_at: None,
    };
    publish_launch_job(&job).await;

    // MCP passes false and already runs inside its own bounded job. Return the
    // terminal result there so it retains its slot and can report launch errors.
    if !allow_restore {
        return Ok(execute_launch_job(
            &app,
            context.inner(),
            moonlight.inner(),
            false,
            action,
            job,
            epoch,
        )
        .await);
    }

    let queued = job.clone();
    let context = context.inner().clone();
    tauri::async_runtime::spawn(async move {
        let moonlight = app.state::<MoonlightManager>();
        execute_launch_job(&app, &context, moonlight.inner(), true, action, job, epoch).await;
    });
    Ok(queued)
}

#[tauri::command]
pub async fn get_launch_instance_software_job(
    job_id: String,
) -> Result<LaunchSoftwareJob, FrontendError> {
    launch_jobs()
        .read()
        .await
        .get(job_id.trim())
        .cloned()
        .ok_or_else(|| {
            AppError::NotFound(format!("Software launch job {} was not found", job_id)).into()
        })
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct IgdbCredentialsUpdate {
    pub twitch_client_id: String,
    pub twitch_client_secret: String,
}

#[tauri::command]
pub async fn get_software_artwork(
    name: String,
    artwork: State<'_, SoftwareArtworkService>,
) -> Result<SoftwareArtworkResult, FrontendError> {
    Ok(artwork.get(&name).await)
}

#[tauri::command]
pub async fn update_igdb_credentials(
    payload: IgdbCredentialsUpdate,
    context: State<'_, AppContext>,
    artwork: State<'_, SoftwareArtworkService>,
) -> Result<PersistedAppState, FrontendError> {
    let twitch_client_id = payload.twitch_client_id.trim().to_string();
    let twitch_client_secret = payload.twitch_client_secret.trim().to_string();
    if twitch_client_id.is_empty() != twitch_client_secret.is_empty() {
        return Err(AppError::InvalidInput(
            "Enter both Twitch Client ID and Twitch Client Secret, or leave both empty."
                .to_string(),
        )
        .into());
    }

    let next_state = context
        .update_state(|state| {
            state.credentials.twitch_client_id = twitch_client_id.clone();
            state.credentials.twitch_client_secret = twitch_client_secret.clone();
            state.last_error = None;
        })
        .await?;

    artwork
        .update_config(resolve_igdb_config(context.inner(), &next_state))
        .await;

    Ok(next_state)
}

async fn execute_launch_job(
    app: &AppHandle,
    context: &AppContext,
    moonlight: &MoonlightManager,
    allow_restore: bool,
    action: InstanceActionGuard,
    mut job: LaunchSoftwareJob,
    epoch: u64,
) -> LaunchSoftwareJob {
    let result = AssertUnwindSafe(Box::pin(run_launch(
        app,
        context,
        moonlight,
        allow_restore,
        &mut job,
        epoch,
    )))
    .catch_unwind()
    .await
    .unwrap_or_else(|_| {
        tracing::error!(job_id = %job.job_id, "Launch worker stopped unexpectedly");
        Err("The launch worker stopped unexpectedly. Check the instance before retrying.".into())
    });
    job.finished_at = Some(chrono::Utc::now().to_rfc3339());
    match result {
        Ok(()) => {
            job.status = "completed".into();
            job.message = "Software launch requested successfully".into();
        }
        Err(error) => {
            job.status = "failed".into();
            job.message = "Software could not be launched".into();
            job.error = Some(error);
        }
    }
    drop(action);
    publish_launch_job(&job).await;
    job
}

async fn run_launch(
    app: &AppHandle,
    context: &AppContext,
    moonlight: &MoonlightManager,
    allow_restore: bool,
    job: &mut LaunchSoftwareJob,
    epoch: u64,
) -> Result<(), String> {
    let scope_changed =
        "The account or Shared Storage profile changed; reopen the library and try again.";
    let check_scope = || {
        if context.storage_catalog_epoch.load(Ordering::SeqCst) != epoch
            || context.quit_rental_cleanup.load(Ordering::SeqCst)
        {
            Err(scope_changed.to_string())
        } else {
            Ok(())
        }
    };
    check_scope()?;
    let selected_profile = launch_profile(&context.load_state().await);
    let check_profile = || async {
        // Restoring can refresh the selected profile's OAuth token. That
        // invalidates catalog reads but doesn't change the selected repository.
        if context.quit_rental_cleanup.load(Ordering::SeqCst)
            || launch_profile(&context.load_state().await) != selected_profile
        {
            Err(scope_changed.to_string())
        } else {
            Ok(())
        }
    };
    let instance_id = job.instance_id;
    let app_id = job.app_id.clone();
    set_launch_phase(
        job,
        "checking_target",
        "Checking the application on this instance",
    )
    .await;
    if super::docker_play_instance(context, instance_id)
        .await
        .map_err(|error| error.to_string())?
    {
        let launch = prepare_docker_software_launch(context, instance_id, &app_id)
            .await
            .map_err(|error| error.to_string())?;
        let operations = launch
            .recent_operations(context, &app_id)
            .await
            .map_err(|error| {
                format!("Could not check pending restores for this application: {error}")
            })?;
        if let Some(operation_id) = check_recent_restores(operations)? {
            return Err(format!(
                "Restore {operation_id} was interrupted. Use Shared Storage recovery before launching this application."
            ));
        }
        check_scope()?;
        start_library_stream(app, context, moonlight, job).await?;
        check_scope()?;
        return launch.launch().await.map_err(|error| error.to_string());
    }
    let remote = super::build_remote_exec_for_instance(context, instance_id)
        .await
        .map_err(|error| error.to_string())?;
    let target_user = &context.config.audio_target_user;
    let (catalog, _, entries) = load_launch_entries(context, &remote, target_user, instance_id)
        .await
        .map_err(|error| error.to_string())?;
    let mut entry = find_entry(entries, &app_id, catalog)?;

    // If the desktop was restarted, a restore may still be finalizing on the
    // state-agent. A newly published executable alone isn't sufficient.
    let interrupted = interrupted_app_restore(&remote, &app_id).await?;
    check_launch_target(&remote, target_user, &mut entry).await;
    check_scope()?;
    let display_name = entry.item.display_name.clone();
    match entry.item.target_state {
        LaunchTargetState::Unknown => return Err(format!(
            "Could not verify {display_name} on this instance. No restore was started. Try again or use Launch PC to inspect it."
        )),
        LaunchTargetState::Verified => {
            if let Some(operation_id) = interrupted {
                return Err(format!(
                    "The restore for {display_name} was interrupted ({operation_id}). Use shared storage recovery before launching it."
                ));
            }
        }
        LaunchTargetState::Missing => {
            let bundle_id = entry.complete_bundle_for_restore().ok_or_else(|| {
                if catalog == LaunchCloudCatalogState::Failed {
                    format!("{display_name} is missing, but shared storage could not be checked. Try again before restoring.")
                } else {
                    format!("{display_name} is missing and has no complete application backup. Install it before launching.")
                }
            })?;
            if !allow_restore {
                return Err("This library entry needs a restore. Request storage_restore with human approval before launching it through MCP.".into());
            }

            set_launch_phase(job, "restoring_application", "Restoring the complete application").await;
            // Shared runtime admission belongs here, before the first game restore.
            crate::services::runtime_backend::require_streaming_backend(context, instance_id)
                .await
                .map_err(|error| error.to_string())?;
            check_scope()?;
            let restored = SharedStorageManager::start_agent_restore(
                context, &remote, instance_id, target_user, &app_id, bundle_id, "complete_application",
            )
            .await
            .map_err(|error| format!("Could not restore {display_name}: {error}"))?;
            require_completed_restore(&restored)?;
            job.restore_performed = true;
            check_profile().await?;

            if let Some(overlay_bundle_id) = entry.personal_state_overlay_bundle_id.as_deref() {
                set_launch_phase(job, "applying_personal_state", "Applying newer personal state").await;
                check_profile().await?;
                let overlay = SharedStorageManager::start_agent_restore(
                    context, &remote, instance_id, target_user, &app_id, overlay_bundle_id, "personal_state",
                )
                .await
                .map_err(|error| {
                    format!("Restored {display_name}, but could not apply its latest personal state: {error}")
                })?;
                require_completed_restore(&overlay)?;
            }

            set_launch_phase(job, "verifying_restore", "Verifying the restored application").await;
            let (_, _, refreshed) = load_launch_entries(context, &remote, target_user, instance_id)
                .await
                .map_err(|error| error.to_string())?;
            if let Some(refreshed_entry) = refreshed.into_iter().find(|entry| entry.item.app_id == app_id) {
                entry = refreshed_entry;
            }
            check_launch_target(&remote, target_user, &mut entry).await;
            match entry.item.target_state {
                LaunchTargetState::Verified => {}
                LaunchTargetState::Missing => return Err(format!(
                    "The restore finished, but the launch target for {display_name} is still missing. Use Launch PC or shared storage recovery to inspect it."
                )),
                LaunchTargetState::Unknown => return Err(format!(
                    "The restore finished, but {display_name} could not be verified. No further restore was started."
                )),
            }
        }
    }

    check_profile().await?;
    start_library_stream(app, context, moonlight, job).await?;
    check_profile().await?;
    launch_remote_software(&remote, target_user, &entry)
        .await
        .map_err(|error| error.to_string())
}

fn launch_profile(state: &PersistedAppState) -> Value {
    let profiles = state
        .shared_storage_profiles
        .iter()
        .filter(|profile| profile.active)
        .collect::<Vec<_>>();
    json!([state.credentials.vast_api_key, profiles])
}

async fn start_library_stream(
    app: &AppHandle,
    context: &AppContext,
    moonlight: &MoonlightManager,
    job: &mut LaunchSoftwareJob,
) -> Result<(), String> {
    set_launch_phase(job, "starting_stream", "Starting the PC stream").await;
    Box::pin(super::start_launch_pc_for_instance(
        app,
        job.instance_id,
        context,
        moonlight,
    ))
    .await
    .map_err(frontend_error_message)?;
    job.stream_started = true;
    set_launch_phase(
        job,
        "launching_application",
        "Requesting application launch",
    )
    .await;

    Ok(())
}

fn find_entry(
    entries: Vec<LaunchLibraryEntry>,
    app_id: &str,
    catalog: LaunchCloudCatalogState,
) -> Result<LaunchLibraryEntry, String> {
    entries
        .into_iter()
        .find(|entry| entry.item.app_id == app_id)
        .ok_or_else(|| match catalog {
            LaunchCloudCatalogState::Failed => format!(
                "Application {app_id} was not found on this instance, and shared storage could not be checked. Try again."
            ),
            _ => format!(
                "Application {app_id} was not found on this instance or in connected shared storage. Reopen the library and try again."
            ),
        })
}

#[derive(serde::Deserialize)]
struct RecentOperations {
    operations: Vec<RecentOperation>,
}

#[derive(serde::Deserialize)]
struct RecentOperation {
    operation_id: Uuid,
    kind: String,
    state: String,
    running: bool,
}

async fn interrupted_app_restore(
    remote: &RemoteExec,
    app_id: &str,
) -> Result<Option<Uuid>, String> {
    let status = call_agent_raw(
        remote,
        "ListRecentOperations",
        json!({"app_id": app_id, "limit": 100}),
    )
    .await
    .map_err(|error| format!("Could not check pending restores for this application: {error}"))?;
    check_recent_restores(status)
}

fn check_recent_restores(status: Value) -> Result<Option<Uuid>, String> {
    let recent: RecentOperations = serde_json::from_value(status)
        .map_err(|error| format!("Could not read pending restore status: {error}"))?;
    let mut restores = recent
        .operations
        .into_iter()
        .filter(|operation| operation.kind == "restore")
        .peekable();
    let interrupted = restores
        .peek()
        .filter(|operation| operation.state == "INTERRUPTED")
        .map(|operation| operation.operation_id);
    for operation in restores {
        if operation.running
            || !matches!(
                operation.state.as_str(),
                "COMPLETED" | "CANCELLED" | "FAILED" | "ROLLED_BACK" | "INTERRUPTED"
            )
        {
            return Err(format!(
                "Restore {} has not finished. Wait for it before launching the application.",
                operation.operation_id
            ));
        }
    }
    Ok(interrupted)
}

fn require_completed_restore(status: &Value) -> Result<(), String> {
    let state = status
        .get("state")
        .and_then(Value::as_str)
        .unwrap_or("unknown");
    if state == "COMPLETED" {
        return Ok(());
    }
    let operation_id = status
        .get("operation_id")
        .and_then(Value::as_str)
        .unwrap_or("(unknown ID)");
    Err(format!(
        "Restore {operation_id} did not finalize successfully ({state}). Use shared storage recovery before launching."
    ))
}

async fn set_launch_phase(job: &mut LaunchSoftwareJob, status: &str, message: &str) {
    job.status = status.into();
    job.message = message.into();
    publish_launch_job(job).await;
}

async fn publish_launch_job(job: &LaunchSoftwareJob) {
    let mut jobs = launch_jobs().write().await;
    jobs.insert(job.job_id.clone(), job.clone());
    if job.finished_at.is_some() && jobs.len() > FINISHED_LAUNCH_JOB_LIMIT {
        let finished = jobs.values().filter(|job| job.finished_at.is_some());
        if finished.clone().count() > FINISHED_LAUNCH_JOB_LIMIT {
            if let Some(oldest) = finished.min_by(|a, b| a.finished_at.cmp(&b.finished_at)) {
                let id = oldest.job_id.clone();
                jobs.remove(&id);
            }
        }
    }
}

async fn launch_pc_available(context: &AppContext, instance_id: u64) -> bool {
    let state = context.load_state().await;
    state
        .provisioned_servers
        .iter()
        .find(|server| server.instance_id == instance_id)
        .is_some_and(|server| {
            !server.ssh_host.trim().is_empty()
                && server.ssh_port != 0
                && super::resolve_embedded_moonlight_host_address(&state, instance_id).is_some()
        })
}

fn frontend_error_message(error: FrontendError) -> String {
    match error.details {
        Some(details) if !details.trim().is_empty() => format!("{}: {}", error.message, details),
        _ => error.message,
    }
}

fn resolve_igdb_config(context: &AppContext, state: &PersistedAppState) -> IgdbConfig {
    let twitch_client_id = if state.credentials.twitch_client_id.trim().is_empty() {
        context.config.igdb.twitch_client_id.clone()
    } else {
        Some(state.credentials.twitch_client_id.trim().to_string())
    };
    let twitch_client_secret = if state.credentials.twitch_client_secret.trim().is_empty() {
        context.config.igdb.twitch_client_secret.clone()
    } else {
        Some(state.credentials.twitch_client_secret.trim().to_string())
    };
    IgdbConfig {
        twitch_client_id,
        twitch_client_secret,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_restore_must_finalize_before_launch_can_continue() {
        let id = Uuid::new_v4();
        for state in ["READY_TO_LAUNCH", "APPLYING", "ROLLED_BACK", "CANCELLED"] {
            let status = json!({
                "operation_id": id,
                "state": state,
                "progress": {"detail_json": {"ready_to_launch_reached": true}},
            });
            let error = require_completed_restore(&status).unwrap_err();
            assert!(error.contains(&id.to_string()));
            assert!(error.contains(state));
        }
        assert!(require_completed_restore(&json!({})).is_err());
        assert!(
            require_completed_restore(&json!({"operation_id": id, "state": "COMPLETED"})).is_ok()
        );
    }

    #[test]
    fn restart_preserves_the_operation_identity_and_blocks_unfinished_restores() {
        let id = Uuid::new_v4();
        let operation = |state, running| {
            json!({
                "operation_id": id, "kind": "restore", "state": state, "running": running,
            })
        };
        let status = |operations| json!({"operations": operations});
        let pending = check_recent_restores(status(vec![operation("APPLYING", true)])).unwrap_err();
        assert!(pending.contains(&id.to_string()));
        assert_eq!(
            check_recent_restores(status(vec![operation("INTERRUPTED", false)])).unwrap(),
            Some(id)
        );
        assert_eq!(
            check_recent_restores(status(vec![
                operation("COMPLETED", false),
                operation("INTERRUPTED", false)
            ]))
            .unwrap(),
            None
        );
        assert!(check_recent_restores(json!({})).is_err());
    }
}
