use std::{
    collections::{BTreeMap, HashSet},
    time::{Duration, Instant},
};

use chrono::{DateTime, Utc};
use noland_network_contracts::runtime_qualification::ExecutionBackend;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use tracing::{debug, info, warn};

use crate::{
    errors::{AppError, AppResult},
    models::{
        app_state::{normalize_docker_template_hash, ProviderLaunchIntent, ServerPreferences},
        vast::{VastInstance, VastOffer, VastSshKey},
    },
};

use super::location::{canonical_country, coordinates_from_fields};

const OFFER_CATEGORIES: [&str; 3] = ["ondemand", "bid", "reserved"];
pub(super) const DOCKER_MARKET_LIMIT: usize = 10_000;
const DOCKER_MARKET_REQUEST_LIMIT: usize = 32;
const DOCKER_MARKET_TIMEOUT: Duration = Duration::from_secs(30);
const DOCKER_MARKET_REQUEST_PAUSE: Duration = Duration::from_millis(250);
// Vast has returned this many rows even with limit=10,000 and truncated=false.
const OBSERVED_DOCKER_MARKET_CHUNK_CAP: usize = 64;
const DOCKER_MACHINE_LIMIT: usize = 64;
pub(super) const DOCKER_STORAGE_MIN_GB: u32 = 30;
pub(super) const DOCKER_STORAGE_MAX_GB: u32 = 10_000;

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct OfferSearchResult {
    pub offers: Vec<VastOffer>,
    pub coverage: OfferSearchCoverage,
}

/// Observed coverage of the requested provider pool, not market size or runtime qualification.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OfferSearchCoverage {
    pub execution_backend: ExecutionBackend,
    /// UTC time the set of category requests finished (RFC 3339 on the wire).
    pub fetched_at: DateTime<Utc>,
    /// `None` means the provider was queried without a country filter.
    pub country_code: Option<String>,
    /// Successful provider rows before offer-ID de-duplication and any local filtering.
    pub returned_rows: usize,
    pub unique_offers: usize,
    /// Distinct known Vast `machine_id`s only, across all successful partitions.
    pub unique_physical_machines: usize,
    pub rows_without_machine_id: usize,
    pub partitions: Vec<OfferSearchPartitionCoverage>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OfferSearchPartitionCoverage {
    /// The provider's `type` value (`ondemand`, `bid` or `reserved`).
    pub category: String,
    pub limit: usize,
    /// Failed partitions have no authoritative row or machine counts.
    pub returned_rows: Option<usize>,
    pub unique_physical_machines: Option<usize>,
    pub rows_without_machine_id: Option<usize>,
    /// The search hit a limit or could not verify the end of this partition.
    pub truncated: bool,
    pub failed: bool,
}

struct OfferSearchQuery {
    min_reliability: f64,
    limit: usize,
    storage_gb: u32,
    country_code: Option<String>,
    require_verified: bool,
    require_datacenter: bool,
    require_avx: bool,
    execution_backend: ExecutionBackend,
}

impl OfferSearchQuery {
    fn payload(&self, category: &str) -> Value {
        let mut payload = json!({
            "limit": self.limit,
            "type": category,
            "rentable": { "eq": true },
            "rented": { "eq": false },
            "reliability": { "gte": self.min_reliability.max(0.8) },
            "gpu_arch": { "eq": "nvidia" },
            "vms_enabled": { "eq": true },
            "num_gpus": { "eq": 1 },
            "allocated_storage": self.storage_gb.max(30),
            "order": [["dph_total", "asc"]]
        });

        if self.execution_backend == ExecutionBackend::Docker {
            payload.as_object_mut().unwrap().remove("vms_enabled");
        }
        if let Some(country_code) = &self.country_code {
            payload["geolocation"] = json!({ "in": [country_code] });
        }
        if self.require_verified {
            payload["verification"] = json!({ "eq": "verified" });
        }
        if self.require_datacenter {
            payload["datacenter"] = json!({ "eq": true });
        }
        if self.require_avx {
            payload["has_avx"] = json!({ "eq": true });
        }
        payload
    }
}

#[derive(Clone, PartialEq, Eq)]
pub(super) struct DockerTemplate {
    pub hash: String,
    pub launch_mode: String,
    pub config_hash: String,
    pub minimum_storage_gb: u32,
    filters: serde_json::Map<String, Value>,
}

#[derive(Debug, Clone)]
pub struct VastWalletSummary {
    pub balance_usd: Option<f64>,
}

#[derive(Clone)]
pub struct VastApiClient {
    http: reqwest::Client,
    base_url: String,
    api_key: String,
}

impl VastApiClient {
    pub fn new(http: reqwest::Client, base_url: String, api_key: String) -> Self {
        Self {
            http,
            base_url,
            api_key,
        }
    }

    pub async fn search_offers(
        &self,
        min_reliability: f64,
        limit: usize,
        storage_gb: u32,
        geolocation_country_code: Option<&str>,
        require_verified: bool,
        require_datacenter: bool,
        require_avx: bool,
    ) -> AppResult<Vec<VastOffer>> {
        let result = self
            .search_offers_with_coverage(
                min_reliability,
                limit,
                storage_gb,
                geolocation_country_code,
                require_verified,
                require_datacenter,
                require_avx,
                ExecutionBackend::Kvm,
            )
            .await?;
        // Legacy callers cannot distinguish partial empty results from a successful empty pool.
        if result.offers.is_empty() && result.coverage.partitions.iter().any(|part| part.failed) {
            return Err(AppError::Api("Vast offer search was incomplete".into()));
        }
        Ok(result.offers)
    }

    /// Fetch bounded, price-ordered marketplace samples for one backend. Never widens
    /// a country filter and does not imply compatibility with a particular runtime profile.
    /// If at least one partition succeeds, coverage describes partial results (even if empty).
    #[allow(clippy::too_many_arguments)]
    pub async fn search_offers_with_coverage(
        &self,
        min_reliability: f64,
        limit: usize,
        storage_gb: u32,
        geolocation_country_code: Option<&str>,
        require_verified: bool,
        require_datacenter: bool,
        require_avx: bool,
        execution_backend: ExecutionBackend,
    ) -> AppResult<OfferSearchResult> {
        if limit == 0 {
            return Err(AppError::InvalidInput(
                "Vast offer search requires a positive per-category limit".into(),
            ));
        }
        let query = OfferSearchQuery {
            min_reliability,
            limit,
            storage_gb,
            country_code: normalize_country_filter(geolocation_country_code),
            require_verified,
            require_datacenter,
            require_avx,
            execution_backend,
        };
        let mut partitions = Vec::with_capacity(OFFER_CATEGORIES.len());
        for category in OFFER_CATEGORIES {
            partitions.push((
                category,
                self.fetch_offer_partition(&query, category, None, None)
                    .await
                    .and_then(|body| parse_offer_rows(&body, category, None)),
            ));
        }
        merge_offer_partitions(&query, partitions)
    }

    pub(super) async fn resolve_docker_template(
        &self,
        preferences: &ServerPreferences,
    ) -> AppResult<DockerTemplate> {
        let hash = normalize_docker_template_hash(&preferences.docker_template_hash)
            .filter(|hash| !hash.is_empty())
            .ok_or_else(|| {
                AppError::InvalidInput(
                    "Set a valid Docker template hash in Server Configuration.".into(),
                )
            })?;
        let url = format!("{}/api/v0/template/", self.base_url.trim_end_matches('/'));
        let filter = json!({"hash_id": {"eq": &hash}}).to_string();
        let response = self
            .http
            .get(&url)
            .bearer_auth(&self.api_key)
            .query(&[("select_filters", filter.as_str())])
            .timeout(Duration::from_secs(12))
            .send()
            .await
            .map_err(|_| {
                AppError::Api("Could not reach Vast to look up the Docker template.".into())
            })?;
        if !response.status().is_success() {
            return Err(AppError::Api(format!(
                "Vast template lookup failed (HTTP {}).",
                response.status().as_u16()
            )));
        }
        // Do not pass raw template metadata (which can contain environment settings) to UI or logs.
        let body: Value = response
            .json()
            .await
            .map_err(|_| AppError::Api("Vast returned invalid template metadata.".into()))?;
        parse_docker_template(&body, &hash)
    }

    pub(super) async fn search_docker_market(
        &self,
        preferences: &ServerPreferences,
        template: &DockerTemplate,
        storage_gb: u32,
    ) -> AppResult<OfferSearchResult> {
        let query = docker_offer_query(preferences, template, storage_gb, DOCKER_MARKET_LIMIT)?;
        let mut base = query.payload("ondemand");
        intersect_template_filters(base.as_object_mut().unwrap(), &template.filters)?;
        base["order"] = json!([["machine_id", "asc"]]);

        let deadline = tokio::time::Instant::now() + DOCKER_MARKET_TIMEOUT;
        let mut scan = DockerMarketScan::default();
        let mut bound: Option<MarketMachineBound> = None;
        let mut largest_chunk = 0;
        let mut observed_chunk_cap = false;
        let mut skipped_saturated_boundary = false;
        let mut reached_tail = false;
        for request_index in 0..DOCKER_MARKET_REQUEST_LIMIT {
            let page = tokio::time::timeout_at(deadline, async {
                if request_index != 0 {
                    tokio::time::sleep(DOCKER_MARKET_REQUEST_PAUSE).await;
                }
                let mut payload = base.clone();
                if let Some(bound) = bound {
                    bound.apply(&mut payload)?;
                }
                let body = self
                    .request_offer_partition(&query, "ondemand", &payload)
                    .await?;
                let rows = parse_offer_rows(&body, "ondemand", Some(storage_gb))?;
                let provider_limited = provider_indicates_offer_limit(&body, rows.len());
                Ok((rows, provider_limited))
            })
            .await
            .unwrap_or_else(|_| {
                Err(AppError::Timeout(
                    "Vast Docker market search timed out".into(),
                ))
            });
            let (rows, provider_limited) = match page {
                Ok(page) => page,
                Err(error) if request_index == 0 => return Err(error),
                Err(error) => {
                    warn!(%error, "Vast Docker market continuation failed");
                    break;
                }
            };
            let last_machine = match market_last_machine(&rows, bound) {
                Ok(last) => last,
                Err(()) => {
                    warn!("Vast Docker market returned an invalid machine order or bound");
                    // Initial rows can still be displayed, but cannot anchor a continuation.
                    // Do not admit any rows from a later page with an invalid cursor.
                    if bound.is_none() {
                        scan.extend(rows);
                    }
                    break;
                }
            };
            let chunk_len = rows.len();
            let added = scan.extend(rows);
            if scan.offers.len() == DOCKER_MARKET_LIMIT {
                break;
            }
            let Some(last_machine) = last_machine else {
                // A short, nonempty page is never proof of the tail. An empty page
                // is, unless the provider explicitly contradicts its own response.
                reached_tail = !provider_limited;
                break;
            };

            observed_chunk_cap |= provider_limited || (bound.is_some() && added > 0);
            if matches!(bound, Some(MarketMachineBound::AtLeast(first)) if first == last_machine) {
                // Re-read the boundary inclusively first, since it can straddle pages.
                // Only a strict advance can tell if there are machines beyond this group.
                // A filled or explicitly truncated group might still conceal more offers.
                skipped_saturated_boundary |= provider_limited
                    || chunk_len >= OBSERVED_DOCKER_MARKET_CHUNK_CAP
                    || (observed_chunk_cap && chunk_len >= largest_chunk);
                bound = Some(MarketMachineBound::After(last_machine));
            } else {
                bound = Some(MarketMachineBound::AtLeast(last_machine));
            }
            largest_chunk = largest_chunk.max(chunk_len);
        }
        Ok(scan.into_result(query, !reached_tail || skipped_saturated_boundary))
    }

