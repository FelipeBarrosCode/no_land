use crate::models::app_state::ExecutionBackend;
use crate::{
    errors::{AppError, FrontendError},
    services::{
        app_context::AppContext,
        runtime_manager::{self, RuntimeStatus},
    },
};
use tauri::State;

async fn require_portable_runtime_backend(
    context: &AppContext,
    instance_id: u64,
) -> Result<ExecutionBackend, AppError> {
    let state = context.load_state().await;
    // Match SSH target resolution: a tracked server takes precedence even if
    // its backend is unknown. Never replace unknown metadata with active KVM.
    let backend = state
        .provisioned_servers
        .iter()
        .find(|server| server.instance_id == instance_id)
        .map(|server| server.execution_backend)
        .unwrap_or_else(|| {
            (state.instance.instance_id == Some(instance_id))
                .then_some(state.instance.execution_backend)
                .flatten()
        });
    if backend == Some(ExecutionBackend::Docker) {
        crate::services::runtime_backend::require_docker_test_build()?;
        if !crate::services::docker_play::is_docker(context, instance_id).await? {
            return Err(AppError::InvalidInput("Rental backend changed".into()));
        }
        return Ok(ExecutionBackend::Docker);
    }
    super::connection::require_kvm_backend(backend, instance_id, "Portable runtime operations")?;
    Ok(ExecutionBackend::Kvm)
}

fn docker_pin(context: &AppContext, instance_id: u64) -> Result<std::path::PathBuf, AppError> {
    let path = context
        .state_store
        .path()
        .parent()
        .ok_or_else(|| AppError::State("App data unavailable".into()))?
        .join(format!("docker-preflight-{instance_id}.known-hosts"));
    if !std::fs::metadata(&path).is_ok_and(|m| m.is_file() && m.len() > 0) {
        return Err(AppError::InvalidInput(
            "Managed Docker SSH host pin is missing".into(),
        ));
    }
    Ok(path)
}

#[tauri::command]
pub async fn get_instance_runtime_status(
    instance_id: u64,
    context: State<'_, AppContext>,
) -> Result<RuntimeStatus, FrontendError> {
    let backend = require_portable_runtime_backend(context.inner(), instance_id).await?;
    let remote = super::build_remote_exec_for_instance(context.inner(), instance_id).await?;
    if backend == ExecutionBackend::Docker {
        return Ok(runtime_manager::docker_status(
            &remote,
            &docker_pin(context.inner(), instance_id)?,
            instance_id,
        )
        .await?);
    }
    Ok(runtime_manager::status(&remote, &context.config.audio_target_user).await?)
}

#[tauri::command]
pub async fn instance_runtime_action(
    instance_id: u64,
    action: String,
    file: Option<String>,
    app_id: Option<String>,
    artifact_sha256: Option<String>,
    context: State<'_, AppContext>,
) -> Result<serde_json::Value, FrontendError> {
    let backend = require_portable_runtime_backend(context.inner(), instance_id).await?;
    let _action = crate::services::instance_lifecycle::InstanceLifecycleService::begin_action(
        context.inner(),
        instance_id,
        "runtime action",
    )
    .await?;
    if require_portable_runtime_backend(context.inner(), instance_id).await? != backend {
        return Err(AppError::InvalidInput(
            "Rental backend changed during runtime admission".into(),
        )
        .into());
    }
    let remote = super::build_remote_exec_for_instance(context.inner(), instance_id).await?;
    let user = &context.config.audio_target_user;
    // Retained as a wire-compatible argument for older preview clients. Standard
    // installation now happens during provisioning, with no signed manifest.
    let _ = artifact_sha256;
    if action == "enable" {
        if backend == ExecutionBackend::Docker {
            return Err(AppError::InvalidInput("Install the container runtime with the managed container installer before using runtime actions.".into()).into());
        }
        runtime_manager::enable(&remote, user).await?;
        return Ok(runtime_manager::run(&remote, user, &["create-shortcut"]).await?);
    }
    let args = match action.as_str() {
        "plan" => vec!["plan"],
        "install" => vec!["ensure", "--approve"],
        "cancel" => vec!["cancel"],
        "doctor" => vec!["doctor", "--json"],
        "rollback" => vec!["rollback"],
        "register" => vec![
            "register",
            "--file",
            file.as_deref()
                .ok_or_else(|| AppError::InvalidInput("Select a remote application path".into()))?,
        ],
        "launch" => vec![
            "launch",
            "--app-id",
            app_id
                .as_deref()
                .ok_or_else(|| AppError::InvalidInput("Select a registered app".into()))?,
        ],
        "shortcut" => vec![
            "create-shortcut",
            "--app-id",
            app_id
                .as_deref()
                .ok_or_else(|| AppError::InvalidInput("Select a registered app".into()))?,
        ],
        "storage-describe" => vec![
            "storage",
            "describe",
            "--app-id",
            app_id
                .as_deref()
                .ok_or_else(|| AppError::InvalidInput("Select a registered app".into()))?,
            "--json",
        ],
        "storage-adopt" => vec![
            "storage",
            "adopt",
            "--app-id",
            app_id
                .as_deref()
                .ok_or_else(|| AppError::InvalidInput("Select a registered app".into()))?,
            "--install-root",
            file.as_deref().ok_or_else(|| {
                AppError::InvalidInput("Select the remote installation directory".into())
            })?,
        ],
        _ => return Err(AppError::InvalidInput("Unsupported runtime operation".into()).into()),
    };
    if backend == ExecutionBackend::Docker {
        return Ok(runtime_manager::run_docker(
            &remote,
            &docker_pin(context.inner(), instance_id)?,
            instance_id,
            &args,
        )
        .await?);
    }
    Ok(runtime_manager::run(&remote, user, &args).await?)
}
