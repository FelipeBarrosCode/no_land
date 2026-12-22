use super::{
    agent_handoff::{emit_operation_progress, wait_for_agent_operation_with},
    agent_runtime::{call_agent_raw, ensure_state_agent},
    docker_upload,
    operation_submission::{submit_with_id, SubmissionAttemptError, SubmissionFailure},
    shared_storage_manager::SharedStorageManager,
};
use crate::errors::{AppError, AppResult};
use crate::services::{
    app_context::{ActiveAgentOperation, AppContext},
    remote_exec::RemoteExec,
};
use serde_json::{json, Value};
use std::time::Duration;

enum DeletionAgent<'a> {
    Vm(&'a RemoteExec),
    Docker(docker_upload::Agent),
}

impl DeletionAgent<'_> {
    async fn call(&self, method: &str, params: Value) -> AppResult<Value> {
        match self {
            Self::Vm(remote) => call_agent_raw(remote, method, params).await,
            Self::Docker(agent) => agent.call(method, params).await,
        }
    }

    fn submission_error(&self, error: AppError) -> SubmissionAttemptError {
        match error {
            AppError::Provisioning(message)
                if matches!(self, Self::Docker(_))
                    || message.starts_with("state-agent StartDeletion:") =>
            {
                SubmissionAttemptError::Rejected(message)
            }
            _ => SubmissionAttemptError::Unavailable,
        }
    }
}

impl SharedStorageManager {
    pub async fn deletion_request(
        context: &AppContext,
        remote: &RemoteExec,
        instance_id: u64,
        target_user: &str,
        target: &str,
        selected_paths: Option<&[String]>,
        plan_id: Option<&str>,
    ) -> AppResult<Value> {
        if !matches!(target, "remote_pc" | "cloud") {
            return Err(AppError::InvalidInput("Unknown deletion target".into()));
        }
        let mut params = json!({"target":target});
        if target == "cloud" {
            let (session, key) =
                Self::prepare_agent_operation_with_destination(
                    context, remote, target_user, true, None,
                ).await?;
            params["session"] = json!(session);
            params["master_key_hex"] = json!(key);
        } else {
            ensure_state_agent(remote, target_user).await?;
        }
        deletion_request(
            context,
            instance_id,
            selected_paths,
            plan_id,
            params,
            DeletionAgent::Vm(remote),
        )
        .await
    }

    pub(crate) async fn docker_cloud_deletion(
        context: &AppContext,
        remote: &RemoteExec,
        instance_id: u64,
        selected_paths: Option<&[String]>,
        plan_id: Option<&str>,
    ) -> AppResult<Value> {
        let agent = docker_upload::Agent::connect(context, remote, instance_id).await?;
        let mut params = docker_upload::deletion_credentials(context, &agent).await?;
        params["target"] = json!("cloud");
        deletion_request(
            context,
            instance_id,
            selected_paths,
            plan_id,
            params,
            DeletionAgent::Docker(agent),
        )
        .await
    }
}

async fn deletion_request(
    context: &AppContext,
    instance_id: u64,
    selected_paths: Option<&[String]>,
    plan_id: Option<&str>,
    mut params: Value,
    agent: DeletionAgent<'_>,
) -> AppResult<Value> {
    let agent = &agent;
    let Some(id) = plan_id else {
        params["selected_paths"] = json!(selected_paths.unwrap_or_default());
        return agent.call("PrepareDeletion", params).await;
    };
    uuid::Uuid::parse_str(id)
        .map_err(|_| AppError::InvalidInput("Invalid deletion preview".into()))?;
    let _invalidate = super::browse::BrowseMutationGuard::new(context);
    params["plan_id"] = json!(id);
    params["confirmed"] = json!(true);
    // A lost reply can only replay this exact preview/operation identity.
    let submission = submit_with_id(
        id.into(),
        |operation_id| async move {
            context
                .retain_agent_operation(ActiveAgentOperation {
                    instance_id,
                    operation_id,
                    kind: "delete".into(),
                })
                .await;
        },
        |_| {
            let params = params.clone();
            async move {
                agent
                    .call("StartDeletion", params)
                    .await
                    .map_err(|error| agent.submission_error(error))
            }
        },
        |status| emit_operation_progress(context, instance_id, "delete", id, status),
    )
    .await;
    if matches!(submission, Err(SubmissionFailure::Rejected(_))) {
        context.clear_agent_operation(instance_id, id).await;
    }
    let submission = submission.map_err(|error| match error {
        SubmissionFailure::Rejected(message) => AppError::State(message),
        SubmissionFailure::Incompatible(message) | SubmissionFailure::Unconfirmed(message) => {
            AppError::Timeout(message)
        }
    })?;
    wait_for_agent_operation_with(
        context,
        instance_id,
        id,
        "delete",
        None,
        None,
        Duration::from_secs(2 * 60 * 60),
        submission.status,
        |operation| async move {
            agent
                .call(
                    "GetOperationStatus",
                    json!({"operation_id": operation, "projection":"progress"}),
                )
                .await
        },
    )
    .await
}
