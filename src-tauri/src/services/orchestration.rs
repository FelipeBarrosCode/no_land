use std::{
    fs,
    future::Future,
    path::{Path, PathBuf},
    sync::atomic::Ordering,
    time::Duration,
};

use chrono::Utc;
use tauri::AppHandle;
use tokio::time::sleep;
use tracing::{error, info, warn};

use crate::{
    errors::{AppError, AppResult},
    models::{
        app_state::{
            AutoShutdownSettings, ConnectionProvider, EdidMode, MoonlightPreferences,
            NetworkEndpoint, OrchestrationState, PathAvailability, ProvisionedServerState,
            ProvisionedServerSteps,
        },
        events::ProvisioningEvent,
    },
};

use super::{
    app_context::{AppContext, OrchestrationStartRequest},
    audio_latency::AudioLatencyService,
    health_check::run_system_health_report,
    instance_manager::InstanceManager,
    lifecycle_agent::LifecycleAgentProvisioner,
    moonlight::detect_client_display_for_provisioning,
    network_agent::NetworkAgentProvisioner,
    nvidia_headless::NvidiaHeadlessService,
    package_manager::prepare_provisioning_packages,
    post_wireguard_setup::initialize_post_wireguard_flow,
    provisioning::{boxed_stage, join_lanes, measure},
    remote_exec::RemoteExec,
    shared_storage::agent_runtime::ensure_state_agent,
    ssh_keys::SshKeyService,
    sunshine::SunshineService,
    vast_api::VastApiClient,
    wireguard::{WireGuardProvisionMode, WireGuardProvisionResult, WireGuardService},
};

use super::mic_receiver::MicReceiverProvisioner;

#[derive(Debug, Clone)]
pub struct OrchestrationService;

fn microphone_receiver_provisioning_enabled() -> bool {
    true
}

async fn provision_microphone_receiver(
    remote: &RemoteExec,
    target_user: &str,
) -> AppResult<String> {
    MicReceiverProvisioner::install(remote, target_user).await
}

async fn provision_desktop_runtime(
    app: &AppHandle,
    context: &AppContext,
    remote: &RemoteExec,
    target_user: &str,
) {
    emit_transition(
        app, context, OrchestrationState::ConfiguringRemote,
        "Installing No Land Runtime on the cloud desktop",
        Some("Downloading and preparing the Ubuntu app runtime. Its desktop icon will open a drag-and-drop launcher; no separate activation or signed runtime release is required.".into()),
        false,
    ).await;
    match measure(
        "desktop_runtime",
        super::runtime_manager::enable(remote, target_user),
    )
    .await
    {
        Ok(()) => {
            emit_transition(app, context, OrchestrationState::ConfiguringRemote,
                "No Land Runtime desktop launcher ready",
                Some("Open No Land Runtime on the cloud PC desktop and drop a trusted Linux executable or AppImage.".into()), false).await;
        }
        Err(error) => {
            // Runtime/namespace support must not take down a working streamed PC.
            // Every resume retries this idempotent step; never claim it installed.
            warn!(%error, "Cloud runtime unavailable; preserving normal desktop provisioning");
            emit_transition(
                app,
                context,
                OrchestrationState::ConfiguringRemote,
                "No Land Runtime setup failed; normal desktop remains available",
                Some(format!(
                    "Resume Provisioning to retry runtime installation: {error}"
                )),
                false,
            )
            .await;
        }
    }
}

async fn provision_lifecycle_agent(
    context: &AppContext,
    remote: &RemoteExec,
    instance_id: u64,
    target_user: &str,
) -> AppResult<()> {
    LifecycleAgentProvisioner::ensure_installed(remote, target_user).await?;
    // Automatic backup/shutdown must never activate implicitly on a newly
    // provisioned instance. Install the lifecycle configuration in a disabled
    // state; the user enables it explicitly from the automatic-backup settings.
    let settings = AutoShutdownSettings {
        enabled: false,
        ..AutoShutdownSettings::default()
    };
    LifecycleAgentProvisioner::configure_for_instance_settings(
        context,
        remote,
        instance_id,
        &settings,
    )
    .await
}

async fn persist_direct_network_metadata(
    context: &AppContext,
    instance_id: u64,
    endpoint_host: &str,
    endpoint_port: u16,
    probe_host: &str,
    probe_port: u16,
) -> AppResult<()> {
    let updated_at = Utc::now().to_rfc3339();
    let credential_ref = context.load_state().await.cloudflare_turn.credential_ref;
    context
        .update_state(|state| {
            let turn_enabled = state.cloudflare_turn.enabled;
            if let Some(server) = state
                .provisioned_servers
                .iter_mut()
                .find(|server| server.instance_id == instance_id)
            {
                server.network.client_revision = server.network.client_revision.saturating_add(1);
                server.network.updated_at = Some(updated_at.clone());
                server.network.direct.endpoint = Some(NetworkEndpoint {
                    host: endpoint_host.to_string(),
                    port: endpoint_port,
                });
                server.network.direct.probe_endpoint = (probe_port != 0).then(|| NetworkEndpoint {
                    host: probe_host.to_string(),
                    port: probe_port,
                });
                server.network.direct.effective_mtu = Some(context.config.wireguard.tunnel_mtu);
                server.network.direct.availability = PathAvailability::Preparing;
                server.network.cloudflare_turn.enabled = turn_enabled;
                server.network.cloudflare_turn.credential_ref =
                    turn_enabled.then(|| credential_ref.clone());
            }
        })
        .await?;
    Ok(())
}

fn build_display_profile(
    preferences: &MoonlightPreferences,
    edid_base64: &str,
) -> AppResult<crate::services::sunshine::DisplayProfile> {
    let (width, height, refresh_millihz) =
        crate::services::sunshine::decode_headless_edid_preferred_mode(edid_base64)?;
    Ok(crate::services::sunshine::DisplayProfile::from_edid_timing(
        width,
        height,
        refresh_millihz,
        preferences.fps,
    ))
}

fn resolve_edid_profile(
    moonlight_preferences: &MoonlightPreferences,
    edid_mode: EdidMode,
    edid_refresh_rate_hz: u32,
) -> crate::services::sunshine::ResolvedEdidProfile {
    match edid_mode {
        EdidMode::Manual => crate::services::sunshine::ResolvedEdidProfile {
            width: moonlight_preferences.width,
            height: moonlight_preferences.height,
            refresh_hz: edid_refresh_rate_hz,
            source_label: "Manual".to_string(),
        },
        EdidMode::MacHardware => {
            if let Some((width, height, refresh_hz)) =
                crate::services::moonlight::detect_hardware_display_for_provisioning()
            {
                crate::services::sunshine::ResolvedEdidProfile {
                    width,
                    height,
                    refresh_hz,
                    source_label: "Mac Hardware".to_string(),
                }
            } else {
                crate::services::sunshine::ResolvedEdidProfile {
                    width: 1920,
                    height: 1080,
                    refresh_hz: 60,
                    source_label: "Fallback 1920x1080@60".to_string(),
                }
            }
        }
        EdidMode::AutoDetect => {
            if let Some((width, height, refresh_hz)) = detect_client_display_for_provisioning() {
                crate::services::sunshine::ResolvedEdidProfile {
                    width,
                    height,
                    refresh_hz,
                    source_label: "Auto-Detected".to_string(),
                }
            } else {
                crate::services::sunshine::ResolvedEdidProfile {
                    width: 1920,
                    height: 1080,
                    refresh_hz: 60,
                    source_label: "Fallback 1920x1080@60".to_string(),
                }
            }
        }
    }
}

fn parse_wireguard_endpoint_from_config(config_path: &Path) -> Option<(String, u16)> {
    let content = fs::read_to_string(config_path).ok()?;
    let endpoint_line = content
        .lines()
        .map(str::trim)
        .find(|line| line.to_ascii_lowercase().starts_with("endpoint ="))?;
    let endpoint = endpoint_line.split_once('=')?.1.trim();

    if let Some(rest) = endpoint.strip_prefix('[') {
        if let Some((host, port)) = rest.split_once("]:") {
            return Some((host.trim().to_string(), port.trim().parse::<u16>().ok()?));
        }
    }

    let (host, port) = endpoint.rsplit_once(':')?;
    Some((host.trim().to_string(), port.trim().parse::<u16>().ok()?))
}

fn cached_wireguard_endpoint_matches(
    cached_config_path: &Path,
    expected_host: &str,
    expected_port: u16,
) -> bool {
    let Some((host, port)) = parse_wireguard_endpoint_from_config(cached_config_path) else {
        return false;
    };

    host.trim() == expected_host.trim() && port == expected_port
}

impl OrchestrationService {
    pub async fn start_play_flow(app: AppHandle, context: AppContext) -> AppResult<()> {
        Self::request_start(app, context, OrchestrationStartRequest::SelectedOffer).await
    }

    pub async fn start_approved_rental(
        app: AppHandle,
        context: AppContext,
        rental: super::app_context::ApprovedRental,
    ) -> AppResult<()> {
        Self::request_start(
            app,
            context,
            OrchestrationStartRequest::ApprovedRental(rental),
        )
        .await
    }

    pub async fn start_play_for_existing_instance(
        app: AppHandle,
        context: AppContext,
        instance_id: u64,
    ) -> AppResult<()> {
        Self::request_start(
            app,
            context,
            OrchestrationStartRequest::ExistingInstance(instance_id),
        )
        .await
    }

    async fn request_start(
        app: AppHandle,
        context: AppContext,
        request: OrchestrationStartRequest,
    ) -> AppResult<()> {
        let mut guard = context.orchestration_guard.lock().await;
        if context.quit_rental_cleanup.load(Ordering::SeqCst) {
            return Err(AppError::Command(
                "Cannot start provisioning while shutting down rentals to quit.".into(),
            ));
        }
        if let OrchestrationStartRequest::ExistingInstance(id) = &request {
            super::instance_lifecycle::InstanceLifecycleService::ensure_not_destroying(*id)?;
        }
        if *guard {
            let current = context.provisioning_instance_id.load(Ordering::SeqCst);
            if current != 0 {
                super::instance_lifecycle::InstanceLifecycleService::ensure_not_destroying(
                    current,
                )?;
            }
            if matches!(&request, OrchestrationStartRequest::ApprovedRental(_)) {
                return Err(AppError::Command("A provisioning flow is already running. Paid MCP requests are never queued to replace it.".into()));
            }
            {
                let mut pending = context.pending_start.lock().await;
                *pending = Some(request);
            }
            context.cancel_requested.store(true, Ordering::SeqCst);
            drop(guard);

            emit_transition(
                &app,
                &context,
                OrchestrationState::ConfiguringRemote,
                "Stopping current setup and switching to the new server...",
                None,
                false,
            )
            .await;

            return Ok(());
        }

        *guard = true;
        if let Err(error) =
            super::instance_lifecycle::InstanceLifecycleService::ensure_actions_idle()
        {
            *guard = false;
            return Err(error);
        }
        let target = match &request {
            OrchestrationStartRequest::ExistingInstance(id) => *id,
            _ => 0,
        };
        context
            .provisioning_instance_id
            .store(target, Ordering::SeqCst);
        context.cancel_requested.store(false, Ordering::SeqCst);
        drop(guard);

        let health = run_system_health_report(&app, &context).await;
        if !health.ok {
            let failed = health
                .probes
                .iter()
                .filter(|probe| {
                    matches!(
                        probe.status,
                        crate::services::health_check::HealthProbeStatus::Failed
                    )
                })
                .map(|probe| format!("{}: {}", probe.label, probe.summary))
                .collect::<Vec<_>>()
                .join("; ");
            {
                let mut guard = context.orchestration_guard.lock().await;
                context.provisioning_instance_id.store(0, Ordering::SeqCst);
                *guard = false;
            }
            return Err(AppError::Provisioning(format!(
                "Local health check failed before provisioning: {failed}"
            )));
        }

        context.provisioning_epoch.fetch_add(1, Ordering::SeqCst);
        Self::spawn_run(app, context, request);
        Ok(())
    }

    fn spawn_run(app: AppHandle, context: AppContext, request: OrchestrationStartRequest) {
        tauri::async_runtime::spawn(async move {
            let result = match request {
                OrchestrationStartRequest::SelectedOffer => {
                    measure(
                        "new_instance_total",
                        Box::pin(run_orchestration(app.clone(), context.clone(), None)),
                    )
                    .await
                }
                OrchestrationStartRequest::ExistingInstance(instance_id) => {
                    measure(
                        "existing_instance_total",
                        Box::pin(run_existing_instance_orchestration(
                            app.clone(),
                            context.clone(),
                            instance_id,
                        )),
                    )
                    .await
                }
                OrchestrationStartRequest::ApprovedRental(rental) => {
                    measure(
                        "approved_new_instance_total",
                        Box::pin(run_orchestration(
                            app.clone(),
                            context.clone(),
                            Some(rental),
                        )),
                    )
                    .await
                }
            };

            match result {
                Ok(()) => {}
                Err(AppError::Cancelled) => {
                    emit_transition(
                        &app,
                        &context,
                        OrchestrationState::Idle,
                        "Current setup cancelled.",
                        None,
                        false,
                    )
                    .await;
                }
                Err(error) => {
                    error!("orchestration failed: {error}");
                    let instance_id_for_error = { context.state.read().await.instance.instance_id };
                    if let Err(track_error) =
                        mark_server_error(&context, instance_id_for_error, &error.to_string()).await
                    {
                        warn!("failed to mark server error in state: {track_error}");
                    }
                    let details = Some(error.to_string());
                    emit_transition(
                        &app,
                        &context,
                        OrchestrationState::Error,
                        "Provisioning failed",
                        details,
                        true,
                    )
                    .await;
                }
            }

            let pending = {
                let mut guard = context.orchestration_guard.lock().await;
                context.provisioning_instance_id.store(0, Ordering::SeqCst);
                *guard = false;
                context.pending_start.lock().await.take()
            };

            if let Some(next_request) = pending {
                if let Err(error) =
                    Self::request_start(app.clone(), context.clone(), next_request).await
                {
                    error!("failed to start queued orchestration request: {error}");
                    emit_transition(
                        &app,
                        &context,
                        OrchestrationState::Error,
                        "Failed starting queued server setup",
                        Some(error.to_string()),
                        true,
                    )
                    .await;
                }
            }
        });
    }

    /// Signals the running orchestration flow to stop once the current step
    /// finishes. Stage-boundary cancellation checks (`ensure_not_cancelled`)
    /// abort the pipeline before the next step starts.
    pub async fn request_stop_after_current_stage(
        app: AppHandle,
        context: AppContext,
    ) -> AppResult<()> {
        context.cancel_requested.store(true, Ordering::SeqCst);

        let current_state = context.load_state().await.orchestration_state;
        emit_transition(
            &app,
            &context,
            current_state,
            "Stop requested. Finishing the current step before stopping provisioning.",
            None,
            false,
        )
        .await;

        Ok(())
    }

    pub async fn resume_if_needed(app: &AppHandle, context: &AppContext) {
        let initial_state = context.state.read().await.clone();
        let active_instance_id = initial_state.instance.instance_id;
        let completed_active_server = active_instance_id.and_then(|instance_id| {
            initial_state
                .provisioned_servers
                .iter()
                .find(|server| server.instance_id == instance_id)
                .filter(|server| {
                    matches!(server.last_state, OrchestrationState::Ready)
                        && (server.steps.pairing_completed
                            || server.embedded_moonlight_paired
                            || initial_state.post_wireguard_setup.setup_complete)
                })
        });

        if completed_active_server.is_some()
            && !matches!(initial_state.orchestration_state, OrchestrationState::Ready)
        {
            if let Err(error) = context
                .update_state(|state| {
                    state.orchestration_state = OrchestrationState::Ready;
                    state.post_wireguard_setup.stage =
                        crate::models::app_state::SetupStage::SetupComplete;
                    state.post_wireguard_setup.setup_complete = true;
                    state.post_wireguard_setup.paired = true;
                    state.post_wireguard_setup.last_error = None;
                    state.last_error = None;
                })
                .await
            {
                warn!("Failed normalizing completed provisioning state on startup: {error}");
            }
        }

        let state = context.state.read().await.clone();
        if matches!(
            state.orchestration_state,
            OrchestrationState::AwaitingPairPin | OrchestrationState::Pairing
        ) {
            emit_transition(
                app,
                context,
                state.orchestration_state,
                "Resumed pairing state from disk",
                None,
                false,
            )
            .await;
        }

        let reconnect_instance_ids = state
            .instance
            .instance_id
            .filter(|instance_id| {
                state.provisioned_servers.iter().any(|server| {
                    server.instance_id == *instance_id
                        && !server.wireguard_config_path.trim().is_empty()
                        && matches!(
                            server.last_state,
                            OrchestrationState::Ready
                                | OrchestrationState::WireGuardConnected
                                | OrchestrationState::MoonlightSunshineReadyToSetup
                        )
                }) || (!state.wireguard.config_path.trim().is_empty()
                    && (matches!(
                        state.post_wireguard_setup.wireguard_setup_status,
                        crate::models::app_state::WireGuardSetupStatus::Connected
                            | crate::models::app_state::WireGuardSetupStatus::Verifying
                    ) || state.post_wireguard_setup.setup_complete))
            })
            .into_iter()
            .collect::<Vec<_>>();

        for instance_id in reconnect_instance_ids {
            info!(
                instance_id,
                "Attempting to restore managed WireGuard tunnel for persisted instance on app startup"
            );

            match crate::commands::sync_instance_connection_internal(
                app,
                context,
                instance_id,
                crate::commands::InstanceConnectionSyncMode::StartupRestore,
            )
            .await
            {
                Ok(message) => {
                    info!(
                        instance_id,
                        "Restored managed WireGuard tunnel on startup: {}", message
                    );
                }
                Err(error) => {
                    warn!(
                        instance_id,
                        "Failed restoring managed WireGuard tunnel on startup: {}", error
                    );
                }
            }
        }
    }
}

