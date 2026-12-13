//! Native admission shared by provisioning, playback, and restore-and-launch.
use crate::{
    errors::{AppError, AppResult},
    models::{app_state::ExecutionBackend, vast::VastInstance},
};

use super::{app_context::AppContext, vast_api::VastApiClient};

pub(crate) const DOCKER_PROVISIONING_AVAILABLE: bool = cfg!(debug_assertions);

pub(crate) fn require_docker_test_build() -> AppResult<()> {
    if DOCKER_PROVISIONING_AVAILABLE {
        Ok(())
    } else {
        Err(AppError::InvalidInput(
            "This Docker operation is only available in development builds.".into(),
        ))
    }
}

pub fn require_new_rental(backend: ExecutionBackend) -> AppResult<()> {
    match backend {
        ExecutionBackend::Kvm => Ok(()),
        ExecutionBackend::Docker => Err(AppError::InvalidInput(
            "Docker cannot use the normal rental and Play flow. Use the Docker offers list to request a test rental.".into(),
        )),
    }
}

pub fn effective_backend(
    instance: &VastInstance,
    last_verified: Option<ExecutionBackend>,
) -> Option<ExecutionBackend> {
    if instance.has_runtime_metadata() {
        instance.execution_backend()
    } else {
        last_verified
    }
}

pub fn require_provisioning_backend(instance: &VastInstance) -> AppResult<()> {
    require_verified_backend(instance.id, instance.execution_backend())
}

fn require_verified_backend(instance_id: u64, backend: Option<ExecutionBackend>) -> AppResult<()> {
    match backend {
        Some(ExecutionBackend::Kvm) => Ok(()),
        Some(ExecutionBackend::Docker) => Err(AppError::Provisioning(format!(
            "Docker rental {instance_id} is not qualified for streaming. It remains available for management and recovery."
        ))),
        None => Err(AppError::Provisioning(format!(
            "Vast did not confirm the execution backend for rental {instance_id}. Refresh the rental details before streaming."
        ))),
    }
}

pub async fn require_streaming_backend(context: &AppContext, instance_id: u64) -> AppResult<()> {
    let state = context.load_state().await;
    if let Some(backend) = state
        .provisioned_servers
        .iter()
        .find(|server| server.instance_id == instance_id)
        .and_then(|server| server.execution_backend)
    {
        // Existing KVM sessions still use the existing connection/pairing checks.
        // No feedback or new probe service is needed to resume them.
        return require_verified_backend(instance_id, Some(backend));
    }
    let provider_key = state.credentials.vast_api_key;
    if provider_key.trim().is_empty() {
        return require_verified_backend(instance_id, None);
    }
    let api = VastApiClient::new(
        context.http_client.clone(),
        context.config.vast_base_url.clone(),
        provider_key.clone(),
    );
    let instance = api.get_instance(instance_id).await?;
    let backend = if !instance.has_runtime_metadata() {
        api.list_instances()
            .await?
            .into_iter()
            .find(|listed| listed.id == instance_id)
            .and_then(|listed| listed.execution_backend())
    } else {
        instance.execution_backend()
    };
    if context.load_state().await.credentials.vast_api_key != provider_key {
        return Err(AppError::Cancelled);
    }
    require_verified_backend(instance_id, backend)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn explicit_provider_disagreement_never_reuses_a_saved_kvm_identity() {
        let instance =
            VastInstance::from_value(&json!({"id": 12, "runtype": "vm", "vm": false})).unwrap();
        assert_eq!(
            effective_backend(&instance, Some(ExecutionBackend::Kvm)),
            None
        );
        assert!(require_provisioning_backend(&instance).is_err());
    }

    #[test]
    fn only_confirmed_kvm_enters_the_existing_streaming_path() {
        let unknown = VastInstance::from_value(&json!({"id": 12, "vms_enabled": true})).unwrap();
        let docker = VastInstance::from_value(&json!({"id": 13, "runtype": "jupyter"})).unwrap();
        let kvm = VastInstance::from_value(&json!({"id": 14, "runtype": " KVM "})).unwrap();
        assert_eq!(effective_backend(&unknown, None), None);
        assert_eq!(
            effective_backend(&unknown, Some(ExecutionBackend::Kvm)),
            Some(ExecutionBackend::Kvm)
        );
        assert_eq!(
            effective_backend(&docker, Some(ExecutionBackend::Kvm)),
            Some(ExecutionBackend::Docker)
        );
        assert!(require_provisioning_backend(&docker).is_err());
        assert!(require_provisioning_backend(&kvm).is_ok());
        assert!(require_new_rental(ExecutionBackend::Docker).is_err());
        assert!(require_new_rental(ExecutionBackend::Kvm).is_ok());
    }
}
