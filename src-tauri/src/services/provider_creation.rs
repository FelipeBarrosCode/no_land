//! Recover a possibly accepted paid request before another is allowed. This is
//! provider safety state, independent of feedback enrollment or journal health.
use super::{
    app_context::AppContext, feedback::native_task, runtime_backend, vast_api::VastApiClient,
};
use crate::{
    errors::{AppError, AppResult},
    models::{
        app_state::{
            ExecutionBackend, OfferCandidate, ProviderCreationAttempt, ProviderLaunchIntent,
            ProvisionedServerState,
        },
        vast::VastInstance,
    },
};
use sha2::{Digest, Sha256};
use std::sync::atomic::Ordering;
use uuid::Uuid;
fn provider_key_fingerprint(key: &str) -> String {
    hex::encode(Sha256::digest(key.trim().as_bytes()))
}

pub struct ProviderCreationService;
impl ProviderCreationService {
    pub async fn prepare(
        context: &AppContext,
        offer: &OfferCandidate,
        provider_key: &str,
        template_hash: &str,
        storage_gb: u32,
    ) -> AppResult<ProviderCreationAttempt> {
        if context.load_state().await.credentials.vast_api_key != provider_key {
            return Err(AppError::Cancelled);
        }
        if context
            .load_state()
            .await
            .pending_provider_creation
            .is_some()
        {
            return Err(ambiguous());
        }
        runtime_backend::require_new_rental(offer.execution_backend)?;
        context.feedback.require_rental_enrollment(context).await?;
        let launch_intent = ProviderLaunchIntent {
            execution_backend: offer.execution_backend,
            template_hash: template_hash.to_owned(),
            storage_gb,
            candidate_key: offer.candidate_key(),
        };
        let execution_backend = launch_intent.execution_backend;
        let feedback_context = context.clone();
        let feedback_offer = offer.clone();
        let feedback_session_id = native_task(async move {
            feedback_context
                .feedback
                .begin_rental_with_backend(&feedback_context, &feedback_offer, execution_backend)
                .await
        })
        .await
        .flatten();
        let request_id = Uuid::new_v4().to_string();
        let attempt = ProviderCreationAttempt {
            provider_label: format!("Noland Connect {request_id}"),
            request_id,
            credential_fingerprint: provider_key_fingerprint(provider_key),
            offer_id: offer.id,
            machine_id: offer.machine_id.clone(),
            requested_at: chrono::Utc::now().to_rfc3339(),
            confirmed_instance_id: None,
            feedback_session_id,
            launch_intent: Some(launch_intent),
        };
        let saved = context
            .update_state(|state| {
                if state.pending_provider_creation.is_none()
                    && state.credentials.vast_api_key == provider_key
                    && state.server_preferences.template_hash == template_hash
                    && state.server_preferences.storage_gb == storage_gb
                {
                    state.pending_provider_creation = Some(attempt.clone());
                }
            })
            .await?;
        if saved.pending_provider_creation.as_ref() != Some(&attempt) {
            Self::rejected(context, &attempt).await;
            return Err(AppError::InvalidInput(
                "The account, template, or storage changed before creating the rental. No paid request was sent.".into(),
            ));
        }
        Ok(attempt)
    }

    pub async fn submit(
        context: &AppContext,
        attempt: &ProviderCreationAttempt,
        env_vars: serde_json::Value,
    ) -> AppResult<VastInstance> {
        let admission = async {
            let intent = attempt.launch_intent.as_ref().ok_or_else(ambiguous)?;
            runtime_backend::require_new_rental(intent.execution_backend)?;
            context.feedback.require_rental_enrollment(context).await?;
            let state = context.load_state().await;
            if context.cancel_requested.load(Ordering::SeqCst)
                || context.quit_rental_cleanup.load(Ordering::SeqCst)
            {
                return Err(AppError::Cancelled);
            }
            if state.pending_provider_creation.as_ref() != Some(attempt)
                || attempt.confirmed_instance_id.is_some()
                || provider_key_fingerprint(&state.credentials.vast_api_key) != attempt.credential_fingerprint
                || state.server_preferences.template_hash != intent.template_hash
                || state.server_preferences.storage_gb != intent.storage_gb
            {
                return Err(AppError::InvalidInput(
                    "The saved rental approval no longer matches the current account or settings. No paid request was sent.".into(),
                ));
            }
            Ok((intent, state.credentials.vast_api_key))
        }.await;
        let (intent, provider_key) = match admission {
            Ok(approved) => approved,
            Err(error) => {
                Self::rejected(context, attempt).await;
                return Err(error);
            }
        };
        let api = VastApiClient::new(
            context.http_client.clone(),
            context.config.vast_base_url.clone(),
            provider_key,
        );
        let result = api
            .create_instance(
                attempt.offer_id,
                &intent.template_hash,
                intent.storage_gb,
                &attempt.provider_label,
                Some(env_vars),
                |instance| Self::accepted(context, attempt, instance),
            )
            .await;
        if matches!(&result, Err(AppError::ProviderCreationRejected(_))) {
            Self::rejected(context, attempt).await;
        }
        result
    }

