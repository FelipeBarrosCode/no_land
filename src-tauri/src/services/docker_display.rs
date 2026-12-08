//! Display/service controls for an already provisioned, pinned Docker rental.
//! No provisioning, pairing, SSH trust enrollment, or host/container reboot.
use std::{
    future::Future,
    path::Path,
    process::Stdio,
    sync::atomic::{AtomicBool, Ordering},
    time::Duration,
};

use base64::{engine::general_purpose::STANDARD, Engine as _};
use serde::Deserialize;
use serde_json::Value;
use sha2::{Digest, Sha256};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};

use super::{
    app_context::AppContext,
    display_profile::{DisplayModeSpec, DisplayProfile},
    docker_play,
    instance_lifecycle::InstanceLifecycleService,
    remote_display::{ApplyDisplayModeResult, InstanceDisplayStatus},
    remote_exec::RemoteExec,
    runtime_backend::require_docker_test_build,
    vast_api::VastApiClient,
};
use crate::{
    errors::{AppError, AppResult},
    models::app_state::ExecutionBackend,
};

const SCRIPT: &str = include_str!("../../../streaming-images/vast-docker/startup-sunshine-x11.py");
const OUTPUT_LIMIT: u64 = 64 * 1024;

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Observation {
    installed_profile_hash: String,
    output_name: Option<String>,
    active_mode: Option<DisplayModeSpec>,
    selected_mode: Option<DisplayModeSpec>,
    available_modes: Vec<DisplayModeSpec>,
    xorg_active: bool,
    sunshine_active: bool,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Report {
    nonce: String,
    result: String,
    status: Option<Value>,
}

fn invalid_report() -> AppError {
    AppError::Provisioning("Docker control failed or returned an invalid report. Check the pinned SSH connection and managed runtime.".into())
}

async fn check_scope(context: &AppContext, key: &str, id: u64) -> AppResult<()> {
    if context.load_state().await.credentials.vast_api_key != key
        || context.quit_rental_cleanup.load(Ordering::SeqCst)
    {
        return Err(AppError::Cancelled);
    }
    InstanceLifecycleService::ensure_not_destroying(id)
}

async fn scoped<T>(
    context: &AppContext,
    key: &str,
    id: u64,
    drain_started: Option<&AtomicBool>,
    work: impl Future<Output = AppResult<T>>,
) -> AppResult<T> {
    check_scope(context, key, id).await?;
    tokio::pin!(work);
    tokio::select! {
        result = &mut work => { check_scope(context, key, id).await?; result }
        error = async {
            loop {
                tokio::time::sleep(Duration::from_millis(100)).await;
                if let Err(error) = check_scope(context, key, id).await { break error; }
            }
        } => {
            // Dropping SSH cannot prove a remote mutation stopped. Retain the
            // caller's admission/action guards while its bounded operation drains.
            // Before spawn (and for status), cancellation remains immediate. The
            // observed error stays latched even if the account switches back.
            if drain_started.is_some_and(|started| started.load(Ordering::SeqCst)) {
                let _ = work.await;
            }
            Err(error)
        },
    }
}

async fn bounded_output(reader: impl AsyncRead + Unpin) -> AppResult<Vec<u8>> {
    let mut bytes = Vec::new();
    reader
        .take(OUTPUT_LIMIT + 1)
        .read_to_end(&mut bytes)
        .await
        .map_err(|_| invalid_report())?;
    if bytes.len() as u64 > OUTPUT_LIMIT {
        return Err(invalid_report());
    }
    Ok(bytes)
}

// Mutating callers already hold a lifecycle action reservation. Keep the shared
// admission mutex until SSH completes so Play cannot enter after the idle check.
async fn control(
    context: &AppContext,
    id: u64,
    action: &str,
    mode: Option<DisplayModeSpec>,
    play_key: Option<&str>,
) -> AppResult<(Observation, String)> {
    let (status, key) = control_request(context, id, action, mode, play_key, None).await?;
    Ok((
        serde_json::from_value(status).map_err(|_| invalid_report())?,
        key,
    ))
}

async fn control_request(
    context: &AppContext,
    id: u64,
    action: &str,
    mode: Option<DisplayModeSpec>,
    play_key: Option<&str>,
    sunshine_request: Option<Value>,
) -> AppResult<(Value, String)> {
    require_docker_test_build()?;
    let read_only = matches!(action, "status" | "sunshine-read");
    let _orchestration = if !read_only && action != "recover" {
        let guard = context.orchestration_guard.try_lock().map_err(|_| AppError::Provisioning(
            "Stop Docker Play/provisioning and wait for current operations before changing the display or restarting services.".into()))?;
        if *guard || context.is_stream_network_active() || docker_play::ensure_play_idle().is_err()
        {
            return Err(AppError::Provisioning(
                "Stop Docker Play/provisioning before changing the display or restarting services."
                    .into(),
            ));
        }
        Some(guard)
    } else {
        None
    };
    let snapshot = context.load_state().await;
    let key = snapshot.credentials.vast_api_key;
    if play_key.is_some_and(|expected| expected != key) {
        return Err(AppError::Cancelled);
    }
    if id == 0 || key.trim().is_empty() {
        return Err(AppError::Authentication);
    }
    let ssh_started = AtomicBool::new(false);
    let drain_started = (!read_only).then_some(&ssh_started);
    let observation = scoped(context, &key, id, drain_started, async {
        let vast = VastApiClient::new(context.http_client.clone(), context.config.vast_base_url.clone(), key.clone());
        let instances = tokio::time::timeout(Duration::from_secs(10), vast.list_instances()).await
            .map_err(|_| AppError::Timeout("Vast rental ownership verification timed out".into()))??;
        let mut matches = instances.into_iter().filter(|instance| instance.id == id);
        let instance = matches.next().ok_or_else(|| AppError::NotFound("Rental is not in the current Vast account".into()))?;
        if matches.next().is_some() || instance.execution_backend() != Some(ExecutionBackend::Docker)
            || !instance.status.eq_ignore_ascii_case("running") || instance.ssh_port == 0
            || instance.ssh_host.is_empty() || instance.ssh_host.starts_with('-')
            || !instance.ssh_host.bytes().all(|c| c.is_ascii_alphanumeric() || b".-:".contains(&c))
        {
            return Err(AppError::InvalidInput("Vast must confirm one account-owned running Docker rental with a usable SSH endpoint.".into()));
        }
        let directory = context.state_store.path().parent().ok_or_else(|| AppError::State("App data is unavailable".into()))?;
        let known_hosts = directory.join(format!("docker-preflight-{id}.known-hosts"));
        if !std::fs::metadata(&known_hosts).is_ok_and(|meta| meta.is_file() && meta.len() > 0)
            || !Path::new(&snapshot.ssh.private_key_path).is_file()
        {
            return Err(AppError::InvalidInput("Docker controls require the existing managed SSH key and per-rental host pins. Run explicit preflight first.".into()));
        }
        let remote = RemoteExec {
            ssh_user: context.config.ssh_user.clone(), ssh_host: instance.ssh_host,
            ssh_port: instance.ssh_port, private_key_path: snapshot.ssh.private_key_path,
            ssh_password: String::new(),
        };
        let nonce = uuid::Uuid::new_v4().simple().to_string();
        let encoded = if sunshine_request.is_some() { String::new() } else {
            STANDARD.encode(serde_json::to_vec(&mode)?)
        };
        // Only fixed code and validated, non-secret identifiers enter argv. The
        // script travels on stdin and cannot install anything in control-v1 mode.
        let line = format!("/usr/bin/python3 -I -B - control-v1 {nonce} {action} {id} '{encoded}'");
        let mut command = remote.pinned_automation_command(&line, &known_hosts)?;
        command.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped());
        check_scope(context, &key, id).await?;
        tokio::time::timeout(Duration::from_secs(110), async {
            let mut child = command.spawn().map_err(|_| invalid_report())?;
            // No await between spawning SSH and recording that cancellation must drain it.
            ssh_started.store(true, Ordering::SeqCst);
            let mut input = child.stdin.take().ok_or_else(invalid_report)?;
            let stdout = child.stdout.take().ok_or_else(invalid_report)?;
            let stderr = child.stderr.take().ok_or_else(invalid_report)?;
            let send = async {
                if let Some(payload) = sunshine_request {
                    let encoded = STANDARD.encode(serde_json::to_vec(&payload)?);
                    let prefix = format!("import base64, json\nSUNSHINE_REQUEST = json.loads(base64.b64decode('{encoded}', validate=True))\n");
                    input.write_all(prefix.as_bytes()).await.map_err(|_| invalid_report())?;
                }
                input.write_all(SCRIPT.as_bytes()).await.map_err(|_| invalid_report())?;
                input.shutdown().await.map_err(|_| invalid_report())?;
                drop(input);
                Ok::<_, AppError>(())
            };
            // SSH can close its stdin early on a connection/authentication error.
            // Collect the exit status before reporting that as a protocol failure.
            let (sent, bytes, diagnostics) =
                tokio::join!(send, bounded_output(stdout), bounded_output(stderr));
            let exit = child.wait().await.map_err(|_| invalid_report())?;
            if exit.code() == Some(255) {
                let diagnostics = diagnostics?;
                let diagnostic = String::from_utf8_lossy(&diagnostics);
                let reason = if diagnostic.contains("Host key verification failed")
                    || diagnostic.contains("REMOTE HOST IDENTIFICATION HAS CHANGED")
                {
                    "The rental SSH host key could not be verified."
                } else if diagnostic.contains("Permission denied") {
                    "The rental rejected the managed SSH authentication."
                } else {
                    "The managed SSH connection closed before Docker control completed."
                };
                return Err(AppError::Provisioning(reason.into()));
            }
            sent?;
            diagnostics?;
            let bytes = bytes?;
            let report: Report = serde_json::from_slice(&bytes).map_err(|error| {
                AppError::Provisioning(format!(
                    "Docker control returned an invalid JSON response (line {}, column {}, SSH exit {}).",
                    error.line(),
                    error.column(),
                    exit.code().map_or_else(|| "signal".to_owned(), |code| code.to_string())
                ))
            })?;
            if report.nonce != nonce { return Err(invalid_report()); }
            if report.result != "ok" || !exit.success() {
                let message = match report.result.as_str() {
                    "stream_active" => "Stop the active Sunshine stream before changing the display or restarting services. No stream was stopped.",
                    "mode_unavailable" => "This mode is not available in the installed Docker X11 display. Explicitly re-provision the managed display with the desired EDID; these controls never replace EDID or provision automatically.",
                    "startup_busy" => "The managed runtime is busy. Wait for provisioning or another display/service operation to finish.",
                    "session_not_ready" => "The managed desktop/audio/Sunshine did not become healthy. No host or container reboot was attempted; bounded supervisor logs remain in /opt/noland/runtime/control/.",
                    "mode_apply_failed" => "The requested display mode could not be verified. Read display status again before retrying; the saved selection was not updated.",
                    "sunshine_auth" => "Sunshine rejected the management credentials.",
                    "sunshine_api_unavailable" => "The authenticated Sunshine API on the rental's loopback did not return a valid response.",
                    "invalid_sunshine_settings" => "Docker Sunshine settings support only NVENC preset (1–7) and FEC percentage (0–100).",
                    "sunshine_settings_rolled_back" => "The new Sunshine settings could not be verified. The previous configuration was restored.",
                    "sunshine_settings_recovery_required" => "Sunshine did not recover after applying settings. Use managed service recovery before retrying.",
                    "configuration_changed" | "unsafe_runtime_path" | "account_changed" => "Managed Docker runtime ownership or configuration checks failed. Existing state was preserved; explicit repair/re-provisioning is required.",
                    _ => "Docker control could not verify the managed runtime, private supervisor, or idle Sunshine state. No automatic installation, provisioning, or trust enrollment was attempted.",
                };
                return Err(AppError::Provisioning(message.into()));
            }
            report.status.ok_or_else(invalid_report)
        }).await.map_err(|_| AppError::Timeout("Docker control timed out. Refresh status before retrying; a requested mutation may already have completed.".into()))?
    }).await?;
    Ok((observation, key))
}