async fn run_orchestration(
    app: AppHandle,
    context: AppContext,
    approved: Option<super::app_context::ApprovedRental>,
) -> AppResult<()> {
    let mut initial_state = context.state.read().await.clone();
    if let Some(rental) = approved {
        let estimate = rental
            .offer
            .hourly_price
            .max(rental.offer.compute_hourly_price + rental.offer.storage_hourly_price);
        if super::app_context::rental_fingerprint(&rental.offer, &initial_state)
            != rental.fingerprint
            || rental.storage_gb != initial_state.server_preferences.storage_gb
            || rental.storage_gb < 30
            || rental.storage_gb > rental.offer.available_storage_gb.min(10000)
            || !estimate.is_finite()
            || estimate <= 0.0
            || estimate > rental.max_hourly_price
        {
            return Err(AppError::InvalidInput("The approved offer/account/template/storage/price estimate changed. Search again and request a fresh approval.".into()));
        }
        // Capture the approved selection before any awaits. Later UI selections
        // cannot retarget this paid operation to another offer or disk size.
        initial_state.selected_offer = Some(rental.offer.clone());
        initial_state.server_preferences.max_hourly_price = rental.max_hourly_price;
        context
            .update_state(|s| {
                s.selected_offer = Some(rental.offer);
                s.last_error = None;
            })
            .await?;
    }

    let offer = initial_state.selected_offer.clone().ok_or_else(|| {
        AppError::InvalidInput("Select a server before clicking Play".to_string())
    })?;

    let api_key = initial_state.credentials.vast_api_key.clone();
    if api_key.trim().is_empty() {
        return Err(AppError::InvalidInput(
            "Missing Vast.ai API key. Complete onboarding first.".to_string(),
        ));
    }

    let app_data_dir = context.state_store.path().parent().ok_or_else(|| {
        AppError::State("Could not resolve app data directory from state file path".to_string())
    })?;

    let vast = VastApiClient::new(
        context.http_client.clone(),
        context.config.vast_base_url.clone(),
        api_key,
    );

    if let Some(instance) =
        super::provider_creation::ProviderCreationService::recover(&context, &vast).await?
    {
        return Box::pin(run_existing_instance_orchestration(
            app,
            context,
            instance.id,
        ))
        .await;
    }

    super::runtime_backend::require_new_rental(offer.execution_backend)?;

    match vast.list_instances().await {
        Ok(existing_instances) => {
            let existing_count = existing_instances
                .iter()
                .filter(|instance| {
                    let status = instance.status.to_ascii_lowercase();
                    !status.contains("destroy")
                        && !status.contains("stopped")
                        && !status.contains("exited")
                        && !instance.ssh_host.is_empty()
                })
                .count();
            if existing_count > 0 {
                info!(
                    "Found {} active rented instance(s) in account, but selected-offer flow will still request a new instance",
                    existing_count
                );
            }
        }
        Err(error) => {
            warn!(
                "Failed to list existing instances before create flow; continuing anyway: {}",
                error
            );
        }
    }

    emit_transition(
        &app,
        &context,
        OrchestrationState::CreatingInstance,
        "Preparing a new reservation for the selected offer.",
        Some(format!("Offer {} selected", offer.id)),
        false,
    )
    .await;

    emit_transition(
        &app,
        &context,
        OrchestrationState::GeneratingSshKey,
        "Ensuring SSH keypair exists",
        None,
        false,
    )
    .await;

    let ssh_service = SshKeyService::new(initial_state.ssh.key_name.clone());
    let key_paths = ssh_service.ensure_keypair(app_data_dir).await?;
    ensure_private_key_path_exists(key_paths.private_key_path.as_path())?;
    ensure_not_cancelled(&context)?;

    emit_transition(
        &app,
        &context,
        OrchestrationState::UploadingSshKeyToVast,
        "Syncing SSH key with Vast.ai",
        None,
        false,
    )
    .await;

    let uploaded = ssh_service
        .upload_public_key_if_missing(&vast, &key_paths.public_key_path)
        .await?;

    context
        .update_state(|state| {
            state.ssh.private_key_path = key_paths.private_key_path.display().to_string();
            state.ssh.public_key_path = key_paths.public_key_path.display().to_string();
            state.ssh.uploaded_to_vast = uploaded || state.ssh.uploaded_to_vast;
            state.last_error = None;
        })
        .await?;
    ensure_not_cancelled(&context)?;

    emit_transition(
        &app,
        &context,
        OrchestrationState::CreatingInstance,
        "Creating Vast.ai instance",
        Some(format!(
            "Offer {} using template {}",
            offer.id, initial_state.server_preferences.template_hash
        )),
        false,
    )
    .await;

    let instance_manager = InstanceManager {
        poll_interval: context.config.poll_interval,
        max_attempts: context.config.poll_max_attempts,
    };

    info!(
        "Provisioning create_instance start offer_id={} template_hash={} storage_gb={}",
        offer.id,
        initial_state.server_preferences.template_hash,
        initial_state.server_preferences.storage_gb
    );

    use super::provider_creation::ProviderCreationService;
    let creation = ProviderCreationService::prepare(
        &context,
        &offer,
        &initial_state.credentials.vast_api_key,
        &initial_state.server_preferences.template_hash,
        initial_state.server_preferences.storage_gb,
    )
    .await?;
    let env_user = creation
        .launch_intent
        .as_ref()
        .and_then(|intent| intent.desktop_username.clone())
        .ok_or_else(|| AppError::State("Approved rental has no desktop username".into()))?;
    let env_pass = context.state.read().await.credentials.app_password.clone();
    let env_vars = serde_json::json!({
        "-e USER": env_user,
        "-e PASS": env_pass
    });
    let mut instance = ProviderCreationService::submit(&context, &creation, env_vars).await?;
    if instance.machine_id.is_none() {
        instance.machine_id = offer.machine_id.clone();
    }
    bind_provisioning_target(&context, instance.id).await?;
    ensure_not_cancelled(&context)?;

    emit_transition(
        &app,
        &context,
        OrchestrationState::CreatingInstance,
        "Create-instance request accepted by Vast",
        Some(format!(
            "Instance {} status {} ssh {}:{}",
            instance.id, instance.status, instance.ssh_host, instance.ssh_port
        )),
        false,
    )
    .await;

    let desktop_username = creation
        .launch_intent
        .as_ref()
        .and_then(|intent| intent.desktop_username.clone());
    context
        .update_state(|state| {
            state.instance.instance_id = Some(instance.id);
            state.instance.execution_backend = instance.execution_backend();
            state.instance.desktop_username = desktop_username.clone();
            state.instance.machine_id = instance.machine_id.clone();
            state.instance.feedback_session_id = None;
            state.instance.feedback_journal_ref = None;
            state.instance.offer_id = Some(offer.id);
            state.instance.status = instance.status.clone();
            state.instance.ssh_host = instance.ssh_host.clone();
            state.instance.ssh_port = instance.ssh_port;
            state.instance.ssh_user = context.config.ssh_user.clone();
            state.instance.ssh_command = instance.ssh_command.clone();
            state.instance.hourly_price = instance.hourly_price;
            state.instance.compute_hourly_price = instance.compute_hourly_price;
            state.instance.storage_hourly_price = instance.storage_hourly_price;
        })
        .await?;

    ensure_server_record(
        &context,
        instance.id,
        Some(offer.id),
        &instance.ssh_host,
        instance.ssh_port,
        &instance.status,
        OrchestrationState::CreatingInstance,
    )
    .await?;
    super::provider_creation::ProviderCreationService::complete(&context, instance.id).await?;
    let feedback_context = context.clone();
    let feedback_instance = instance.id;
    let _ = super::feedback::native_task(async move {
        feedback_context
            .feedback
            .attach_references(&feedback_context, feedback_instance)
            .await;
    })
    .await;
    mark_server_step_completed(
        &context,
        instance.id,
        ProvisionStepMarker::SshKeyReady,
        OrchestrationState::GeneratingSshKey,
        &instance.status,
        &instance.ssh_host,
        instance.ssh_port,
        Some(offer.id),
    )
    .await?;
    mark_server_step_completed(
        &context,
        instance.id,
        ProvisionStepMarker::SshKeyUploadedToVast,
        OrchestrationState::UploadingSshKeyToVast,
        &instance.status,
        &instance.ssh_host,
        instance.ssh_port,
        Some(offer.id),
    )
    .await?;
    mark_server_step_completed(
        &context,
        instance.id,
        ProvisionStepMarker::InstanceCreated,
        OrchestrationState::CreatingInstance,
        &instance.status,
        &instance.ssh_host,
        instance.ssh_port,
        Some(offer.id),
    )
    .await?;

    if server_step_is_completed(&context, instance.id, ProvisionStepMarker::InstanceReady).await {
        emit_step_skipped(
            &app,
            &context,
            OrchestrationState::WaitingForInstance,
            "Skipping instance readiness wait",
            instance.id,
        )
        .await;
    } else {
        emit_transition(
            &app,
            &context,
            OrchestrationState::WaitingForInstance,
            "Waiting for instance readiness",
            Some("Polling every 60 seconds".to_string()),
            false,
        )
        .await;

        instance = instance_manager
            .wait_until_ssh_ready(
                &vast,
                instance.id,
                |attempt, current| {
                    info!(
                        "poll attempt {attempt} instance {} status {}",
                        current.id, current.status
                    );
                },
                || context.cancel_requested.load(Ordering::SeqCst),
            )
            .await?;

        mark_server_step_completed(
            &context,
            instance.id,
            ProvisionStepMarker::InstanceReady,
            OrchestrationState::WaitingForInstance,
            &instance.status,
            &instance.ssh_host,
            instance.ssh_port,
            Some(offer.id),
        )
        .await?;
    }
    ensure_not_cancelled(&context)?;

    context
        .update_state(|state| {
            state.instance.status = instance.status.clone();
            state.instance.ssh_host = instance.ssh_host.clone();
            state.instance.ssh_port = instance.ssh_port;
            state.instance.ssh_command = instance.ssh_command.clone();
            state.instance.hourly_price = instance.hourly_price;
            state.instance.compute_hourly_price = instance.compute_hourly_price;
            state.instance.storage_hourly_price = instance.storage_hourly_price;
        })
        .await?;

    instance =
        verify_instance_reserved_in_account(&app, &context, &vast, instance.id, Some(offer.id))
            .await?;
    super::runtime_backend::require_provisioning_backend(&instance)?;
    ensure_not_cancelled(&context)?;

    // ssh_user: who we authenticate as over SSH (typically root on cloud VMs)
    // target_user: who Sunshine/Xorg run as (unprivileged user)
    let ssh_user = sanitize_ssh_user(&{
        let state = context.state.read().await;
        if state.ssh.ssh_username.is_empty() {
            context.config.ssh_user.clone()
        } else {
            state.ssh.ssh_username.clone()
        }
    });
    let ssh_password = context.state.read().await.ssh.ssh_password.clone();
    let target_user = desktop_user_for_instance(&context, instance.id).await;
    let mut remote = RemoteExec {
        ssh_user,
        ssh_host: instance.public_ip.clone(),
        ssh_port: instance.ssh_port,
        private_key_path: key_paths.private_key_path.display().to_string(),
        ssh_password,
    };

    if server_step_is_completed(&context, instance.id, ProvisionStepMarker::SshConnected).await {
        emit_step_skipped(
            &app,
            &context,
            OrchestrationState::ConnectingSsh,
            "Skipping SSH connectivity check",
            instance.id,
        )
        .await;
    } else {
        emit_transition(
            &app,
            &context,
            OrchestrationState::ConnectingSsh,
            "Checking SSH connectivity",
            Some(format!("{}:{}", instance.public_ip, instance.ssh_port)),
            false,
        )
        .await;

        wait_for_ssh_acceptance(&app, &context, &remote, &vast, instance.id).await?;
        mark_server_step_completed(
            &context,
            instance.id,
            ProvisionStepMarker::SshConnected,
            OrchestrationState::ConnectingSsh,
            &instance.status,
            &instance.ssh_host,
            instance.ssh_port,
            Some(offer.id),
        )
        .await?;
    }
    ensure_not_cancelled(&context)?;

    measure("packages", prepare_provisioning_packages(&remote)).await?;
    crate::services::desktop_password::provision(&context, &remote, instance.id).await?;
    info!(
        "Ensuring state-agent is installed and enabled on instance {}",
        instance.id
    );
    measure("state_agent", ensure_state_agent(&remote, &target_user)).await?;
    ensure_not_cancelled(&context)?;

    emit_transition(
        &app,
        &context,
        OrchestrationState::ConfiguringNvidiaHeadless,
        "Configuring NVIDIA headless streaming",
        None,
        false,
    )
    .await;

    let nvidia = NvidiaHeadlessService;
    if server_step_is_completed(
        &context,
        instance.id,
        ProvisionStepMarker::NvidiaHeadlessConfigured,
    )
    .await
    {
        emit_step_skipped(
            &app,
            &context,
            OrchestrationState::ConfiguringNvidiaHeadless,
            "Skipping NVIDIA headless setup",
            instance.id,
        )
        .await;
    } else {
        emit_transition(
            &app,
            &context,
            OrchestrationState::ConfiguringNvidiaHeadless,
            "Configuring NVIDIA headless streaming",
            None,
            false,
        )
        .await;

        match nvidia.setup_and_validate(&remote).await {
            Ok(()) => {}
            Err(AppError::DriverMismatch(_)) => {
                warn!("NVIDIA driver mismatch detected — triggering reboot and retry");
                ensure_post_nvidia_reboot(
                    &app,
                    &context,
                    &vast,
                    &mut instance,
                    &mut remote,
                    Some(offer.id),
                )
                .await?;
                ensure_not_cancelled(&context)?;
                // Retry NVIDIA setup after reboot
                if let Err(error) = nvidia.setup_and_validate(&remote).await {
                    let diagnostics = nvidia.collect_diagnostics(&remote).await.ok();
                    let diag_summary = diagnostics
                        .map(|diag| {
                            diag.commands
                                .into_iter()
                                .map(|(command, output)| {
                                    format!("{command} -> {}", output.status_code)
                                })
                                .collect::<Vec<_>>()
                                .join("; ")
                        })
                        .unwrap_or_else(|| "no diagnostics collected".to_string());
                    return Err(AppError::Provisioning(format!(
                        "{error}. Diagnostics: {diag_summary}"
                    )));
                }
            }
            Err(error) => {
                let diagnostics = nvidia.collect_diagnostics(&remote).await.ok();
                let diag_summary = diagnostics
                    .map(|diag| {
                        diag.commands
                            .into_iter()
                            .map(|(command, output)| format!("{command} -> {}", output.status_code))
                            .collect::<Vec<_>>()
                            .join("; ")
                    })
                    .unwrap_or_else(|| "no diagnostics collected".to_string());
                return Err(AppError::Provisioning(format!(
                    "{error}. Diagnostics: {diag_summary}"
                )));
            }
        }

        mark_server_step_completed(
            &context,
            instance.id,
            ProvisionStepMarker::NvidiaHeadlessConfigured,
            OrchestrationState::ConfiguringNvidiaHeadless,
            &instance.status,
            &instance.ssh_host,
            instance.ssh_port,
            Some(offer.id),
        )
        .await?;
    }
    ensure_not_cancelled(&context)?;

    // Reboots invalidate the per-boot package coordination marker.
    measure("packages_after_gpu", prepare_provisioning_packages(&remote)).await?;
    let display_instance = instance.clone();
    let display_remote = remote.clone();
    let display_setup = boxed_stage(|| async {
        let instance = &display_instance;
        let remote = &display_remote;
        let sunshine = SunshineService {
            defaults: context.config.sunshine.clone(),
        };
        let sunshine_step_completed = server_step_is_completed(
            &context,
            instance.id,
            ProvisionStepMarker::SunshineConfigured,
        )
        .await;
        let mut should_install_sunshine = !sunshine_step_completed;
        if sunshine_step_completed {
            match sunshine.verify_resume_health(&remote, &target_user).await {
                Ok(()) => {
                    emit_step_skipped(
                        &app,
                        &context,
                        OrchestrationState::ConfiguringSunshine,
                        "Skipping Sunshine install/config",
                        instance.id,
                    )
                    .await;
                }
                Err(error) => {
                    warn!(
                    "Saved Sunshine state drifted for instance {}. Forcing full reconfiguration. {}",
                    instance.id, error
                );
                    emit_transition(
                        &app,
                        &context,
                        OrchestrationState::ConfiguringSunshine,
                        "Saved Sunshine state is stale. Reconfiguring Sunshine.",
                        Some("Remote Sunshine preflight failed; rerunning full setup".to_string()),
                        false,
                    )
                    .await;
                    should_install_sunshine = true;
                }
            }
        }
        if should_install_sunshine {
            let (sunshine_username, sunshine_password) = {
                let state = context.state.read().await;
                (
                    state.credentials.app_username.clone(),
                    state.credentials.app_password.clone(),
                )
            };
            let (moonlight_preferences, edid_mode, edid_refresh_rate_hz, headless_edid_base64) = {
                let state = context.state.read().await;
                (
                    state.moonlight_preferences.clone(),
                    state.sunshine.edid_mode,
                    state.sunshine.edid_refresh_rate_hz,
                    state.sunshine.headless_edid_base64.clone(),
                )
            };
            let resolved_edid =
                resolve_edid_profile(&moonlight_preferences, edid_mode, edid_refresh_rate_hz);
            let should_generate_edid = headless_edid_base64.trim().is_empty();
            let effective_edid_base64 = if should_generate_edid {
                crate::services::sunshine::generate_headless_edid_base64(
                    resolved_edid.width,
                    resolved_edid.height,
                    resolved_edid.refresh_hz,
                )?
            } else {
                headless_edid_base64
            };
            let display_profile =
                build_display_profile(&moonlight_preferences, &effective_edid_base64)?;
            let generated_edid_for_save = effective_edid_base64.clone();
            let edid_source_for_save = resolved_edid.source_label.clone();
            context
                .update_state(|state| {
                    state.sunshine.headless_edid_base64 = generated_edid_for_save;
                    state.sunshine.edid_source_label = edid_source_for_save;
                })
                .await?;
            info!(
            "EDID selection (new instance): mode={:?} source='{}' width={} height={} refresh_hz={} generate_new={} (priority=autodetect->fallback)",
            edid_mode,
            resolved_edid.source_label,
            resolved_edid.width,
            resolved_edid.height,
            resolved_edid.refresh_hz,
            should_generate_edid
        );
            info!(
                "Sunshine display profile: {}x{} @ {}Hz ({} FPS target)",
                display_profile.width,
                display_profile.height,
                display_profile.virtual_hz_string(),
                display_profile.fps
            );
            emit_transition(
                &app,
                &context,
                OrchestrationState::ConfiguringSunshine,
                "Installing and configuring Sunshine",
                Some(format!(
                    "Display: {}x{} @ {}Hz",
                    display_profile.width,
                    display_profile.height,
                    display_profile.virtual_hz_string()
                )),
                false,
            )
            .await;
            sunshine
                .install_and_configure(
                    &remote,
                    &target_user,
                    display_profile,
                    &effective_edid_base64,
                    &sunshine_username,
                    &sunshine_password,
                )
                .await?;
            mark_server_step_completed(
                &context,
                instance.id,
                ProvisionStepMarker::SunshineConfigured,
                OrchestrationState::ConfiguringSunshine,
                &instance.status,
                &instance.ssh_host,
                instance.ssh_port,
                Some(offer.id),
            )
            .await?;
        }
        ensure_not_cancelled(&context)?;

        let audio_latency = AudioLatencyService::from_config(&context.config);
        if server_step_is_completed(
            &context,
            instance.id,
            ProvisionStepMarker::LowLatencyAudioConfigured,
        )
        .await
        {
            emit_step_skipped(
                &app,
                &context,
                OrchestrationState::ConfiguringSunshine,
                "Skipping low-latency audio setup",
                instance.id,
            )
            .await;
        } else {
            emit_transition(
                &app,
                &context,
                OrchestrationState::ConfiguringSunshine,
                "Applying low-latency PipeWire/WirePlumber audio profile",
                Some(format!(
                    "target_user={} profile={}",
                    context.config.audio_target_user, context.config.audio_profile
                )),
                false,
            )
            .await;

            let audio_result = audio_latency.configure(&remote).await?;
            mark_server_step_completed(
                &context,
                instance.id,
                ProvisionStepMarker::LowLatencyAudioConfigured,
                OrchestrationState::ConfiguringSunshine,
                &instance.status,
                &instance.ssh_host,
                instance.ssh_port,
                Some(offer.id),
            )
            .await?;

            emit_transition(
                &app,
                &context,
                OrchestrationState::ConfiguringSunshine,
                "Low-latency audio profile configured",
                Some(summarize_verification_output(
                    &audio_result.verification_output,
                )),
                false,
            )
            .await;
        }
        ensure_not_cancelled(&context)?;

        Ok::<(), AppError>(())
    });
    let network_setup = boxed_stage(|| async {
        match vast.get_instance(instance.id).await {
            Ok(refreshed_instance) => {
                instance.public_ip = refreshed_instance.public_ip;
                instance.ssh_host = refreshed_instance.ssh_host;
                instance.wireguard_port = refreshed_instance.wireguard_port;
                instance.wireguard_listen_port = refreshed_instance.wireguard_listen_port;
                instance.wireguard_host_ip = refreshed_instance.wireguard_host_ip;
                instance.network_probe_port = refreshed_instance.network_probe_port;
                instance.network_probe_listen_port = refreshed_instance.network_probe_listen_port;
                instance.network_probe_host_ip = refreshed_instance.network_probe_host_ip;
                info!(
                "Refreshed instance networking before WireGuard: public_ip={} ssh_host={} wireguard_host_ip={} wireguard_port={} wireguard_listen_port={}",
                instance.public_ip, instance.ssh_host, instance.wireguard_host_ip, instance.wireguard_port, instance.wireguard_listen_port
            );
            }
            Err(error) => {
                warn!(
                "Failed to refresh instance networking before WireGuard; using cached values: {}",
                error
            );
            }
        }

        let wireguard = WireGuardService {
            defaults: context.config.wireguard.clone(),
        };
        let _wireguard_mutation_guard = context.begin_wireguard_mutation()?;
        let endpoint_host = instance.wireguard_endpoint_host();
        let endpoint_port = instance.wireguard_port;
        if endpoint_host.trim().is_empty() || endpoint_port == 0 {
            return Err(AppError::Provisioning(format!(
            "Instance {} does not expose a valid WireGuard endpoint on Vast (host='{}' port={}). Pick a VM-enabled offer with direct UDP ports.",
            instance.id, endpoint_host, endpoint_port
        )));
        }

        let wireguard_step_completed = server_step_is_completed(
            &context,
            instance.id,
            ProvisionStepMarker::WireguardConfigured,
        )
        .await;

        let wireguard_result: WireGuardProvisionResult = if wireguard_step_completed {
            if let Some(cached) =
                load_wireguard_result_from_server_record(&context, instance.id).await
            {
                if !cached_wireguard_endpoint_matches(
                    cached.client_config_path.as_path(),
                    &endpoint_host,
                    endpoint_port,
                ) {
                    emit_transition(
                        &app,
                        &context,
                        OrchestrationState::ConfiguringWireGuard,
                        "WireGuard endpoint changed. Regenerating tunnel config.",
                        Some(format!(
                            "Expected endpoint {}:{}, cached config endpoint mismatched",
                            endpoint_host, endpoint_port
                        )),
                        false,
                    )
                    .await;

                    clear_server_steps(
                        &context,
                        instance.id,
                        &[
                            ProvisionStepMarker::WireguardConfigured,
                            ProvisionStepMarker::MicReceiverInstalled,
                            ProvisionStepMarker::MoonlightConfigured,
                            ProvisionStepMarker::AwaitingPairPin,
                            ProvisionStepMarker::PairingCompleted,
                        ],
                    )
                    .await?;

                    let result = wireguard
                        .configure(
                            &remote,
                            app_data_dir,
                            instance.id,
                            &endpoint_host,
                            endpoint_port,
                            instance.wireguard_listen_port,
                            WireGuardProvisionMode::FreshProvision,
                        )
                        .await?;
                    mark_server_step_completed(
                        &context,
                        instance.id,
                        ProvisionStepMarker::WireguardConfigured,
                        OrchestrationState::ConfiguringWireGuard,
                        &instance.status,
                        &instance.ssh_host,
                        instance.ssh_port,
                        Some(offer.id),
                    )
                    .await?;
                    result
                } else {
                    emit_step_skipped(
                        &app,
                        &context,
                        OrchestrationState::ConfiguringWireGuard,
                        "Skipping WireGuard setup",
                        instance.id,
                    )
                    .await;

                    context
                        .update_state(|state| {
                            state.wireguard.server_ip = cached.server_ip.clone();
                            state.wireguard.client_ip = cached.client_ip.clone();
                            state.wireguard.server_public_key = cached.server_public_key.clone();
                            state.wireguard.client_public_key = cached.client_public_key.clone();
                            state.wireguard.config_path =
                                cached.client_config_path.display().to_string();
                            state.sunshine.configured = true;
                        })
                        .await?;

                    cached
                }
            } else {
                emit_transition(
                    &app,
                    &context,
                    OrchestrationState::ConfiguringWireGuard,
                    "WireGuard checkpoint is stale. Reconfiguring tunnel.",
                    Some("No saved WireGuard artifacts were found for this instance".to_string()),
                    false,
                )
                .await;

                clear_server_steps(
                    &context,
                    instance.id,
                    &[
                        ProvisionStepMarker::WireguardConfigured,
                        ProvisionStepMarker::MicReceiverInstalled,
                        ProvisionStepMarker::MoonlightConfigured,
                        ProvisionStepMarker::AwaitingPairPin,
                        ProvisionStepMarker::PairingCompleted,
                    ],
                )
                .await?;

                emit_transition(
                    &app,
                    &context,
                    OrchestrationState::ConfiguringWireGuard,
                    "Setting up WireGuard tunnel",
                    None,
                    false,
                )
                .await;

                let result = wireguard
                    .configure(
                        &remote,
                        app_data_dir,
                        instance.id,
                        &endpoint_host,
                        endpoint_port,
                        instance.wireguard_listen_port,
                        WireGuardProvisionMode::FreshProvision,
                    )
                    .await?;
                mark_server_step_completed(
                    &context,
                    instance.id,
                    ProvisionStepMarker::WireguardConfigured,
                    OrchestrationState::ConfiguringWireGuard,
                    &instance.status,
                    &instance.ssh_host,
                    instance.ssh_port,
                    Some(offer.id),
                )
                .await?;
                persist_wireguard_result_for_server(&context, instance.id, &result).await?;

                context
                    .update_state(|state| {
                        state.wireguard.server_ip = result.server_ip.clone();
                        state.wireguard.client_ip = result.client_ip.clone();
                        state.wireguard.server_public_key = result.server_public_key.clone();
                        state.wireguard.client_public_key = result.client_public_key.clone();
                        state.wireguard.config_path =
                            result.client_config_path.display().to_string();
                        state.sunshine.configured = true;
                    })
                    .await?;

                result
            }
        } else {
            emit_transition(
                &app,
                &context,
                OrchestrationState::ConfiguringWireGuard,
                "Setting up WireGuard tunnel",
                None,
                false,
            )
            .await;

            let result = wireguard
                .configure(
                    &remote,
                    app_data_dir,
                    instance.id,
                    &endpoint_host,
                    endpoint_port,
                    instance.wireguard_listen_port,
                    WireGuardProvisionMode::FreshProvision,
                )
                .await?;
            mark_server_step_completed(
                &context,
                instance.id,
                ProvisionStepMarker::WireguardConfigured,
                OrchestrationState::ConfiguringWireGuard,
                &instance.status,
                &instance.ssh_host,
                instance.ssh_port,
                Some(offer.id),
            )
            .await?;
            persist_wireguard_result_for_server(&context, instance.id, &result).await?;

            context
                .update_state(|state| {
                    state.wireguard.server_ip = result.server_ip.clone();
                    state.wireguard.client_ip = result.client_ip.clone();
                    state.wireguard.server_public_key = result.server_public_key.clone();
                    state.wireguard.client_public_key = result.client_public_key.clone();
                    state.wireguard.config_path = result.client_config_path.display().to_string();
                    state.sunshine.configured = true;
                })
                .await?;

            result
        };
        persist_direct_network_metadata(
            &context,
            instance.id,
            &endpoint_host,
            endpoint_port,
            &instance.network_probe_endpoint_host(),
            instance.network_probe_port,
        )
        .await?;
        if !cached_wireguard_endpoint_matches(
            wireguard_result.client_config_path.as_path(),
            &endpoint_host,
            endpoint_port,
        ) {
            return Err(AppError::Provisioning(format!(
            "Generated WireGuard config endpoint does not match active Vast endpoint (expected {}:{}, config path {}).",
            endpoint_host,
            endpoint_port,
            wireguard_result.client_config_path.display()
        )));
        }
        persist_wireguard_result_for_server(&context, instance.id, &wireguard_result).await?;
        context
            .update_state(|state| {
                state.wireguard.server_ip = wireguard_result.server_ip.clone();
                state.wireguard.client_ip = wireguard_result.client_ip.clone();
                state.wireguard.server_public_key = wireguard_result.server_public_key.clone();
                state.wireguard.client_public_key = wireguard_result.client_public_key.clone();
                state.wireguard.config_path =
                    wireguard_result.client_config_path.display().to_string();
                state.sunshine.configured = true;
            })
            .await?;
        // The mutation guard protects remote WireGuard configuration only. Do not
        // hold it through microphone setup, post-WireGuard initialization, or
        // connection-manager evaluation: those flows may legitimately perform a
        // separate managed-tunnel operation, and the UI can expose tunnel setup
        // as soon as the config-ready state is emitted.
        drop(_wireguard_mutation_guard);
        ensure_not_cancelled(&context)?;

        let (lifecycle, network_agent) = tokio::join!(
            measure(
                "lifecycle_agent",
                provision_lifecycle_agent(&context, &remote, instance.id, &target_user)
            ),
            measure(
                "network_agent",
                NetworkAgentProvisioner::ensure(&remote, instance.id)
            )
        );
        lifecycle?;
        if let Err(error) = network_agent {
            warn!(instance_id = instance.id, %error, "Network-agent unavailable; continuing core setup");
        }
        Ok::<_, AppError>((wireguard_result, wireguard_step_completed))
    });
    // Both lanes finish before returning an error: don't leave remote SSH
    // mutations running while a retry or a server switch begins.
    let (_, (wireguard_result, wireguard_step_completed)) =
        join_lanes(display_setup, network_setup).await?;
    let microphone_provisioning_enabled = microphone_receiver_provisioning_enabled();
    emit_transition(
        &app,
        &context,
        OrchestrationState::ConfiguringWireGuard,
        if microphone_provisioning_enabled {
            "Ensuring remote microphone receiver is installed"
        } else {
            "Skipping remote microphone receiver on this client"
        },
        Some(format!(
            "target_user={} remote_bind_ip={}",
            target_user, wireguard_result.server_ip
        )),
        false,
    )
    .await;

    match measure(
        "microphone",
        provision_microphone_receiver(&remote, &target_user),
    )
    .await
    {
        Ok(install_output) => {
            mark_server_step_completed(
                &context,
                instance.id,
                ProvisionStepMarker::MicReceiverInstalled,
                OrchestrationState::ConfiguringWireGuard,
                &instance.status,
                &instance.ssh_host,
                instance.ssh_port,
                Some(offer.id),
            )
            .await?;

            emit_transition(
                &app,
                &context,
                OrchestrationState::ConfiguringWireGuard,
                if microphone_provisioning_enabled {
                    "Remote microphone receiver ready"
                } else {
                    "Remote microphone receiver skipped"
                },
                Some(install_output),
                false,
            )
            .await;
        }
        Err(error) => {
            warn!(
                instance_id = instance.id,
                %error,
                "Remote microphone receiver setup failed; continuing core provisioning"
            );
            emit_transition(
                &app,
                &context,
                OrchestrationState::ConfiguringWireGuard,
                "Remote microphone receiver unavailable; continuing provisioning",
                Some(format!("Microphone setup can be retried later: {error}")),
                false,
            )
            .await;
        }
    }
    ensure_not_cancelled(&context)?;

    provision_desktop_runtime(&app, &context, &remote, &target_user).await;
    ensure_not_cancelled(&context)?;

    if !wireguard_step_completed {
        emit_transition(
            &app,
            &context,
            OrchestrationState::ConfiguringWireGuard,
            "WireGuard config ready for app handoff",
            Some(
                "Do not change provisioning logic before this point. New post-WireGuard setup flow starts here."
                    .to_string(),
            ),
            false,
        )
        .await;
        ensure_not_cancelled(&context)?;
    }

    initialize_post_wireguard_flow(
        &app,
        &context,
        instance.id,
        &wireguard_result.client_config_path,
    )
    .await?;

    Ok(())
}