    pub(super) async fn find_docker_candidate(
        &self,
        preferences: &ServerPreferences,
        template: &DockerTemplate,
        storage_gb: u32,
        machine_id: u64,
        offer_id: u64,
    ) -> AppResult<Option<VastOffer>> {
        let query = docker_offer_query(preferences, template, storage_gb, DOCKER_MACHINE_LIMIT)?;
        // Vast's `id` filter can miss still-visible offers; restrict the provider query
        // to the physical machine and pin the exact native offer ID in its response.
        let body = self
            .fetch_offer_partition(
                &query,
                "ondemand",
                Some(&template.filters),
                Some(machine_id),
            )
            .await?;
        let rows = parse_offer_rows(&body, "ondemand", Some(storage_gb))?;
        let machine_id = machine_id.to_string();
        if rows
            .iter()
            .any(|offer| offer.machine_id.as_deref() != Some(machine_id.as_str()))
        {
            return Err(AppError::Api(
                "Vast returned an offer outside the requested machine.".into(),
            ));
        }
        let mut matches = rows.into_iter().filter(|offer| offer.id == offer_id);
        Ok(matches.next().filter(|_| matches.next().is_none()))
    }

    async fn fetch_offer_partition(
        &self,
        query: &OfferSearchQuery,
        category: &str,
        template_filters: Option<&serde_json::Map<String, Value>>,
        machine_id: Option<u64>,
    ) -> AppResult<Value> {
        let mut payload = query.payload(category);
        if let Some(machine_id) = machine_id {
            payload["machine_id"] = json!({"eq": machine_id});
        }
        if let Some(filters) = template_filters {
            intersect_template_filters(payload.as_object_mut().unwrap(), filters)?;
        }
        self.request_offer_partition(query, category, &payload)
            .await
    }

    async fn request_offer_partition(
        &self,
        query: &OfferSearchQuery,
        category: &str,
        payload: &Value,
    ) -> AppResult<Value> {
        let url = format!("{}/api/v0/bundles/", self.base_url.trim_end_matches('/'));
        info!(
            backend = ?query.execution_backend,
            "Vast request search_offers category={} limit={} min_reliability={} endpoint={}",
            category, query.limit, query.min_reliability, url
        );
        let started = Instant::now();

        let mut request = self
            .http
            .post(&url)
            .bearer_auth(&self.api_key)
            .json(payload);
        if query.execution_backend == ExecutionBackend::Docker {
            request = request.timeout(Duration::from_secs(12));
        }
        let response = request
            .send()
            .await
            .map_err(|error| map_send_error("POST", &url, error))?;

        parse_response(response, "POST", &url, started).await
    }

    pub(super) async fn create_instance<F, Fut>(
        &self,
        offer_id: u64,
        intent: &ProviderLaunchIntent,
        label: &str,
        env_vars: Option<Value>,
        on_confirmed: F,
    ) -> AppResult<VastInstance>
    where
        F: FnOnce(u64) -> Fut,
        Fut: std::future::Future<Output = ()>,
    {
        let url = format!(
            "{}/api/v0/asks/{offer_id}/",
            self.base_url.trim_end_matches('/')
        );

        let docker_test = intent.execution_backend == ExecutionBackend::Docker;
        if docker_test {
            super::runtime_backend::require_docker_test_build()?;
        }
        let payload = create_instance_payload(intent, label, env_vars)?;
        info!(
            backend = ?intent.execution_backend,
            "Vast request create_instance offer_id={} storage_gb={} endpoint={}",
            offer_id, intent.storage_gb, url
        );
        let started = Instant::now();

        let mut request = self
            .http
            .put(&url)
            .bearer_auth(&self.api_key)
            .json(&payload);
        if docker_test {
            request = request.timeout(Duration::from_secs(30));
        }
        let response = request
            .send()
            .await
            .map_err(|error| map_send_error("PUT", &url, error))?;

        let status = response.status();
        let definite_rejection =
            status.is_client_error() && status != reqwest::StatusCode::REQUEST_TIMEOUT;
        let parsed = parse_response(response, "PUT", &url, started).await;
        let body = match parsed {
            Ok(body) => body,
            Err(error) if definite_rejection => {
                return Err(AppError::ProviderCreationRejected(error.to_string()))
            }
            Err(error) => return Err(error),
        };
        // A successful create response can contain an instance API key. Only
        // the numeric contract ID is needed; never log or forward the payload.
        if body.get("success").and_then(Value::as_bool) == Some(false) {
            return Err(AppError::ProviderCreationRejected(
                provider_failure_hint(status, &body).into(),
            ));
        }
        let contract_id = body
            .get("new_contract")
            .or_else(|| body.get("instance_id"))
            .and_then(noland_network_contracts::feedback::provider_id)
            .and_then(|id| id.parse::<u64>().ok())
            .ok_or_else(|| AppError::Api("Vast did not return a confirmed rental ID".into()))?;

        info!(
            "Vast create_instance accepted offer_id={} contract_id={}",
            offer_id, contract_id
        );

        on_confirmed(contract_id).await;
        let hydrated = if docker_test {
            tokio::time::timeout(Duration::from_secs(5), self.get_instance(contract_id))
                .await
                .unwrap_or_else(|_| Err(AppError::Api("Vast instance details timed out".into())))
        } else {
            self.get_instance(contract_id).await
        };
        let instance = hydrated.unwrap_or_else(|error| {
            warn!(
                "Vast create_instance contract_id={} accepted but get_instance failed: {}",
                contract_id, error
            );
            // The paid reservation already exists. Preserve its confirmed ID and let
            // the normal readiness poll hydrate it, rather than encouraging a second rental.
            pending_confirmed_instance(contract_id)
        });

        info!(
            "Vast create_instance hydrated contract_id={} status={} ssh={}:{}",
            instance.id, instance.status, instance.ssh_host, instance.ssh_port
        );
        Ok(instance)
    }

    pub async fn get_instance(&self, instance_id: u64) -> AppResult<VastInstance> {
        let url = format!(
            "{}/api/v0/instances/{instance_id}/",
            self.base_url.trim_end_matches('/')
        );

        info!(
            "Vast request get_instance instance_id={} endpoint={}",
            instance_id, url
        );
        let started = Instant::now();

        let response = self
            .http
            .get(&url)
            .bearer_auth(&self.api_key)
            .send()
            .await
            .map_err(|error| map_send_error("GET", &url, error))?;

        let body = parse_response(response, "GET", &url, started).await?;
        parse_instance_detail(&body, instance_id)
    }

    pub async fn list_instances(&self) -> AppResult<Vec<VastInstance>> {
        let url = format!("{}/api/v1/instances/", self.base_url.trim_end_matches('/'));

        info!("Vast request list_instances endpoint={}", url);
        let started = Instant::now();

        let response = self
            .http
            .get(&url)
            .bearer_auth(&self.api_key)
            .send()
            .await
            .map_err(|error| map_send_error("GET", &url, error))?;
        let body = parse_response(response, "GET", &url, started).await?;

        parse_owned_instances(&body)
    }

    pub async fn list_ssh_keys(&self) -> AppResult<Vec<VastSshKey>> {
        let url = format!("{}/api/v0/ssh/", self.base_url.trim_end_matches('/'));

        info!("Vast request list_ssh_keys endpoint={}", url);
        let started = Instant::now();

        let response = self
            .http
            .get(&url)
            .bearer_auth(&self.api_key)
            .send()
            .await
            .map_err(|error| map_send_error("GET", &url, error))?;

        let body = parse_response(response, "GET", &url, started).await?;

        let keys = body
            .as_array()
            .cloned()
            .unwrap_or_default()
            .into_iter()
            .filter_map(|item| {
                Some(VastSshKey {
                    id: item.get("id")?.as_u64()?,
                    key: item
                        .get("key")
                        .or_else(|| item.get("public_key"))
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_string(),
                })
            })
            .collect::<Vec<_>>();

        Ok(keys)
    }

    pub async fn get_wallet_summary(&self) -> AppResult<VastWalletSummary> {
        let url = format!(
            "{}/api/v0/users/current/",
            self.base_url.trim_end_matches('/')
        );

        info!("Vast request get_wallet_summary endpoint={}", url);
        let started = Instant::now();

        let response = self
            .http
            .get(&url)
            .bearer_auth(&self.api_key)
            .send()
            .await
            .map_err(|error| map_send_error("GET", &url, error))?;

        let body = parse_response(response, "GET", &url, started).await?;
        Ok(VastWalletSummary {
            balance_usd: extract_wallet_balance_usd(&body),
        })
    }

    pub async fn upload_ssh_key(&self, public_key: &str) -> AppResult<()> {
        let url = format!("{}/api/v0/ssh/", self.base_url.trim_end_matches('/'));
        let payload = json!({ "ssh_key": public_key });

        info!(
            "Vast request upload_ssh_key endpoint={} key_length={}",
            url,
            public_key.len()
        );
        let started = Instant::now();

        let response = self
            .http
            .post(&url)
            .bearer_auth(&self.api_key)
            .json(&payload)
            .send()
            .await
            .map_err(|error| map_send_error("POST", &url, error))?;

        let _ = parse_response(response, "POST", &url, started).await?;
        Ok(())
    }

    pub async fn attach_ssh_key(&self, instance_id: u64, public_key: &str) -> AppResult<()> {
        let url = format!(
            "{}/api/v0/instances/{instance_id}/ssh",
            self.base_url.trim_end_matches('/')
        );
        let payload = json!({ "ssh_key": public_key });

        info!(
            "Vast request attach_ssh_key instance_id={} endpoint={} key_length={}",
            instance_id,
            url,
            public_key.len()
        );
        let started = Instant::now();
        let response = self
            .http
            .post(&url)
            .bearer_auth(&self.api_key)
            .json(&payload)
            .send()
            .await
            .map_err(|error| map_send_error("POST", &url, error))?;

        let _ = parse_response(response, "POST", &url, started).await?;
        Ok(())
    }