pub(crate) async fn sunshine_settings(
    context: &AppContext,
    id: u64,
    action: &str,
    username: &str,
    password: &str,
    settings: &std::collections::HashMap<String, Value>,
) -> AppResult<std::collections::HashMap<String, Value>> {
    if username.is_empty()
        || username.len() > 1024
        || username.contains(':')
        || password.is_empty()
        || password.len() > 4096
        || settings.len() > 2
        || settings.iter().any(|(key, value)| {
            !matches!(key.as_str(), "nvenc_preset" | "fec_percentage")
                || !(value.is_u64() || value.as_str().is_some_and(|text| text.len() <= 3))
        })
    {
        return Err(AppError::InvalidInput(
            "Invalid Docker Sunshine credentials or settings.".into(),
        ));
    }
    let _action = if action == "sunshine-read" {
        None
    } else {
        Some(InstanceLifecycleService::begin_action(context, id, "docker-sunshine-settings").await?)
    };
    let request = serde_json::json!({"username":username,"password":password,"settings":settings});
    let (status, _) = control_request(context, id, action, None, None, Some(request)).await?;
    let values: std::collections::HashMap<String, Value> =
        serde_json::from_value(status).map_err(|_| invalid_report())?;
    if values.iter().any(|(key, value)| {
        let range = match key.as_str() {
            "nvenc_preset" => 1..=7,
            "fec_percentage" => 0..=100,
            _ => return true,
        };
        !value.as_u64().is_some_and(|number| range.contains(&number))
    }) {
        return Err(invalid_report());
    }
    Ok(values)
}