async fn run_existing_instance_orchestration(
    app: AppHandle,
    context: AppContext,
    instance_id: u64,
) -> AppResult<()> {
    ensure_not_cancelled(&context)?;

    let _ = context.reload_state_from_disk().await?;

    context
        .update_state(|state| {
            if state.instance.instance_id != Some(instance_id) {
                state.instance = Default::default();
            }
            state.instance.instance_id = Some(instance_id);
            state.last_error = None;
        })
        .await?;

    let _ = hydrate_state_from_server_record(&context, instance_id, true).await?;

    // Check saved steps and determine where to resume from
    let saved_steps = {
        let snapshot = context.state.read().await;
        snapshot
            .provisioned_servers
            .iter()
            .find(|r| r.instance_id == instance_id)
            .map(|r| r.steps.clone())
    };

    if let Some(steps) = saved_steps {
        let (resume_state, resume_msg) = determine_resume_step(&steps);
        info!(
            "Resuming instance {} from step: {:?} - {}",
            instance_id, resume_state, resume_msg
        );
        emit_transition(
            &app,
            &context,
            resume_state,
            &resume_msg,
            Some(format!(
                "Progress: SSH={}, NVIDIA={}, Sunshine={}, WireGuard={}, Moonlight={}",
                steps.ssh_connected,
                steps.nvidia_headless_configured,
                steps.sunshine_configured,
                steps.wireguard_configured,
                steps.moonlight_configured
            )),
            false,
        )
        .await;
    }

    let initial_state = context.state.read().await.clone();

    let api_key = initial_state.credentials.vast_api_key.clone();
    if api_key.trim().is_empty() {
        return Err(AppError::InvalidInput(
            "Missing Vast.ai API key. Complete onboarding first.".to_string(),
        ));
    }

    let app_data_dir = context.state_store.path().parent().ok_or_else(|| {
        AppError::State("Could not resolve app data directory from state file path".to_string())
    })?;

    let vast = VastApiClient::new(
        context.http_client.clone(),
        context.config.vast_base_url.clone(),
        api_key,
    );

    let offer_id = initial_state.instance.offer_id;

    emit_transition(
        &app,
        &context,
        OrchestrationState::GeneratingSshKey,
        "Ensuring SSH keypair exists",
        None,
        false,
    )
    .await;

    let ssh_service = SshKeyService::new(initial_state.ssh.key_name.clone());
    let key_paths = ssh_service.ensure_keypair(app_data_dir).await?;
    ensure_private_key_path_exists(key_paths.private_key_path.as_path())?;
    ensure_not_cancelled(&context)?;

    emit_transition(
        &app,
        &context,
        OrchestrationState::UploadingSshKeyToVast,
        "Syncing SSH key with Vast.ai",
        None,
        false,
    )
    .await;

    let uploaded = ssh_service
        .upload_public_key_if_missing(&vast, &key_paths.public_key_path)
        .await?;

    context
        .update_state(|state| {
            state.ssh.private_key_path = key_paths.private_key_path.display().to_string();
            state.ssh.public_key_path = key_paths.public_key_path.display().to_string();
            state.ssh.uploaded_to_vast = uploaded || state.ssh.uploaded_to_vast;
            state.last_error = None;
        })
        .await?;
    ensure_not_cancelled(&context)?;

    emit_transition(
        &app,
        &context,
        OrchestrationState::WaitingForInstance,
        "Loading rented instance",
        Some(format!("Checking instance {instance_id}")),
        false,
    )
    .await;

    let instance_manager = InstanceManager {
        poll_interval: context.config.poll_interval,
        max_attempts: context.config.poll_max_attempts,
    };

    let mut instance = vast.get_instance(instance_id).await?;
    context
        .update_state(|state| {
            if let Some(machine) = &instance.machine_id {
                state.instance.machine_id = Some(machine.clone());
                if let Some(server) = state
                    .provisioned_servers
                    .iter_mut()
                    .find(|s| s.instance_id == instance_id)
                {
                    server.machine_id = Some(machine.clone());
                }
            }
        })
        .await?;
    ensure_not_cancelled(&context)?;

    ensure_server_record(
        &context,
        instance.id,
        offer_id,
        &instance.ssh_host,
        instance.ssh_port,
        &instance.status,
        OrchestrationState::WaitingForInstance,
    )
    .await?;
    mark_server_step_completed(
        &context,
        instance.id,
        ProvisionStepMarker::SshKeyReady,
        OrchestrationState::GeneratingSshKey,
        &instance.status,
        &instance.ssh_host,
        instance.ssh_port,
        offer_id,
    )
    .await?;
    mark_server_step_completed(
        &context,
        instance.id,
        ProvisionStepMarker::SshKeyUploadedToVast,
        OrchestrationState::UploadingSshKeyToVast,
        &instance.status,
        &instance.ssh_host,
        instance.ssh_port,
        offer_id,
    )
    .await?;
    mark_server_step_completed(
        &context,
        instance.id,
        ProvisionStepMarker::InstanceCreated,
        OrchestrationState::CreatingInstance,
        &instance.status,
        &instance.ssh_host,
        instance.ssh_port,
        offer_id,
    )
    .await?;

    if server_step_is_completed(&context, instance_id, ProvisionStepMarker::InstanceReady).await {
        emit_step_skipped(
            &app,
            &context,
            OrchestrationState::WaitingForInstance,
            "Skipping rented instance readiness wait",
            instance_id,
        )
        .await;
    } else if !instance.ssh_ready() || instance.ssh_host.is_empty() {
        instance = instance_manager
            .wait_until_ssh_ready(
                &vast,
                instance_id,
                |attempt, current| {
                    info!(
                        "existing instance poll attempt {attempt} instance {} status {}",
                        current.id, current.status
                    );
                },
                || context.cancel_requested.load(Ordering::SeqCst),
            )
            .await?;

        mark_server_step_completed(
            &context,
            instance.id,
            ProvisionStepMarker::InstanceReady,
            OrchestrationState::WaitingForInstance,
            &instance.status,
            &instance.ssh_host,
            instance.ssh_port,
            offer_id,
        )
        .await?;
    } else {
        mark_server_step_completed(
            &context,
            instance.id,
            ProvisionStepMarker::InstanceReady,
            OrchestrationState::WaitingForInstance,
            &instance.status,
            &instance.ssh_host,
            instance.ssh_port,
            offer_id,
        )
        .await?;
    }
    ensure_not_cancelled(&context)?;

    context
        .update_state(|state| {
            state.instance.instance_id = Some(instance.id);
            state.instance.offer_id = state
                .instance
                .offer_id
                .or(state.selected_offer.as_ref().map(|offer| offer.id));
            state.instance.status = instance.status.clone();
            state.instance.ssh_host = instance.ssh_host.clone();
            state.instance.ssh_port = instance.ssh_port;
            state.instance.ssh_user = context.config.ssh_user.clone();
            state.instance.ssh_command = instance.ssh_command.clone();
            state.instance.hourly_price = instance.hourly_price;
            state.instance.compute_hourly_price = instance.compute_hourly_price;
            state.instance.storage_hourly_price = instance.storage_hourly_price;
        })
        .await?;

    ensure_server_record(
        &context,
        instance.id,
        offer_id,
        &instance.ssh_host,
        instance.ssh_port,
        &instance.status,
        OrchestrationState::ConnectingSsh,
    )
    .await?;

    instance =
        verify_instance_reserved_in_account(&app, &context, &vast, instance.id, offer_id).await?;
    super::runtime_backend::require_provisioning_backend(&instance)?;
    ensure_not_cancelled(&context)?;

    // ssh_user: who we authenticate as over SSH (typically root on cloud VMs)
    // target_user: who Sunshine/Xorg run as (unprivileged user)
    let ssh_user = sanitize_ssh_user(&{
        let state = context.state.read().await;
        if state.ssh.ssh_username.is_empty() {
            context.config.ssh_user.clone()
        } else {
            state.ssh.ssh_username.clone()
        }
    });
    let ssh_password = context.state.read().await.ssh.ssh_password.clone();
    let target_user = desktop_user_for_instance(&context, instance.id).await;
    let mut remote = RemoteExec {
        ssh_user,
        ssh_host: instance.public_ip.clone(),
        ssh_port: instance.ssh_port,
        private_key_path: key_paths.private_key_path.display().to_string(),
        ssh_password,
    };

    if server_step_is_completed(&context, instance.id, ProvisionStepMarker::SshConnected).await {
        emit_step_skipped(
            &app,
            &context,
            OrchestrationState::ConnectingSsh,
            "Skipping SSH connectivity check",
            instance.id,
        )
        .await;
    } else {
        emit_transition(
            &app,
            &context,
            OrchestrationState::ConnectingSsh,
            "Checking SSH connectivity",
            Some(format!("{}:{}", instance.public_ip, instance.ssh_port)),
            false,
        )
        .await;

        wait_for_ssh_acceptance(&app, &context, &remote, &vast, instance.id).await?;
        mark_server_step_completed(
            &context,
            instance.id,
            ProvisionStepMarker::SshConnected,
            OrchestrationState::ConnectingSsh,
            &instance.status,
            &instance.ssh_host,
            instance.ssh_port,
            offer_id,
        )
        .await?;
    }
    ensure_not_cancelled(&context)?;

    measure("packages", prepare_provisioning_packages(&remote)).await?;
    crate::services::desktop_password::provision(&context, &remote, instance.id).await?;
    info!(
        "Ensuring state-agent is installed and enabled on existing instance {}",
        instance.id
    );
    measure("state_agent", ensure_state_agent(&remote, &target_user)).await?;
    ensure_not_cancelled(&context)?;

    emit_transition(
        &app,
        &context,
        OrchestrationState::ConfiguringNvidiaHeadless,
        "Configuring NVIDIA headless streaming",
        None,
        false,
    )
    .await;

    let nvidia = NvidiaHeadlessService;
    if server_step_is_completed(
        &context,
        instance.id,
        ProvisionStepMarker::NvidiaHeadlessConfigured,
    )
    .await
    {
        emit_step_skipped(
            &app,
            &context,
            OrchestrationState::ConfiguringNvidiaHeadless,
            "Skipping NVIDIA headless setup",
            instance.id,
        )
        .await;
    } else {
        match nvidia.setup_and_validate(&remote).await {
            Ok(()) => {}
            Err(AppError::DriverMismatch(_)) => {
                warn!(
                    "NVIDIA driver mismatch detected on existing instance — triggering reboot and retry"
                );
                ensure_post_nvidia_reboot(
                    &app,
                    &context,
                    &vast,
                    &mut instance,
                    &mut remote,
                    offer_id,
                )
                .await?;
                ensure_not_cancelled(&context)?;
                if let Err(error) = nvidia.setup_and_validate(&remote).await {
                    let diagnostics = nvidia.collect_diagnostics(&remote).await.ok();
                    let diag_summary = diagnostics
                        .map(|diag| {
                            diag.commands
                                .into_iter()
                                .map(|(command, output)| {
                                    format!("{command} -> {}", output.status_code)
                                })
                                .collect::<Vec<_>>()
                                .join("; ")
                        })
                        .unwrap_or_else(|| "no diagnostics collected".to_string());
                    return Err(AppError::Provisioning(format!(
                        "{error}. Diagnostics: {diag_summary}"
                    )));
                }
            }
            Err(error) => {
                let diagnostics = nvidia.collect_diagnostics(&remote).await.ok();
                let diag_summary = diagnostics
                    .map(|diag| {
                        diag.commands
                            .into_iter()
                            .map(|(command, output)| format!("{command} -> {}", output.status_code))
                            .collect::<Vec<_>>()
                            .join("; ")
                    })
                    .unwrap_or_else(|| "no diagnostics collected".to_string());

                return Err(AppError::Provisioning(format!(
                    "{error}. Diagnostics: {diag_summary}"
                )));
            }
        }

        mark_server_step_completed(
            &context,
            instance.id,
            ProvisionStepMarker::NvidiaHeadlessConfigured,
            OrchestrationState::ConfiguringNvidiaHeadless,
            &instance.status,
            &instance.ssh_host,
            instance.ssh_port,
            offer_id,
        )
        .await?;
    }

    ensure_not_cancelled(&context)?;

    measure("packages_after_gpu", prepare_provisioning_packages(&remote)).await?;
    let display_instance = instance.clone();
    let display_remote = remote.clone();
    let display_setup = boxed_stage(|| async {
        let instance = &display_instance;
        let remote = &display_remote;
        let sunshine = SunshineService {
            defaults: context.config.sunshine.clone(),
        };
        let sunshine_step_completed = server_step_is_completed(
            &context,
            instance.id,
            ProvisionStepMarker::SunshineConfigured,
        )
        .await;
        let mut should_install_sunshine = !sunshine_step_completed;
        if sunshine_step_completed {
            match sunshine.verify_resume_health(&remote, &target_user).await {
                Ok(()) => {
                    emit_step_skipped(
                        &app,
                        &context,
                        OrchestrationState::ConfiguringSunshine,
                        "Skipping Sunshine install/config",
                        instance.id,
                    )
                    .await;
                }
                Err(error) => {
                    warn!(
                    "Saved Sunshine state drifted for existing instance {}. Forcing full reconfiguration. {}",
                    instance.id, error
                );
                    emit_transition(
                        &app,
                        &context,
                        OrchestrationState::ConfiguringSunshine,
                        "Saved Sunshine state is stale. Reconfiguring Sunshine.",
                        Some("Remote Sunshine preflight failed; rerunning full setup".to_string()),
                        false,
                    )
                    .await;
                    should_install_sunshine = true;
                }
            }
        }
        if should_install_sunshine {
            let (sunshine_username, sunshine_password) = {
                let state = context.state.read().await;
                (
                    state.credentials.app_username.clone(),
                    state.credentials.app_password.clone(),
                )
            };
            let (moonlight_preferences, edid_mode, edid_refresh_rate_hz, headless_edid_base64) = {
                let state = context.state.read().await;
                (
                    state.moonlight_preferences.clone(),
                    state.sunshine.edid_mode,
                    state.sunshine.edid_refresh_rate_hz,
                    state.sunshine.headless_edid_base64.clone(),
                )
            };
            let resolved_edid =
                resolve_edid_profile(&moonlight_preferences, edid_mode, edid_refresh_rate_hz);
            let should_generate_edid = headless_edid_base64.trim().is_empty();
            let effective_edid_base64 = if should_generate_edid {
                crate::services::sunshine::generate_headless_edid_base64(
                    resolved_edid.width,
                    resolved_edid.height,
                    resolved_edid.refresh_hz,
                )?
            } else {
                headless_edid_base64
            };
            let display_profile =
                build_display_profile(&moonlight_preferences, &effective_edid_base64)?;
            let generated_edid_for_save = effective_edid_base64.clone();
            let edid_source_for_save = resolved_edid.source_label.clone();
            context
                .update_state(|state| {
                    state.sunshine.headless_edid_base64 = generated_edid_for_save;
                    state.sunshine.edid_source_label = edid_source_for_save;
                })
                .await?;
            info!(
            "EDID selection (existing instance): mode={:?} source='{}' width={} height={} refresh_hz={} generate_new={} (priority=autodetect->fallback)",
            edid_mode,
            resolved_edid.source_label,
            resolved_edid.width,
            resolved_edid.height,
            resolved_edid.refresh_hz,
            should_generate_edid
        );
            info!(
                "Sunshine display profile (existing instance): {}x{} @ {}Hz ({} FPS target)",
                display_profile.width,
                display_profile.height,
                display_profile.virtual_hz_string(),
                display_profile.fps
            );
            emit_transition(
                &app,
                &context,
                OrchestrationState::ConfiguringSunshine,
                "Installing and configuring Sunshine",
                Some(format!(
                    "Display: {}x{} @ {}Hz",
                    display_profile.width,
                    display_profile.height,
                    display_profile.virtual_hz_string()
                )),
                false,
            )
            .await;
            sunshine
                .install_and_configure(
                    &remote,
                    &target_user,
                    display_profile,
                    &effective_edid_base64,
                    &sunshine_username,
                    &sunshine_password,
                )
                .await?;
            mark_server_step_completed(
                &context,
                instance.id,
                ProvisionStepMarker::SunshineConfigured,
                OrchestrationState::ConfiguringSunshine,
                &instance.status,
                &instance.ssh_host,
                instance.ssh_port,
                offer_id,
            )
            .await?;
        }
        ensure_not_cancelled(&context)?;

        let audio_latency = AudioLatencyService::from_config(&context.config);
        if server_step_is_completed(
            &context,
            instance.id,
            ProvisionStepMarker::LowLatencyAudioConfigured,
        )
        .await
        {
            emit_step_skipped(
                &app,
                &context,
                OrchestrationState::ConfiguringSunshine,
                "Skipping low-latency audio setup",
                instance.id,
            )
            .await;
        } else {
            emit_transition(
                &app,
                &context,
                OrchestrationState::ConfiguringSunshine,
                "Applying low-latency PipeWire/WirePlumber audio profile",
                Some(format!(
                    "target_user={} profile={}",
                    context.config.audio_target_user, context.config.audio_profile
                )),
                false,
            )
            .await;

            let audio_result = audio_latency.configure(&remote).await?;
            mark_server_step_completed(
                &context,
                instance.id,
                ProvisionStepMarker::LowLatencyAudioConfigured,
                OrchestrationState::ConfiguringSunshine,
                &instance.status,
                &instance.ssh_host,
                instance.ssh_port,
                offer_id,
            )
            .await?;

            emit_transition(
                &app,
                &context,
                OrchestrationState::ConfiguringSunshine,
                "Low-latency audio profile configured",
                Some(summarize_verification_output(
                    &audio_result.verification_output,
                )),
                false,
            )
            .await;
        }
        ensure_not_cancelled(&context)?;

        Ok::<(), AppError>(())
    });
    let network_setup = boxed_stage(|| async {
        match vast.get_instance(instance.id).await {
            Ok(refreshed_instance) => {
                instance.public_ip = refreshed_instance.public_ip;
                instance.ssh_host = refreshed_instance.ssh_host;
                instance.wireguard_port = refreshed_instance.wireguard_port;
                instance.wireguard_listen_port = refreshed_instance.wireguard_listen_port;
                instance.wireguard_host_ip = refreshed_instance.wireguard_host_ip;
                instance.network_probe_port = refreshed_instance.network_probe_port;
                instance.network_probe_listen_port = refreshed_instance.network_probe_listen_port;
                instance.network_probe_host_ip = refreshed_instance.network_probe_host_ip;
                info!(
                "Refreshed existing-instance networking before WireGuard: public_ip={} ssh_host={} wireguard_host_ip={} wireguard_port={} wireguard_listen_port={}",
                instance.public_ip, instance.ssh_host, instance.wireguard_host_ip, instance.wireguard_port, instance.wireguard_listen_port
            );
            }
            Err(error) => {
                warn!(
                "Failed to refresh existing-instance networking before WireGuard; using cached values: {}",
                error
            );
            }
        }

        let wireguard = WireGuardService {
            defaults: context.config.wireguard.clone(),
        };
        let _wireguard_mutation_guard = context.begin_wireguard_mutation()?;
        let endpoint_host = instance.wireguard_endpoint_host();
        let endpoint_port = instance.wireguard_port;
        if endpoint_host.trim().is_empty() || endpoint_port == 0 {
            return Err(AppError::Provisioning(format!(
            "Instance {} does not expose a valid WireGuard endpoint on Vast (host='{}' port={}). Pick a VM-enabled offer with direct UDP ports.",
            instance.id, endpoint_host, endpoint_port
        )));
        }

        let wireguard_step_completed = server_step_is_completed(
            &context,
            instance.id,
            ProvisionStepMarker::WireguardConfigured,
        )
        .await;

        let wireguard_result: WireGuardProvisionResult = if wireguard_step_completed {
            if let Some(cached) =
                load_wireguard_result_from_server_record(&context, instance.id).await
            {
                if !cached_wireguard_endpoint_matches(
                    cached.client_config_path.as_path(),
                    &endpoint_host,
                    endpoint_port,
                ) {
                    emit_transition(
                        &app,
                        &context,
                        OrchestrationState::ConfiguringWireGuard,
                        "WireGuard endpoint changed. Regenerating tunnel config.",
                        Some(format!(
                            "Expected endpoint {}:{}, cached config endpoint mismatched",
                            endpoint_host, endpoint_port
                        )),
                        false,
                    )
                    .await;

                    clear_server_steps(
                        &context,
                        instance.id,
                        &[
                            ProvisionStepMarker::WireguardConfigured,
                            ProvisionStepMarker::MicReceiverInstalled,
                            ProvisionStepMarker::MoonlightConfigured,
                            ProvisionStepMarker::AwaitingPairPin,
                            ProvisionStepMarker::PairingCompleted,
                        ],
                    )
                    .await?;

                    let result = wireguard
                        .configure(
                            &remote,
                            app_data_dir,
                            instance.id,
                            &endpoint_host,
                            endpoint_port,
                            instance.wireguard_listen_port,
                            WireGuardProvisionMode::ReinitializeExisting,
                        )
                        .await?;
                    mark_server_step_completed(
                        &context,
                        instance.id,
                        ProvisionStepMarker::WireguardConfigured,
                        OrchestrationState::ConfiguringWireGuard,
                        &instance.status,
                        &instance.ssh_host,
                        instance.ssh_port,
                        offer_id,
                    )
                    .await?;
                    result
                } else {
                    emit_step_skipped(
                        &app,
                        &context,
                        OrchestrationState::ConfiguringWireGuard,
                        "Skipping WireGuard setup",
                        instance.id,
                    )
                    .await;

                    context
                        .update_state(|state| {
                            state.wireguard.server_ip = cached.server_ip.clone();
                            state.wireguard.client_ip = cached.client_ip.clone();
                            state.wireguard.server_public_key = cached.server_public_key.clone();
                            state.wireguard.client_public_key = cached.client_public_key.clone();
                            state.wireguard.config_path =
                                cached.client_config_path.display().to_string();
                            state.sunshine.configured = true;
                        })
                        .await?;

                    cached
                }
            } else {
                emit_transition(
                    &app,
                    &context,
                    OrchestrationState::ConfiguringWireGuard,
                    "WireGuard checkpoint is stale. Reconfiguring tunnel.",
                    Some("No saved WireGuard artifacts were found for this instance".to_string()),
                    false,
                )
                .await;

                clear_server_steps(
                    &context,
                    instance.id,
                    &[
                        ProvisionStepMarker::WireguardConfigured,
                        ProvisionStepMarker::MicReceiverInstalled,
                        ProvisionStepMarker::MoonlightConfigured,
                        ProvisionStepMarker::AwaitingPairPin,
                        ProvisionStepMarker::PairingCompleted,
                    ],
                )
                .await?;

                emit_transition(
                    &app,
                    &context,
                    OrchestrationState::ConfiguringWireGuard,
                    "Setting up WireGuard tunnel",
                    None,
                    false,
                )
                .await;

                let result = wireguard
                    .configure(
                        &remote,
                        app_data_dir,
                        instance.id,
                        &endpoint_host,
                        endpoint_port,
                        instance.wireguard_listen_port,
                        WireGuardProvisionMode::FreshProvision,
                    )
                    .await?;
                mark_server_step_completed(
                    &context,
                    instance.id,
                    ProvisionStepMarker::WireguardConfigured,
                    OrchestrationState::ConfiguringWireGuard,
                    &instance.status,
                    &instance.ssh_host,
                    instance.ssh_port,
                    offer_id,
                )
                .await?;
                persist_wireguard_result_for_server(&context, instance.id, &result).await?;

                context
                    .update_state(|state| {
                        state.wireguard.server_ip = result.server_ip.clone();
                        state.wireguard.client_ip = result.client_ip.clone();
                        state.wireguard.server_public_key = result.server_public_key.clone();
                        state.wireguard.client_public_key = result.client_public_key.clone();
                        state.wireguard.config_path =
                            result.client_config_path.display().to_string();
                        state.sunshine.configured = true;
                    })
                    .await?;

                result
            }
        } else {
            emit_transition(
                &app,
                &context,
                OrchestrationState::ConfiguringWireGuard,
                "Setting up WireGuard tunnel",
                None,
                false,
            )
            .await;

            let result = wireguard
                .configure(
                    &remote,
                    app_data_dir,
                    instance.id,
                    &endpoint_host,
                    endpoint_port,
                    instance.wireguard_listen_port,
                    WireGuardProvisionMode::ReinitializeExisting,
                )
                .await?;
            mark_server_step_completed(
                &context,
                instance.id,
                ProvisionStepMarker::WireguardConfigured,
                OrchestrationState::ConfiguringWireGuard,
                &instance.status,
                &instance.ssh_host,
                instance.ssh_port,
                offer_id,
            )
            .await?;
            persist_wireguard_result_for_server(&context, instance.id, &result).await?;

            context
                .update_state(|state| {
                    state.wireguard.server_ip = result.server_ip.clone();
                    state.wireguard.client_ip = result.client_ip.clone();
                    state.wireguard.server_public_key = result.server_public_key.clone();
                    state.wireguard.client_public_key = result.client_public_key.clone();
                    state.wireguard.config_path = result.client_config_path.display().to_string();
                    state.sunshine.configured = true;
                })
                .await?;

            result
        };
        // Release the provisioning mutation lock before the remaining existing-
        // instance setup and connection-manager evaluation stages.
        drop(_wireguard_mutation_guard);
        persist_direct_network_metadata(
            &context,
            instance.id,
            &endpoint_host,
            endpoint_port,
            &instance.network_probe_endpoint_host(),
            instance.network_probe_port,
        )
        .await?;
        if !cached_wireguard_endpoint_matches(
            wireguard_result.client_config_path.as_path(),
            &endpoint_host,
            endpoint_port,
        ) {
            return Err(AppError::Provisioning(format!(
            "Generated WireGuard config endpoint does not match active Vast endpoint (expected {}:{}, config path {}).",
            endpoint_host,
            endpoint_port,
            wireguard_result.client_config_path.display()
        )));
        }
        persist_wireguard_result_for_server(&context, instance.id, &wireguard_result).await?;
        context
            .update_state(|state| {
                state.wireguard.server_ip = wireguard_result.server_ip.clone();
                state.wireguard.client_ip = wireguard_result.client_ip.clone();
                state.wireguard.server_public_key = wireguard_result.server_public_key.clone();
                state.wireguard.client_public_key = wireguard_result.client_public_key.clone();
                state.wireguard.config_path =
                    wireguard_result.client_config_path.display().to_string();
                state.sunshine.configured = true;
            })
            .await?;
        ensure_not_cancelled(&context)?;

        let (lifecycle, network_agent) = tokio::join!(
            measure(
                "lifecycle_agent",
                provision_lifecycle_agent(&context, &remote, instance.id, &target_user)
            ),
            measure(
                "network_agent",
                NetworkAgentProvisioner::ensure(&remote, instance.id)
            )
        );
        lifecycle?;
        if let Err(error) = network_agent {
            warn!(instance_id = instance.id, %error, "Network-agent unavailable; continuing core setup");
        }
        Ok::<_, AppError>((wireguard_result, wireguard_step_completed))
    });
    let (_, (wireguard_result, wireguard_step_completed)) =
        join_lanes(display_setup, network_setup).await?;
    let microphone_provisioning_enabled = microphone_receiver_provisioning_enabled();
    emit_transition(
        &app,
        &context,
        OrchestrationState::ConfiguringWireGuard,
        if microphone_provisioning_enabled {
            "Ensuring remote microphone receiver is installed"
        } else {
            "Skipping remote microphone receiver on this client"
        },
        Some(format!(
            "target_user={} remote_bind_ip={}",
            target_user, wireguard_result.server_ip
        )),
        false,
    )
    .await;

    match measure(
        "microphone",
        provision_microphone_receiver(&remote, &target_user),
    )
    .await
    {
        Ok(install_output) => {
            mark_server_step_completed(
                &context,
                instance.id,
                ProvisionStepMarker::MicReceiverInstalled,
                OrchestrationState::ConfiguringWireGuard,
                &instance.status,
                &instance.ssh_host,
                instance.ssh_port,
                offer_id,
            )
            .await?;

            emit_transition(
                &app,
                &context,
                OrchestrationState::ConfiguringWireGuard,
                if microphone_provisioning_enabled {
                    "Remote microphone receiver ready"
                } else {
                    "Remote microphone receiver skipped"
                },
                Some(install_output),
                false,
            )
            .await;
        }
        Err(error) => {
            warn!(
                instance_id = instance.id,
                %error,
                "Remote microphone receiver setup failed; continuing core provisioning"
            );
            emit_transition(
                &app,
                &context,
                OrchestrationState::ConfiguringWireGuard,
                "Remote microphone receiver unavailable; continuing provisioning",
                Some(format!("Microphone setup can be retried later: {error}")),
                false,
            )
            .await;
        }
    }
    ensure_not_cancelled(&context)?;

    provision_desktop_runtime(&app, &context, &remote, &target_user).await;
    ensure_not_cancelled(&context)?;

    if !wireguard_step_completed {
        emit_transition(
            &app,
            &context,
            OrchestrationState::ConfiguringWireGuard,
            "WireGuard config ready for app handoff",
            Some(
                "Do not change provisioning logic before this point. New post-WireGuard setup flow starts here."
                    .to_string(),
            ),
            false,
        )
        .await;
        ensure_not_cancelled(&context)?;
    }

    initialize_post_wireguard_flow(
        &app,
        &context,
        instance.id,
        &wireguard_result.client_config_path,
    )
    .await?;

    Ok(())
}