    pub async fn pause_instance(&self, instance_id: u64) -> AppResult<VastInstance> {
        let url = format!(
            "{}/api/v0/instances/{instance_id}/",
            self.base_url.trim_end_matches('/')
        );
        let payload = json!({ "state": "stopped" });

        info!(
            "Vast request pause_instance instance_id={} endpoint={}",
            instance_id, url
        );
        let started = Instant::now();

        let response = self
            .http
            .put(&url)
            .bearer_auth(&self.api_key)
            .json(&payload)
            .send()
            .await
            .map_err(|error| map_send_error("PUT", &url, error))?;

        parse_response(response, "PUT", &url, started).await?;
        self.get_instance(instance_id).await
    }

    pub async fn start_instance(&self, instance_id: u64) -> AppResult<VastInstance> {
        let url = format!(
            "{}/api/v0/instances/{instance_id}/",
            self.base_url.trim_end_matches('/')
        );
        let started = Instant::now();
        let response = self
            .http
            .put(&url)
            .bearer_auth(&self.api_key)
            .json(&json!({"state":"running"}))
            .send()
            .await
            .map_err(|error| map_send_error("PUT", &url, error))?;
        parse_response(response, "PUT", &url, started).await?;
        self.get_instance(instance_id).await
    }

    pub async fn destroy_instance(&self, instance_id: u64) -> AppResult<()> {
        let url = format!(
            "{}/api/v0/instances/{instance_id}/",
            self.base_url.trim_end_matches('/')
        );

        info!(
            "Vast request destroy_instance instance_id={} endpoint={}",
            instance_id, url
        );
        let started = Instant::now();

        let response = self
            .http
            .delete(&url)
            .bearer_auth(&self.api_key)
            .send()
            .await
            .map_err(|error| map_send_error("DELETE", &url, error))?;

        let status = response.status();
        let body = parse_response(response, "DELETE", &url, started).await?;
        if !provider_delete_confirmed(status, &body) {
            return Err(AppError::Api("Vast did not confirm deletion".into()));
        }
        info!(
            "Vast destroy_instance instance_id={} succeeded",
            instance_id
        );
        Ok(())
    }
}

fn extract_wallet_balance_usd(body: &Value) -> Option<f64> {
    let candidates = [
        body.pointer("/credit"),
        body.pointer("/credit_balance"),
        body.pointer("/balance"),
        body.pointer("/balance_usd"),
        body.pointer("/wallet/balance"),
        body.pointer("/wallet/balance_usd"),
        body.pointer("/wallet/credit"),
        body.pointer("/billing/balance"),
        body.pointer("/billing/credit"),
    ];

    for candidate in candidates.into_iter().flatten() {
        if let Some(value) = parse_wallet_number(candidate) {
            return Some(value);
        }
    }

    None
}

fn parse_wallet_number(value: &Value) -> Option<f64> {
    match value {
        Value::Number(number) => number.as_f64(),
        Value::String(text) => text.trim().parse::<f64>().ok(),
        Value::Object(map) => {
            for key in ["usd", "amount", "balance", "credit", "value"] {
                if let Some(parsed) = map.get(key).and_then(parse_wallet_number) {
                    return Some(parsed);
                }
            }
            None
        }
        _ => None,
    }
}

pub(super) fn is_container_launch_mode(mode: &str) -> bool {
    matches!(
        mode,
        "jupyter"
            | "jupyter_direct"
            | "jupyter_proxy"
            | "ssh"
            | "ssh_direct"
            | "ssh_proxy"
            | "args"
    )
}

fn create_instance_payload(
    intent: &ProviderLaunchIntent,
    label: &str,
    env_vars: Option<Value>,
) -> AppResult<Value> {
    let (vm, mode) = match (intent.execution_backend, &intent.docker_test) {
        (ExecutionBackend::Kvm, None) => (true, "vm"),
        (ExecutionBackend::Docker, Some(profile))
            if env_vars.is_none() && is_container_launch_mode(&profile.launch_mode) =>
        {
            (false, profile.launch_mode.as_str())
        }
        _ => {
            return Err(AppError::InvalidInput(
                "Invalid provider launch intent.".into(),
            ))
        }
    };
    let mut payload = json!({
        "template_hash_id": intent.template_hash,
        "disk": intent.storage_gb,
        "runtype": mode,
        "vm": vm,
        "target_state": "running",
        "label": label,
        "cancel_unavail": true
    });
    if let Some(env) = env_vars {
        payload["env"] = env;
    } else if !vm {
        use noland_network_contracts::docker_stream::DOCKER_RELAY_UDP_PORT;
        // Vast merges these Docker flags into the template settings at creation.
        // Request only the relay port; never expose Sunshine's management API.
        payload["env"] = json!(format!(
            "-p {DOCKER_RELAY_UDP_PORT}:{DOCKER_RELAY_UDP_PORT}/udp"
        ));
    }
    Ok(payload)
}

pub(super) fn parse_docker_template(body: &Value, hash: &str) -> AppResult<DockerTemplate> {
    let templates = body
        .get("templates")
        .and_then(Value::as_array)
        .ok_or_else(|| AppError::Api("Vast returned an unrecognized template list.".into()))?;
    let mut matching = templates
        .iter()
        .filter(|row| row.get("hash_id").and_then(Value::as_str) == Some(hash));
    let template = matching
        .next()
        .filter(|_| matching.next().is_none())
        .ok_or_else(|| {
            AppError::InvalidInput(
                "Vast did not return a unique match for the saved Docker template hash.".into(),
            )
        })?;
    let unsupported = || {
        AppError::InvalidInput(
            "The Vast template did not identify a supported container image and launch mode."
                .into(),
        )
    };
    if !matches!(
        template.get("vm"),
        None | Some(Value::Null | Value::Bool(false))
    ) || template
        .get("image")
        .and_then(Value::as_str)
        .is_none_or(|image| image.trim().is_empty())
    {
        return Err(unsupported());
    }
    let launch_mode = template
        .get("runtype")
        .and_then(Value::as_str)
        .filter(|mode| is_container_launch_mode(mode))
        .ok_or_else(unsupported)?;
    let minimum_storage_gb = match template.get("recommended_disk_space") {
        None | Some(Value::Null) => DOCKER_STORAGE_MIN_GB,
        Some(raw) => {
            let gb = nonnegative_number(raw)
                .filter(|gb| *gb <= f64::from(DOCKER_STORAGE_MAX_GB))
                .ok_or_else(|| {
                    AppError::InvalidInput(
                        "The Docker template’s recommended disk size is invalid or exceeds 10,000 GB."
                            .into(),
                    )
                })?;
            (gb.ceil() as u32).max(DOCKER_STORAGE_MIN_GB)
        }
    };
    let filters = match template.get("extra_filters") {
        None | Some(Value::Null) => serde_json::Map::new(),
        Some(Value::Object(filters)) => filters.clone(),
        // Vast also returns extra_filters as a JSON-encoded string on template lookup.
        Some(Value::String(encoded)) => serde_json::from_str(encoded).map_err(|_| {
            AppError::Api("Vast returned invalid JSON for the Docker template filters.".into())
        })?,
        _ => {
            return Err(AppError::Api(
                "Vast returned unrecognized Docker template filters.".into(),
            ))
        }
    };
    // The provider's content-based template ID chooses the configuration. Also bind the
    // observed launch fields, without saving environment values or tracking popularity counters.
    let config: BTreeMap<_, _> = [
        "image",
        "tag",
        "default_tag",
        "vm",
        "runtype",
        "env",
        "onstart",
        "args",
        "args_str",
        "use_ssh",
        "ssh_direct",
        "jup_direct",
        "jupyter_dir",
        "use_jupyter_lab",
        "recommended_disk_space",
    ]
    .into_iter()
    .filter_map(|field| template.get(field).map(|value| (field, value)))
    .collect();
    let mut snapshot = json!({ "template": hash, "config": config, "filters": &filters });
    snapshot.sort_all_objects();
    Ok(DockerTemplate {
        hash: hash.to_owned(),
        launch_mode: launch_mode.to_owned(),
        config_hash: hex::encode(Sha256::digest(snapshot.to_string())),
        minimum_storage_gb,
        filters,
    })
}

fn intersect_template_filters(
    query: &mut serde_json::Map<String, Value>,
    filters: &serde_json::Map<String, Value>,
) -> AppResult<()> {
    let conflict = || {
        AppError::InvalidInput(
            "Docker template filters conflict with the current search settings.".into(),
        )
    };
    for (field, condition) in filters {
        // Never let template data override search controls or reintroduce a VM condition.
        if matches!(
            field.as_str(),
            "type" | "limit" | "order" | "allocated_storage" | "vms_enabled"
        ) {
            return Err(conflict());
        }
        let condition = condition
            .as_object()
            .filter(|c| !c.is_empty())
            .ok_or_else(conflict)?;
        if condition.keys().any(|op| {
            !matches!(
                op.as_str(),
                "eq" | "neq" | "gt" | "gte" | "lt" | "lte" | "in" | "notin"
            )
        }) {
            return Err(conflict());
        }
        let Some(existing) = query.get_mut(field) else {
            query.insert(field.clone(), Value::Object(condition.clone()));
            continue;
        };
        let existing = existing.as_object_mut().ok_or_else(conflict)?;
        for (op, value) in condition {
            let Some(current) = existing.get_mut(op) else {
                existing.insert(op.clone(), value.clone());
                continue;
            };
            if current == value {
                continue;
            }
            match op.as_str() {
                "gte" | "gt" | "lte" | "lt" => {
                    let a = current.as_f64().ok_or_else(conflict)?;
                    let b = value.as_f64().ok_or_else(conflict)?;
                    if (matches!(op.as_str(), "gte" | "gt") && b > a)
                        || (matches!(op.as_str(), "lte" | "lt") && b < a)
                    {
                        *current = value.clone();
                    }
                }
                "in" => {
                    let allowed = value.as_array().ok_or_else(conflict)?;
                    let values = current.as_array_mut().ok_or_else(conflict)?;
                    values.retain(|entry| allowed.contains(entry));
                    if values.is_empty() {
                        return Err(conflict());
                    }
                }
                _ => return Err(conflict()),
            }
        }
    }
    Ok(())
}

fn normalize_country_filter(country_code: Option<&str>) -> Option<String> {
    country_code
        .map(str::trim)
        .filter(|code| !code.is_empty() && !code.eq_ignore_ascii_case("GLOBAL"))
        .map(str::to_uppercase)
}