fn display_status(
    mut observation: Observation,
    profile: DisplayProfile,
    edid: &str,
) -> AppResult<InstanceDisplayStatus> {
    if observation.installed_profile_hash.len() != 64
        || !observation
            .installed_profile_hash
            .bytes()
            .all(|c| c.is_ascii_hexdigit())
        || observation.output_name.as_ref().is_some_and(|name| {
            name.len() > 128
                || !name
                    .bytes()
                    .all(|c| c.is_ascii_alphanumeric() || b"_.:-".contains(&c))
        })
    {
        return Err(invalid_report());
    }
    for mode in [observation.active_mode, observation.selected_mode]
        .into_iter()
        .flatten()
    {
        mode.validate().map_err(|_| invalid_report())?;
    }
    let bytes = STANDARD
        .decode(edid)
        .map_err(|_| AppError::InvalidInput("Invalid desired EDID".into()))?;
    let desired_hash = hex::encode(Sha256::digest(bytes));
    observation
        .available_modes
        .retain(|mode| mode.validate().is_ok());
    observation.available_modes.dedup();
    Ok(InstanceDisplayStatus {
        desired_profile: profile,
        profile_update_required: desired_hash != observation.installed_profile_hash,
        desired_profile_hash: desired_hash,
        installed_profile_hash: observation.installed_profile_hash,
        output_name: observation.output_name,
        active_mode: observation.active_mode,
        selected_mode: observation.selected_mode,
        available_modes: Some(observation.available_modes),
        xorg_active: observation.xorg_active,
        sunshine_active: observation.sunshine_active,
    })
}