async fn wait_for_ssh_acceptance(
    app: &AppHandle,
    context: &AppContext,
    remote: &RemoteExec,
    vast: &VastApiClient,
    instance_id: u64,
) -> AppResult<()> {
    ensure_private_key_path_exists(Path::new(&remote.private_key_path))?;

    let passphrase = {
        let state = context.state.read().await;
        state.credentials.app_password.clone()
    };

    if passphrase.is_empty() {
        return Err(AppError::InvalidInput(
            "Platform password is required to unlock SSH key".to_string(),
        ));
    }

    let ssh_service = SshKeyService::new("nolandConnectSSH");
    ssh_service
        .load_key_into_agent(Path::new(&remote.private_key_path), &passphrase)
        .await?;

    let mut resynced_after_auth_failure = false;
    let mut key_sync_warning = None;

    for attempt in 1..=context.config.ssh_connect_probe_attempts {
        if context.cancel_requested.load(Ordering::SeqCst) {
            return Err(AppError::Cancelled);
        }

        let probe = {
            let remote = remote.clone();
            tokio::task::spawn_blocking(move || {
                remote.ssh("echo connected", Duration::from_secs(20))
            })
            .await
            .map_err(|error| AppError::Command(format!("ssh check join failure: {error}")))??
        };

        if probe.status_code == 0 {
            return Ok(());
        }

        if looks_like_ssh_auth_failure(&probe.stderr) {
            if !resynced_after_auth_failure {
                emit_transition(
                    app,
                    context,
                    OrchestrationState::UploadingSshKeyToVast,
                    "SSH auth failed; re-attaching the existing managed key",
                    Some(format!(
                        "Attempt {attempt}/{}; preserving the private key and syncing its verified public key",
                        context.config.ssh_connect_probe_attempts
                    )),
                    false,
                )
                .await;

                let public_key_path = {
                    let state = context.state.read().await;
                    PathBuf::from(&state.ssh.public_key_path)
                };
                let public_key = fs::read_to_string(&public_key_path).map_err(|error| {
                    AppError::State(format!(
                        "Could not read verified managed SSH public key {}: {error}",
                        public_key_path.display()
                    ))
                })?;
                let uploaded = ssh_service
                    .upload_public_key_if_missing(vast, &public_key_path)
                    .await?;
                if let Err(error) = vast.attach_ssh_key(instance_id, public_key.trim()).await {
                    warn!(
                        instance_id,
                        error = %error,
                        "Could not attach managed SSH key directly to instance"
                    );
                    key_sync_warning = Some(error.to_string());
                }
                context
                    .update_state(|state| {
                        state.ssh.uploaded_to_vast = uploaded || state.ssh.uploaded_to_vast;
                        state.last_error = None;
                    })
                    .await?;

                resynced_after_auth_failure = true;

                if attempt < context.config.ssh_connect_probe_attempts {
                    sleep(context.config.ssh_connect_probe_interval).await;
                    continue;
                }
            }

            if attempt < context.config.ssh_connect_probe_attempts {
                sleep(context.config.ssh_connect_probe_interval).await;
                continue;
            }

            let sync_details = key_sync_warning
                .as_deref()
                .map(|warning| format!(" Direct instance key attachment also failed: {warning}."))
                .unwrap_or_default();
            return Err(AppError::Provisioning(format!(
                "SSH authentication failed for {}@{}:{} after safely re-syncing the existing key. The private key was preserved. Vast VM keys cannot be replaced after creation, so this instance may need to be destroyed and recreated with the current managed key.{} stderr: {}",
                remote.ssh_user,
                remote.ssh_host,
                remote.ssh_port,
                sync_details,
                probe.stderr.trim()
            )));
        }

        let mut reservation_suffix = String::new();
        if looks_like_ssh_connectivity_refusal(&probe.stderr) {
            match reservation_snapshot_from_list(vast, instance_id).await {
                Ok(Some(instance)) => {
                    if is_inactive_instance_status(&instance.status) {
                        return Err(AppError::Provisioning(format!(
                            "SSH is still refusing connections and instance {instance_id} is inactive in your account (status: {})",
                            instance.status
                        )));
                    }

                    reservation_suffix = format!(
                        " | reservation check: instance {} still listed as {}",
                        instance.id, instance.status
                    );
                }
                Ok(None) => {
                    return Err(AppError::Provisioning(format!(
                        "SSH is refusing connections and instance {instance_id} is no longer listed under your Vast account reservations"
                    )));
                }
                Err(error) => {
                    reservation_suffix =
                        format!(" | warning: reservation re-check failed ({error})");
                }
            }
        }

        let details = if probe.stderr.trim().is_empty() {
            format!(
                "Attempt {attempt}/{}; ssh -p {} {}@{}; retrying in {}s{}",
                context.config.ssh_connect_probe_attempts,
                remote.ssh_port,
                remote.ssh_user,
                remote.ssh_host,
                context.config.ssh_connect_probe_interval.as_secs(),
                reservation_suffix
            )
        } else {
            format!(
                "Attempt {attempt}/{}; ssh -p {} {}@{}; error: {}; retrying in {}s{}",
                context.config.ssh_connect_probe_attempts,
                remote.ssh_port,
                remote.ssh_user,
                remote.ssh_host,
                probe.stderr.trim(),
                context.config.ssh_connect_probe_interval.as_secs(),
                reservation_suffix
            )
        };

        emit_transition(
            app,
            context,
            OrchestrationState::ConnectingSsh,
            "VM is not yet accepting SSH connections",
            Some(details),
            false,
        )
        .await;

        if attempt < context.config.ssh_connect_probe_attempts {
            sleep(context.config.ssh_connect_probe_interval).await;
        }
    }

    match reservation_snapshot_from_list(vast, instance_id).await {
        Ok(Some(instance)) => Err(AppError::Timeout(format!(
            "Instance never became SSH-connectable after readiness polling (instance status: {})",
            instance.status
        ))),
        Ok(None) => Err(AppError::Provisioning(format!(
            "Instance {instance_id} never became SSH-connectable and is no longer listed under your Vast account reservations"
        ))),
        Err(error) => Err(AppError::Timeout(format!(
            "Instance never became SSH-connectable after readiness polling; final reservation re-check failed: {error}"
        ))),
    }
}