fn docker_offer_query(
    preferences: &ServerPreferences,
    template: &DockerTemplate,
    storage_gb: u32,
    limit: usize,
) -> AppResult<OfferSearchQuery> {
    if !preferences.include_on_demand {
        return Err(AppError::InvalidInput(
            "Enable on-demand offers in Server Configuration to rent a Docker test container."
                .into(),
        ));
    }
    if !(template.minimum_storage_gb..=DOCKER_STORAGE_MAX_GB).contains(&storage_gb) {
        return Err(AppError::InvalidInput(format!(
            "Docker storage must be between {} and {DOCKER_STORAGE_MAX_GB} GB for this template.",
            template.minimum_storage_gb,
        )));
    }
    Ok(OfferSearchQuery {
        min_reliability: preferences.min_reliability,
        limit,
        storage_gb,
        country_code: normalize_country_filter(Some(&preferences.geolocation_country_code)),
        require_verified: preferences.require_verified,
        require_datacenter: preferences.require_datacenter,
        require_avx: preferences.require_avx,
        execution_backend: ExecutionBackend::Docker,
    })
}

#[derive(Clone, Copy)]
enum MarketMachineBound {
    AtLeast(u64),
    After(u64),
}

impl MarketMachineBound {
    fn accepts(self, machine_id: u64) -> bool {
        match self {
            Self::AtLeast(minimum) => machine_id >= minimum,
            Self::After(last) => machine_id > last,
        }
    }

    fn apply(self, payload: &mut Value) -> AppResult<()> {
        let (op, machine_id) = match self {
            Self::AtLeast(id) => ("gte", id),
            Self::After(id) => ("gt", id),
        };
        let invalid = || {
            AppError::InvalidInput(
                "Cannot combine the Docker template's machine filter with the market cursor."
                    .into(),
            )
        };
        let condition = payload
            .as_object_mut()
            .unwrap()
            .entry("machine_id")
            .or_insert_with(|| json!({}))
            .as_object_mut()
            .ok_or_else(invalid)?;
        // Preserve other template conditions, and intersect the same lower-bound
        // operator as integers (provider IDs may not fit exactly in an f64).
        if let Some(existing) = condition.get(op) {
            let existing_id = existing
                .as_u64()
                .or_else(|| existing.as_str()?.parse::<u64>().ok())
                .ok_or_else(invalid)?;
            if existing_id >= machine_id {
                return Ok(());
            }
        }
        condition.insert(op.into(), json!(machine_id));
        Ok(())
    }
}

fn market_last_machine(
    rows: &[VastOffer],
    bound: Option<MarketMachineBound>,
) -> Result<Option<u64>, ()> {
    let mut previous = None;
    for row in rows {
        let machine = row
            .machine_id
            .as_deref()
            .and_then(|id| id.parse::<u64>().ok())
            .ok_or(())?;
        if machine == 0
            || previous.is_some_and(|id| machine < id)
            || bound.is_some_and(|bound| !bound.accepts(machine))
        {
            return Err(());
        }
        previous = Some(machine);
    }
    Ok(previous)
}

#[derive(Default)]
struct DockerMarketScan {
    offers: Vec<VastOffer>,
    ids: HashSet<u64>,
    machines: HashSet<String>,
    returned_rows: usize,
    rows_without_machine_id: usize,
}

impl DockerMarketScan {
    fn extend(&mut self, rows: Vec<VastOffer>) -> usize {
        self.returned_rows += rows.len();
        let previous = self.offers.len();
        for row in rows {
            if let Some(machine) = &row.machine_id {
                self.machines.insert(machine.clone());
            } else {
                self.rows_without_machine_id += 1;
            }
            if self.offers.len() < DOCKER_MARKET_LIMIT && self.ids.insert(row.id) {
                self.offers.push(row);
            }
        }
        self.offers.len() - previous
    }

    fn into_result(self, query: OfferSearchQuery, truncated: bool) -> OfferSearchResult {
        let unique_physical_machines = self.machines.len();
        OfferSearchResult {
            coverage: OfferSearchCoverage {
                execution_backend: query.execution_backend,
                fetched_at: Utc::now(),
                country_code: query.country_code,
                returned_rows: self.returned_rows,
                unique_offers: self.offers.len(),
                unique_physical_machines,
                rows_without_machine_id: self.rows_without_machine_id,
                partitions: vec![OfferSearchPartitionCoverage {
                    category: "ondemand".into(),
                    limit: query.limit,
                    returned_rows: Some(self.returned_rows),
                    unique_physical_machines: Some(unique_physical_machines),
                    rows_without_machine_id: Some(self.rows_without_machine_id),
                    truncated,
                    failed: false,
                }],
            },
            offers: self.offers,
        }
    }
}

fn provider_indicates_offer_limit(body: &Value, returned: usize) -> bool {
    let count = returned as u64;
    [Some(body), body.get("pagination")]
        .into_iter()
        .flatten()
        .any(|meta| {
            let number = |key| meta.get(key).and_then(Value::as_u64);
            ["truncated", "has_more"]
                .into_iter()
                .any(|key| meta.get(key).and_then(Value::as_bool) == Some(true))
                || number("total_count")
                    .or_else(|| number("total"))
                    .is_some_and(|total| total > count)
                || number("limit").is_some_and(|limit| limit > 0 && count >= limit)
                || ["next", "next_page"].into_iter().any(|key| {
                    meta.get(key).is_some_and(|next| match next {
                        Value::String(value) => !value.trim().is_empty(),
                        Value::Number(value) => value.as_u64().is_some_and(|page| page > 0),
                        _ => false,
                    })
                })
        })
}

fn parse_offer_rows(
    body: &Value,
    category: &str,
    docker_storage_gb: Option<u32>,
) -> AppResult<Vec<VastOffer>> {
    let has_error = ["error", "errors"]
        .iter()
        .filter_map(|key| body.get(*key))
        .any(|value| match value {
            Value::Null | Value::Bool(false) => false,
            Value::String(value) => !value.trim().is_empty(),
            Value::Array(values) => !values.is_empty(),
            Value::Object(values) => !values.is_empty(),
            _ => true,
        });
    if has_error
        || body
            .get("success")
            .is_some_and(|value| value.as_bool() != Some(true))
    {
        return Err(AppError::Api(
            "Vast reported an offer search failure".into(),
        ));
    }
    let rows = body
        .get("offers")
        .and_then(Value::as_array)
        .ok_or_else(|| AppError::Api("Vast offer search did not return an offers array".into()))?;
    let normalized_category = normalize_offer_category(category);
    rows.iter()
        .enumerate()
        .map(|(index, row)| {
            let mut offer = VastOffer::from_value(row).ok_or_else(|| {
                AppError::Api(format!(
                    "Vast offer search returned an invalid row at index {index}"
                ))
            })?;
            offer.offer_type.clone_from(&normalized_category);
            // The legacy model defaults components separately. Never promote half a pair
            // (e.g. missing latitude with a nonzero longitude) to known coordinates.
            (offer.latitude, offer.longitude) = coordinates_from_fields(row).unwrap_or_default();
            apply_offer_geolocation(&mut offer);
            if let Some(storage_gb) = docker_storage_gb {
                apply_docker_disk_and_price(&mut offer, row, storage_gb);
            }
            Ok(offer)
        })
        .collect()
}

fn nonnegative_number(value: &Value) -> Option<f64> {
    value
        .as_f64()
        .or_else(|| value.as_str()?.trim().parse().ok())
        .filter(|number| number.is_finite() && *number >= 0.0)
}

fn apply_docker_disk_and_price(offer: &mut VastOffer, row: &Value, storage_gb: u32) {
    // Unlike the legacy display model, a Docker approval must not invent a disk
    // capacity or use the full capacity to price an allocation of a different size.
    offer.available_storage_gb = row
        .get("disk_space")
        .and_then(nonnegative_number)
        .map_or(0, |gb| gb.floor() as u32);
    let storage = ["/search/diskHour", "/storage_total_cost"]
        .iter()
        .find_map(|path| row.pointer(path).and_then(nonnegative_number))
        .or_else(|| {
            let monthly_per_gb = row.get("storage_cost").and_then(nonnegative_number)?;
            let hourly = monthly_per_gb * (f64::from(storage_gb) / (30.0 * 24.0));
            hourly.is_finite().then_some(hourly)
        });
    offer.storage_hourly_price = storage.unwrap_or_default();
    offer.hourly_price = [
        "/search/discountedTotalPerHour",
        "/discounted_dph_total",
        "/search/totalHour",
        "/dph_total",
        "/dph_total_adj",
    ]
    .into_iter()
    .filter_map(|path| row.pointer(path).and_then(nonnegative_number))
    .find(|price| *price > 0.0)
    .or_else(|| {
        storage
            .filter(|_| offer.compute_hourly_price > 0.0)
            .map(|disk| offer.compute_hourly_price + disk)
    })
    .unwrap_or_default();
}

fn apply_offer_geolocation(offer: &mut VastOffer) {
    let mut parts = offer.raw_geolocation.split(',').map(str::trim);
    // Vast's country suffix is optional. Do not copy it into the region of a
    // two-part label, or interpret a country-only label as a city.
    let last = parts.next_back().unwrap_or_default();
    if let Some(code) = canonical_country(last) {
        offer.country = code.to_owned();
        offer.city = parts.next().unwrap_or_default().to_owned();
        offer.region = parts.next_back().unwrap_or_default().to_owned();
    } else {
        offer.country.clear();
    }
}

