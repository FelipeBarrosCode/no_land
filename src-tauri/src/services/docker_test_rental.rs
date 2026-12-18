//! Vast allocation admission for Docker test rentals. This never starts a stream or runs guest provisioning.
use std::{
    collections::{BTreeMap, VecDeque},
    sync::{atomic::Ordering, Arc},
    time::{Duration, Instant},
};

use serde::Serialize;
use tokio::sync::OnceCell;
use uuid::Uuid;

use crate::{
    errors::{AppError, AppResult},
    models::app_state::{
        DockerTestLaunch, ExecutionBackend, LocationState, OfferCandidate,
        OfferCountryAvailability, PersistedAppState, ProviderLaunchIntent, ServerPreferences,
    },
};

use super::{
    app_context::AppContext,
    instance_lifecycle::InstanceLifecycleService,
    offer_selector::OfferSelector,
    provider_creation::{provider_key_fingerprint, ProviderCreationService},
    ssh_keys::SshKeyService,
    vast_api::{
        DockerTemplate, OfferSearchCoverage, VastApiClient, DOCKER_MARKET_LIMIT,
        DOCKER_STORAGE_MAX_GB,
    },
};

const MARKET_TTL: Duration = Duration::from_secs(180);
const QUOTE_TTL: Duration = Duration::from_secs(180);
const MAX_QUOTES: usize = 64;
const MICROUSD: f64 = 1_000_000.0;
const MAX_SAFE_MICROUSD: f64 = 9_007_199_254_740_991.0; // Exact integer on the UI wire.

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct TestOffer {
    offer: OfferCandidate,
    hourly_microusd: u64,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct TestOffers {
    market_id: Uuid,
    template_hash: String,
    launch_mode: String,
    storage_gb: u32,
    minimum_storage_gb: u32,
    offers: Vec<TestOffer>,
    coverage: OfferSearchCoverage,
    page: usize,
    // Displayable rows in this snapshot, not a provider-wide total.
    total_offers: usize,
    has_next_page: bool,
    available_countries: Vec<OfferCountryAvailability>,
    provisioning_available: bool,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct RentalQuote {
    quote_id: Uuid,
    storage_gb: u32,
    hourly_microusd: u64,
    template_hash: String,
    launch_mode: String,
}

#[derive(Clone)]
struct RentalBinding {
    account: String,
    preferences: ServerPreferences,
}

impl RentalBinding {
    fn from_state(state: &PersistedAppState) -> Self {
        Self {
            account: provider_key_fingerprint(&state.credentials.vast_api_key),
            preferences: state.server_preferences.clone(),
        }
    }

    fn matches(&self, state: &PersistedAppState) -> bool {
        self.preferences == state.server_preferences
            && self.account == provider_key_fingerprint(&state.credentials.vast_api_key)
    }
}

struct Market {
    id: Uuid,
    binding: RentalBinding,
    snapshot: OnceCell<MarketSnapshot>,
}

struct MarketSnapshot {
    observed_at: Instant,
    template: DockerTemplate,
    storage_gb: u32,
    offers: Vec<TestOffer>,
    coverage: OfferSearchCoverage,
    available_countries: Vec<OfferCountryAvailability>,
}

impl MarketSnapshot {
    fn is_fresh(&self) -> bool {
        self.observed_at.elapsed() < MARKET_TTL
    }

    fn page(&self, market_id: Uuid, page: usize, page_size: usize) -> TestOffers {
        let total_offers = self.offers.len();
        let page_size = page_size.clamp(1, DOCKER_MARKET_LIMIT);
        let last_page = total_offers.div_ceil(page_size).max(1);
        let page = page.clamp(1, last_page);
        let start = (page - 1) * page_size;
        let end = (start + page_size).min(total_offers);
        TestOffers {
            provisioning_available: super::runtime_backend::DOCKER_PROVISIONING_AVAILABLE,
            market_id,
            template_hash: self.template.hash.clone(),
            launch_mode: self.template.launch_mode.clone(),
            storage_gb: self.storage_gb,
            minimum_storage_gb: self.template.minimum_storage_gb,
            offers: self.offers[start..end].to_vec(),
            coverage: self.coverage.clone(),
            page,
            total_offers,
            has_next_page: page < last_page,
            available_countries: self.available_countries.clone(),
        }
    }
}

struct CachedQuote {
    id: Uuid,
    observed_at: Instant,
    binding: RentalBinding,
    template: DockerTemplate,
    storage_gb: u32,
    approved: TestOffer,
}

impl CachedQuote {
    fn is_fresh(&self) -> bool {
        self.observed_at.elapsed() < QUOTE_TTL
    }

    fn response(&self) -> RentalQuote {
        RentalQuote {
            quote_id: self.id,
            storage_gb: self.storage_gb,
            hourly_microusd: self.approved.hourly_microusd,
            template_hash: self.template.hash.clone(),
            launch_mode: self.template.launch_mode.clone(),
        }
    }

    fn launch_intent(&self) -> ProviderLaunchIntent {
        ProviderLaunchIntent {
            setup_steps: vec![],
            execution_backend: ExecutionBackend::Docker,
            template_hash: self.template.hash.clone(),
            storage_gb: self.storage_gb,
            candidate_key: self.approved.offer.candidate_key(),
            desktop_username: None,
            docker_test: Some(DockerTestLaunch {
                launch_mode: self.template.launch_mode.clone(),
                template_config_hash: self.template.config_hash.clone(),
                approved_hourly_microusd: self.approved.hourly_microusd,
            }),
        }
    }
}

#[derive(Default)]
pub(super) struct DockerTestCache {
    market: Option<Arc<Market>>,
    // Independent approvals: a market refresh or another edit cannot replace a quote UUID.
    quotes: VecDeque<CachedQuote>,
}

impl DockerTestCache {
    fn market_for(&mut self, state: &PersistedAppState, refresh: bool) -> Arc<Market> {
        if let Some(market) = self.market.as_ref().filter(|market| {
            market.binding.matches(state)
                && market
                    .snapshot
                    .get()
                    .is_none_or(|snapshot| !refresh && snapshot.is_fresh())
        }) {
            return Arc::clone(market);
        }
        let market = Arc::new(Market {
            id: Uuid::new_v4(),
            binding: RentalBinding::from_state(state),
            snapshot: OnceCell::new(),
        });
        self.market = Some(Arc::clone(&market));
        market
    }

    fn is_current_market(&self, market: &Arc<Market>) -> bool {
        self.market
            .as_ref()
            .is_some_and(|current| Arc::ptr_eq(current, market))
    }

    fn insert_quote(&mut self, entry: CachedQuote) -> RentalQuote {
        self.quotes.retain(CachedQuote::is_fresh);
        if self.quotes.len() == MAX_QUOTES {
            self.quotes.pop_front();
        }
        let response = entry.response();
        self.quotes.push_back(entry);
        response
    }

    fn take_quote(
        &mut self,
        state: &PersistedAppState,
        id: Uuid,
        candidate_key: &str,
    ) -> AppResult<CachedQuote> {
        self.quotes.retain(CachedQuote::is_fresh);
        let index = self
            .quotes
            .iter()
            .position(|entry| {
                entry.id == id
                    && entry.approved.offer.candidate_key == candidate_key
                    && entry.binding.matches(state)
            })
            .ok_or_else(stale_quote)?;
        self.quotes.remove(index).ok_or_else(stale_quote)
    }
}

fn api(context: &AppContext, provider_key: &str) -> VastApiClient {
    VastApiClient::new(
        context.http_client.clone(),
        context.config.vast_base_url.clone(),
        provider_key.to_owned(),
    )
}

pub(crate) async fn search(
    context: &AppContext,
    page: usize,
    page_size: usize,
    refresh: bool,
) -> AppResult<Option<TestOffers>> {
    let (market, key, location) = {
        let state = context.state.read().await;
        if state
            .server_preferences
            .docker_template_hash
            .trim()
            .is_empty()
        {
            return Ok(None);
        }
        if state.credentials.vast_api_key.trim().is_empty() {
            return Err(AppError::InvalidInput(
                "Set a Vast API key to find Docker test offers.".into(),
            ));
        }
        let market = context.docker_test_cache.lock().market_for(&state, refresh);
        (
            market,
            state.credentials.vast_api_key.clone(),
            state.location.clone(),
        )
    };

    // Concurrent pages join the same load. If settings or the active market
    // change, completing this cell cannot overwrite or clear the new market.
    let result = market
        .snapshot
        .get_or_try_init(|| fetch_market(context, &key, &market.binding.preferences, &location))
        .await;
    {
        let state = context.state.read().await;
        if !market.binding.matches(&state)
            || !context.docker_test_cache.lock().is_current_market(&market)
        {
            return Err(AppError::Cancelled);
        }
    }
    let snapshot = result?;
    if !snapshot.is_fresh() {
        return Err(AppError::Cancelled);
    }
    Ok(Some(snapshot.page(market.id, page, page_size)))
}

async fn fetch_market(
    context: &AppContext,
    key: &str,
    preferences: &ServerPreferences,
    location: &LocationState,
) -> AppResult<MarketSnapshot> {
    let vast = api(context, key);
    let template = vast.resolve_docker_template(preferences).await?;
    // A template may require more than the saved default, which is also used by KVM.
    let storage_gb = preferences.storage_gb.max(template.minimum_storage_gb);
    // Country availability must describe the whole matching market, not only this page/country.
    let mut global_preferences = preferences.clone();
    global_preferences.geolocation_country_code = "GLOBAL".into();
    let result = vast
        .search_docker_market(&global_preferences, &template, storage_gb)
        .await?;
    let selector = OfferSelector {
        scoring: context.config.scoring.clone(),
    };
    let all_offers: Vec<_> = selector
        .rank_backend_offers(result.offers, location, &[], ExecutionBackend::Docker)
        .into_iter()
        .filter_map(|offer| priced_offer(offer, preferences, &template, storage_gb))
        .collect();
    let mut counts = BTreeMap::<String, usize>::new();
    for entry in &all_offers {
        let code = entry.offer.country.trim().to_uppercase();
        if code.len() == 2 && code.chars().all(|ch| ch.is_ascii_alphabetic()) {
            *counts.entry(code).or_default() += 1;
        }
    }
    let available_countries = counts
        .into_iter()
        .map(|(code, offer_count)| OfferCountryAvailability { code, offer_count })
        .collect();
    let country = preferences.geolocation_country_code.trim();
    let offers = all_offers
        .into_iter()
        .filter(|entry| {
            country.is_empty()
                || country.eq_ignore_ascii_case("GLOBAL")
                || entry.offer.country.eq_ignore_ascii_case(country)
        })
        .collect();
    Ok(MarketSnapshot {
        observed_at: Instant::now(),
        template,
        storage_gb,
        offers,
        coverage: result.coverage,
        available_countries,
    })
}

pub(crate) async fn quote_offer(
    context: &AppContext,
    market_id: Uuid,
    candidate_key: &str,
    storage_gb: u32,
) -> AppResult<RentalQuote> {
    let (market, key) = {
        let state = context.state.read().await;
        let cache = context.docker_test_cache.lock();
        let market = cache
            .market
            .as_ref()
            .filter(|market| market.id == market_id && market.binding.matches(&state))
            .ok_or_else(stale_market)?;
        (Arc::clone(market), state.credentials.vast_api_key.clone())
    };
    let snapshot = market
        .snapshot
        .get()
        .filter(|snapshot| snapshot.is_fresh())
        .ok_or_else(stale_market)?;
    let listed = snapshot
        .offers
        .iter()
        .find(|entry| entry.offer.candidate_key == candidate_key)
        .ok_or_else(stale_market)?;
    let minimum = snapshot.template.minimum_storage_gb;
    let maximum = storage_limit(&listed.offer);
    if !(minimum..=maximum).contains(&storage_gb) {
        return Err(AppError::InvalidInput(format!(
            "Storage must be between {minimum} and {maximum} GB for this Docker offer."
        )));
    }
    let current = exact_offer(
        context,
        &api(context, &key),
        &market.binding.preferences,
        &snapshot.template,
        &listed.offer,
        storage_gb,
    )
    .await?;

    let state = context.state.read().await;
    let mut cache = context.docker_test_cache.lock();
    if !cache.is_current_market(&market) || !market.binding.matches(&state) || !snapshot.is_fresh()
    {
        return Err(stale_market());
    }
    Ok(cache.insert_quote(CachedQuote {
        id: Uuid::new_v4(),
        observed_at: Instant::now(),
        binding: market.binding.clone(),
        template: snapshot.template.clone(),
        storage_gb,
        approved: current,
    }))
}

fn storage_limit(offer: &OfferCandidate) -> u32 {
    offer.available_storage_gb.min(DOCKER_STORAGE_MAX_GB)
}

fn priced_offer(
    offer: OfferCandidate,
    preferences: &ServerPreferences,
    template: &DockerTemplate,
    storage_gb: u32,
) -> Option<TestOffer> {
    let estimate = offer
        .hourly_price
        .max(offer.compute_hourly_price + offer.storage_hourly_price);
    let micros = (estimate * MICROUSD).ceil();
    if offer.execution_backend != ExecutionBackend::Docker
        || offer.offer_type != "on-demand"
        || machine_id(&offer).is_none()
        || !(template.minimum_storage_gb..=storage_limit(&offer)).contains(&storage_gb)
        || !offer.hourly_price.is_finite()
        || offer.hourly_price <= 0.0
        || !(1.0..=MAX_SAFE_MICROUSD).contains(&micros)
        || !crate::commands::offer_matches_server_preferences(&offer, preferences)
        || (preferences.max_hourly_price > 0.0 && estimate > preferences.max_hourly_price)
    {
        return None;
    }
    Some(TestOffer {
        offer,
        hourly_microusd: micros as u64,
    })
}

async fn exact_offer(
    context: &AppContext,
    vast: &VastApiClient,
    preferences: &ServerPreferences,
    template: &DockerTemplate,
    expected: &OfferCandidate,
    storage_gb: u32,
) -> AppResult<TestOffer> {
    let machine = machine_id(expected).ok_or_else(stale_quote)?;
    let offer = vast
        .find_docker_candidate(preferences, template, storage_gb, machine, expected.id)
        .await?
        .ok_or_else(stale_quote)?;
    let location = context.state.read().await.location.clone();
    let selector = OfferSelector {
        scoring: context.config.scoring.clone(),
    };
    let current = selector
        .rank_backend_offers(vec![offer], &location, &[], ExecutionBackend::Docker)
        .pop()
        .and_then(|offer| priced_offer(offer, preferences, template, storage_gb))
        .ok_or_else(stale_quote)?;
    if !same_offer(expected, &current.offer) {
        return Err(stale_quote());
    }
    Ok(current)
}

fn same_offer(expected: &OfferCandidate, current: &OfferCandidate) -> bool {
    current.id == expected.id
        && current.machine_id == expected.machine_id
        && current.execution_backend == expected.execution_backend
        && current.offer_type == expected.offer_type
}

fn verify_offer(approved: &TestOffer, current: &TestOffer) -> AppResult<()> {
    if !same_offer(&approved.offer, &current.offer)
        || current.hourly_microusd > approved.hourly_microusd
    {
        return Err(stale_quote());
    }
    Ok(())
}

fn machine_id(offer: &OfferCandidate) -> Option<u64> {
    offer
        .machine_id
        .as_deref()?
        .parse::<u64>()
        .ok()
        .filter(|&id| id > 0)
}

fn stale_market() -> AppError {
    AppError::InvalidInput("The Docker market snapshot expired or changed. Review the latest offers. No rental was requested.".into())
}

fn stale_quote() -> AppError {
    AppError::InvalidInput("The Docker quote expired or its offer, account, settings, template, or price changed. Review the latest offers and confirm again. No rental was requested.".into())
}

async fn require_current_approval(
    context: &AppContext,
    approved: &CachedQuote,
    key: &str,
) -> AppResult<()> {
    let state = context.state.read().await;
    if !approved.is_fresh()
        || !approved.binding.matches(&state)
        || state.credentials.vast_api_key != key
    {
        return Err(stale_quote());
    }
    Ok(())
}

pub(crate) async fn rent(
    context: &AppContext,
    quote_id: Uuid,
    candidate_key: &str,
) -> AppResult<String> {
    // Use the existing orchestration lock so an allocation cannot race a KVM rental,
    // an instance action, or another test confirmation. Do not queue paid requests.
    let guard = context
        .orchestration_guard
        .try_lock()
        .map_err(|_| AppError::Command("Another rental operation is running.".into()))?;
    if *guard || context.quit_rental_cleanup.load(Ordering::SeqCst) {
        return Err(AppError::Command(
            "Wait for the current instance action before renting a test container.".into(),
        ));
    }
    InstanceLifecycleService::ensure_actions_idle()?;
    let (approved, key, ssh_key_name) = {
        let state = context.state.read().await;
        if let Some(attempt) = &state.pending_provider_creation {
            return Err(AppError::InvalidInput(format!(
                "A previous Vast rental request is unresolved ({}). Check Rented Servers or your Vast account. No new rental was requested.",
                attempt.provider_label,
            )));
        }
        let approved =
            context
                .docker_test_cache
                .lock()
                .take_quote(&state, quote_id, candidate_key)?;
        (
            approved,
            state.credentials.vast_api_key.clone(),
            state.ssh.key_name.clone(),
        )
    };
    context.cancel_requested.store(false, Ordering::SeqCst);
    let vast = api(context, &key);

    // Reuse the onboarded public key; no desktop password, provider key, or setup
    // script goes into the container. SSH is available only if the template exposes it.
    let app_data_dir = context
        .state_store
        .path()
        .parent()
        .ok_or_else(|| AppError::State("Could not resolve the SSH key directory".into()))?;
    let ssh = SshKeyService::new(ssh_key_name);
    let paths = ssh.ensure_keypair(app_data_dir).await?;
    require_current_approval(context, &approved, &key).await?;
    let uploaded = tokio::time::timeout(
        Duration::from_secs(15),
        ssh.upload_public_key_if_missing(&vast, &paths.public_key_path),
    )
    .await
    .map_err(|_| AppError::Api("Vast SSH key sync timed out. No rental was requested.".into()))??;
    context
        .update_state(|state| {
            if state.credentials.vast_api_key == key {
                state.ssh.private_key_path = paths.private_key_path.display().to_string();
                state.ssh.public_key_path = paths.public_key_path.display().to_string();
                state.ssh.uploaded_to_vast |= uploaded;
            }
        })
        .await?;

    let preferences = &approved.binding.preferences;
    let template = vast.resolve_docker_template(preferences).await?;
    if template != approved.template {
        return Err(stale_quote());
    }
    let fresh = exact_offer(
        context,
        &vast,
        preferences,
        &template,
        &approved.approved.offer,
        approved.storage_gb,
    )
    .await?;
    verify_offer(&approved.approved, &fresh)?;
    require_current_approval(context, &approved, &key).await?;
    let intent = approved.launch_intent();
    let attempt = ProviderCreationService::prepare_intent(
        context,
        &fresh.offer,
        &key,
        intent,
        Some(preferences),
    )
    .await?;
    let instance = match ProviderCreationService::submit_intent(
        context,
        &attempt,
        None,
        Some(preferences),
    )
    .await
    {
        Ok(instance) => instance,
        Err(error) => {
            if context
                .load_state()
                .await
                .pending_provider_creation
                .is_some_and(|pending| pending.request_id == attempt.request_id)
            {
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
    use crate::{
        models::vast::VastOffer,
        services::{
            app_config::AppConfig, app_context::AppContext,
            instance_lifecycle::InstanceLifecycleService, state_store::JsonStateStore,
        },
    };
    use serde_json::json;
    use std::sync::{Arc, Mutex as StdMutex};
    use tempfile::TempDir;
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        net::TcpListener,
        task::JoinHandle,
    };

    const SYNTHETIC_KEY: &str = "synthetic-docker-account";
    const QUOTE_CANDIDATE: &str = "vast:docker:91:on-demand";

    struct RequestRecorder {
        base_url: String,
        requests: Arc<StdMutex<Vec<(String, String)>>>,
        task: JoinHandle<()>,
    }

    impl RequestRecorder {
        async fn start() -> Self {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let base_url = format!("http://{}", listener.local_addr().unwrap());
            let requests = Arc::new(StdMutex::new(Vec::new()));
            let recorded = requests.clone();
            let task = tokio::spawn(async move {
                loop {
                    let Ok((mut stream, _)) = listener.accept().await else {
                        break;
                    };
                    let mut bytes = Vec::new();
                    loop {
                        if bytes.windows(4).any(|part| part == b"\r\n\r\n") {
                            break;
                        }
                        let mut chunk = [0; 4096];
                        let Ok(count) = stream.read(&mut chunk).await else {
                            break;
                        };
                        if count == 0 {
                            break;
                        }
                        bytes.extend_from_slice(&chunk[..count]);
                    }
                    if let Some(line) = String::from_utf8_lossy(&bytes)
                        .lines()
                        .next()
                        .map(str::to_owned)
                    {
                        let mut parts = line.split_whitespace();
                        if let (Some(method), Some(path)) = (parts.next(), parts.next()) {
                            recorded
                                .lock()
                                .unwrap()
                                .push((method.to_owned(), path.to_owned()));
                        }
                    }
                    let body = r#"{"error":"test recorder refuses provider operations"}"#;
                    let response = format!(
                        "HTTP/1.1 500 Internal Server Error\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        body.len(),
                        body,
                    );
                    let _ = stream.write_all(response.as_bytes()).await;
                    let _ = stream.flush().await;
                }
            });
            Self {
                base_url,
                requests,
                task,
            }
        }

        fn requests(&self) -> Vec<(String, String)> {
            self.requests.lock().unwrap().clone()
        }
    }

    impl Drop for RequestRecorder {
        fn drop(&mut self) {
            self.task.abort();
        }
    }

    struct RentalFixture {
        _root: TempDir,
        context: AppContext,
        provider: RequestRecorder,
    }

    async fn rental_fixture() -> RentalFixture {
        let root = tempfile::tempdir().unwrap();
        let app_data = root.path().join("app-data");
        std::fs::create_dir_all(&app_data).unwrap();
        let provider = RequestRecorder::start().await;
        let config = AppConfig {
            vast_base_url: provider.base_url.clone(),
            ..AppConfig::default()
        };
        let store = Arc::new(JsonStateStore::new(
            app_data.join("state.json"),
            config.state_schema_version,
        ));
        let mut state = PersistedAppState::default();
        state.credentials.vast_api_key = SYNTHETIC_KEY.into();
        let mut context = AppContext::new(config, store, state);
        context.http_client = reqwest::Client::builder().no_proxy().build().unwrap();
        RentalFixture {
            _root: root,
            context,
            provider,
        }
    }

    async fn seed_quote(context: &AppContext, expired: bool) -> Uuid {
        let state = context.load_state().await;
        let mut quote = approval(&state, 175);
        if expired {
            quote.observed_at -= QUOTE_TTL;
        }
        let id = quote.id;
        context.docker_test_cache.lock().quotes.push_back(quote);
        id
    }

    async fn assert_no_rental_side_effects(fixture: &RentalFixture, variant: &str) {
        assert!(
            fixture.provider.requests().is_empty(),
            "BE-S02-F002-{variant}: rejected approval causes no local provider requests"
        );
        assert_eq!(
            fixture.context.load_state().await.pending_provider_creation,
            None,
            "BE-S02-F002-{variant}: pending provider-create state is unchanged"
        );
        assert!(
            !fixture._root.path().join("app-data/keys").exists(),
            "BE-S02-F002-{variant}: rejection happens before SSH key setup"
        );
    }

    fn candidate(id: u64, machine: u64, price: f64) -> OfferCandidate {
        let vast = VastOffer::from_value(&json!({
            "id": id, "machine_id": machine, "num_gpus": 1, "gpu_name": "RTX 4090",
            "dph_total": price, "disk_space": 200, "offer_type": "on-demand",
        }))
        .unwrap();
        OfferSelector {
            scoring: AppConfig::default().scoring,
        }
        .rank_backend_offers(
            vec![vast],
            &LocationState::default(),
            &[],
            ExecutionBackend::Docker,
        )
        .pop()
        .unwrap()
    }

    fn template() -> DockerTemplate {
        super::super::vast_api::parse_docker_template(&json!({"templates":[{
            "hash_id": "fixture", "image": "fixture", "runtype": "jupyter", "recommended_disk_space": 31.5,
        }]}), "fixture").unwrap()
    }

    fn listed(id: u64, machine: u64, price: f64) -> TestOffer {
        priced_offer(
            candidate(id, machine, price),
            &ServerPreferences::default(),
            &template(),
            100,
        )
        .unwrap()
    }

    fn snapshot(offers: Vec<TestOffer>) -> MarketSnapshot {
        MarketSnapshot {
            available_countries: vec![],
            observed_at: Instant::now(),
            template: template(),
            storage_gb: 100,
            coverage: OfferSearchCoverage {
                execution_backend: ExecutionBackend::Docker,
                fetched_at: chrono::Utc::now(),
                country_code: Some("US".into()),
                returned_rows: offers.len(),
                unique_offers: offers.len(),
                unique_physical_machines: offers.len(),
                rows_without_machine_id: 0,
                partitions: vec![],
            },
            offers,
        }
    }

    fn approval(state: &PersistedAppState, storage_gb: u32) -> CachedQuote {
        CachedQuote {
            id: Uuid::new_v4(),
            observed_at: Instant::now(),
            binding: RentalBinding::from_state(state),
            template: template(),
            storage_gb,
            approved: listed(91, 17, 0.125),
        }
    }

    #[test]
    fn country_availability_is_not_limited_to_the_current_page() {
        let mut market = snapshot(vec![listed(3, 13, 0.1), listed(1, 11, 0.1)]);
        market.available_countries = vec![
            OfferCountryAvailability {
                code: "BR".into(),
                offer_count: 1,
            },
            OfferCountryAvailability {
                code: "US".into(),
                offer_count: 1,
            },
        ];
        let id = Uuid::new_v4();
        for page in [1, 2] {
            let response = market.page(id, page, 1);
            assert_eq!(response.offers.len(), 1);
            assert_eq!(response.available_countries.len(), 2);
            assert_eq!(response.available_countries[0].code, "BR");
            assert_eq!(response.available_countries[1].offer_count, 1);
        }
    }

    #[test]
    fn pages_reuse_the_market_order_and_clamp_both_ends() {
        let market_id = Uuid::new_v4();
        let market = snapshot(vec![
            listed(3, 13, 0.1),
            listed(1, 11, 0.1),
            listed(2, 12, 0.1),
        ]);
        let first = serde_json::to_value(market.page(market_id, 0, 2)).unwrap();
        assert_eq!(first["page"], 1);
        assert_eq!(first["marketId"], market_id.to_string());
        assert!(first.get("quoteId").is_none());
        assert_eq!(first["minimumStorageGb"], 32);
        assert_eq!(first["totalOffers"], 3);
        assert_eq!(first["coverage"]["returnedRows"], 3);
        assert_eq!(first["offers"][0]["offer"]["id"], 3);
        assert_eq!(first["offers"][1]["offer"]["id"], 1);
        assert_eq!(first["offers"][1]["hourlyMicrousd"], 100_000);
        assert_eq!(first["hasNextPage"], true);
        let last = market.page(market_id, usize::MAX, 2);
        assert_eq!(last.page, 2);
        assert_eq!(last.offers.len(), 1);
        assert_eq!(last.offers[0].offer.id, 2);
        assert!(!last.has_next_page);
        assert_eq!(market.page(market_id, 2, 0).offers[0].offer.id, 1);
        let empty = snapshot(vec![]).page(market_id, usize::MAX, usize::MAX);
        assert_eq!(
            (empty.page, empty.total_offers, empty.has_next_page),
            (1, 0, false)
        );
    }

    #[test]
    fn newer_market_is_unchanged_by_an_old_load_and_pages_do_not_refresh_it() {
        let mut cache = DockerTestCache::default();
        let mut state = PersistedAppState::default();
        let stale = cache.market_for(&state, false);
        assert!(Arc::ptr_eq(&cache.market_for(&state, true), &stale));
        state.server_preferences.require_static_ip = true;
        let current = cache.market_for(&state, false);
        assert!(!cache.is_current_market(&stale));
        assert!(!stale.binding.matches(&state));
        assert!(stale.snapshot.set(snapshot(vec![])).is_ok());
        assert!(current.snapshot.set(snapshot(vec![])).is_ok());
        assert!(Arc::ptr_eq(&cache.market_for(&state, false), &current));
        let refreshed = cache.market_for(&state, true);
        assert!(!cache.is_current_market(&current));
        assert!(Arc::ptr_eq(&cache.market_for(&state, false), &refreshed));
        let mut expired = snapshot(vec![]);
        expired.observed_at -= MARKET_TTL;
        assert!(refreshed.snapshot.set(expired).is_ok());
        assert!(!Arc::ptr_eq(&cache.market_for(&state, false), &refreshed));
    }

    #[test]
    fn quotes_are_independent_one_use_and_bound_to_account_candidate_and_all_preferences() {
        let mut state = PersistedAppState::default();
        state.credentials.vast_api_key = "fixture-account".into();
        let mut cache = DockerTestCache::default();
        let market = cache.market_for(&state, false);
        assert!(market.snapshot.set(snapshot(vec![])).is_ok());
        // The later input's response is issued first. Neither the earlier input's
        // eventual response nor refreshing the market can replace that approval.
        let later = cache.insert_quote(approval(&state, 175));
        let earlier = cache.insert_quote(approval(&state, 80));
        assert_ne!(cache.market_for(&state, true).id, market.id);
        let key = "vast:docker:91:on-demand";
        assert!(cache.take_quote(&state, market.id, key).is_err());
        assert!(cache
            .take_quote(&state, later.quote_id, "vast:docker:92:on-demand")
            .is_err());
        let mut changed = state.clone();
        changed.credentials.vast_api_key = "other-fixture-account".into();
        assert!(cache.take_quote(&changed, later.quote_id, key).is_err());
        changed = state.clone();
        changed.server_preferences.include_interruptible = false;
        assert!(cache.take_quote(&changed, later.quote_id, key).is_err());
        let accepted = cache.take_quote(&state, later.quote_id, key).unwrap();
        assert_eq!(accepted.launch_intent().storage_gb, 175);
        assert_eq!(
            accepted.binding.preferences.storage_gb,
            state.server_preferences.storage_gb
        );
        assert!(cache.take_quote(&state, later.quote_id, key).is_err());
        assert_eq!(
            cache
                .take_quote(&state, earlier.quote_id, key)
                .unwrap()
                .storage_gb,
            80
        );
        assert_eq!(
            serde_json::to_value(later).unwrap(),
            json!({
                "quoteId": accepted.id, "storageGb": 175, "hourlyMicrousd": 125_000,
                "templateHash": "fixture", "launchMode": "jupyter",
            })
        );
    }

    #[test]
    fn quote_cache_evicts_old_and_expired_approvals() {
        let mut cache = DockerTestCache::default();
        let state = PersistedAppState::default();
        let key = "vast:docker:91:on-demand";
        let oldest = cache.insert_quote(approval(&state, 100)).quote_id;
        for _ in 0..MAX_QUOTES {
            cache.insert_quote(approval(&state, 100));
        }
        assert_eq!(cache.quotes.len(), MAX_QUOTES);
        assert!(cache.take_quote(&state, oldest, key).is_err());
        let newest = cache.quotes.back_mut().unwrap();
        newest.observed_at -= QUOTE_TTL;
        let expired = newest.id;
        assert!(cache.take_quote(&state, expired, key).is_err());
    }

    #[test]
    fn quote_checks_exact_storage_limits_and_full_hourly_estimate() {
        let mut preferences = ServerPreferences::default();
        let template = template();
        let mut offer = candidate(1, 2, 0.149);
        offer.compute_hourly_price = 0.150;
        offer.storage_hourly_price = 0.010;
        let price = |offer, preferences: &ServerPreferences, storage| {
            priced_offer(offer, preferences, &template, storage)
        };
        assert_eq!(
            price(offer.clone(), &preferences, 175)
                .unwrap()
                .hourly_microusd,
            160_000
        );
        assert!(price(offer.clone(), &preferences, 32).is_some());
        assert!(price(offer.clone(), &preferences, 31).is_none());
        assert!(price(offer.clone(), &preferences, 200).is_some());
        assert!(price(offer.clone(), &preferences, 201).is_none());
        preferences.max_hourly_price = 0.15;
        assert!(price(offer.clone(), &preferences, 175).is_none());
        preferences.max_hourly_price = 0.17;
        offer.available_storage_gb = 12_000;
        assert!(price(offer.clone(), &preferences, 10_000).is_some());
        assert!(price(offer, &preferences, 10_001).is_none());
    }

    // BE-S02-F002-T003 — stale/replayed quote failures stop before key setup or provider I/O.
    #[tokio::test]
    async fn be_s02_f002_t003_rejects_stale_or_replayed_quotes_before_provider_creation() {
        for (variant, scenario) in [
            ("V01", "expired"),
            ("V02", "replayed"),
            ("V03", "wrong-candidate"),
            ("V04", "changed-account"),
            ("V05", "changed-preference"),
        ] {
            let fixture = rental_fixture().await;
            let quote_id = seed_quote(&fixture.context, scenario == "expired").await;
            if scenario == "replayed" {
                let state = fixture.context.load_state().await;
                fixture
                    .context
                    .docker_test_cache
                    .lock()
                    .take_quote(&state, quote_id, QUOTE_CANDIDATE)
                    .expect("the first consumption represents the prior rent");
            }
            if scenario == "changed-account" {
                fixture
                    .context
                    .update_state(|state| {
                        state.credentials.vast_api_key = "other-synthetic-account".into();
                    })
                    .await
                    .unwrap();
            }
            if scenario == "changed-preference" {
                fixture
                    .context
                    .update_state(|state| {
                        state.server_preferences.include_interruptible = false;
                    })
                    .await
                    .unwrap();
            }
            let candidate_key = if scenario == "wrong-candidate" {
                "vast:docker:92:on-demand"
            } else {
                QUOTE_CANDIDATE
            };

            assert!(
                rent(&fixture.context, quote_id, candidate_key)
                    .await
                    .is_err(),
                "BE-S02-F002-{variant}: stale, replayed, or mismatched quote is rejected"
            );
            assert_no_rental_side_effects(&fixture, variant).await;

            // Wrong-candidate lookup must not consume the still-valid quote. State changes
            // invalidate the cache, while expired/replayed entries are already unavailable.
            if scenario == "wrong-candidate" {
                let state = fixture.context.load_state().await;
                fixture
                    .context
                    .docker_test_cache
                    .lock()
                    .take_quote(&state, quote_id, QUOTE_CANDIDATE)
                    .expect(
                        "BE-S02-F002-V03: mismatched candidate leaves the correct quote usable",
                    );
                assert!(fixture
                    .context
                    .docker_test_cache
                    .lock()
                    .take_quote(&state, quote_id, QUOTE_CANDIDATE)
                    .is_err());
            }
        }
    }

    // BE-S02-F002-T004 — orchestration/action contention rejects before consuming approval.
    #[tokio::test]
    async fn be_s02_f002_t004_rejects_competing_operations_before_consuming_quote() {
        for (variant, blocker) in [("V01", "orchestration"), ("V02", "instance-action")] {
            let fixture = rental_fixture().await;
            let quote_id = seed_quote(&fixture.context, false).await;
            let state = fixture.context.load_state().await;

            if blocker == "orchestration" {
                let guard = fixture.context.orchestration_guard.try_lock().unwrap();
                assert!(
                    rent(&fixture.context, quote_id, QUOTE_CANDIDATE)
                        .await
                        .is_err(),
                    "BE-S02-F002-{variant}: held orchestration guard blocks admission"
                );
                drop(guard);
            } else {
                let instance_id = if variant == "V02" {
                    9_100_002
                } else {
                    9_100_001
                };
                let action = InstanceLifecycleService::begin_action(
                    &fixture.context,
                    instance_id,
                    "synthetic test action",
                )
                .await
                .expect("synthetic instance action reserves locally");
                assert!(
                    rent(&fixture.context, quote_id, QUOTE_CANDIDATE)
                        .await
                        .is_err(),
                    "BE-S02-F002-{variant}: active instance action blocks admission"
                );
                drop(action);
            }

            assert_no_rental_side_effects(&fixture, variant).await;
            fixture
                .context
                .docker_test_cache
                .lock()
                .take_quote(&state, quote_id, QUOTE_CANDIDATE)
                .unwrap_or_else(|error| {
                    panic!("BE-S02-F002-{variant}: same quote remains available: {error}")
                });
            assert!(
                fixture
                    .context
                    .docker_test_cache
                    .lock()
                    .take_quote(&state, quote_id, QUOTE_CANDIDATE)
                    .is_err(),
                "BE-S02-F002-{variant}: after release, approval is consumable exactly once"
            );
        }
    }

    #[test]
    fn an_approved_offer_cannot_be_substituted_or_increase_in_price() {
        let approved = listed(1, 2, 0.1);
        assert!(verify_offer(&approved, &listed(1, 2, 0.09)).is_ok());
        assert!(verify_offer(&approved, &listed(1, 2, 0.11)).is_err());
        assert!(verify_offer(&approved, &listed(1, 3, 0.09)).is_err());
        assert!(verify_offer(&approved, &listed(7, 2, 0.09)).is_err());
    }
}