async fn ensure_post_nvidia_reboot(
    app: &AppHandle,
    context: &AppContext,
    vast: &VastApiClient,
    instance: &mut crate::models::vast::VastInstance,
    remote: &mut RemoteExec,
    offer_id: Option<u64>,
) -> AppResult<()> {
    if server_step_is_completed(
        context,
        instance.id,
        ProvisionStepMarker::PostNvidiaRebootCompleted,
    )
    .await
    {
        emit_step_skipped(
            app,
            context,
            OrchestrationState::ConnectingSsh,
            "Skipping post-NVIDIA reboot",
            instance.id,
        )
        .await;
        return Ok(());
    }

    if let Some((old_boot_id, current_boot_id)) =
        remote_post_nvidia_reboot_marker_completed(remote).await?
    {
        emit_transition(
            app,
            context,
            OrchestrationState::ConnectingSsh,
            "Detected completed post-NVIDIA reboot",
            Some(format!(
                "Remote reboot marker shows the instance already rebooted | old_boot_id={} | current_boot_id={}",
                old_boot_id, current_boot_id
            )),
            false,
        )
        .await;

        mark_server_step_completed(
            context,
            instance.id,
            ProvisionStepMarker::PostNvidiaRebootCompleted,
            OrchestrationState::ConnectingSsh,
            &instance.status,
            &instance.ssh_host,
            instance.ssh_port,
            offer_id,
        )
        .await?;

        return Ok(());
    }

    emit_transition(
        app,
        context,
        OrchestrationState::ConnectingSsh,
        "Rebooting instance to recover NVIDIA driver compatibility",
        Some(
            "NVIDIA kernel and userspace driver versions do not match; the instance will disconnect briefly, then auto-reconnect"
                .to_string(),
        ),
        false,
    )
    .await;

    let reboot_output = {
        let remote = remote.clone();
        tokio::task::spawn_blocking(move || {
            remote.ssh(
                "sudo bash -lc 'set -e; mkdir -p /var/lib/noland; old_boot_id=$(cat /proc/sys/kernel/random/boot_id 2>/dev/null || true); printf %s \"$old_boot_id\" > /var/lib/noland/post-nvidia-reboot.old_boot_id; sync /var/lib/noland/post-nvidia-reboot.old_boot_id 2>/dev/null || sync; nohup sh -c \"sleep 2; reboot\" >/dev/null 2>&1 & echo REBOOT_SCHEDULED old_boot_id=$old_boot_id marker=/var/lib/noland/post-nvidia-reboot.old_boot_id'",
                Duration::from_secs(20),
            )
        })
        .await
        .map_err(|error| AppError::Command(format!("join failure: {error}")))??
    };

    if reboot_output.status_code != 0 {
        warn!(
            "Reboot command returned non-zero (continuing): stdout: {} | stderr: {}",
            reboot_output.stdout.trim(),
            reboot_output.stderr.trim()
        );
    }

    let old_boot_id = parse_reboot_marker_value(&reboot_output.stdout, "old_boot_id");
    if let Some(old_boot_id) = old_boot_id.as_deref() {
        info!(old_boot_id = old_boot_id, "Captured boot ID before reboot");
    } else {
        warn!(
            stdout = %reboot_output.stdout.trim(),
            "Could not capture boot ID before reboot; reconnect wait will rely on SSH readiness"
        );
    }

    sleep(Duration::from_secs(8)).await;

    const REBOOT_RECONNECT_ATTEMPTS: usize = 90;
    const REBOOT_RECONNECT_INTERVAL: Duration = Duration::from_secs(10);

    for attempt in 1..=REBOOT_RECONNECT_ATTEMPTS {
        if context.cancel_requested.load(Ordering::SeqCst) {
            return Err(AppError::Cancelled);
        }

        match vast.get_instance(instance.id).await {
            Ok(refreshed) => {
                if !refreshed.public_ip.trim().is_empty() {
                    instance.public_ip = refreshed.public_ip.clone();
                }
                if !refreshed.ssh_host.trim().is_empty() {
                    instance.ssh_host = refreshed.ssh_host.clone();
                }
                if refreshed.ssh_port > 0 {
                    instance.ssh_port = refreshed.ssh_port;
                }
                if !refreshed.status.trim().is_empty() {
                    instance.status = refreshed.status.clone();
                }

                remote.ssh_host = if !instance.public_ip.trim().is_empty() {
                    instance.public_ip.clone()
                } else {
                    instance.ssh_host.clone()
                };
                remote.ssh_port = instance.ssh_port;

                let probe_result = {
                    let remote = remote.clone();
                    tokio::task::spawn_blocking(move || {
                        remote.ssh("echo reboot-online", Duration::from_secs(15))
                    })
                    .await
                    .map_err(|error| {
                        AppError::Command(format!("reboot probe join failure: {error}"))
                    })?
                };
                let probe = match probe_result {
                    Ok(probe) => probe,
                    Err(error) => {
                        emit_transition(
                            app,
                            context,
                            OrchestrationState::ConnectingSsh,
                            "Waiting for SSH after reboot",
                            Some(format!(
                                "Attempt {}/{} | ssh={}:{} | transient error={}",
                                attempt,
                                REBOOT_RECONNECT_ATTEMPTS,
                                remote.ssh_host,
                                remote.ssh_port,
                                error
                            )),
                            false,
                        )
                        .await;
                        if attempt < REBOOT_RECONNECT_ATTEMPTS {
                            sleep(REBOOT_RECONNECT_INTERVAL).await;
                        }
                        continue;
                    }
                };

                if probe.status_code == 0 {
                    let new_boot_id = probe_remote_boot_id(remote).await.ok().flatten();
                    let reboot_confirmed = match (old_boot_id.as_deref(), new_boot_id.as_deref()) {
                        (Some(old), Some(new)) if old != new => true,
                        (Some(old), Some(new)) => {
                            warn!(
                                old_boot_id = old,
                                new_boot_id = new,
                                "SSH is online, but boot ID has not changed yet; instance may not have rebooted or probe raced the reboot"
                            );
                            false
                        }
                        _ => false,
                    };

                    // Wait for systemd to finish booting before continuing.
                    // This probe can hang while the host is still settling after reboot, so timeouts
                    // are treated as transient readiness failures instead of provisioning failures.
                    const SYSTEM_STATE_ATTEMPTS: usize = 30;
                    const SYSTEM_STATE_INTERVAL: Duration = Duration::from_secs(2);
                    let mut system_ready = false;
                    for sys_attempt in 1..=SYSTEM_STATE_ATTEMPTS {
                        let system_state_result = {
                            let remote = remote.clone();
                            tokio::task::spawn_blocking(move || {
                                remote.ssh(
                                    "systemctl is-system-running 2>/dev/null",
                                    Duration::from_secs(10),
                                )
                            })
                            .await
                            .map_err(|error| {
                                AppError::Command(format!(
                                    "system-state probe join failure: {error}"
                                ))
                            })?
                        };

                        let details = match system_state_result {
                            Ok(system_state) => {
                                let state = system_state.stdout.trim();
                                if state == "running" || state == "degraded" {
                                    system_ready = true;
                                    break;
                                }
                                format!(
                                    "system state: {} (status {}, attempt {}/{})",
                                    if state.is_empty() { "unknown" } else { state },
                                    system_state.status_code,
                                    sys_attempt,
                                    SYSTEM_STATE_ATTEMPTS
                                )
                            }
                            Err(error) => {
                                warn!(
                                    sys_attempt = sys_attempt,
                                    error = %error,
                                    "Systemd readiness probe failed after SSH returned; treating as transient post-reboot state"
                                );
                                format!(
                                    "system state probe failed after SSH returned: {} (attempt {}/{})",
                                    error, sys_attempt, SYSTEM_STATE_ATTEMPTS
                                )
                            }
                        };

                        emit_transition(
                            app,
                            context,
                            OrchestrationState::ConnectingSsh,
                            "Waiting for system to finish booting after reboot",
                            Some(format!(
                                "{} | reboot_confirmed={} | old_boot_id={} | new_boot_id={}",
                                details,
                                reboot_confirmed,
                                old_boot_id.as_deref().unwrap_or("unknown"),
                                new_boot_id.as_deref().unwrap_or("unknown")
                            )),
                            false,
                        )
                        .await;
                        sleep(SYSTEM_STATE_INTERVAL).await;
                    }
                    if !system_ready {
                        warn!(
                            reboot_confirmed = reboot_confirmed,
                            old_boot_id = old_boot_id.as_deref().unwrap_or("unknown"),
                            new_boot_id = new_boot_id.as_deref().unwrap_or("unknown"),
                            "System did not reach 'running' state after reboot readiness polling, continuing because SSH is online"
                        );
                    }

                    mark_server_step_completed(
                        context,
                        instance.id,
                        ProvisionStepMarker::PostNvidiaRebootCompleted,
                        OrchestrationState::ConnectingSsh,
                        &instance.status,
                        &instance.ssh_host,
                        instance.ssh_port,
                        offer_id,
                    )
                    .await?;

                    emit_transition(
                        app,
                        context,
                        OrchestrationState::ConnectingSsh,
                        "Instance reboot completed and SSH is back online",
                        Some(format!(
                            "{}:{} (attempt {}/{})",
                            remote.ssh_host, remote.ssh_port, attempt, REBOOT_RECONNECT_ATTEMPTS
                        )),
                        false,
                    )
                    .await;

                    return Ok(());
                }

                emit_transition(
                    app,
                    context,
                    OrchestrationState::ConnectingSsh,
                    "Waiting for SSH after reboot",
                    Some(format!(
                        "Attempt {}/{} | status={} | ssh={}:{} | error={} ",
                        attempt,
                        REBOOT_RECONNECT_ATTEMPTS,
                        instance.status,
                        remote.ssh_host,
                        remote.ssh_port,
                        probe.stderr.trim()
                    )),
                    false,
                )
                .await;
            }
            Err(error) => {
                emit_transition(
                    app,
                    context,
                    OrchestrationState::WaitingForInstance,
                    "Waiting for Vast instance metadata after reboot",
                    Some(format!(
                        "Attempt {}/{} failed to refresh instance {}: {}",
                        attempt, REBOOT_RECONNECT_ATTEMPTS, instance.id, error
                    )),
                    false,
                )
                .await;
            }
        }

        if attempt < REBOOT_RECONNECT_ATTEMPTS {
            sleep(REBOOT_RECONNECT_INTERVAL).await;
        }
    }

    Err(AppError::Timeout(format!(
        "Timed out waiting for instance {} to reconnect after reboot",
        instance.id
    )))
}