fn merge_offer_partitions(
    query: &OfferSearchQuery,
    partitions: impl IntoIterator<Item = (&'static str, AppResult<Vec<VastOffer>>)>,
) -> AppResult<OfferSearchResult> {
    let mut offers = Vec::new();
    let mut seen_offers = HashSet::new();
    let mut all_machines = HashSet::new();
    let mut coverage = Vec::with_capacity(OFFER_CATEGORIES.len());
    let mut returned_rows = 0;
    let mut rows_without_machine_id = 0;
    let mut last_error = None;

    for (category, result) in partitions {
        let mut part = OfferSearchPartitionCoverage {
            category: category.to_owned(),
            limit: query.limit,
            returned_rows: None,
            unique_physical_machines: None,
            rows_without_machine_id: None,
            truncated: false,
            failed: false,
        };
        match result {
            Ok(rows) => {
                let machines: HashSet<_> = rows
                    .iter()
                    .filter_map(|row| row.machine_id.as_deref())
                    .collect();
                let unknown_rows = rows.iter().filter(|row| row.machine_id.is_none()).count();
                part.returned_rows = Some(rows.len());
                part.unique_physical_machines = Some(machines.len());
                part.rows_without_machine_id = Some(unknown_rows);
                part.truncated = rows.len() >= query.limit;
                returned_rows += rows.len();
                rows_without_machine_id += unknown_rows;
                all_machines.extend(machines.into_iter().map(str::to_owned));
                // Preserve the existing category precedence for duplicate offer IDs.
                offers.extend(
                    rows.into_iter()
                        .filter(|offer| seen_offers.insert(offer.id)),
                );
            }
            Err(error) => {
                warn!(category, %error, "Vast offer search partition failed");
                part.failed = true;
                last_error = Some(error);
            }
        }
        coverage.push(part);
    }

    if coverage.iter().all(|part| part.failed) {
        return Err(last_error.unwrap_or_else(|| {
            AppError::Api("No Vast offer search partitions were fetched".into())
        }));
    }

    debug!(
        returned_rows,
        unique_offers = offers.len(),
        "Vast offer search completed"
    );
    Ok(OfferSearchResult {
        coverage: OfferSearchCoverage {
            execution_backend: query.execution_backend,
            fetched_at: Utc::now(),
            country_code: query.country_code.clone(),
            returned_rows,
            unique_offers: offers.len(),
            unique_physical_machines: all_machines.len(),
            rows_without_machine_id,
            partitions: coverage,
        },
        offers,
    })
}

fn normalize_offer_category(category: &str) -> String {
    match category.trim().to_ascii_lowercase().as_str() {
        "bid" | "interruptible" => "interruptible".to_string(),
        "reserved" => "reserved".to_string(),
        _ => "on-demand".to_string(),
    }
}

fn pending_confirmed_instance(contract_id: u64) -> VastInstance {
    VastInstance::from_value(&json!({"id": contract_id, "status": "pending"}))
        .expect("the confirmed contract ID is sufficient for a pending record")
}

fn parse_instance_detail(body: &Value, instance_id: u64) -> AppResult<VastInstance> {
    let unrecognized = || {
        AppError::Api(format!(
            "Vast did not return a matching instance record for {instance_id}"
        ))
    };
    if body.get("success").and_then(Value::as_bool) == Some(false) || instance_id == 0 {
        return Err(unrecognized());
    }
    let values = extract_instance_values(body);
    let one = values.len() == 1;
    let mut matches = values.iter().filter_map(|value| {
        // The targeted endpoint can omit the ID for a single detail object.
        // Never assign the requested ID to an unrecognized error or list row.
        let fallback = (one
            && value.as_object().is_some_and(looks_like_instance_object)
            && !["id", "new_contract", "instance_id", "contract_id"]
                .iter()
                .any(|key| value.get(*key).is_some()))
        .then_some(instance_id);
        VastInstance::from_value_with_fallback_id(value, fallback)
            .filter(|instance| instance.id == instance_id)
    });
    let instance = matches.next().ok_or_else(unrecognized)?;
    if matches.next().is_some() {
        return Err(unrecognized());
    }
    Ok(instance)
}

fn extract_instance_values(body: &Value) -> Vec<Value> {
    if let Some(array) = body.as_array() {
        return array.clone();
    }

    if let Some(instance) = body.get("instance") {
        if instance.is_object() {
            return vec![instance.clone()];
        }
    }

    if let Some(instances) = body.get("instances") {
        if let Some(array) = instances.as_array() {
            return array.clone();
        }

        if let Some(object) = instances.as_object() {
            let mut values = Vec::new();

            if looks_like_instance_object(object) {
                values.push(Value::Object(object.clone()));
            }

            for (key, value) in object {
                if let Some(array) = value.as_array() {
                    values.extend(array.clone());
                } else if value.is_object() {
                    if let Ok(id) = key.parse::<u64>() {
                        if let Some(instance_obj) = value.as_object() {
                            let mut merged = instance_obj.clone();
                            merged
                                .entry("id".to_string())
                                .or_insert_with(|| Value::from(id));
                            values.push(Value::Object(merged));
                            continue;
                        }
                    }

                    values.push(value.clone());
                }
            }

            if values.is_empty() {
                for (key, value) in object {
                    if let Ok(id) = key.parse::<u64>() {
                        if let Some(instance_obj) = value.as_object() {
                            let mut merged = instance_obj.clone();
                            merged
                                .entry("id".to_string())
                                .or_insert_with(|| Value::from(id));
                            values.push(Value::Object(merged));
                        }
                    }
                }
            }

            if !values.is_empty() {
                return values;
            }
        }
    }

    if body.is_object() {
        return vec![body.clone()];
    }

    Vec::new()
}

fn provider_delete_confirmed(status: reqwest::StatusCode, body: &Value) -> bool {
    status == reqwest::StatusCode::NO_CONTENT
        || (status == reqwest::StatusCode::OK
            && body.get("success").and_then(Value::as_bool) == Some(true))
}

fn parse_owned_instances(body: &Value) -> AppResult<Vec<VastInstance>> {
    // Unknown/error-shaped HTTP 200 responses must never look like an authoritative empty account.
    let recognized = body.is_array()
        || body
            .get("instances")
            .is_some_and(|v| v.is_array() || v.is_object())
        || body.get("id").is_some();
    if !recognized || body.get("success").and_then(Value::as_bool) == Some(false) {
        return Err(AppError::Api(
            "Vast owned-instance list was incomplete or unrecognized".into(),
        ));
    }
    if body
        .get("instances")
        .and_then(Value::as_object)
        .is_some_and(|object| object.is_empty())
    {
        return Ok(Vec::new());
    }
    let mut seen = std::collections::HashSet::new();
    extract_instance_values(body)
        .iter()
        .map(|value| {
            VastInstance::from_value(value)
                .filter(|instance| instance.id > 0 && seen.insert(instance.id))
                .ok_or_else(|| {
                    AppError::Api(
                        "Vast owned-instance list contained an invalid or duplicate rental".into(),
                    )
                })
        })
        .collect()
}

fn looks_like_instance_object(object: &serde_json::Map<String, Value>) -> bool {
    object.contains_key("actual_status")
        || object.contains_key("status")
        || object.contains_key("cur_state")
        || object.contains_key("ssh_host")
        || object.contains_key("ssh_port")
        || object.contains_key("public_ipaddr")
}

async fn parse_response(
    response: reqwest::Response,
    method: &str,
    url: &str,
    started: Instant,
) -> AppResult<Value> {
    let status = response.status();
    let text = response
        .text()
        .await
        .map_err(|error| AppError::Api(format!("{method} {url} response read failed: {error}")))?;
    let elapsed_ms = started.elapsed().as_millis();

    let parsed = serde_json::from_str::<Value>(&text).unwrap_or(Value::String(text));

    if !status.is_success() {
        let detail = provider_failure_hint(status, &parsed);
        warn!(
            "Vast API {} {} -> {} in {}ms",
            method, url, status, elapsed_ms
        );

        if status == reqwest::StatusCode::UNAUTHORIZED || status == reqwest::StatusCode::FORBIDDEN {
            return Err(AppError::Authentication);
        }

        if status == reqwest::StatusCode::NOT_FOUND {
            return Err(AppError::NotFound(format!("{method} {url}: {detail}")));
        }

        return Err(AppError::Api(format!(
            "{method} {url} -> {status}: {detail}"
        )));
    }

    info!(
        "Vast API {} {} -> {} in {}ms",
        method, url, status, elapsed_ms
    );
    Ok(parsed)
}

fn provider_failure_hint(status: reqwest::StatusCode, body: &Value) -> &'static str {
    use reqwest::StatusCode;
    // Provider error messages can echo request credentials. Use fixed local
    // explanations for recognized conditions and do not expose arbitrary text.
    match (status, body.get("error").and_then(Value::as_str)) {
        (StatusCode::GONE, _) | (_, Some("no_such_ask")) => {
            "The Vast offer is no longer available."
        }
        (StatusCode::PAYMENT_REQUIRED, _)
        | (_, Some("insufficient_credit" | "insufficient_funds")) => {
            "Check the available credit in your Vast account."
        }
        (StatusCode::TOO_MANY_REQUESTS, _) => {
            "Vast rate-limited the request. Wait before trying again."
        }
        (StatusCode::NOT_FOUND, _) => "Vast could not find the requested resource.",
        (StatusCode::BAD_REQUEST, _) | (_, Some("invalid_args")) => {
            "Vast did not accept the request parameters."
        }
        _ if status.is_server_error() => "Vast reported a server error.",
        _ => "Vast declined the request.",
    }
}

#[cfg(test)]
mod offer_search_tests {
    #[test]
    fn provider_failure_does_not_forward_untrusted_response_text() {
        let reply = json!({
            "error": "no_such_ask", "msg": "fixture secret", "instance_api_key": "fixture key",
        });
        assert_eq!(
            provider_failure_hint(reqwest::StatusCode::GONE, &reply),
            "The Vast offer is no longer available."
        );
        assert_eq!(
            provider_failure_hint(reqwest::StatusCode::OK, &json!({"error":"fixture secret"})),
            "Vast declined the request."
        );
    }

    #[test]
    fn docker_test_uses_exact_template_constraints_without_widening_search() {
        let body = json!({"templates":[{"hash_id":"fixture","image":"vastai/linux-desktop","runtype":"jupyter","recommended_disk_space":31.25,
            "extra_filters":{"compute_cap":{"gte":750},"cuda_max_good":{"gte":12.9},"cpu_arch":{"in":["amd64","arm64"]},"reliability":{"gte":0.9}}}]});
        let template = parse_docker_template(&body, "fixture").unwrap();
        assert_eq!(template.launch_mode, "jupyter");
        assert_eq!(template.minimum_storage_gb, 32);
        let mut encoded = body.clone();
        encoded["templates"][0]["extra_filters"] =
            json!(serde_json::to_string(&template.filters).unwrap());
        assert!(parse_docker_template(&encoded, "fixture").unwrap() == template);
        encoded["templates"][0]["onstart"] = json!("echo modified");
        assert!(parse_docker_template(&encoded, "fixture").unwrap() != template);
        assert!(parse_docker_template(&body, "other").is_err());
        let preferences = ServerPreferences::default();
        assert!(docker_offer_query(&preferences, &template, 31, DOCKER_MARKET_LIMIT).is_err());
        assert!(docker_offer_query(&preferences, &template, 32, DOCKER_MARKET_LIMIT).is_ok());
        assert!(docker_offer_query(&preferences, &template, 10_001, DOCKER_MARKET_LIMIT).is_err());
        let mut payload = json!({"reliability":{"gte":0.95},"num_gpus":{"eq":1}});
        intersect_template_filters(payload.as_object_mut().unwrap(), &template.filters).unwrap();
        assert_eq!(payload["compute_cap"]["gte"], 750);
        assert_eq!(payload["reliability"]["gte"], 0.95);
        assert!(payload.get("vms_enabled").is_none());
        let mut vm = body.clone();
        vm["templates"][0]["vm"] = json!(true);
        assert!(parse_docker_template(&vm, "fixture").is_err());
        assert!(intersect_template_filters(
            payload.as_object_mut().unwrap(),
            json!({"num_gpus":{"eq":2}}).as_object().unwrap()
        )
        .is_err());
    }
    #[test]
    fn docker_template_minimum_is_floored_by_product_and_invalid_recommendations_fail() {
        let mut body =
            json!({"templates":[{"hash_id":"fixture","image":"fixture","runtype":"jupyter"}]});
        assert_eq!(
            parse_docker_template(&body, "fixture")
                .unwrap()
                .minimum_storage_gb,
            30
        );
        for (input, expected) in [
            (json!(12.5), 30),
            (json!("100.01"), 101),
            (json!(10_000), 10_000),
        ] {
            body["templates"][0]["recommended_disk_space"] = input;
            assert_eq!(
                parse_docker_template(&body, "fixture")
                    .unwrap()
                    .minimum_storage_gb,
                expected
            );
        }
        for invalid in [json!(-1), json!("NaN"), json!("bad"), json!(10_000.01)] {
            body["templates"][0]["recommended_disk_space"] = invalid;
            assert!(parse_docker_template(&body, "fixture").is_err());
        }
    }