pub(crate) async fn status(
    context: &AppContext,
    id: u64,
    profile: DisplayProfile,
    edid: &str,
) -> AppResult<InstanceDisplayStatus> {
    display_status(
        control(context, id, "status", None, None).await?.0,
        profile,
        edid,
    )
}

pub(crate) async fn apply(
    context: &AppContext,
    id: u64,
    profile: DisplayProfile,
    edid: &str,
    mode: DisplayModeSpec,
) -> AppResult<ApplyDisplayModeResult> {
    mode.validate()
        .map_err(|error| AppError::InvalidInput(error.to_string()))?;
    // The pinned remote control checks Xorg's current mode list before applying.
    let (observation, key) = control(context, id, "apply", Some(mode), None).await?;
    let status = display_status(observation, profile, edid)?;
    context
        .update_state(|state| {
            // Never write a completed old-account observation into a new account.
            if state.credentials.vast_api_key != key {
                return;
            }
            if let Some(server) = state
                .provisioned_servers
                .iter_mut()
                .find(|server| server.instance_id == id)
            {
                server.display.desired_profile_hash = status.desired_profile_hash.clone();
                server.display.installed_profile_hash = status.installed_profile_hash.clone();
                server.display.advertised_modes = status.desired_profile.advertised_modes.clone();
                server.display.selected_mode = status.selected_mode;
                server.display.active_mode = status.active_mode;
                server.display.output_name = status.output_name.clone();
                server.display.applied_at = Some(chrono::Utc::now().to_rfc3339());
                server.display.last_apply_error = None;
            }
        })
        .await?;
    check_scope(context, &key, id).await?;
    Ok(ApplyDisplayModeResult {
        status,
        xorg_restarted: false,
    })
}

pub(crate) async fn restart(context: &AppContext, id: u64) -> AppResult<String> {
    control(context, id, "restart", None, None).await?;
    Ok("Managed Docker desktop, audio, and Sunshine restarted and verified. Missing private supervisor and Xorg services were recovered.".into())
}

/// Play holds lifecycle and orchestration admission throughout recovery and relay
/// setup. Reacquiring those locks here would deadlock or reject our own Play.
pub(crate) async fn recover_for_play(
    context: &AppContext,
    id: u64,
    api_key: &str,
    _admission: &tokio::sync::MutexGuard<'_, bool>,
) -> AppResult<()> {
    control(context, id, "recover", None, Some(api_key)).await?;
    Ok(())
}