async fn remote_post_nvidia_reboot_marker_completed(
    remote: &RemoteExec,
) -> AppResult<Option<(String, String)>> {
    let output = {
        let remote = remote.clone();
        tokio::task::spawn_blocking(move || {
            remote.ssh(
                "sudo bash -lc 'marker=/var/lib/noland/post-nvidia-reboot.old_boot_id; if [ ! -s \"$marker\" ]; then echo POST_NVIDIA_REBOOT_MARKER_MISSING; exit 0; fi; old=$(cat \"$marker\" 2>/dev/null || true); current=$(cat /proc/sys/kernel/random/boot_id 2>/dev/null || true); if [ -n \"$old\" ] && [ -n \"$current\" ] && [ \"$old\" != \"$current\" ]; then echo POST_NVIDIA_REBOOT_CONFIRMED old_boot_id=$old current_boot_id=$current; else echo POST_NVIDIA_REBOOT_NOT_CONFIRMED old_boot_id=$old current_boot_id=$current; fi'",
                Duration::from_secs(8),
            )
        })
        .await
        .map_err(|error| {
            AppError::Command(format!(
                "post-NVIDIA reboot marker probe join failure: {error}"
            ))
        })??
    };

    if output.status_code != 0 {
        warn!(
            status_code = output.status_code,
            stdout = %output.stdout.trim(),
            stderr = %output.stderr.trim(),
            "Post-NVIDIA reboot marker probe returned non-zero; continuing with normal reboot flow"
        );
        return Ok(None);
    }

    if !output.stdout.contains("POST_NVIDIA_REBOOT_CONFIRMED") {
        return Ok(None);
    }

    let old_boot_id = parse_reboot_marker_value(&output.stdout, "old_boot_id");
    let current_boot_id = parse_reboot_marker_value(&output.stdout, "current_boot_id");
    match (old_boot_id, current_boot_id) {
        (Some(old), Some(current)) => Ok(Some((old, current))),
        _ => Ok(None),
    }
}

async fn probe_remote_boot_id(remote: &RemoteExec) -> AppResult<Option<String>> {
    let output = {
        let remote = remote.clone();
        tokio::task::spawn_blocking(move || {
            remote.ssh(
                "cat /proc/sys/kernel/random/boot_id 2>/dev/null || true",
                Duration::from_secs(8),
            )
        })
        .await
        .map_err(|error| AppError::Command(format!("boot-id probe join failure: {error}")))??
    };

    let boot_id = output.stdout.trim();
    if boot_id.is_empty() {
        Ok(None)
    } else {
        Ok(Some(boot_id.to_string()))
    }
}

fn parse_reboot_marker_value(stdout: &str, key: &str) -> Option<String> {
    stdout
        .split_whitespace()
        .find_map(|part| part.strip_prefix(&format!("{key}=")))
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(ToString::to_string)
}

fn looks_like_ssh_connectivity_refusal(stderr: &str) -> bool {
    let normalized = stderr.to_ascii_lowercase();
    normalized.contains("connection refused")
        || normalized.contains("connection reset")
        || normalized.contains("connection timed out")
        || normalized.contains("no route to host")
}

fn looks_like_ssh_auth_failure(stderr: &str) -> bool {
    let normalized = stderr.to_ascii_lowercase();
    normalized.contains("permission denied (publickey)")
        || normalized.contains("permission denied")
        || normalized.contains("publickey")
        || normalized.contains("too many authentication failures")
        || normalized.contains("sign_and_send_pubkey")
        || normalized.contains("agent refused operation")
        || normalized.contains("no supported authentication methods available")
}

fn is_inactive_instance_status(status: &str) -> bool {
    let normalized = status.to_ascii_lowercase();
    normalized.contains("destroy")
        || normalized.contains("stopped")
        || normalized.contains("exited")
}

async fn reservation_snapshot_from_list(
    vast: &VastApiClient,
    instance_id: u64,
) -> AppResult<Option<crate::models::vast::VastInstance>> {
    Ok(vast
        .list_instances()
        .await?
        .into_iter()
        .find(|candidate| candidate.id == instance_id))
}