    #[test]
    fn docker_disk_price_fallback_uses_requested_storage_never_capacity() {
        let body = json!({"offers": [
            {"id": 1, "dph_base": 0.25, "storage_cost": 0.72, "disk_space": 600.9},
            {"id": 2, "dph_total": 0.25},
            {"id": 3, "dph_base": 0.25, "disk_space": 600},
        ]});
        let offers = parse_offer_rows(&body, "ondemand", Some(125)).unwrap();
        assert_eq!(offers[0].available_storage_gb, 600);
        assert!((offers[0].storage_hourly_price - 0.125).abs() < f64::EPSILON);
        assert!((offers[0].hourly_price - 0.375).abs() < f64::EPSILON);
        assert_eq!(offers[1].available_storage_gb, 0); // No fabricated capacity.
        assert_eq!(offers[2].hourly_price, 0.0); // Compute alone is not a quote.
    }

    fn intent(backend: ExecutionBackend) -> ProviderLaunchIntent {
        ProviderLaunchIntent {
            execution_backend: backend,
            template_hash: "08f28529944b227aeb7e1370be6609f5".into(),
            storage_gb: 32,
            candidate_key: "fixture".into(),
            docker_test: (backend == ExecutionBackend::Docker).then(|| {
                crate::models::app_state::DockerTestLaunch {
                    launch_mode: "jupyter".into(),
                    template_config_hash: "fixture".into(),
                    approved_hourly_microusd: 100_000,
                }
            }),
        }
    }

    #[test]
    fn create_payload_preserves_kvm_and_never_passes_vm_env_to_a_docker_template() {
        let env = json!({"-e USER": "fixture", "-e PASS": "test only"});
        let kvm = intent(ExecutionBackend::Kvm);
        assert_eq!(
            create_instance_payload(&kvm, "label", Some(env.clone())).unwrap(),
            json!({
                "template_hash_id": kvm.template_hash, "disk": 32, "vm": true, "runtype": "vm",
                "target_state": "running", "label": "label", "cancel_unavail": true, "env": env,
            })
        );
        let mut docker = intent(ExecutionBackend::Docker);
        docker.storage_gb = 175;
        assert_eq!(
            create_instance_payload(&docker, "label", None).unwrap(),
            json!({
                "template_hash_id": docker.template_hash, "disk": 175, "vm": false, "runtype": "jupyter",
                "target_state": "running", "label": "label", "cancel_unavail": true,
                "env": "-p 6240:6240/udp",
            })
        );
        assert!(create_instance_payload(&docker, "label", Some(env)).is_err());
        docker.docker_test.as_mut().unwrap().launch_mode = "vm".into();
        assert!(create_instance_payload(&docker, "label", None).is_err());
    }

    #[test]
    fn docker_coverage_detects_reported_limits_below_the_requested_limit() {
        assert!(provider_indicates_offer_limit(&json!({"limit": 64}), 64));
        assert!(provider_indicates_offer_limit(
            &json!({"total_count": 65}),
            64
        ));
        assert!(provider_indicates_offer_limit(
            &json!({"pagination": {"next_page": 2}}),
            64
        ));
        assert!(!provider_indicates_offer_limit(
            &json!({"limit": 10_000, "has_more": false}),
            64
        ));
    }

    #[cfg(debug_assertions)]
    #[tokio::test]
    async fn docker_market_pages_share_one_filtered_provider_snapshot_and_quote_at_custom_storage()
    {
        use std::sync::Arc;

        use crate::{
            models::app_state::PersistedAppState,
            services::{
                app_config::AppConfig, app_context::AppContext, docker_test_rental,
                state_store::JsonStateStore,
            },
        };
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let config = AppConfig {
            vast_base_url: format!("http://{}", listener.local_addr().unwrap()),
            ..AppConfig::default()
        };
        let path =
            std::env::temp_dir().join(format!("docker-market-{}.json", uuid::Uuid::new_v4()));
        let store = Arc::new(JsonStateStore::new(
            path.clone(),
            config.state_schema_version,
        ));
        let mut state = PersistedAppState::default();
        state.credentials.vast_api_key = "not-a-real-key".into();
        state.server_preferences.storage_gb = 30;
        state.server_preferences.geolocation_country_code = "US".into();
        let template_hash = state.server_preferences.docker_template_hash.clone();
        let mut context = AppContext::new(config, store, state);
        context.http_client = reqwest::Client::builder().no_proxy().build().unwrap();
        let serve = async {
            let tail = 9_007_199_254_740_993_u64;
            let template = json!({"templates": [{
                "hash_id": template_hash, "image": "fixture", "runtype": "jupyter",
                "recommended_disk_space": 31.25, "extra_filters": {
                    "compute_cap": {"gte": 750}, "disk_space": {"gte": 32},
                    "geolocation": {"in": ["US", "CA"]}, "machine_id": {"gte": 1, "lte": tail},
                },
            }]});
            let (request, _) = mock_response(&listener, "200 OK", &template.to_string()).await;
            assert!(request.starts_with("GET /api/v0/template/?select_filters="));
            let (request, body) = mock_response(
                &listener,
                "200 OK",
                r#"{"truncated":false,"offers":[
                {"id":10,"machine_id":9,"disk_space":200,"dph_total":0.125,"geolocation":"US"},
                {"id":11,"machine_id":20,"disk_space":200,"dph_total":0.25,"geolocation":"US"},
                {"id":12,"machine_id":77,"disk_space":200,"dph_total":0.3125,"geolocation":"US"}
            ]}"#,
            )
            .await;
            let market = body.unwrap();
            assert_eq!(request, "POST /api/v0/bundles/ HTTP/1.1");
            assert_eq!(market["limit"], 10_000);
            assert_eq!(market["allocated_storage"], 32);
            assert_eq!(market["geolocation"], json!({"in": ["US", "CA"]}));
            assert_eq!(market["compute_cap"], json!({"gte": 750}));
            assert_eq!(market["disk_space"], json!({"gte": 32}));
            assert_eq!(market["type"], "ondemand");
            assert_eq!(market["order"], json!([["machine_id", "asc"]]));
            assert_eq!(market["machine_id"], json!({"gte": 1, "lte": tail}));
            assert!(market.get("vms_enabled").is_none());

            let tail_offer = json!({
                "id":14,"machine_id":tail.to_string(),"disk_space":200,"dph_total":0.5,
                "geolocation":"US",
            });
            for (machine_filter, reply) in [
                (
                    json!({"gte": 77, "lte": tail}),
                    json!({"limit":3,"truncated":false,"offers":[
                        {"id":12,"machine_id":77,"disk_space":200,"dph_total":0.3125,"geolocation":"US"},
                        {"id":13,"machine_id":77,"disk_space":200,"dph_total":0.375,"geolocation":"US"},
                        tail_offer.clone(),
                    ]}),
                ),
                (
                    json!({"gte": tail, "lte": tail}),
                    json!({"offers":[tail_offer]}),
                ),
                (
                    json!({"gte": 1, "gt": tail, "lte": tail}),
                    json!({"offers":[]}),
                ),
            ] {
                let (request, body) = mock_response(&listener, "200 OK", &reply.to_string()).await;
                let mut expected = market.clone();
                expected["machine_id"] = machine_filter;
                assert_eq!(request, "POST /api/v0/bundles/ HTTP/1.1");
                assert_eq!(body.unwrap(), expected);
            }

