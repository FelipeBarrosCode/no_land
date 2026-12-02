//! Development-only Vast allocation. This never starts a stream or runs guest provisioning.
use std::{sync::atomic::Ordering, time::{Duration, Instant}};

use serde::Serialize;
use uuid::Uuid;

use crate::{
    errors::{AppError, AppResult},
    models::app_state::{DockerTestLaunch, ExecutionBackend, OfferCandidate, ProviderLaunchIntent, ServerPreferences},
};

use super::{
    app_context::AppContext,
    instance_lifecycle::InstanceLifecycleService,
    offer_selector::OfferSelector,
    provider_creation::{provider_key_fingerprint, ProviderCreationService},
    runtime_backend::require_docker_test_build,
    ssh_keys::SshKeyService,
    vast_api::{DockerTemplate, OfferSearchCoverage, VastApiClient},
};

const LIMIT: usize = 24;
const MACHINE_LIMIT: usize = 64;
const QUOTE_TTL: Duration = Duration::from_secs(180);
const MICROUSD: f64 = 1_000_000.0;

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct TestOffer {
    offer: OfferCandidate,
    hourly_microusd: u64,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct TestOffers {
    quote_id: Uuid,
    template_hash: String,
    launch_mode: String,
    storage_gb: u32,
    offers: Vec<TestOffer>,
    coverage: OfferSearchCoverage,
}

pub(super) struct CachedQuotes {
    id: Uuid,
    observed_at: Instant,
    account: String,
    preferences: ServerPreferences,
    template: DockerTemplate,
    offers: Vec<TestOffer>,
}

fn api(context: &AppContext, provider_key: &str) -> VastApiClient {
    VastApiClient::new(context.http_client.clone(), context.config.vast_base_url.clone(), provider_key.to_owned())
}

pub(crate) async fn search(context: &AppContext) -> AppResult<Option<TestOffers>> {
    if !cfg!(debug_assertions) {
        return Ok(None);
    }
    let snapshot = context.load_state().await;
    let preferences = snapshot.server_preferences;
    if preferences.docker_template_hash.trim().is_empty() {
        return Ok(None);
    }
    let key = snapshot.credentials.vast_api_key;
    if key.trim().is_empty() {
        return Err(AppError::InvalidInput("Set a Vast API key to find Docker test offers.".into()));
    }
    let vast = api(context, &key);
    let template = vast.resolve_docker_template(&preferences).await?;
    let result = vast.search_docker_candidates(&preferences, &template, LIMIT, None).await?;
    let selector = OfferSelector { scoring: context.config.scoring.clone() };
    let offers: Vec<_> = selector.rank_backend_offers(result.offers, &snapshot.location, &[100.0, 500.0, 1500.0], ExecutionBackend::Docker)
        .into_iter().filter_map(|offer| quote(offer, &preferences)).collect();
    let current = context.load_state().await;
    if current.credentials.vast_api_key != key || current.server_preferences != preferences {
        return Err(AppError::Cancelled);
    }
    let quote_id = Uuid::new_v4();
    *context.docker_test_quotes.write().await = Some(CachedQuotes {
        id: quote_id,
        observed_at: Instant::now(),
        account: provider_key_fingerprint(&key),
        preferences: preferences.clone(),
        template: template.clone(),
        offers: offers.clone(),
    });
    Ok(Some(TestOffers {
        quote_id,
        template_hash: template.hash,
        launch_mode: template.launch_mode,
        storage_gb: preferences.storage_gb,
        offers,
        coverage: result.coverage,
    }))
}

fn quote(offer: OfferCandidate, preferences: &ServerPreferences) -> Option<TestOffer> {
    let estimate = offer.hourly_price.max(offer.compute_hourly_price + offer.storage_hourly_price);
    if offer.execution_backend != ExecutionBackend::Docker
        || offer.offer_type != "on-demand"
        || machine_id(&offer).is_none()
        || !(30..=offer.available_storage_gb.min(10000)).contains(&preferences.storage_gb)
        || !estimate.is_finite() || estimate <= 0.0
        || !crate::commands::offer_matches_server_preferences(&offer, preferences)
        || (preferences.max_hourly_price > 0.0 && estimate > preferences.max_hourly_price)
    {
        return None;
    }
    let hourly_microusd = (estimate * MICROUSD).ceil() as u64;
    Some(TestOffer { offer, hourly_microusd })
}

fn verify_offer(approved: &TestOffer, current: &TestOffer) -> AppResult<()> {
    if current.offer.candidate_key() != approved.offer.candidate_key()
        || current.offer.machine_id != approved.offer.machine_id
        || current.hourly_microusd > approved.hourly_microusd
    {
        return Err(stale_quote());
    }
    Ok(())
}

fn machine_id(offer: &OfferCandidate) -> Option<u64> {
    offer.machine_id.as_deref()?.parse::<u64>().ok().filter(|&id| id > 0)
}

fn stale_quote() -> AppError {
    AppError::InvalidInput("The Docker quote expired or its offer, account, settings, template, or price changed. Review the latest offers and confirm again. No rental was requested.".into())
}

pub(crate) async fn rent(context: &AppContext, quote_id: Uuid, candidate_key: &str) -> AppResult<String> {
    require_docker_test_build()?;
    // Use the existing orchestration lock so an allocation cannot race a KVM rental,
    // an instance action, or another test confirmation. Do not queue paid requests.
    let guard = context.orchestration_guard.try_lock().map_err(|_| AppError::Command("Another rental operation is running.".into()))?;
    if *guard || context.quit_rental_cleanup.load(Ordering::SeqCst) {
        return Err(AppError::Command("Wait for the current instance action before renting a test container.".into()));
    }
    InstanceLifecycleService::ensure_actions_idle()?;
    let snapshot = context.load_state().await;
    if let Some(attempt) = snapshot.pending_provider_creation {
        return Err(AppError::InvalidInput(format!(
            "A previous Vast rental request is unresolved ({}). Check Rented Servers or your Vast account. No new rental was requested.",
            attempt.provider_label,
        )));
    }
    let key = snapshot.credentials.vast_api_key;
    let batch = {
        let mut cache = context.docker_test_quotes.write().await;
        if !cache.as_ref().is_some_and(|batch| {
            batch.id == quote_id && batch.observed_at.elapsed() < QUOTE_TTL
                && batch.account == provider_key_fingerprint(&key)
                && batch.preferences == snapshot.server_preferences
                && batch.offers.iter().any(|entry| entry.offer.candidate_key() == candidate_key)
        }) {
            return Err(stale_quote());
        }
        cache.take().ok_or_else(stale_quote)?
    };
    let approved = batch.offers.iter().find(|entry| entry.offer.candidate_key() == candidate_key)
        .ok_or_else(stale_quote)?;
    context.feedback.require_rental_enrollment(context).await?;
    context.cancel_requested.store(false, Ordering::SeqCst);
    let vast = api(context, &key);

    // Reuse the onboarded public key; no desktop password, provider key, or setup
    // script goes into the container. SSH is available only if the template exposes it.
    let app_data_dir = context.state_store.path().parent().ok_or_else(|| AppError::State("Could not resolve the SSH key directory".into()))?;
    let ssh = SshKeyService::new(snapshot.ssh.key_name);
    let paths = ssh.ensure_keypair(app_data_dir).await?;
    let uploaded = tokio::time::timeout(Duration::from_secs(15), ssh.upload_public_key_if_missing(&vast, &paths.public_key_path))
        .await.map_err(|_| AppError::Api("Vast SSH key sync timed out. No rental was requested.".into()))??;
    context.update_state(|state| {
        if state.credentials.vast_api_key == key {
            state.ssh.private_key_path = paths.private_key_path.display().to_string();
            state.ssh.public_key_path = paths.public_key_path.display().to_string();
            state.ssh.uploaded_to_vast |= uploaded;
        }
    }).await?;

    // Vast's `id` search filter can omit a still-visible offer. Query its physical
    // machine with the same template constraints, then pin the original offer ID.
    let template = vast.resolve_docker_template(&batch.preferences).await?;
    if template != batch.template {
        return Err(stale_quote());
    }
    let machine_id = machine_id(&approved.offer).ok_or_else(stale_quote)?;
    let current = vast.search_docker_candidates(&batch.preferences, &template, MACHINE_LIMIT, Some(machine_id)).await?;
    let selector = OfferSelector { scoring: context.config.scoring.clone() };
    let fresh = selector.rank_backend_offers(current.offers, &snapshot.location, &[100.0, 500.0, 1500.0], ExecutionBackend::Docker)
        .into_iter().find(|offer| offer.id == approved.offer.id)
        .and_then(|offer| quote(offer, &batch.preferences)).ok_or_else(stale_quote)?;
    verify_offer(approved, &fresh)?;
    let intent = ProviderLaunchIntent {
        execution_backend: ExecutionBackend::Docker,
        template_hash: template.hash,
        storage_gb: batch.preferences.storage_gb,
        candidate_key: approved.offer.candidate_key(),
        docker_test: Some(DockerTestLaunch {
            launch_mode: template.launch_mode,
            template_config_hash: template.config_hash,
            approved_hourly_microusd: approved.hourly_microusd,
        }),
    };
    let attempt = ProviderCreationService::prepare_intent(context, &fresh.offer, &key, intent, Some(&batch.preferences)).await?;
    let instance = match ProviderCreationService::submit_intent(context, &attempt, None, Some(&batch.preferences)).await {
        Ok(instance) => instance,
        Err(error) => {
            if context.load_state().await.pending_provider_creation.is_some_and(|pending| pending.request_id == attempt.request_id) {
                return Err(AppError::Api(format!(
                    "Vast did not confirm the outcome of {}. No second request was sent. Check Rented Servers or Vast before retrying. {error}", attempt.provider_label
                )));
            }
            return Err(error);
        }
    };
    ProviderCreationService::record_docker_test(context, &attempt, &instance, false).await?;
    Ok(instance.id.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{models::{app_state::LocationState, vast::VastOffer}, services::app_config::AppConfig};
    use serde_json::json;

    fn candidate(id: u64, machine: u64, price: f64) -> OfferCandidate {
        let vast = VastOffer::from_value(&json!({
            "id": id, "machine_id": machine, "num_gpus": 1, "gpu_name": "RTX 4090",
            "dph_total": price, "disk_space": 200, "offer_type": "on-demand",
        })).unwrap();
        OfferSelector { scoring: AppConfig::default().scoring }
            .rank_backend_offers(vec![vast], &LocationState::default(), &[], ExecutionBackend::Docker)
            .pop().unwrap()
    }

    #[test]
    fn quote_checks_current_disk_limit_and_full_hourly_estimate() {
        let mut preferences = ServerPreferences::default();
        let mut offer = candidate(1, 2, 0.149);
        offer.compute_hourly_price = 0.150;
        offer.storage_hourly_price = 0.010;
        let entry = quote(offer.clone(), &preferences).unwrap();
        assert_eq!(entry.hourly_microusd, 160_000);
        preferences.max_hourly_price = 0.15;
        assert!(quote(offer.clone(), &preferences).is_none());
        preferences.max_hourly_price = 0.17;
        preferences.storage_gb = 201;
        assert!(quote(offer, &preferences).is_none());
    }

    #[test]
    fn an_approved_offer_cannot_be_substituted_or_increase_in_price() {
        let preferences = ServerPreferences::default();
        let at = |id, machine, price| quote(candidate(id, machine, price), &preferences).unwrap();
        let approved = at(1, 2, 0.1);
        assert!(verify_offer(&approved, &at(1, 2, 0.09)).is_ok());
        assert!(verify_offer(&approved, &at(1, 2, 0.11)).is_err());
        assert!(verify_offer(&approved, &at(1, 3, 0.09)).is_err());
        assert!(verify_offer(&approved, &at(7, 2, 0.09)).is_err());
    }
}