async fn verify_instance_reserved_in_account(
    app: &AppHandle,
    context: &AppContext,
    vast: &VastApiClient,
    instance_id: u64,
    offer_id: Option<u64>,
) -> AppResult<crate::models::vast::VastInstance> {
    const VERIFY_ATTEMPTS: usize = 6;
    const VERIFY_RETRY_DELAY: Duration = Duration::from_secs(5);

    emit_transition(
        app,
        context,
        OrchestrationState::VerifyingReservation,
        "Verifying reservation ownership in Vast account",
        Some(format!("Checking instance {instance_id}")),
        false,
    )
    .await;

    let mut last_get_instance_snapshot: Option<crate::models::vast::VastInstance> = None;
    let mut last_lookup_error: Option<String> = None;
    for attempt in 1..=VERIFY_ATTEMPTS {
        ensure_not_cancelled(context)?;

        match vast.get_instance(instance_id).await {
            Ok(snapshot) => {
                last_get_instance_snapshot = Some(snapshot);
                last_lookup_error = None;
            }
            Err(AppError::NotFound(_)) => {
                last_get_instance_snapshot = None;
                last_lookup_error = Some(format!(
                    "get_instance did not find instance {} on attempt {}/{}",
                    instance_id, attempt, VERIFY_ATTEMPTS
                ));
            }
            Err(error) => {
                last_lookup_error = Some(format!(
                    "get_instance lookup failed on attempt {}/{}: {}",
                    attempt, VERIFY_ATTEMPTS, error
                ));
            }
        }

        let listed = reservation_snapshot_from_list(vast, instance_id).await?;
        if let Some(mut instance) = listed {
            if let Some(snapshot) = last_get_instance_snapshot
                .as_ref()
                .filter(|snapshot| snapshot.id == instance_id)
            {
                if !instance.has_runtime_metadata() {
                    instance.image_runtype = snapshot.image_runtype.clone();
                    instance.vm = snapshot.vm;
                } else if snapshot.has_runtime_metadata()
                    && snapshot.execution_backend() != instance.execution_backend()
                {
                    instance.image_runtype = "conflicting Vast runtime metadata".into();
                    instance.vm = None;
                }
            }
            let execution_backend = instance.execution_backend();

            if is_inactive_instance_status(&instance.status) {
                return Err(AppError::Provisioning(format!(
                    "Instance {instance_id} exists in your account but is not active (status: {})",
                    instance.status
                )));
            }

            let status = instance.status.clone();
            let ssh_host = instance.ssh_host.clone();
            let ssh_port = instance.ssh_port;
            let ssh_command = instance.ssh_command.clone();
            context
                .update_state(move |state| {
                    state.instance.instance_id = Some(instance_id);
                    state.instance.execution_backend = execution_backend;
                    state.instance.offer_id = offer_id.or(state.instance.offer_id);
                    state.instance.status = status.clone();
                    state.instance.ssh_host = ssh_host.clone();
                    state.instance.ssh_port = ssh_port;
                    state.instance.ssh_user = context.config.ssh_user.clone();
                    state.instance.ssh_command = ssh_command.clone();
                    state.last_error = None;
                })
                .await?;

            ensure_server_record(
                context,
                instance_id,
                offer_id,
                &instance.ssh_host,
                instance.ssh_port,
                &instance.status,
                OrchestrationState::VerifyingReservation,
            )
            .await?;

            emit_transition(
                app,
                context,
                OrchestrationState::VerifyingReservation,
                "Reservation confirmed in your Vast account",
                Some(format!(
                    "Instance {} status {} ssh {}:{}",
                    instance.id, instance.status, instance.ssh_host, instance.ssh_port
                )),
                false,
            )
            .await;

            return Ok(instance);
        }

        if attempt < VERIFY_ATTEMPTS {
            let mut details = format!(
                "Attempt {attempt}/{VERIFY_ATTEMPTS}; retrying in {}s",
                VERIFY_RETRY_DELAY.as_secs()
            );
            if let Some(lookup_error) = &last_lookup_error {
                details.push_str(" | ");
                details.push_str(lookup_error);
            }

            emit_transition(
                app,
                context,
                OrchestrationState::VerifyingReservation,
                "Instance not yet visible in your reserved instances list",
                Some(details),
                false,
            )
            .await;
            sleep(VERIFY_RETRY_DELAY).await;
        }
    }

    let base_diagnostic = if let Some(snapshot) = last_get_instance_snapshot {
        format!(
            "Direct lookup saw status '{}' at {}:{} but it never appeared in the reserved instances list",
            snapshot.status, snapshot.ssh_host, snapshot.ssh_port
        )
    } else {
        "Direct lookup by id also did not return this instance".to_string()
    };

    let diagnostic = if let Some(lookup_error) = last_lookup_error {
        format!("{} | Last lookup detail: {}", base_diagnostic, lookup_error)
    } else {
        base_diagnostic
    };

    Err(AppError::Provisioning(format!(
        "Instance {instance_id} was not confirmed under your Vast account reservations after {VERIFY_ATTEMPTS} checks. {diagnostic}"
    )))
}

fn summarize_verification_output(output: &str) -> String {
    const MAX_LINES: usize = 18;
    const MAX_CHARS: usize = 2200;

    let mut collected = String::new();
    let mut lines = 0usize;

    for line in output.lines() {
        if lines >= MAX_LINES || collected.len() >= MAX_CHARS {
            break;
        }

        collected.push_str(line);
        collected.push('\n');
        lines += 1;
    }

    if output.lines().count() > MAX_LINES || output.len() > MAX_CHARS {
        collected.push_str("... (verification output truncated)");
    }

    if collected.trim().is_empty() {
        "Audio profile applied. Verification output was empty.".to_string()
    } else {
        collected
    }
}

#[derive(Clone, Copy)]
pub(crate) enum ProvisionStepMarker {
    SshKeyReady,
    SshKeyUploadedToVast,
    InstanceCreated,
    InstanceReady,
    SshConnected,
    NvidiaHeadlessConfigured,
    PostNvidiaRebootCompleted,
    SunshineConfigured,
    LowLatencyAudioConfigured,
    WireguardConfigured,
    MicReceiverInstalled,
    MoonlightConfigured,
    AwaitingPairPin,
    PairingCompleted,
}

fn step_completed(steps: &ProvisionedServerSteps, step: ProvisionStepMarker) -> bool {
    match step {
        ProvisionStepMarker::SshKeyReady => steps.ssh_key_ready,
        ProvisionStepMarker::SshKeyUploadedToVast => steps.ssh_key_uploaded_to_vast,
        ProvisionStepMarker::InstanceCreated => steps.instance_created,
        ProvisionStepMarker::InstanceReady => steps.instance_ready,
        ProvisionStepMarker::SshConnected => steps.ssh_connected,
        ProvisionStepMarker::NvidiaHeadlessConfigured => steps.nvidia_headless_configured,
        ProvisionStepMarker::PostNvidiaRebootCompleted => steps.post_nvidia_reboot_completed,
        ProvisionStepMarker::SunshineConfigured => steps.sunshine_configured,
        ProvisionStepMarker::LowLatencyAudioConfigured => steps.low_latency_audio_configured,
        ProvisionStepMarker::MicReceiverInstalled => steps.mic_receiver_installed,
        ProvisionStepMarker::WireguardConfigured => steps.wireguard_configured,
        ProvisionStepMarker::MoonlightConfigured => steps.moonlight_configured,
        ProvisionStepMarker::AwaitingPairPin => steps.awaiting_pair_pin,
        ProvisionStepMarker::PairingCompleted => steps.pairing_completed,
    }
}

fn set_step_completed(steps: &mut ProvisionedServerSteps, step: ProvisionStepMarker, value: bool) {
    match step {
        ProvisionStepMarker::SshKeyReady => steps.ssh_key_ready = value,
        ProvisionStepMarker::SshKeyUploadedToVast => steps.ssh_key_uploaded_to_vast = value,
        ProvisionStepMarker::InstanceCreated => steps.instance_created = value,
        ProvisionStepMarker::InstanceReady => steps.instance_ready = value,
        ProvisionStepMarker::SshConnected => steps.ssh_connected = value,
        ProvisionStepMarker::NvidiaHeadlessConfigured => steps.nvidia_headless_configured = value,
        ProvisionStepMarker::PostNvidiaRebootCompleted => {
            steps.post_nvidia_reboot_completed = value
        }
        ProvisionStepMarker::SunshineConfigured => steps.sunshine_configured = value,
        ProvisionStepMarker::LowLatencyAudioConfigured => {
            steps.low_latency_audio_configured = value
        }
        ProvisionStepMarker::MicReceiverInstalled => steps.mic_receiver_installed = value,
        ProvisionStepMarker::WireguardConfigured => steps.wireguard_configured = value,
        ProvisionStepMarker::MoonlightConfigured => steps.moonlight_configured = value,
        ProvisionStepMarker::AwaitingPairPin => steps.awaiting_pair_pin = value,
        ProvisionStepMarker::PairingCompleted => steps.pairing_completed = value,
    }
}

/// Determines the resume step for an existing instance based on saved progress
fn determine_resume_step(steps: &ProvisionedServerSteps) -> (OrchestrationState, String) {
    if steps.post_provision_completed {
        (
            OrchestrationState::Ready,
            "Resuming: Post-provision setup already completed".to_string(),
        )
    } else if steps.pairing_completed {
        (
            OrchestrationState::Ready,
            "Resuming: Pairing done, pending post-provision setup".to_string(),
        )
    } else if steps.awaiting_pair_pin {
        (
            OrchestrationState::AwaitingPairPin,
            "Resuming: Awaiting pairing PIN".to_string(),
        )
    } else if steps.moonlight_configured {
        (
            OrchestrationState::ConfiguringMoonlight,
            "Resuming: Moonlight configured, need pairing".to_string(),
        )
    } else if steps.mic_receiver_installed {
        (
            OrchestrationState::ConfiguringWireGuard,
            "Resuming: Remote microphone receiver installed, continuing post-WireGuard setup"
                .to_string(),
        )
    } else if steps.wireguard_configured {
        (
            OrchestrationState::ConfiguringWireGuard,
            "Resuming: WireGuard configured, installing remote microphone receiver".to_string(),
        )
    } else if steps.low_latency_audio_configured {
        (
            OrchestrationState::ConfiguringSunshine,
            "Resuming: Starting from WireGuard setup".to_string(),
        )
    } else if steps.sunshine_configured {
        (
            OrchestrationState::ConfiguringSunshine,
            "Resuming: Sunshine configured, continue setup".to_string(),
        )
    } else if steps.nvidia_headless_configured {
        (
            OrchestrationState::ConfiguringNvidiaHeadless,
            "Resuming: Starting from NVIDIA setup".to_string(),
        )
    } else if steps.ssh_connected {
        (
            OrchestrationState::ConnectingSsh,
            "Resuming: SSH connected, starting remote config".to_string(),
        )
    } else if steps.instance_ready {
        (
            OrchestrationState::WaitingForInstance,
            "Resuming: Instance ready, waiting for SSH".to_string(),
        )
    } else if steps.instance_created {
        (
            OrchestrationState::CreatingInstance,
            "Resuming: Instance created, waiting for ready state".to_string(),
        )
    } else {
        (
            OrchestrationState::CreatingInstance,
            "Starting provisioning from beginning".to_string(),
        )
    }
}

async fn hydrate_state_from_server_record(
    context: &AppContext,
    instance_id: u64,
    include_instance_metadata: bool,
) -> AppResult<bool> {
    let record = {
        let snapshot = context.state.read().await;
        snapshot
            .provisioned_servers
            .iter()
            .find(|record| record.instance_id == instance_id)
            .cloned()
    };

    let Some(record) = record else {
        return Ok(false);
    };

    let offer_id = record.offer_id;
    let status = record.status.clone();
    let ssh_host = record.ssh_host.clone();
    let ssh_port = record.ssh_port;
    let ssh_command = record.ssh_command.clone();
    let wireguard_server_ip = record.wireguard_server_ip.clone();
    let wireguard_client_ip = record.wireguard_client_ip.clone();
    let wireguard_server_public_key = record.wireguard_server_public_key.clone();
    let wireguard_client_public_key = record.wireguard_client_public_key.clone();
    let wireguard_config_path = record.wireguard_config_path.clone();
    let sunshine_configured = record.steps.sunshine_configured;
    let moonlight_configured = record.steps.moonlight_configured || record.steps.pairing_completed;
    let moonlight_host_address = if !record.moonlight_host_address.trim().is_empty() {
        record.moonlight_host_address.clone()
    } else {
        wireguard_server_ip.clone()
    };

    context
        .update_state(move |state| {
            state.instance.instance_id = Some(instance_id);
            state.instance.desktop_username = record.desktop_username.clone();
            if include_instance_metadata {
                state.instance.offer_id = offer_id;
                state.instance.execution_backend = record.execution_backend;
                state.instance.machine_id = record.machine_id.clone();
                state.instance.feedback_session_id = record.feedback_session_id.clone();
                state.instance.feedback_journal_ref = record.feedback_journal_ref.clone();
                if !status.is_empty() {
                    state.instance.status = status.clone();
                }
                if !ssh_host.is_empty() {
                    state.instance.ssh_host = ssh_host.clone();
                }
                if ssh_port > 0 {
                    state.instance.ssh_port = ssh_port;
                }
                if !ssh_command.is_empty() {
                    state.instance.ssh_command = ssh_command.clone();
                }
            }

            state.wireguard.server_ip = wireguard_server_ip.clone();
            state.wireguard.client_ip = wireguard_client_ip.clone();
            state.wireguard.server_public_key = wireguard_server_public_key.clone();
            state.wireguard.client_public_key = wireguard_client_public_key.clone();
            state.wireguard.config_path = wireguard_config_path.clone();
            state.connection_provider = ConnectionProvider::Wireguard;
            state.sunshine.configured = sunshine_configured;
            state.moonlight.configured = moonlight_configured;
            state.moonlight.host_address = moonlight_host_address.clone();
        })
        .await?;

    Ok(true)
}

async fn load_wireguard_result_from_server_record(
    context: &AppContext,
    instance_id: u64,
) -> Option<WireGuardProvisionResult> {
    let snapshot = context.state.read().await;
    let record = snapshot
        .provisioned_servers
        .iter()
        .find(|record| record.instance_id == instance_id)?;

    if record.wireguard_server_ip.trim().is_empty() {
        return None;
    }

    Some(WireGuardProvisionResult {
        server_ip: record.wireguard_server_ip.clone(),
        client_ip: record.wireguard_client_ip.clone(),
        server_public_key: record.wireguard_server_public_key.clone(),
        client_public_key: record.wireguard_client_public_key.clone(),
        client_config_path: PathBuf::from(record.wireguard_config_path.clone()),
    })
}

async fn persist_wireguard_result_for_server(
    context: &AppContext,
    instance_id: u64,
    result: &WireGuardProvisionResult,
) -> AppResult<()> {
    let server_ip = result.server_ip.clone();
    let client_ip = result.client_ip.clone();
    let server_public_key = result.server_public_key.clone();
    let client_public_key = result.client_public_key.clone();
    let config_path = result.client_config_path.display().to_string();

    context
        .update_state(|app_state| {
            let index = app_state
                .provisioned_servers
                .iter()
                .position(|record| record.instance_id == instance_id)
                .unwrap_or_else(|| {
                    app_state
                        .provisioned_servers
                        .push(ProvisionedServerState::new(instance_id));
                    app_state.provisioned_servers.len() - 1
                });
            let record = &mut app_state.provisioned_servers[index];

            record.wireguard_server_ip = server_ip.clone();
            record.wireguard_client_ip = client_ip.clone();
            record.wireguard_server_public_key = server_public_key.clone();
            record.wireguard_client_public_key = client_public_key.clone();
            record.wireguard_config_path = config_path.clone();
        })
        .await?;

    Ok(())
}

async fn clear_server_steps(
    context: &AppContext,
    instance_id: u64,
    steps: &[ProvisionStepMarker],
) -> AppResult<()> {
    let steps_to_clear = steps.to_vec();

    context
        .update_state(move |app_state| {
            if let Some(record) = app_state
                .provisioned_servers
                .iter_mut()
                .find(|record| record.instance_id == instance_id)
            {
                for step in &steps_to_clear {
                    set_step_completed(&mut record.steps, *step, false);
                }
            }
        })
        .await?;

    Ok(())
}