            let (request, body) = mock_response(
                &listener,
                "200 OK",
                r#"{"offers":[
                {"id":99,"machine_id":9,"disk_space":200,"dph_total":0.0625,"geolocation":"US"},
                {"id":10,"machine_id":9,"disk_space":200,"dph_total":0.1875,"geolocation":"US"}
            ]}"#,
            )
            .await;
            let quote = body.unwrap();
            assert_eq!(request, "POST /api/v0/bundles/ HTTP/1.1");
            assert_eq!(quote["machine_id"], json!({"eq": 9, "gte": 1, "lte": tail}));
            assert_eq!(quote["allocated_storage"], 175);
            assert_eq!(quote["order"], json!([["dph_total", "asc"]]));
            assert_eq!(quote["geolocation"], json!({"in": ["US"]}));
            assert_eq!(quote["compute_cap"], market["compute_cap"]);
            assert_eq!(quote["disk_space"], market["disk_space"]);
            assert_eq!(quote["num_gpus"], json!({"eq": 1}));
            assert_eq!(quote["type"], "ondemand");
            assert!(quote.get("id").is_none() && quote.get("vms_enabled").is_none());
        };
        let browse = async {
            let (first, last) = tokio::join!(
                docker_test_rental::search(&context, 0, 1, false),
                docker_test_rental::search(&context, usize::MAX, 1, false),
            );
            let first = serde_json::to_value(first.unwrap().unwrap()).unwrap();
            let last = serde_json::to_value(last.unwrap().unwrap()).unwrap();
            assert_eq!(first["marketId"], last["marketId"]);
            assert_eq!(first["page"], 1);
            assert_eq!(last["page"], 5);
            assert_eq!(first["totalOffers"], 5);
            assert_eq!(first["minimumStorageGb"], 32);
            assert_eq!(first["storageGb"], 32);
            assert_eq!(first["coverage"]["returnedRows"], 7);
            assert_eq!(first["coverage"]["uniquePhysicalMachines"], 4);
            assert_eq!(first["coverage"]["partitions"][0]["truncated"], false);
            let market_id = serde_json::from_value(first["marketId"].clone()).unwrap();
            let candidate = "vast:docker:10:on-demand";
            for storage in [31, 201] {
                assert!(
                    docker_test_rental::quote_offer(&context, market_id, candidate, storage)
                        .await
                        .is_err()
                );
            }
            assert!(docker_test_rental::quote_offer(
                &context,
                market_id,
                "vast:docker:99:on-demand",
                175
            )
            .await
            .is_err());
            let quote = docker_test_rental::quote_offer(&context, market_id, candidate, 175)
                .await
                .unwrap();
            let quote = serde_json::to_value(quote).unwrap();
            assert_eq!(quote["storageGb"], 175);
            assert_eq!(quote["hourlyMicrousd"], 187_500);
            assert_eq!(context.load_state().await.server_preferences.storage_gb, 30);
            assert!(!path.exists());
        };
        tokio::time::timeout(Duration::from_secs(5), async {
            tokio::join!(serve, browse)
        })
        .await
        .unwrap();
    }

    #[test]
    fn docker_market_requires_numeric_order_and_valid_machine_bounds() {
        let rows = |machines: &[Value]| {
            let offers: Vec<_> = machines
                .iter()
                .enumerate()
                .map(|(i, machine)| json!({"id": i + 1, "machine_id": machine}))
                .collect();
            parse_offer_rows(&json!({"offers": offers}), "ondemand", Some(100)).unwrap()
        };
        let ordered = rows(&[json!(9), json!("10"), json!(10)]);
        assert_eq!(market_last_machine(&ordered, None), Ok(Some(10)));
        assert_eq!(
            market_last_machine(&ordered, Some(MarketMachineBound::AtLeast(9))),
            Ok(Some(10))
        );
        assert_eq!(
            market_last_machine(&ordered, Some(MarketMachineBound::After(9))),
            Err(())
        );
        assert_eq!(
            market_last_machine(&rows(&[json!(10), json!(9)]), None),
            Err(())
        );
        assert_eq!(
            market_last_machine(&rows(&[json!("unusable")]), None),
            Err(())
        );
    }

    #[cfg(debug_assertions)]
    async fn docker_market_fixture(
        pages: Vec<(Option<Value>, &str, Value)>,
    ) -> AppResult<OfferSearchResult> {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let provider = VastApiClient::new(
            reqwest::Client::builder().no_proxy().build().unwrap(),
            format!("http://{}", listener.local_addr().unwrap()),
            "not-a-real-key".into(),
        );
        let preferences = ServerPreferences::default();
        let template = parse_docker_template(
            &json!({"templates":[{
                "hash_id":"fixture", "image":"fixture", "runtype":"jupyter",
            }]}),
            "fixture",
        )
        .unwrap();
        let serve = async {
            for (bound, status, body) in pages {
                let (request, payload) = mock_response(&listener, status, &body.to_string()).await;
                assert_eq!(request, "POST /api/v0/bundles/ HTTP/1.1");
                let payload = payload.unwrap();
                assert_eq!(payload.get("machine_id"), bound.as_ref());
                assert_eq!(payload["order"], json!([["machine_id", "asc"]]));
            }
        };
        let (_, result) = tokio::time::timeout(Duration::from_secs(5), async {
            tokio::join!(
                serve,
                provider.search_docker_market(&preferences, &template, 100)
            )
        })
        .await
        .unwrap();
        result
    }

    #[cfg(debug_assertions)]
    #[tokio::test]
    async fn docker_market_keeps_saturated_boundary_rows_and_continues_beyond_them() {
        let result = docker_market_fixture(vec![
            (
                None,
                "200 OK",
                json!({"truncated": false, "offers": [
                    {"id":1, "machine_id":9}, {"id":2, "machine_id":10},
                ]}),
            ),
            (
                Some(json!({"gte":10})),
                "200 OK",
                json!({"truncated": false, "offers": [
                    {"id":2, "machine_id":10}, {"id":3, "machine_id":10},
                ]}),
            ),
            (
                Some(json!({"gt":10})),
                "200 OK",
                json!({"offers":[{"id":4, "machine_id":11}]}),
            ),
            (
                Some(json!({"gte":11})),
                "200 OK",
                json!({"offers":[{"id":4, "machine_id":11}]}),
            ),
            (Some(json!({"gt":11})), "200 OK", json!({"offers":[]})),
        ])
        .await
        .unwrap();
        assert_eq!(
            result
                .offers
                .iter()
                .map(|offer| offer.id)
                .collect::<Vec<_>>(),
            [1, 2, 3, 4]
        );
        assert_eq!(result.coverage.returned_rows, 6);
        assert!(result.coverage.partitions[0].truncated);
        assert!(!result.coverage.partitions[0].failed);
    }

    #[cfg(debug_assertions)]
    #[tokio::test]
    async fn docker_market_preserves_initial_errors_and_keeps_valid_rows_on_later_failures() {
        let unavailable = "503 Service Unavailable";
        assert!(docker_market_fixture(vec![(None, unavailable, json!({}))])
            .await
            .is_err());
        for (status, body) in [
            (unavailable, json!({})),
            ("200 OK", json!({"offers":[{"id":2, "machine_id":8}]})),
        ] {
            let result = docker_market_fixture(vec![
                (None, "200 OK", json!({"offers":[{"id":1, "machine_id":9}]})),
                (Some(json!({"gte":9})), status, body),
            ])
            .await
            .unwrap();
            assert_eq!(
                result
                    .offers
                    .iter()
                    .map(|offer| offer.id)
                    .collect::<Vec<_>>(),
                [1]
            );
            assert_eq!(result.coverage.returned_rows, 1);
            assert!(result.coverage.partitions[0].truncated);
            assert!(!result.coverage.partitions[0].failed);
        }
    }

    #[cfg(debug_assertions)]
    #[tokio::test]
    async fn docker_market_stops_at_the_unique_offer_cap() {
        let offers: Vec<_> = (1..=DOCKER_MARKET_LIMIT)
            .map(|id| json!({"id": id, "machine_id": id}))
            .collect();
        let result = docker_market_fixture(vec![(None, "200 OK", json!({"offers":offers}))])
            .await
            .unwrap();
        assert_eq!(result.offers.len(), DOCKER_MARKET_LIMIT);
        assert!(result.coverage.partitions[0].truncated);
    }

    #[cfg(debug_assertions)]
    #[tokio::test]
    async fn docker_exact_search_rejects_substitution_mismatched_machine_and_duplicate_identity() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let provider = VastApiClient::new(
            reqwest::Client::builder().no_proxy().build().unwrap(),
            format!("http://{}", listener.local_addr().unwrap()),
            "not-a-real-key".into(),
        );
        let preferences = ServerPreferences::default();
        let template = parse_docker_template(
            &json!({"templates":[{
                "hash_id": "fixture", "image": "fixture", "runtype": "jupyter",
            }]}),
            "fixture",
        )
        .unwrap();
        let serve = async {
            for body in [
                r#"{"offers":[{"id":11,"machine_id":77}]}"#,
                r#"{"offers":[{"id":10,"machine_id":78}]}"#,
                r#"{"offers":[{"id":10,"machine_id":77},{"id":10,"machine_id":77}]}"#,
            ] {
                mock_response(&listener, "200 OK", body).await;
            }
        };
        let queries = async {
            assert!(provider
                .find_docker_candidate(&preferences, &template, 175, 77, 10)
                .await
                .unwrap()
                .is_none());
            assert!(provider
                .find_docker_candidate(&preferences, &template, 175, 77, 10)
                .await
                .is_err());
            assert!(provider
                .find_docker_candidate(&preferences, &template, 175, 77, 10)
                .await
                .unwrap()
                .is_none());
        };
        tokio::time::timeout(Duration::from_secs(5), async {
            tokio::join!(serve, queries)
        })
        .await
        .unwrap();
    }

    #[cfg(debug_assertions)]
    #[tokio::test]
    async fn docker_create_reaches_exact_vast_endpoint_and_retains_id_if_details_fail() {
        use std::sync::atomic::{AtomicU64, Ordering};
        use tokio::net::TcpListener;
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let mut approved = intent(ExecutionBackend::Docker);
        approved.storage_gb = 175;
        let expected = create_instance_payload(&approved, "test rental label", None).unwrap();
        let confirmed = AtomicU64::new(0);
        let serve = async {
            let (method, body) =
                mock_response(&listener, "200 OK", r#"{"success":true,"new_contract":81}"#).await;
            assert_eq!(method, "PUT /api/v0/asks/9007199254740993/ HTTP/1.1");
            let body = body.unwrap();
            assert_eq!(body["disk"], 175);
            assert_eq!(body, expected);
            let (method, _) = mock_response(&listener, "503 Service Unavailable", "{}").await;
            assert_eq!(method, "GET /api/v0/instances/81/ HTTP/1.1");
        };
        let provider = VastApiClient::new(
            reqwest::Client::builder().no_proxy().build().unwrap(),
            url,
            "not-a-real-key".into(),
        );
        let request = provider.create_instance(
            9_007_199_254_740_993,
            &approved,
            "test rental label",
            None,
            |id| {
                let confirmed = &confirmed;
                async move {
                    confirmed.store(id, Ordering::SeqCst);
                }
            },
        );
        let (_, result) = tokio::time::timeout(Duration::from_secs(5), async {
            tokio::join!(serve, request)
        })
        .await
        .unwrap();
        let instance = result.unwrap();
        assert_eq!(confirmed.load(Ordering::SeqCst), 81);
        assert_eq!(instance.id, 81);
        assert!(!instance.has_runtime_metadata());
    }

    #[cfg(debug_assertions)]
    async fn mock_response(
        listener: &tokio::net::TcpListener,
        status: &str,
        response: &str,
    ) -> (String, Option<Value>) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let (mut stream, _) = listener.accept().await.unwrap();
        let mut request = Vec::new();
        let (line, body) = loop {
            let mut bytes = [0u8; 4096];
            let n = stream.read(&mut bytes).await.unwrap();
            assert!(n > 0 && request.len() < 32 * 1024);
            request.extend_from_slice(&bytes[..n]);
            let Some(end) = request.windows(4).position(|w| w == b"\r\n\r\n") else {
                continue;
            };
            let header = std::str::from_utf8(&request[..end]).unwrap();
            let length = header
                .lines()
                .find_map(|line| {
                    let (key, value) = line.split_once(':')?;
                    key.eq_ignore_ascii_case("content-length")
                        .then(|| value.trim().parse::<usize>().unwrap())
                })
                .unwrap_or(0);
            if request.len() >= end + 4 + length {
                break (
                    header.lines().next().unwrap().to_owned(),
                    serde_json::from_slice(&request[end + 4..end + 4 + length]).ok(),
                );
            }
        };
        let message = format!("HTTP/1.1 {status}\r\nContent-Type: application/json\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{response}", response.len());
        stream.write_all(message.as_bytes()).await.unwrap();
        (line, body)
    }

    #[test]
    fn instance_detail_must_not_adopt_another_contract_or_a_malformed_row() {
        assert!(
            parse_instance_detail(&json!({"instance": {"id": 21, "runtype": "vm"}}), 12).is_err()
        );
        assert!(parse_instance_detail(&json!({"error": "not found"}), 12).is_err());
        assert!(parse_instance_detail(
            &json!({"instance": {"id": "bogus", "status": "running"}}),
            12
        )
        .is_err());
        assert_eq!(
            parse_instance_detail(&json!({"instance": {"id": 12, "runtype": "vm"}}), 12)
                .unwrap()
                .id,
            12
        );
        let pending = pending_confirmed_instance(12);
        assert_eq!(pending.id, 12);
        assert!(pending.is_loading());
        assert!(!pending.has_runtime_metadata());
    }
    use super::*;

    fn query(backend: ExecutionBackend, country: Option<&str>) -> OfferSearchQuery {
        OfferSearchQuery {
            min_reliability: 0.75,
            limit: 3,
            storage_gb: 20,
            country_code: normalize_country_filter(country),
            require_verified: false,
            require_datacenter: false,
            require_avx: false,
            execution_backend: backend,
        }
    }

    #[test]
    fn kvm_query_keeps_the_legacy_payload_for_every_category() {
        let query = query(ExecutionBackend::Kvm, Some(" global "));
        for category in OFFER_CATEGORIES {
            assert_eq!(
                query.payload(category),
                json!({
                    "limit": 3,
                    "type": category,
                    "rentable": { "eq": true },
                    "rented": { "eq": false },
                    "reliability": { "gte": 0.8 },
                    "gpu_arch": { "eq": "nvidia" },
                    "vms_enabled": { "eq": true },
                    "num_gpus": { "eq": 1 },
                    "allocated_storage": 30,
                    "order": [["dph_total", "asc"]]
                })
            );
        }
        assert_eq!(normalize_country_filter(None), None);
        assert_eq!(normalize_country_filter(Some("   ")), None);
    }

    #[test]
    fn docker_omits_only_the_vm_filter_and_does_not_widen_country_or_limit() {
        let mut kvm = query(ExecutionBackend::Kvm, Some(" ca "));
        kvm.min_reliability = 0.97;
        kvm.storage_gb = 200;
        kvm.require_verified = true;
        kvm.require_datacenter = true;
        kvm.require_avx = true;
        for category in OFFER_CATEGORIES {
            let payload = kvm.payload(category);
            assert_eq!(payload["limit"], 3);
            assert_eq!(payload["geolocation"], json!({"in": ["CA"]}));
            assert_eq!(payload["reliability"], json!({"gte": 0.97}));
            assert_eq!(payload["allocated_storage"], 200);
            assert_eq!(payload["verification"], json!({"eq": "verified"}));
            assert_eq!(payload["datacenter"], json!({"eq": true}));
            assert_eq!(payload["has_avx"], json!({"eq": true}));
        }
        let expected = OFFER_CATEGORIES.map(|category| {
            let mut payload = kvm.payload(category);
            payload.as_object_mut().unwrap().remove("vms_enabled");
            payload
        });
        let docker = OfferSearchQuery {
            execution_backend: ExecutionBackend::Docker,
            ..kvm
        };
        assert_eq!(
            OFFER_CATEGORIES.map(|category| docker.payload(category)),
            expected
        );
    }

    #[test]
    fn only_a_valid_offers_array_can_mean_zero_offers() {
        for body in [
            json!({}),
            json!([]),
            json!("not JSON from the provider"),
            json!({"offers": null}),
            json!({"offers": {}}),
            json!({"offers": [], "success": false}),
            json!({"offers": [], "error": "offline"}),
            json!({"offers": [{"id": 0}]}),
            json!({"offers": [{"id": 42}, {"unexpected": true}]}),
        ] {
            assert!(parse_offer_rows(&body, "ondemand", None).is_err(), "{body}");
        }
        assert!(parse_offer_rows(&json!({"offers": []}), "ondemand", None)
            .unwrap()
            .is_empty());
    }

    #[test]
    fn provider_location_does_not_invent_region_or_missing_coordinate_component() {
        let offers = parse_offer_rows(
            &json!({"offers": [
                {"id": 1, "geolocation": "US"},
                {"id": 2, "geolocation": "Toronto, CA", "lon": -79.38},
                {"id": 3, "geolocation": "Paris, , FR", "lat": 48.86, "longitude": 2.35},
                {"id": 4, "geolocation": "Portland, OR, ", "latitude": 49.0, "longitude": 181.0}
            ]}),
            "bid",
            None,
        )
        .unwrap();
        assert_eq!(offers[0].country, "US");
        assert!(offers[0].city.is_empty());
        assert_eq!(offers[1].country, "CA");
        assert!(offers[1].region.is_empty());
        assert_eq!((offers[1].latitude, offers[1].longitude), (0.0, 0.0));
        assert!(offers[2].region.is_empty());
        assert_eq!((offers[2].latitude, offers[2].longitude), (48.86, 2.35));
        assert_eq!(offers[2].offer_type, "interruptible");
        assert!(offers[3].country.is_empty());
        assert_eq!((offers[3].latitude, offers[3].longitude), (0.0, 0.0));
    }

    #[test]
    fn coverage_counts_rows_and_known_physical_machines_without_using_host_or_offer_ids() {
        let ondemand = parse_offer_rows(
            &json!({"offers": [
                {"id": 1, "machine_id": 9_007_199_254_740_993_u64},
                {"id": 2, "machine_id": "9007199254740993"},
                {"id": 3, "host_id": 67, "hosting_id": 12}
            ]}),
            "ondemand",
            None,
        );
        let bid = parse_offer_rows(
            &json!({"offers": [
                {"id": 1, "machine_id": "9007199254740993"},
                {"id": 4, "machine_id": 77, "host_id": 67}
            ]}),
            "bid",
            None,
        );
        let reserved = parse_offer_rows(&json!({"success": false}), "reserved", None);
        let query = query(ExecutionBackend::Docker, Some("us"));
        let result = merge_offer_partitions(
            &query,
            [("ondemand", ondemand), ("bid", bid), ("reserved", reserved)],
        )
        .unwrap();

        assert_eq!(
            result
                .offers
                .iter()
                .map(|offer| offer.id)
                .collect::<Vec<_>>(),
            [1, 2, 3, 4]
        );
        assert_eq!(result.offers[0].offer_type, "on-demand");
        let coverage = serde_json::to_value(result.coverage).unwrap();
        assert_eq!(coverage["executionBackend"], "docker");
        assert_eq!(coverage["countryCode"], "US");
        assert!(DateTime::parse_from_rfc3339(coverage["fetchedAt"].as_str().unwrap()).is_ok());
        assert_eq!(coverage["returnedRows"], 5);
        assert_eq!(coverage["uniqueOffers"], 4);
        assert_eq!(coverage["uniquePhysicalMachines"], 2);
        assert_eq!(coverage["rowsWithoutMachineId"], 1);
        assert_eq!(
            coverage["partitions"],
            json!([
                {"category": "ondemand", "limit": 3, "returnedRows": 3, "uniquePhysicalMachines": 1,
                    "rowsWithoutMachineId": 1, "truncated": true, "failed": false},
                {"category": "bid", "limit": 3, "returnedRows": 2, "uniquePhysicalMachines": 2,
                    "rowsWithoutMachineId": 0, "truncated": false, "failed": false},
                {"category": "reserved", "limit": 3, "returnedRows": null, "uniquePhysicalMachines": null,
                    "rowsWithoutMachineId": null, "truncated": false, "failed": true}
            ])
        );
    }

    #[test]
    fn partial_empty_coverage_is_distinct_from_all_failed_or_all_empty() {
        let query = query(ExecutionBackend::Kvm, Some("CA"));
        let failed = || parse_offer_rows(&json!({}), "bid", None);
        let empty = || parse_offer_rows(&json!({"offers": []}), "ondemand", None);
        let partial =
            merge_offer_partitions(&query, [("ondemand", empty()), ("bid", failed())]).unwrap();
        assert!(partial.offers.is_empty());
        assert!(partial.coverage.partitions[1].failed);
        assert!(merge_offer_partitions(&query, [("bid", failed())]).is_err());
        let all_empty =
            merge_offer_partitions(&query, [("ondemand", empty()), ("bid", empty())]).unwrap();
        assert!(all_empty.offers.is_empty());
        assert_eq!(all_empty.coverage.partitions[1].returned_rows, Some(0));
        assert!(!all_empty.coverage.partitions[1].failed);
    }
}