    async fn accepted(context: &AppContext, issued: &ProviderCreationAttempt, instance: u64) {
        let _ = context
            .update_state(|state| {
                if let Some(attempt) = &mut state.pending_provider_creation {
                    if attempt.request_id == issued.request_id {
                        attempt.confirmed_instance_id = Some(instance);
                    }
                }
            })
            .await;
        let context = context.clone();
        let feedback_session = issued.feedback_session_id.clone();
        let _ = native_task(async move {
            context
                .feedback
                .confirm_rental(&context, feedback_session.as_deref(), instance)
                .await;
        })
        .await;
    }

    pub async fn rejected(context: &AppContext, attempt: &ProviderCreationAttempt) {
        let _ = context
            .update_state(|state| {
                if state
                    .pending_provider_creation
                    .as_ref()
                    .is_some_and(|current| {
                        current == attempt && current.confirmed_instance_id.is_none()
                    })
                {
                    state.pending_provider_creation = None;
                }
            })
            .await;
        let context = context.clone();
        let id = attempt.feedback_session_id.clone();
        let _ = native_task(async move {
            context
                .feedback
                .abandon_unconfirmed(&context, id.as_deref())
                .await;
        })
        .await;
    }

    pub async fn complete(context: &AppContext, instance: u64) -> AppResult<()> {
        context
            .update_state(|state| {
                if state
                    .pending_provider_creation
                    .as_ref()
                    .is_some_and(|attempt| attempt.confirmed_instance_id == Some(instance))
                {
                    state.pending_provider_creation = None;
                }
            })
            .await?;
        Ok(())
    }

    pub async fn recover(
        context: &AppContext,
        api: &VastApiClient,
    ) -> AppResult<Option<VastInstance>> {
        let Some(attempt) = context.load_state().await.pending_provider_creation else {
            return Ok(None);
        };
        if Uuid::parse_str(&attempt.request_id).is_err()
            || attempt.credential_fingerprint
                != provider_key_fingerprint(&context.load_state().await.credentials.vast_api_key)
        {
            return Err(ambiguous());
        }
        let instances = api.list_instances().await?;
        let mut instance = match_allocation(instances, &attempt)?;
        if attempt.credential_fingerprint
            != provider_key_fingerprint(&context.load_state().await.credentials.vast_api_key)
        {
            return Err(AppError::Cancelled);
        }
        let expected_backend = attempt
            .launch_intent
            .as_ref()
            .map(|intent| intent.execution_backend)
            .unwrap_or(ExecutionBackend::Kvm);
        if instance
            .execution_backend()
            .is_some_and(|backend| backend != expected_backend)
        {
            let id = instance.id;
            context
                .update_state(|state| {
                    if let Some(current) = &mut state.pending_provider_creation {
                        if current == &attempt {
                            current.confirmed_instance_id = Some(id);
                        }
                    }
                })
                .await?;
            return Err(AppError::Provisioning(format!(
                "Rental {} does not match the saved execution backend. It remains visible in Vast; no replacement was requested.", instance.id
            )));
        }
        if instance.machine_id.is_none() {
            instance.machine_id = attempt.machine_id.clone();
        }
        let recovered = instance.clone();
        context
            .update_state(|state| {
                // Never copy machine/offer identity from whichever rental happened to be active before this one.
                state.instance = Default::default();
                state.instance.instance_id = Some(recovered.id);
                state.instance.execution_backend = recovered.execution_backend();
                state.instance.machine_id = recovered.machine_id.clone();
                state.instance.offer_id = Some(attempt.offer_id);
                state.instance.status = recovered.status.clone();
                state.instance.ssh_host = recovered.ssh_host.clone();
                state.instance.ssh_port = recovered.ssh_port;
                state.instance.ssh_command = recovered.ssh_command.clone();
                let index = state
                    .provisioned_servers
                    .iter()
                    .position(|s| s.instance_id == recovered.id)
                    .unwrap_or_else(|| {
                        state
                            .provisioned_servers
                            .push(ProvisionedServerState::new(recovered.id));
                        state.provisioned_servers.len() - 1
                    });
                let server = &mut state.provisioned_servers[index];
                server.execution_backend =
                    runtime_backend::effective_backend(&recovered, server.execution_backend);
                server.machine_id = recovered.machine_id.clone();
                server.offer_id = Some(attempt.offer_id);
                server.status = recovered.status.clone();
                server.ssh_host = recovered.ssh_host.clone();
                server.ssh_port = recovered.ssh_port;
                server.steps.instance_created = true;
                state.pending_provider_creation = None;
            })
            .await?;
        let feedback_context = context.clone();
        let feedback_id = attempt.feedback_session_id;
        let id = instance.id;
        let _ = native_task(async move {
            feedback_context
                .feedback
                .confirm_rental_with_recovery(&feedback_context, feedback_id.as_deref(), id, true)
                .await;
            feedback_context
                .feedback
                .attach_references(&feedback_context, id)
                .await;
        })
        .await;
        Ok(Some(instance))
    }