async fn ensure_server_record(
    context: &AppContext,
    instance_id: u64,
    offer_id: Option<u64>,
    ssh_host: &str,
    ssh_port: u16,
    status: &str,
    state: OrchestrationState,
) -> AppResult<()> {
    let ssh_host = ssh_host.to_string();
    let status = status.to_string();

    // Get ssh_command from current instance state
    let (ssh_command, desktop_username, hourly_price, compute_hourly_price, storage_hourly_price) = {
        let snapshot = context.state.read().await;
        (
            snapshot.instance.ssh_command.clone(),
            snapshot.instance.desktop_username.clone(),
            snapshot.instance.hourly_price,
            snapshot.instance.compute_hourly_price,
            snapshot.instance.storage_hourly_price,
        )
    };

    context
        .update_state(|app_state| {
            let index = app_state
                .provisioned_servers
                .iter()
                .position(|record| record.instance_id == instance_id)
                .unwrap_or_else(|| {
                    app_state
                        .provisioned_servers
                        .push(ProvisionedServerState::new(instance_id));
                    app_state.provisioned_servers.len() - 1
                });
            let record = &mut app_state.provisioned_servers[index];

            record.offer_id = offer_id.or(record.offer_id);
            if app_state.instance.instance_id == Some(instance_id) {
                record.execution_backend = app_state.instance.execution_backend;
                if desktop_username.is_some() {
                    record.desktop_username = desktop_username.clone();
                }
                if app_state.instance.machine_id.is_some() {
                    record.machine_id = app_state.instance.machine_id.clone();
                }
                record.feedback_session_id = app_state.instance.feedback_session_id.clone();
                record.feedback_journal_ref = app_state.instance.feedback_journal_ref.clone();
            }
            if !ssh_host.is_empty() {
                record.ssh_host = ssh_host.clone();
            }
            if ssh_port > 0 {
                record.ssh_port = ssh_port;
            }
            if !status.is_empty() {
                record.status = status.clone();
            }
            if !ssh_command.is_empty() {
                record.ssh_command = ssh_command.clone();
            }
            if hourly_price > 0.0 {
                record.hourly_price = hourly_price;
            }
            if compute_hourly_price > 0.0 {
                record.compute_hourly_price = compute_hourly_price;
            }
            if storage_hourly_price > 0.0 {
                record.storage_hourly_price = storage_hourly_price;
            }
            record.last_state = state;
            record.last_error = None;
        })
        .await?;

    Ok(())
}

async fn desktop_user_for_instance(context: &AppContext, instance_id: u64) -> String {
    let state = context.state.read().await;
    sanitize_ssh_user(
        &state
            .provisioned_servers
            .iter()
            .find(|server| server.instance_id == instance_id)
            .and_then(|server| server.desktop_username.as_deref())
            .unwrap_or(&context.config.audio_target_user),
    )
}

async fn server_step_is_completed(
    context: &AppContext,
    instance_id: u64,
    step: ProvisionStepMarker,
) -> bool {
    let snapshot = context.state.read().await;
    snapshot
        .provisioned_servers
        .iter()
        .find(|record| record.instance_id == instance_id)
        .map(|record| step_completed(&record.steps, step))
        .unwrap_or(false)
}

// These checkpoints are awaited many times inside the large provisioning
// state machines. Keep their futures out of every caller's debug poll frame.
pub(crate) fn mark_server_step_completed<'a>(
    context: &'a AppContext,
    instance_id: u64,
    step: ProvisionStepMarker,
    state: OrchestrationState,
    status: &'a str,
    ssh_host: &'a str,
    ssh_port: u16,
    offer_id: Option<u64>,
) -> impl Future<Output = AppResult<()>> + 'a {
    boxed_stage(move || {
        mark_server_step_completed_inner(
            context,
            instance_id,
            step,
            state,
            status,
            ssh_host,
            ssh_port,
            offer_id,
        )
    })
}

async fn mark_server_step_completed_inner(
    context: &AppContext,
    instance_id: u64,
    step: ProvisionStepMarker,
    state: OrchestrationState,
    status: &str,
    ssh_host: &str,
    ssh_port: u16,
    offer_id: Option<u64>,
) -> AppResult<()> {
    let status = status.to_string();
    let ssh_host = ssh_host.to_string();

    context
        .update_state(|app_state| {
            let index = app_state
                .provisioned_servers
                .iter()
                .position(|record| record.instance_id == instance_id)
                .unwrap_or_else(|| {
                    app_state
                        .provisioned_servers
                        .push(ProvisionedServerState::new(instance_id));
                    app_state.provisioned_servers.len() - 1
                });
            let record = &mut app_state.provisioned_servers[index];

            record.offer_id = offer_id.or(record.offer_id);
            if !status.is_empty() {
                record.status = status.clone();
            }
            if !ssh_host.is_empty() {
                record.ssh_host = ssh_host.clone();
            }
            if ssh_port > 0 {
                record.ssh_port = ssh_port;
            }
            record.last_state = state;
            record.last_error = None;
            set_step_completed(&mut record.steps, step, true);
        })
        .await?;

    Ok(())
}

async fn mark_server_error(
    context: &AppContext,
    instance_id: Option<u64>,
    error_message: &str,
) -> AppResult<()> {
    let Some(instance_id) = instance_id else {
        return Ok(());
    };

    let message = error_message.to_string();
    context
        .update_state(|app_state| {
            if let Some(record) = app_state
                .provisioned_servers
                .iter_mut()
                .find(|record| record.instance_id == instance_id)
            {
                record.last_state = OrchestrationState::Error;
                record.last_error = Some(message.clone());
            }
        })
        .await?;

    Ok(())
}

async fn emit_step_skipped(
    app: &AppHandle,
    context: &AppContext,
    state: OrchestrationState,
    message: &str,
    instance_id: u64,
) {
    emit_transition(
        app,
        context,
        state,
        message,
        Some(format!(
            "Step already applied for instance {}. Skipping.",
            instance_id
        )),
        false,
    )
    .await;
}

async fn bind_provisioning_target(context: &AppContext, instance_id: u64) -> AppResult<()> {
    let _provisioning = context.orchestration_guard.lock().await;
    super::instance_lifecycle::InstanceLifecycleService::ensure_not_destroying(instance_id)?;
    context
        .provisioning_instance_id
        .store(instance_id, Ordering::SeqCst);
    Ok(())
}

fn ensure_not_cancelled(context: &AppContext) -> AppResult<()> {
    if context.cancel_requested.load(Ordering::SeqCst) {
        return Err(AppError::Cancelled);
    }

    Ok(())
}

fn ensure_private_key_path_exists(path: &Path) -> AppResult<()> {
    if path.exists() {
        return Ok(());
    }

    Err(AppError::State(format!(
        "SSH private key not found at {}",
        path.display()
    )))
}

fn sanitize_ssh_user(value: &str) -> String {
    value
        .trim()
        .trim_matches('"')
        .trim_matches('\'')
        .to_string()
}

fn emit_transition<'a>(
    app: &'a AppHandle,
    context: &'a AppContext,
    state: OrchestrationState,
    message: &'a str,
    details: Option<String>,
    is_error: bool,
) -> impl Future<Output = ()> + 'a {
    boxed_stage(move || emit_transition_inner(app, context, state, message, details, is_error))
}

async fn emit_transition_inner(
    app: &AppHandle,
    context: &AppContext,
    state: OrchestrationState,
    message: &str,
    details: Option<String>,
    is_error: bool,
) {
    let persisted_error_message = if is_error {
        Some(details.as_deref().unwrap_or(message).to_string())
    } else {
        None
    };

    if let Err(error) = context
        .update_state(|current| {
            current.orchestration_state = state;
            if is_error {
                current.last_error = persisted_error_message.clone();
            } else if current.last_error.as_deref() == Some(message) {
                current.last_error = None;
            }

            if let Some(instance_id) = current.instance.instance_id {
                if let Some(record) = current
                    .provisioned_servers
                    .iter_mut()
                    .find(|record| record.instance_id == instance_id)
                {
                    record.last_state = state;
                    if is_error {
                        record.last_error = persisted_error_message.clone();
                    } else if record.last_error.as_deref() == Some(message) {
                        record.last_error = None;
                    }
                }
            }
        })
        .await
    {
        warn!("could not persist orchestration transition: {error}");
    }

    let event = if is_error {
        ProvisioningEvent::error(state, message, details)
    } else {
        ProvisioningEvent::info(state, message, details)
    };

    context.emit_progress(app, event).await;
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        models::app_state::{ExecutionBackend, PersistedAppState},
        services::{app_config::AppConfig, state_store::JsonStateStore},
    };
    use std::sync::Arc;
    use tempfile::TempDir;
    use tokio::sync::oneshot;

    #[test]
    fn transition_checkpoints_do_not_embed_state_snapshots() {
        fn future_size<F: Future>(
            _: impl FnOnce(
                &'static AppHandle,
                &'static AppContext,
                OrchestrationState,
                &'static str,
                Option<String>,
                bool,
            ) -> F,
        ) -> usize {
            std::mem::size_of::<F>()
        }

        // Inspect the return type without constructing an app or loading state.
        assert!(future_size(emit_transition) < 1024);
    }

    #[test]
    fn server_step_checkpoints_do_not_embed_state_snapshots() {
        fn future_size<F: Future>(
            _: impl FnOnce(
                &'static AppContext,
                u64,
                ProvisionStepMarker,
                OrchestrationState,
                &'static str,
                &'static str,
                u16,
                Option<u64>,
            ) -> F,
        ) -> usize {
            std::mem::size_of::<F>()
        }

        assert!(future_size(mark_server_step_completed) < 1024);
    }

    fn test_context(root: &TempDir, state: PersistedAppState) -> AppContext {
        let mut config = AppConfig::default();
        config.vast_base_url = "http://127.0.0.1:1".into();
        let store = Arc::new(JsonStateStore::new(
            root.path().join("app-data").join("state.json"),
            config.state_schema_version,
        ));
        let mut context = AppContext::new(config, store, state);
        context.http_client = reqwest::Client::builder().no_proxy().build().unwrap();
        context
    }

    #[tokio::test]
    async fn be_s02_f004_t002_current_stage_finishes_before_cancellation_blocks_next_stage() {
        let root = tempfile::tempdir().unwrap();
        let context = test_context(&root, PersistedAppState::default());
        let stage_context = context.clone();
        let current_stage_finished = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let finished_for_task = current_stage_finished.clone();
        let next_stage_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let next_for_task = next_stage_calls.clone();
        let (started_tx, started_rx) = oneshot::channel();
        let (release_tx, release_rx) = oneshot::channel();

        let task = tokio::spawn(async move {
            ensure_not_cancelled(&stage_context)?;
            started_tx.send(()).expect("test is waiting for this stage");
            release_rx.await.expect("test releases the held stage");
            finished_for_task.store(true, Ordering::SeqCst);
            ensure_not_cancelled(&stage_context)?;
            next_for_task.fetch_add(1, Ordering::SeqCst);
            Ok::<_, AppError>(())
        });

        started_rx
            .await
            .expect("the current stage reached its barrier");
        context.cancel_requested.store(true, Ordering::SeqCst);
        context.cancel_requested.store(true, Ordering::SeqCst);
        release_tx.send(()).expect("held stage is released");
        let result = task.await.expect("stage task completes");

        assert!(current_stage_finished.load(Ordering::SeqCst));
        assert!(matches!(result, Err(AppError::Cancelled)));
        assert_eq!(next_stage_calls.load(Ordering::SeqCst), 0);
        assert!(
            context.cancel_requested.load(Ordering::SeqCst),
            "repeated stop requests preserve the cancellation flag"
        );
    }

    #[test]
    fn be_s02_f004_t003_maps_checkpoint_rows_to_exact_resume_states_and_messages() {
        let cases = [
            (
                "V01",
                ProvisionedServerSteps::default(),
                OrchestrationState::CreatingInstance,
                "Starting provisioning from beginning",
            ),
            (
                "V02",
                ProvisionedServerSteps {
                    instance_created: true,
                    ..Default::default()
                },
                OrchestrationState::CreatingInstance,
                "Resuming: Instance created, waiting for ready state",
            ),
            (
                "V03",
                ProvisionedServerSteps {
                    instance_ready: true,
                    ..Default::default()
                },
                OrchestrationState::WaitingForInstance,
                "Resuming: Instance ready, waiting for SSH",
            ),
            (
                "V04",
                ProvisionedServerSteps {
                    ssh_connected: true,
                    ..Default::default()
                },
                OrchestrationState::ConnectingSsh,
                "Resuming: SSH connected, starting remote config",
            ),
            (
                "V05",
                ProvisionedServerSteps {
                    nvidia_headless_configured: true,
                    ..Default::default()
                },
                OrchestrationState::ConfiguringNvidiaHeadless,
                "Resuming: Starting from NVIDIA setup",
            ),
            (
                "V06",
                ProvisionedServerSteps {
                    sunshine_configured: true,
                    ..Default::default()
                },
                OrchestrationState::ConfiguringSunshine,
                "Resuming: Sunshine configured, continue setup",
            ),
            (
                "V07",
                ProvisionedServerSteps {
                    wireguard_configured: true,
                    ..Default::default()
                },
                OrchestrationState::ConfiguringWireGuard,
                "Resuming: WireGuard configured, installing remote microphone receiver",
            ),
            (
                "V08",
                ProvisionedServerSteps {
                    awaiting_pair_pin: true,
                    ..Default::default()
                },
                OrchestrationState::AwaitingPairPin,
                "Resuming: Awaiting pairing PIN",
            ),
            (
                "V09",
                ProvisionedServerSteps {
                    pairing_completed: true,
                    ..Default::default()
                },
                OrchestrationState::Ready,
                "Resuming: Pairing done, pending post-provision setup",
            ),
            (
                "V10",
                ProvisionedServerSteps {
                    post_provision_completed: true,
                    ..Default::default()
                },
                OrchestrationState::Ready,
                "Resuming: Post-provision setup already completed",
            ),
        ];

        for (variant, steps, expected_state, expected_message) in cases {
            let (state, message) = determine_resume_step(&steps);
            assert_eq!(
                state, expected_state,
                "BE-S02-F004-T003-{variant}: resume state"
            );
            assert_eq!(
                message, expected_message,
                "BE-S02-F004-T003-{variant}: exact resume message"
            );
        }
    }

    #[tokio::test]
    async fn be_s02_f004_t003_hydrates_only_the_requested_server_record() {
        let root = tempfile::tempdir().unwrap();
        let mut requested = ProvisionedServerState::new(42);
        requested.execution_backend = Some(ExecutionBackend::Kvm);
        requested.machine_id = Some("synthetic-machine-42".into());
        requested.offer_id = Some(420);
        requested.status = "running-42".into();
        requested.ssh_host = "host-42.invalid".into();
        requested.ssh_port = 2242;
        requested.ssh_command = "ssh synthetic-42".into();
        requested.wireguard_server_ip = "10.42.0.1".into();
        requested.wireguard_client_ip = "10.42.0.2".into();
        requested.wireguard_server_public_key = "server-key-42".into();
        requested.wireguard_client_public_key = "client-key-42".into();
        requested.wireguard_config_path = "/synthetic/42.conf".into();
        requested.moonlight_host_address = "moonlight-42.invalid".into();
        requested.steps.sunshine_configured = true;
        requested.steps.moonlight_configured = true;
        let mut unrelated = ProvisionedServerState::new(43);
        unrelated.execution_backend = Some(ExecutionBackend::Docker);
        unrelated.machine_id = Some("synthetic-machine-43".into());
        unrelated.offer_id = Some(430);
        unrelated.ssh_host = "host-43.invalid".into();
        unrelated.wireguard_server_ip = "10.43.0.1".into();
        unrelated.wireguard_config_path = "/synthetic/43.conf".into();

        let mut initial = PersistedAppState::default();
        initial.instance.instance_id = Some(999);
        initial.instance.machine_id = Some("stale-instance".into());
        initial.provisioned_servers = vec![unrelated.clone(), requested.clone()];
        let context = test_context(&root, initial.clone());
        context.state_store.save_state(&initial).await.unwrap();

        assert!(hydrate_state_from_server_record(&context, 42, true)
            .await
            .unwrap());
        let actual = context.load_state().await;
        assert_eq!(actual.instance.instance_id, Some(42));
        assert_eq!(
            actual.instance.execution_backend,
            Some(ExecutionBackend::Kvm)
        );
        assert_eq!(
            actual.instance.machine_id.as_deref(),
            Some("synthetic-machine-42")
        );
        assert_eq!(actual.instance.offer_id, Some(420));
        assert_eq!(actual.instance.status, "running-42");
        assert_eq!(actual.instance.ssh_host, "host-42.invalid");
        assert_eq!(actual.instance.ssh_port, 2242);
        assert_eq!(actual.instance.ssh_command, "ssh synthetic-42");
        assert_eq!(actual.wireguard.server_ip, "10.42.0.1");
        assert_eq!(actual.wireguard.client_ip, "10.42.0.2");
        assert_eq!(actual.wireguard.server_public_key, "server-key-42");
        assert_eq!(actual.wireguard.client_public_key, "client-key-42");
        assert_eq!(actual.wireguard.config_path, "/synthetic/42.conf");
        assert!(actual.sunshine.configured);
        assert!(actual.moonlight.configured);
        assert_eq!(actual.moonlight.host_address, "moonlight-42.invalid");
        assert_eq!(actual.provisioned_servers.len(), 2);
        assert_eq!(actual.provisioned_servers[0].instance_id, 43);
        assert_eq!(
            actual.provisioned_servers[0].machine_id.as_deref(),
            Some("synthetic-machine-43")
        );

        let reloaded = context.state_store.load_state().await.unwrap();
        assert_eq!(reloaded.instance.instance_id, Some(42));
        assert_eq!(reloaded.instance.offer_id, Some(420));
        assert_eq!(reloaded.wireguard.server_ip, "10.42.0.1");
        assert_eq!(reloaded.provisioned_servers[0].instance_id, 43);
        assert_eq!(
            reloaded.provisioned_servers[0].wireguard_server_ip,
            "10.43.0.1"
        );
    }
}