#[cfg(test)]
mod feedback_provider_tests {
    use super::*;
    #[test]
    fn destruction_requires_a_positive_terminal_provider_acknowledgement() {
        assert!(provider_delete_confirmed(
            reqwest::StatusCode::OK,
            &json!({"success":true})
        ));
        assert!(provider_delete_confirmed(
            reqwest::StatusCode::NO_CONTENT,
            &Value::Null
        ));
        assert!(!provider_delete_confirmed(
            reqwest::StatusCode::OK,
            &json!({"success":false})
        ));
        assert!(!provider_delete_confirmed(
            reqwest::StatusCode::OK,
            &json!({})
        ));
        assert!(!provider_delete_confirmed(
            reqwest::StatusCode::ACCEPTED,
            &json!({"success":true})
        ));
    }
    #[test]
    fn only_an_authoritative_complete_list_can_reconcile_removal() {
        for value in [
            json!({}),
            json!({"success": false}),
            json!({"instances": [{"error":"offline"}]}),
            json!({"instances": [{"id": 1}, {"id": 1}]}),
        ] {
            assert!(parse_owned_instances(&value).is_err());
        }
        assert!(parse_owned_instances(&json!({"instances": []}))
            .unwrap()
            .is_empty());
        assert!(parse_owned_instances(&json!({"instances": {}}))
            .unwrap()
            .is_empty());
        let rentals = parse_owned_instances(&json!({"instances": [{"id": "9007199254740993", "machine_id": "9007199254740995", "status": "running"}]})).unwrap();
        assert_eq!(rentals[0].id, 9_007_199_254_740_993);
        assert_eq!(rentals[0].machine_id.as_deref(), Some("9007199254740995"));
    }
}

fn map_send_error(method: &str, url: &str, error: reqwest::Error) -> AppError {
    if error.status() == Some(reqwest::StatusCode::UNAUTHORIZED)
        || error.status() == Some(reqwest::StatusCode::FORBIDDEN)
    {
        return AppError::Authentication;
    }

    AppError::Api(format!("{method} {url} request failed: {error}"))
}
