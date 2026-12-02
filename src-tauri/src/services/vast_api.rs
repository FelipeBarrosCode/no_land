use std::{collections::{BTreeMap, HashSet}, time::{Duration, Instant}};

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
    /// Reaching the requested limit means potentially truncated, not a proven market total.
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
                self.search_offers_for_category(&query, category, None, None)
                    .await,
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
        parse_docker_template(&body, &hash, preferences.storage_gb)
    }

    pub(super) async fn search_docker_candidates(
        &self,
        preferences: &ServerPreferences,
        template: &DockerTemplate,
        limit: usize,
        machine_id: Option<u64>,
    ) -> AppResult<OfferSearchResult> {
        if !preferences.include_on_demand {
            return Err(AppError::InvalidInput(
                "Enable on-demand offers in Server Configuration to rent a Docker test container.".into(),
            ));
        }
        let query = OfferSearchQuery {
            min_reliability: preferences.min_reliability,
            limit,
            storage_gb: preferences.storage_gb,
            country_code: normalize_country_filter(Some(&preferences.geolocation_country_code)),
            require_verified: preferences.require_verified,
            require_datacenter: preferences.require_datacenter,
            require_avx: preferences.require_avx,
            execution_backend: ExecutionBackend::Docker,
        };
        let rows = self
            .search_offers_for_category(&query, "ondemand", Some(&template.filters), machine_id)
            .await;
        merge_offer_partitions(&query, [("ondemand", rows)])
    }

    async fn search_offers_for_category(
        &self,
        query: &OfferSearchQuery,
        category: &str,
        template_filters: Option<&serde_json::Map<String, Value>>,
        machine_id: Option<u64>,
    ) -> AppResult<Vec<VastOffer>> {
        let url = format!("{}/api/v0/bundles/", self.base_url.trim_end_matches('/'));
        let mut payload = query.payload(category);
        if let Some(machine_id) = machine_id {
            payload["machine_id"] = json!({"eq": machine_id});
        }
        if let Some(filters) = template_filters {
            intersect_template_filters(payload.as_object_mut().unwrap(), filters)?;
        }
        info!(
            backend = ?query.execution_backend,
            "Vast request search_offers category={} limit={} min_reliability={} endpoint={}",
            category, query.limit, query.min_reliability, url
        );
        let started = Instant::now();

        let mut request = self.http.post(&url).bearer_auth(&self.api_key).json(&payload);
        if query.execution_backend == ExecutionBackend::Docker {
            request = request.timeout(Duration::from_secs(12));
        }
        let response = request.send().await.map_err(|error| map_send_error("POST", &url, error))?;

        let body = parse_response(response, "POST", &url, started).await?;
        let offers = parse_offer_rows(&body, category)?;
        if let Some(machine_id) = machine_id {
            let id = machine_id.to_string();
            if offers.iter().any(|offer| offer.machine_id.as_deref() != Some(id.as_str())) {
                return Err(AppError::Api("Vast returned an offer outside the requested machine.".into()));
            }
        }
        Ok(offers)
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

        let mut request = self.http.put(&url).bearer_auth(&self.api_key).json(&payload);
        if docker_test {
            request = request.timeout(Duration::from_secs(30));
        }
        let response = request.send().await.map_err(|error| map_send_error("PUT", &url, error))?;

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
        if body.get("success").and_then(Value::as_bool) == Some(false) {
            return Err(AppError::ProviderCreationRejected(format!(
                "Vast explicitly declined creation: {}",
                abbreviate_text(&body.to_string())
            )));
        }
        info!(
            "Vast create_instance raw response offer_id={} body={}",
            offer_id,
            abbreviate_text(&body.to_string())
        );
        let contract_id = body
            .get("new_contract")
            .or_else(|| body.get("instance_id"))
            .and_then(noland_network_contracts::feedback::provider_id)
            .and_then(|id| id.parse::<u64>().ok())
            .ok_or_else(|| {
                AppError::Api(format!(
                    "Vast create instance response did not include contract id: {}",
                    abbreviate_text(&body.to_string())
                ))
            })?;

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

        let body = parse_response(response, "PUT", &url, started).await?;
        info!(
            "Vast pause_instance instance_id={} response={}",
            instance_id,
            abbreviate_text(&body.to_string())
        );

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
    matches!(mode, "jupyter" | "jupyter_direct" | "jupyter_proxy" | "ssh" | "ssh_direct" | "ssh_proxy" | "args")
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
        _ => return Err(AppError::InvalidInput("Invalid provider launch intent.".into())),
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
    }
    Ok(payload)
}