    /// Explicit local acknowledgement only, never a paid operation. The caller must
    /// first inspect the provider account. Absence is checked again, not inferred from an API error.
    pub async fn clear_unconfirmed(
        context: &AppContext,
        request_id: &str,
        confirmed_absent: bool,
    ) -> AppResult<()> {
        let provisioning = context.orchestration_guard.lock().await;
        if *provisioning || context.quit_rental_cleanup.load(Ordering::SeqCst) {
            return Err(AppError::Command(
                "Wait for the active rental operation to finish before clearing a pending request."
                    .into(),
            ));
        }
        let snapshot = context.load_state().await;
        let attempt = snapshot
            .pending_provider_creation
            .ok_or_else(|| AppError::InvalidInput("No provider creation is pending".into()))?;
        if !confirmed_absent
            || attempt.credential_fingerprint
                != provider_key_fingerprint(&snapshot.credentials.vast_api_key)
            || attempt.request_id != request_id
            || attempt.confirmed_instance_id.is_some()
        {
            return Err(ambiguous());
        }
        let api = VastApiClient::new(
            context.http_client.clone(),
            context.config.vast_base_url.clone(),
            snapshot.credentials.vast_api_key,
        );
        if api
            .list_instances()
            .await?
            .iter()
            .any(|instance| instance.label == attempt.provider_label)
        {
            return Err(ambiguous());
        }
        if attempt.credential_fingerprint
            != provider_key_fingerprint(&context.load_state().await.credentials.vast_api_key)
        {
            return Err(AppError::Cancelled);
        }
        Self::rejected(context, &attempt).await;
        if context
            .load_state()
            .await
            .pending_provider_creation
            .is_some()
        {
            return Err(AppError::State("The provider request acknowledgement could not be saved; no new rental is authorized".into()));
        }
        Ok(())
    }
}
pub(super) fn resolve_confirmed_destruction(
    state: &mut crate::models::app_state::PersistedAppState,
    provider_key: &str,
    instance_id: u64,
) {
    if state
        .pending_provider_creation
        .as_ref()
        .is_some_and(|attempt| {
            attempt.confirmed_instance_id == Some(instance_id)
                && attempt.credential_fingerprint == provider_key_fingerprint(provider_key)
        })
    {
        state.pending_provider_creation = None;
    }
}

fn match_allocation(
    instances: Vec<VastInstance>,
    attempt: &ProviderCreationAttempt,
) -> AppResult<VastInstance> {
    let mut matches =
        instances
            .into_iter()
            .filter(|instance| match attempt.confirmed_instance_id {
                Some(confirmed) => instance.id == confirmed,
                None => instance.label == attempt.provider_label,
            });
    let instance = matches.next().ok_or_else(ambiguous)?;
    if matches.next().is_some()
        || matches!((&attempt.machine_id, &instance.machine_id), (Some(expected), Some(actual)) if expected != actual)
    {
        return Err(ambiguous());
    }
    Ok(instance)
}

fn ambiguous() -> AppError {
    AppError::InvalidInput("A previous paid creation may have succeeded. No second request was sent. Refresh the provider account and retry to recover the labeled rental; if none exists, explicitly acknowledge its absence with provider_creation_clear_unconfirmed before trying again.".into())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn recovery_pins_confirmed_contract_and_never_adopts_an_active_fallback() {
        let mut attempt = ProviderCreationAttempt {
            request_id: Uuid::new_v4().to_string(),
            credential_fingerprint: provider_key_fingerprint("fixture"),
            offer_id: 23,
            machine_id: Some("71".into()),
            provider_label: "recorded attempt".into(),
            requested_at: "2026-11-20T00:00:00Z".into(),
            confirmed_instance_id: None,
            feedback_session_id: None,
            launch_intent: None,
        };
        let unrelated = VastInstance::from_value(
            &json!({"id": 10, "machine_id": 71, "label": "another attempt", "status": "running"}),
        )
        .unwrap();
        let accepted = VastInstance::from_value(
            &json!({"id": 11, "machine_id": 71, "label": "recorded attempt"}),
        )
        .unwrap();
        assert!(match_allocation(vec![unrelated.clone()], &attempt).is_err());
        assert_eq!(
            match_allocation(vec![unrelated.clone(), accepted.clone()], &attempt)
                .unwrap()
                .id,
            11
        );
        assert!(match_allocation(vec![accepted.clone(), accepted.clone()], &attempt).is_err());
        attempt.confirmed_instance_id = Some(11);
        let mislabeled = VastInstance {
            label: accepted.label.clone(),
            ..unrelated
        };
        assert!(match_allocation(vec![mislabeled.clone()], &attempt).is_err());
        assert_eq!(
            match_allocation(vec![mislabeled, accepted.clone()], &attempt)
                .unwrap()
                .id,
            11
        );
        let wrong_machine = VastInstance {
            machine_id: Some("72".into()),
            ..accepted
        };
        assert!(match_allocation(vec![wrong_machine], &attempt).is_err());
    }
}