fn parse_docker_template(body: &Value, hash: &str, storage_gb: u32) -> AppResult<DockerTemplate> {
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
    let unsupported = || AppError::InvalidInput(
        "The Vast template did not identify a supported container image and launch mode.".into(),
    );
    if !matches!(template.get("vm"), None | Some(Value::Null | Value::Bool(false)))
        || template.get("image").and_then(Value::as_str).is_none_or(|image| image.trim().is_empty())
    {
        return Err(unsupported());
    }
    let launch_mode = template.get("runtype").and_then(Value::as_str)
        .filter(|mode| is_container_launch_mode(mode)).ok_or_else(unsupported)?;
    if template
        .get("recommended_disk_space")
        .and_then(Value::as_f64)
        .is_some_and(|min| min > f64::from(storage_gb))
    {
        return Err(AppError::InvalidInput(
            "The selected storage is below the Docker template’s recommended disk size.".into(),
        ));
    }
    let filters = match template.get("extra_filters") {
        None | Some(Value::Null) => serde_json::Map::new(),
        Some(Value::Object(filters)) => filters.clone(),
        // Vast also returns extra_filters as a JSON-encoded string on template lookup.
        Some(Value::String(encoded)) => serde_json::from_str(encoded).map_err(|_| {
            AppError::Api("Vast returned invalid JSON for the Docker template filters.".into())
        })?,
        _ => return Err(AppError::Api("Vast returned unrecognized Docker template filters.".into())),
    };
    // The provider's content-based template ID chooses the configuration. Also bind the
    // observed launch fields, without saving environment values or tracking popularity counters.
    let config: BTreeMap<_, _> = [
        "image", "tag", "default_tag", "vm", "runtype", "env", "onstart", "args", "args_str",
        "use_ssh", "ssh_direct", "jup_direct", "jupyter_dir", "use_jupyter_lab", "recommended_disk_space",
    ].into_iter().filter_map(|field| template.get(field).map(|value| (field, value))).collect();
    let mut snapshot = json!({ "template": hash, "config": config, "filters": &filters });
    snapshot.sort_all_objects();
    Ok(DockerTemplate {
        hash: hash.to_owned(),
        launch_mode: launch_mode.to_owned(),
        config_hash: hex::encode(Sha256::digest(snapshot.to_string())),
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

fn parse_offer_rows(body: &Value, category: &str) -> AppResult<Vec<VastOffer>> {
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
            Ok(offer)
        })
        .collect()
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

    let response_body_excerpt = abbreviate_text(&parsed.to_string());

    if !status.is_success() {
        let detail = parsed
            .get("msg")
            .or_else(|| parsed.get("detail"))
            .or_else(|| parsed.get("error"))
            .and_then(Value::as_str)
            .unwrap_or("Unknown Vast API failure")
            .to_string();

        warn!(
            "Vast API {} {} -> {} in {}ms | detail: {} | body: {}",
            method, url, status, elapsed_ms, detail, response_body_excerpt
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
    debug!(
        "Vast API response {} {} body: {}",
        method, url, response_body_excerpt
    );

    Ok(parsed)
}

#[cfg(test)]
mod offer_search_tests {
    #[test]
    fn docker_test_uses_exact_template_constraints_without_widening_search() {
        let body = json!({"templates":[{"hash_id":"fixture","image":"vastai/linux-desktop","runtype":"jupyter","recommended_disk_space":32,
            "extra_filters":{"compute_cap":{"gte":750},"cuda_max_good":{"gte":12.9},"cpu_arch":{"in":["amd64","arm64"]},"reliability":{"gte":0.9}}}]});
        let template = parse_docker_template(&body, "fixture", 32).unwrap();
        assert_eq!(template.launch_mode, "jupyter");
        let mut encoded = body.clone();
        encoded["templates"][0]["extra_filters"] = json!(serde_json::to_string(&template.filters).unwrap());
        assert!(parse_docker_template(&encoded, "fixture", 32).unwrap() == template);
        encoded["templates"][0]["onstart"] = json!("echo modified");
        assert!(parse_docker_template(&encoded, "fixture", 32).unwrap() != template);
        assert!(parse_docker_template(&body, "other", 32).is_err());
        assert!(parse_docker_template(&body, "fixture", 30).is_err());
        let mut payload = json!({"reliability":{"gte":0.95},"num_gpus":{"eq":1}});
        intersect_template_filters(payload.as_object_mut().unwrap(), &template.filters).unwrap();
        assert_eq!(payload["compute_cap"]["gte"], 750);
        assert_eq!(payload["reliability"]["gte"], 0.95);
        assert!(payload.get("vms_enabled").is_none());
        let mut vm = body.clone();
        vm["templates"][0]["vm"] = json!(true);
        assert!(parse_docker_template(&vm, "fixture", 32).is_err());
        assert!(intersect_template_filters(
            payload.as_object_mut().unwrap(),
            json!({"num_gpus":{"eq":2}}).as_object().unwrap()
        )
        .is_err());
    }
    fn intent(backend: ExecutionBackend) -> ProviderLaunchIntent {
        ProviderLaunchIntent {
            execution_backend: backend,
            template_hash: "08f28529944b227aeb7e1370be6609f5".into(),
            storage_gb: 32,
            candidate_key: "fixture".into(),
            docker_test: (backend == ExecutionBackend::Docker).then(|| crate::models::app_state::DockerTestLaunch {
                launch_mode: "jupyter".into(),
                template_config_hash: "fixture".into(),
                approved_hourly_microusd: 100_000,
            }),
        }
    }

    #[test]
    fn create_payload_preserves_kvm_and_never_passes_vm_env_to_a_docker_template() {
        let env = json!({"-e USER": "fixture", "-e PASS": "test only"});
        let kvm = intent(ExecutionBackend::Kvm);
        assert_eq!(create_instance_payload(&kvm, "label", Some(env.clone())).unwrap(), json!({
            "template_hash_id": kvm.template_hash, "disk": 32, "vm": true, "runtype": "vm",
            "target_state": "running", "label": "label", "cancel_unavail": true, "env": env,
        }));
        let mut docker = intent(ExecutionBackend::Docker);
        assert_eq!(create_instance_payload(&docker, "label", None).unwrap(), json!({
            "template_hash_id": docker.template_hash, "disk": 32, "vm": false, "runtype": "jupyter",
            "target_state": "running", "label": "label", "cancel_unavail": true,
        }));
        assert!(create_instance_payload(&docker, "label", Some(env)).is_err());
        docker.docker_test.as_mut().unwrap().launch_mode = "vm".into();
        assert!(create_instance_payload(&docker, "label", None).is_err());
    }

    #[cfg(debug_assertions)]
    #[tokio::test]
    async fn docker_quote_refresh_filters_by_machine_without_losing_template_constraints() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let preferences = ServerPreferences::default();
        let template = parse_docker_template(&json!({"templates":[{
            "hash_id": "fixture", "image": "vastai/linux-desktop", "runtype": "jupyter",
            "extra_filters": {"compute_cap": {"gte": 750}},
        }]}), "fixture", preferences.storage_gb).unwrap();
        let serve = async {
            let (method, body) = mock_response(&listener, "200 OK", r#"{"offers":[{"id":10,"machine_id":77},{"id":11,"machine_id":77}]}"#).await;
            assert_eq!(method, "POST /api/v0/bundles/ HTTP/1.1");
            let body = body.unwrap();
            assert_eq!(body["machine_id"], json!({"eq": 77}));
            assert_eq!(body["compute_cap"], json!({"gte": 750}));
            assert_eq!(body["num_gpus"], json!({"eq": 1}));
            assert_eq!(body["type"], "ondemand");
            assert!(body.get("id").is_none() && body.get("vms_enabled").is_none());
        };
        let provider = VastApiClient::new(reqwest::Client::new(), url, "not-a-real-key".into());
        let query = provider.search_docker_candidates(&preferences, &template, 64, Some(77));
        let (_, result) = tokio::time::timeout(Duration::from_secs(5), async { tokio::join!(serve, query) }).await.unwrap();
        assert_eq!(result.unwrap().offers.iter().map(|offer| offer.id).collect::<Vec<_>>(), [10, 11]);
    }

    #[cfg(debug_assertions)]
    #[tokio::test]
    async fn docker_create_reaches_exact_vast_endpoint_and_retains_id_if_details_fail() {
        use std::sync::atomic::{AtomicU64, Ordering};
        use tokio::net::TcpListener;
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let approved = intent(ExecutionBackend::Docker);
        let expected = create_instance_payload(&approved, "test rental label", None).unwrap();
        let confirmed = AtomicU64::new(0);
        let serve = async {
            let (method, body) = mock_response(&listener, "200 OK", r#"{"success":true,"new_contract":81}"#).await;
            assert_eq!(method, "PUT /api/v0/asks/9007199254740993/ HTTP/1.1");
            assert_eq!(body.unwrap(), expected);
            let (method, _) = mock_response(&listener, "503 Service Unavailable", "{}").await;
            assert_eq!(method, "GET /api/v0/instances/81/ HTTP/1.1");
        };
        let provider = VastApiClient::new(reqwest::Client::new(), url, "not-a-real-key".into());
        let request = provider.create_instance(9_007_199_254_740_993, &approved, "test rental label", None, |id| {
            let confirmed = &confirmed;
            async move { confirmed.store(id, Ordering::SeqCst); }
        });
        let (_, result) = tokio::time::timeout(Duration::from_secs(5), async { tokio::join!(serve, request) }).await.unwrap();
        let instance = result.unwrap();
        assert_eq!(confirmed.load(Ordering::SeqCst), 81);
        assert_eq!(instance.id, 81);
        assert!(!instance.has_runtime_metadata());
    }

    #[cfg(debug_assertions)]
    async fn mock_response(listener: &tokio::net::TcpListener, status: &str, response: &str) -> (String, Option<Value>) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let (mut stream, _) = listener.accept().await.unwrap();
        let mut request = Vec::new();
        let (line, body) = loop {
            let mut bytes = [0u8; 4096];
            let n = stream.read(&mut bytes).await.unwrap();
            assert!(n > 0 && request.len() < 32 * 1024);
            request.extend_from_slice(&bytes[..n]);
            let Some(end) = request.windows(4).position(|w| w == b"\r\n\r\n") else { continue; };
            let header = std::str::from_utf8(&request[..end]).unwrap();
            let length = header.lines().find_map(|line| {
                let (key, value) = line.split_once(':')?;
                key.eq_ignore_ascii_case("content-length").then(|| value.trim().parse::<usize>().unwrap())
            }).unwrap_or(0);
            if request.len() >= end + 4 + length {
                break (header.lines().next().unwrap().to_owned(), serde_json::from_slice(&request[end + 4..end + 4 + length]).ok());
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
            assert!(parse_offer_rows(&body, "ondemand").is_err(), "{body}");
        }
        assert!(parse_offer_rows(&json!({"offers": []}), "ondemand")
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
        );
        let bid = parse_offer_rows(
            &json!({"offers": [
                {"id": 1, "machine_id": "9007199254740993"},
                {"id": 4, "machine_id": 77, "host_id": 67}
            ]}),
            "bid",
        );
        let reserved = parse_offer_rows(&json!({"success": false}), "reserved");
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
        let failed = || parse_offer_rows(&json!({}), "bid");
        let empty = || parse_offer_rows(&json!({"offers": []}), "ondemand");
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

fn abbreviate_text(raw: &str) -> String {
    const MAX_CHARS: usize = 600;
    if raw.chars().count() <= MAX_CHARS {
        return raw.to_string();
    }

    let mut output = raw.chars().take(MAX_CHARS).collect::<String>();
    output.push_str("... <truncated>");
    output
}
