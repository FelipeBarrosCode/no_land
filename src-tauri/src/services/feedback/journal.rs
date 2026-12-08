use std::{
    collections::{BTreeMap, HashSet},
    path::Path,
};

use chrono::{DateTime, Utc};
use noland_network_contracts::{
    feedback::{valid_provider_id, JitterBucket, MAX_BUCKETS, METRIC_VERSION},
    runtime_qualification::{CurrentAllocation, ExecutionBackend, Verdict},
};
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use uuid::Uuid;

use super::{
    capability::{self, CapabilityRecord, MAX_RUNS_PER_SESSION},
    http::ApiVersion,
};
use crate::{
    errors::{AppError, AppResult},
    models::app_state::OfferCandidate,
    utils::atomic_file::write_atomically,
};

pub const MAX_SESSIONS: usize = 100;
pub const MAX_BYTES: usize = 5 * 1024 * 1024;
pub const MAX_PAYLOAD_BYTES: usize = 64 * 1024;
const MAX_AGE_SECONDS: i64 = 30 * 24 * 60 * 60;
const EVENTS: [&str; 6] = [
    "rentalStarted",
    "ready",
    "paired",
    "setupSuccess",
    "firstStreamFrame",
    "destroyed",
];

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Lifecycle {
    pub rental_started_at: String,
    pub ready_at: Option<String>,
    pub paired_at: Option<String>,
    pub setup_success_at: Option<String>,
    pub first_stream_frame_at: Option<String>,
    pub destroyed_at: Option<String>,
    pub observation_complete: bool,
    pub last_event_sequence: u64,
    pub event_order: BTreeMap<String, Option<u64>>,
}

impl Lifecycle {
    pub fn milestone(&mut self, key: &str, at: &str) -> bool {
        if self.destroyed_at.is_some() {
            return false;
        }
        let target = match key {
            "ready" => &mut self.ready_at,
            "paired" => &mut self.paired_at,
            "setupSuccess" => &mut self.setup_success_at,
            "firstStreamFrame" => &mut self.first_stream_frame_at,
            "destroyed" => &mut self.destroyed_at,
            _ => return false,
        };
        if target.is_some() {
            return false;
        }
        *target = Some(at.into());
        self.last_event_sequence += 1;
        self.event_order
            .insert(key.into(), Some(self.last_event_sequence));
        true
    }

    pub fn ready_and_paired(&mut self, ready: bool, paired: bool, at: &str) -> bool {
        let mut changed = false;
        if ready {
            changed |= self.milestone("ready", at);
        }
        if paired {
            changed |= self.milestone("paired", at);
        }
        if self.ready_at.is_some() && self.paired_at.is_some() {
            changed |= self.milestone("setupSuccess", at);
        }
        changed
    }

    fn valid(&self) -> bool {
        let timestamps = [
            &self.rental_started_at,
            self.ready_at.as_ref().unwrap_or(&self.rental_started_at),
            self.paired_at.as_ref().unwrap_or(&self.rental_started_at),
            self.setup_success_at
                .as_ref()
                .unwrap_or(&self.rental_started_at),
            self.first_stream_frame_at
                .as_ref()
                .unwrap_or(&self.rental_started_at),
            self.destroyed_at
                .as_ref()
                .unwrap_or(&self.rental_started_at),
        ];
        if timestamps.iter().any(|at| !valid_time(at))
            || self.event_order.len() != EVENTS.len()
            || self.event_order.get("rentalStarted") != Some(&Some(1))
        {
            return false;
        }
        let present = [
            true,
            self.ready_at.is_some(),
            self.paired_at.is_some(),
            self.setup_success_at.is_some(),
            self.first_stream_frame_at.is_some(),
            self.destroyed_at.is_some(),
        ];
        let mut sequences = HashSet::new();
        for (key, present) in EVENTS.iter().zip(present) {
            let Some(sequence) = self.event_order.get(*key) else {
                return false;
            };
            if sequence.is_some() != present
                || sequence
                    .is_some_and(|n| n == 0 || n > self.last_event_sequence || !sequences.insert(n))
            {
                return false;
            }
        }
        if self.last_event_sequence != sequences.len() as u64 {
            return false;
        }
        if let Some(success) = self.event_order["setupSuccess"] {
            if self.event_order["ready"].is_none_or(|n| n >= success)
                || self.event_order["paired"].is_none_or(|n| n >= success)
            {
                return false;
            }
        }
        self.event_order["destroyed"].is_none_or(|n| n == self.last_event_sequence)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ReviewDraft {
    pub revision: u64,
    pub score: Option<u8>,
    pub comment: Option<String>,
    pub acknowledged_revision: u64,
    pub rejected: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SessionContext {
    pub platform: String,
    pub app_version: String,
    pub collector_version: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct HardwareSnapshot {
    pub gpu_name: Option<String>,
    pub rented_gpu_count: Option<u32>,
    pub country: Option<String>,
    pub region: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct RuntimeV2 {
    execution_backend: ExecutionBackend,
    // The notice acknowledgement stays fixed through optional-context epoch changes.
    accepted_at: String,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    capabilities: BTreeMap<Uuid, CapabilityRecord>,
}

fn deserialize_runtime<'de, D: Deserializer<'de>>(value: D) -> Result<Option<RuntimeV2>, D::Error> {
    // An absent field is legacy. An explicit null or incomplete v2 marker is corrupt.
    RuntimeV2::deserialize(value).map(Some)
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Journal {
    pub session_id: String,
    pub provider_machine_id: Option<String>,
    pub provider_instance_id: Option<String>,
    pub provider_offer_id: Option<String>,
    /// Local-only binding; never included in snapshot() or any feedback HTTP body.
    pub provider_credential_fingerprint: String,
    pub initial_consent_epoch: u64,
    pub consent_epoch: u64,
    pub revision: u64,
    pub acknowledged_revision: u64,
    pub lifecycle: Lifecycle,
    // Persist context rather than regenerating it at upload: retrying a revision
    // after an app update must have exactly the same payload/digest.
    pub context: SessionContext,
    pub hardware_snapshot: HardwareSnapshot,
    pub jitter_buckets: Vec<JitterBucket>,
    pub review: Option<ReviewDraft>,
    pub rejected: bool,
    pub external_disappearance: bool,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "deserialize_runtime"
    )]
    runtime_v2: Option<RuntimeV2>,
}

impl Journal {
    pub fn pending_v2(
        offer: &OfferCandidate,
        epoch: u64,
        provider_key: &str,
        execution_backend: ExecutionBackend,
        accepted_at: &str,
        started_at: DateTime<Utc>,
    ) -> Option<Self> {
        let acceptance = DateTime::parse_from_rfc3339(accepted_at).ok()?;
        if started_at < acceptance {
            return None;
        }
        let mut journal = Self::pending(offer, epoch, provider_key, started_at);
        journal.runtime_v2 = Some(RuntimeV2 {
            execution_backend,
            accepted_at: accepted_at.into(),
            capabilities: BTreeMap::new(),
        });
        Some(journal)
    }

    fn pending(
        offer: &OfferCandidate,
        epoch: u64,
        provider_key: &str,
        started_at: DateTime<Utc>,
    ) -> Self {
        let mut order = BTreeMap::new();
        for name in EVENTS {
            order.insert(name.into(), (name == "rentalStarted").then_some(1));
        }
        Self {
            session_id: Uuid::new_v4().to_string(),
            provider_machine_id: offer.machine_id.clone().filter(|id| valid_provider_id(id)),
            provider_instance_id: None,
            provider_offer_id: Some(offer.id.to_string()).filter(|id| valid_provider_id(id)),
            provider_credential_fingerprint: provider_key_fingerprint(provider_key),
            initial_consent_epoch: epoch,
            consent_epoch: epoch,
            revision: 1,
            acknowledged_revision: 0,
            lifecycle: Lifecycle {
                rental_started_at: started_at.to_rfc3339(),
                observation_complete: true,
                last_event_sequence: 1,
                event_order: order,
                ..Default::default()
            },
            context: SessionContext {
                platform: std::env::consts::OS.into(),
                app_version: env!("CARGO_PKG_VERSION").into(),
                collector_version: METRIC_VERSION.into(),
            },
            hardware_snapshot: HardwareSnapshot {
                gpu_name: label(&offer.gpu_name, 128),
                rented_gpu_count: (offer.gpu_count > 0).then_some(offer.gpu_count),
                country: country_code(&offer.country),
                region: label(&offer.region, 80),
            },
            jitter_buckets: Vec::new(),
            review: None,
            rejected: false,
            external_disappearance: false,
            runtime_v2: None,
        }
    }

    pub fn confirm(&mut self, instance_id: u64, recovered: bool) -> bool {
        let id = instance_id.to_string();
        if !valid_provider_id(&id) || self.provider_instance_id.is_some() {
            return false;
        }
        self.provider_instance_id = Some(id);
        if recovered {
            self.lifecycle.observation_complete = false;
        } else {
            let now = Utc::now();
            if self.runtime_v2.is_some()
                && DateTime::parse_from_rfc3339(&self.lifecycle.rental_started_at)
                    .is_ok_and(|started| now < started)
            {
                // A backwards clock must not move a v2 rental before its accepted attempt.
                self.lifecycle.observation_complete = false;
            } else {
                self.lifecycle.rental_started_at = now.to_rfc3339();
            }
        }
        self.revision += 1;
        true
    }

    pub fn api_version(&self) -> ApiVersion {
        if self.runtime_v2.is_some() {
            ApiVersion::V2
        } else {
            ApiVersion::V1
        }
    }

    pub fn matches_authority(&self, epoch: u64, accepted_at: Option<&str>) -> bool {
        self.consent_epoch == epoch
            && self
                .runtime_v2
                .as_ref()
                .is_none_or(|scope| accepted_at == Some(scope.accepted_at.as_str()))
    }

    pub fn runtime_backend(&self) -> Option<ExecutionBackend> {
        self.runtime_v2
            .as_ref()
            .map(|scope| scope.execution_backend)
    }

    pub fn rotate_epoch(&mut self, epoch: u64) {
        if self.consent_epoch != epoch {
            self.consent_epoch = epoch;
            self.revision += 1;
            self.retire_capabilities();
        }
    }

    pub fn rotate_provider_key(&mut self, fingerprint: &str) {
        if self.provider_credential_fingerprint != fingerprint {
            self.provider_credential_fingerprint = fingerprint.into();
            self.retire_capabilities();
        }
    }

    fn retire_capabilities(&mut self) {
        if let Some(scope) = &mut self.runtime_v2 {
            for record in scope.capabilities.values_mut() {
                record.terminal = true;
            }
        }
    }

    pub fn stage_capability(&mut self, record: CapabilityRecord, now_ms: u64) -> bool {
        if self.capability_verdict(&record, now_ms).is_none() || self.snapshot().is_none() {
            return false;
        }
        let Some(scope) = &mut self.runtime_v2 else {
            return false;
        };
        if scope.capabilities.len() >= MAX_RUNS_PER_SESSION
            || scope.capabilities.contains_key(&record.id())
        {
            return false;
        }
        scope.capabilities.insert(record.id(), record);
        true
    }

    pub fn next_capability(&self, now_ms: u64) -> Option<(&CapabilityRecord, Verdict)> {
        let scope = self.runtime_v2.as_ref()?;
        scope
            .capabilities
            .keys()
            .find_map(|&id| self.ready_capability(id, now_ms))
    }

    pub fn ready_capability(&self, id: Uuid, now_ms: u64) -> Option<(&CapabilityRecord, Verdict)> {
        // A latest-revision acknowledgement also proves that epoch and the known
        // rental interval have already been submitted before the child's PUT.
        if self.acknowledged_revision != self.revision {
            return None;
        }
        let record = self.runtime_v2.as_ref()?.capabilities.get(&id)?;
        Some((record, self.capability_verdict(record, now_ms)?))
    }

    fn capability_verdict(&self, record: &CapabilityRecord, now_ms: u64) -> Option<Verdict> {
        if self.rejected
            || self.external_disappearance
            || !record.pending_at(
                self.consent_epoch,
                &self.provider_credential_fingerprint,
                now_ms,
            )
        {
            return None;
        }
        let provider_instance_id = self.provider_instance_id.as_deref()?;
        let receipt = &record.report.receipt;
        let observed =
            DateTime::<Utc>::from_timestamp_millis(i64::try_from(receipt.observed_at_ms).ok()?)?;
        let started = DateTime::parse_from_rfc3339(&self.lifecycle.rental_started_at).ok()?;
        if observed < started {
            return None;
        }
        if let Some(at) = &self.lifecycle.destroyed_at {
            if observed > DateTime::parse_from_rfc3339(at).ok()? {
                return None;
            }
        }
        // On retry check the original recorded environment, not the environment
        // seen later. Staging required independent evidence from the actual allocation.
        receipt
            .validate(
                &CurrentAllocation {
                    provider_instance_id,
                    backend: self.runtime_backend()?,
                    profile: &record.report.profile,
                    image_digest: receipt.image_digest.as_deref(),
                    environment_fingerprint: &receipt.environment_fingerprint,
                },
                now_ms,
            )
            .ok()
    }

    pub fn finish_capability(&mut self, sent: &CapabilityRecord) -> bool {
        let Some(record) = self
            .runtime_v2
            .as_mut()
            .and_then(|scope| scope.capabilities.get_mut(&sent.id()))
        else {
            return false;
        };
        if record != sent {
            return false;
        }
        record.terminal = true;
        true
    }

    fn expire_capabilities(&mut self, now_ms: u64) -> bool {
        let mut changed = false;
        if let Some(scope) = &mut self.runtime_v2 {
            for record in scope.capabilities.values_mut() {
                if !record.terminal && record.report.receipt.expires_at_ms <= now_ms {
                    record.terminal = true;
                    changed = true;
                }
            }
        }
        changed
    }

    fn pending_capability(&self, now_ms: u64) -> bool {
        self.runtime_v2.as_ref().is_some_and(|scope| {
            scope
                .capabilities
                .values()
                .any(|record| self.capability_verdict(record, now_ms).is_some())
        })
    }

    pub fn acknowledges_snapshot(&self, response: &Value) -> bool {
        response["revision"].as_u64() == Some(self.revision)
            && self.runtime_v2.as_ref().is_none_or(|scope| {
                response["schemaVersion"].as_u64() == Some(2)
                    && response["sessionId"].as_str() == Some(self.session_id.as_str())
                    && response["executionBackend"] == json!(scope.execution_backend)
                    && matches!(
                        response["setupOutcome"].as_str(),
                        Some("pending" | "success" | "failure" | "unknown")
                    )
            })
    }

    pub fn snapshot(&self) -> Option<Value> {
        let machine = self
            .provider_machine_id
            .as_deref()
            .filter(|id| valid_provider_id(id))?;
        let instance = self
            .provider_instance_id
            .as_deref()
            .filter(|id| valid_provider_id(id))?;
        let mut payload = json!({
            "schemaVersion": 1, "revision": self.revision, "consentEpoch": self.consent_epoch,
            "provider": "vast", "providerMachineId": machine, "providerInstanceId": instance,
            "providerOfferId": self.provider_offer_id, "lifecycle": self.lifecycle,
            "context": self.context, "hardwareSnapshot": self.hardware_snapshot, "jitterBuckets": self.jitter_buckets,
        });
        if let Some(scope) = &self.runtime_v2 {
            payload["schemaVersion"] = json!(2);
            payload["executionBackend"] = json!(scope.execution_backend);
        }
        (serde_json::to_vec(&payload).ok()?.len() <= MAX_PAYLOAD_BYTES).then_some(payload)
    }

    pub fn review_eligible(&self) -> bool {
        self.provider_instance_id.is_some()
            && self.provider_machine_id.is_some()
            && self.lifecycle.first_stream_frame_at.is_some()
            && !self.external_disappearance
            && !self.rejected
    }

    pub fn mark_gap(&mut self) -> bool {
        if self.lifecycle.destroyed_at.is_some() || !self.lifecycle.observation_complete {
            return false;
        }
        self.lifecycle.observation_complete = false;
        self.revision += 1;
        true
    }

    fn valid(&self) -> bool {
        Uuid::parse_str(&self.session_id).is_ok()
            && self.provider_credential_fingerprint.len() == 64
            && self
                .provider_credential_fingerprint
                .bytes()
                .all(|b| b.is_ascii_hexdigit())
            && self
                .provider_machine_id
                .as_deref()
                .is_none_or(valid_provider_id)
            && self
                .provider_instance_id
                .as_deref()
                .is_none_or(valid_provider_id)
            && self
                .provider_offer_id
                .as_deref()
                .is_none_or(valid_provider_id)
            && self.initial_consent_epoch > 0
            && self.consent_epoch >= self.initial_consent_epoch
            && self.revision > 0
            && self.acknowledged_revision <= self.revision
            && self.lifecycle.valid()
            && self.runtime_v2.as_ref().is_none_or(|scope| {
                scope.capabilities.len() <= MAX_RUNS_PER_SESSION
                    && scope
                        .capabilities
                        .iter()
                        .all(|(&id, record)| record.valid_record(id))
                    && valid_time(&scope.accepted_at)
                    && DateTime::parse_from_rfc3339(&scope.accepted_at).is_ok_and(|accepted| {
                        DateTime::parse_from_rfc3339(&self.lifecycle.rental_started_at)
                            .is_ok_and(|started| accepted <= started)
                    })
            })
            && self.jitter_buckets.len() <= MAX_BUCKETS
            && valid_buckets(&self.jitter_buckets)
            && matches!(
                self.context.platform.as_str(),
                "macos" | "windows" | "linux"
            )
            && label(&self.context.app_version, 128).as_ref() == Some(&self.context.app_version)
            && label(&self.context.collector_version, 128).as_ref()
                == Some(&self.context.collector_version)
            && self.review.as_ref().is_none_or(|r| {
                r.revision > 0
                    && r.acknowledged_revision <= r.revision
                    && r.score.is_none_or(|s| (1..=10).contains(&s))
                    && r.comment.as_deref().is_none_or(valid_comment)
            })
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Outbox {
    pub schema_version: u32,
    pub installation_id: Option<String>,
    pub sessions: BTreeMap<String, Journal>,
}
impl Default for Outbox {
    fn default() -> Self {
        Self {
            schema_version: 1,
            installation_id: None,
            sessions: BTreeMap::new(),
        }
    }
}
impl Outbox {
    pub fn load(path: &Path) -> AppResult<Self> {
        if !path.exists() {
            return Ok(Self::default());
        }
        if std::fs::metadata(path)?.len() > MAX_BYTES as u64 {
            return Err(invalid_outbox());
        }
        let mut outbox: Self = serde_json::from_slice(&std::fs::read(path)?)?;
        let mut rentals = HashSet::new();
        if outbox.schema_version != 1
            || outbox.sessions.len() > MAX_SESSIONS
            || outbox.capability_count() > capability::MAX_OUTBOX_RUNS
            || (!outbox.sessions.is_empty()
                && outbox
                    .installation_id
                    .as_ref()
                    .is_none_or(|id| Uuid::parse_str(id).is_err()))
            || outbox.sessions.iter().any(|(id, j)| {
                id != &j.session_id
                    || !j.valid()
                    || j.provider_instance_id
                        .as_ref()
                        .is_some_and(|id| !rentals.insert(id.clone()))
            })
        {
            return Err(invalid_outbox());
        }
        outbox.prune();
        Ok(outbox)
    }
    fn capability_count(&self) -> usize {
        self.sessions
            .values()
            .filter_map(|journal| journal.runtime_v2.as_ref())
            .map(|scope| scope.capabilities.len())
            .sum()
    }
    pub fn fits(&self) -> bool {
        self.sessions.len() <= MAX_SESSIONS
            && self.capability_count() <= capability::MAX_OUTBOX_RUNS
            && serde_json::to_vec(self).is_ok_and(|body| body.len() <= MAX_BYTES)
    }
    pub fn save(&self, path: &Path) -> AppResult<()> {
        let bytes = serde_json::to_vec(self)?;
        if self.sessions.len() > MAX_SESSIONS
            || self.capability_count() > capability::MAX_OUTBOX_RUNS
            || bytes.len() > MAX_BYTES
        {
            return Err(AppError::State(
                "Feedback journal is full; no rental action was blocked".into(),
            ));
        }
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                std::fs::set_permissions(parent, std::fs::Permissions::from_mode(0o700))?;
            }
        }
        write_atomically(path, &bytes)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))?;
        }
        Ok(())
    }
    pub fn prune(&mut self) -> bool {
        let before = self.sessions.len();
        let now = Utc::now();
        let cutoff = now.timestamp() - MAX_AGE_SECONDS;
        self.sessions.retain(|_, j| {
            chrono::DateTime::parse_from_rfc3339(&j.lifecycle.rental_started_at)
                .is_ok_and(|at| at.timestamp() >= cutoff)
        });
        let mut changed = before != self.sessions.len();
        if let Ok(now_ms) = u64::try_from(now.timestamp_millis()) {
            for journal in self.sessions.values_mut() {
                // Persist known expiry so setting the clock back cannot requeue a receipt.
                changed |= journal.expire_capabilities(now_ms);
            }
        }
        changed
    }
    pub fn make_room(&mut self) {
        self.prune();
        if self.sessions.len() < MAX_SESSIONS {
            return;
        }
        // Fully delivered terminal telemetry is disposable before any active rental,
        // draft, or unresolved lifecycle. Controls live separately in atomic app state.
        let now_ms = capability::now_ms().unwrap_or(0);
        let oldest = self
            .sessions
            .iter()
            .filter(|(_, j)| {
                j.lifecycle.destroyed_at.is_some()
                    && j.revision == j.acknowledged_revision
                    && !j.pending_capability(now_ms)
                    && j.review
                        .as_ref()
                        .is_none_or(|r| r.revision == r.acknowledged_revision)
            })
            .min_by_key(|(_, j)| &j.lifecycle.rental_started_at)
            .map(|(id, _)| id.clone());
        if let Some(id) = oldest {
            self.sessions.remove(&id);
        }
    }
    pub fn pending_count(&self) -> usize {
        let now_ms = capability::now_ms().unwrap_or(0);
        self.sessions
            .values()
            .filter(|j| {
                j.provider_instance_id.is_some()
                    && (j.revision > j.acknowledged_revision
                        || j.pending_capability(now_ms)
                        || j.review
                            .as_ref()
                            .is_some_and(|r| r.revision > r.acknowledged_revision))
            })
            .count()
    }
}

pub fn provider_key_fingerprint(key: &str) -> String {
    hex::encode(Sha256::digest(key.trim().as_bytes()))
}

fn invalid_outbox() -> AppError {
    AppError::State(
        "Feedback journal is invalid, too large, or unsupported; collection is paused".into(),
    )
}
fn valid_time(at: &str) -> bool {
    at.len() <= 64 && chrono::DateTime::parse_from_rfc3339(at).is_ok()
}
pub fn valid_comment(comment: &str) -> bool {
    comment.encode_utf16().count() <= 2_000
        && !comment
            .chars()
            .any(|c| c.is_control() && !matches!(c, '\n' | '\r' | '\t'))
}
fn label(value: &str, max: usize) -> Option<String> {
    let value: String = value
        .trim()
        .chars()
        .filter(|c| !c.is_control())
        .take(max)
        .collect();
    (!value.is_empty()).then_some(value)
}
fn country_code(value: &str) -> Option<String> {
    let country = value.trim().to_ascii_uppercase();
    (country.len() == 2 && country.bytes().all(|b| b.is_ascii_uppercase())).then_some(country)
}
fn valid_buckets(buckets: &[JitterBucket]) -> bool {
    let mut keys = HashSet::new();
    buckets.iter().all(|b| {
        let key = format!(
            "{}:{}:{:?}:{}:{}",
            b.metric_version,
            b.nominal_report_interval_ms,
            b.route_mode,
            b.completeness,
            b.threshold_version
        );
        keys.insert(key)
            && b.sample_count > 0
            && b.sample_count <= 10_000_000
            && [
                b.sum_ms,
                b.min_ms,
                b.max_ms,
                b.high_threshold_ms,
                b.severe_threshold_ms,
            ]
            .iter()
            .all(|v| v.is_finite() && *v >= 0.0)
            && b.min_ms <= b.max_ms
            && b.severe_sample_count <= b.high_sample_count
            && b.high_sample_count <= b.sample_count
            && b.severe_threshold_ms >= b.high_threshold_ms
            && valid_time(&b.first_observed_at)
            && valid_time(&b.last_observed_at)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    fn offer() -> OfferCandidate {
        serde_json::from_value(json!({"id": 3, "machineId": "9007199254740993", "hostId": 8,
            "hostLabel": "host", "locationLabel": "CA", "city": "", "region": "Quebec", "country": "CA",
            "latitude": 0, "longitude": 0, "reliability": 0.99, "gpuName": "RTX 3090", "gpuRamMb": 24576,
            "gpuCount": 1, "hourlyPrice": 0.2, "availableStorageGb": 100, "estimatedDistanceKm": 0, "score": 1})).unwrap()
    }
    #[test]
    fn confirmed_rental_keeps_lossless_machine_identity_and_stable_snapshot() {
        let mut j = Journal::pending(&offer(), 1, "provider-fixture", Utc::now());
        assert!(j.snapshot().is_none());
        assert!(j.confirm(9_007_199_254_740_995, false));
        assert!(!j.confirm(99, false));
        let snapshot = j.snapshot().unwrap();
        assert_eq!(snapshot["providerMachineId"], "9007199254740993");
        assert_eq!(snapshot["providerInstanceId"], "9007199254740995");
        assert!(!snapshot
            .to_string()
            .contains("providerCredentialFingerprint"));
        assert!(!snapshot.to_string().contains("provider-fixture"));
        let restored: Journal = serde_json::from_value(serde_json::to_value(&j).unwrap()).unwrap();
        assert_eq!(restored.snapshot(), Some(snapshot));
        assert!(restored.valid());
    }
    #[test]
    fn lifecycle_order_is_idempotent_and_wall_clock_independent() {
        let mut j = Journal::pending(&offer(), 1, "provider-fixture", Utc::now());
        j.confirm(4, false);
        assert!(j
            .lifecycle
            .ready_and_paired(true, false, "2026-10-26T14:00:00Z"));
        assert!(!j
            .lifecycle
            .ready_and_paired(true, false, "2026-10-26T14:01:00Z"));
        assert!(j
            .lifecycle
            .ready_and_paired(false, true, "2026-10-26T13:00:00Z"));
        assert!(!j.review_eligible());
        j.lifecycle
            .milestone("firstStreamFrame", "2026-10-26T13:01:00Z");
        assert!(j.review_eligible());
        assert!(j.mark_gap());
        assert!(j.lifecycle.setup_success_at.is_some());
        assert!(j.lifecycle.destroyed_at.is_none());
        j.lifecycle.milestone("destroyed", "2026-10-26T13:02:00Z");
        assert!(!j
            .lifecycle
            .ready_and_paired(true, true, "2026-10-26T15:00:00Z"));
        assert!(j.valid());
    }
    #[test]
    fn unknown_external_removal_never_fakes_a_failure_or_a_review() {
        let mut j = Journal::pending(&offer(), 1, "provider-fixture", Utc::now());
        j.confirm(4, true);
        j.external_disappearance = true;
        assert!(!j.lifecycle.observation_complete);
        assert!(!j.review_eligible());
        assert!(j.lifecycle.destroyed_at.is_none());
    }
    #[test]
    fn old_journal_and_snapshot_bytes_and_v1_retry_route_are_unchanged() {
        let bytes = concat!(
            r#"{"sessionId":"00000000-0000-4000-8000-000000000001","providerMachineId":"9007199254740993","providerInstanceId":"9007199254740995","providerOfferId":"3","#,
            r#""providerCredentialFingerprint":"1111111111111111111111111111111111111111111111111111111111111111","initialConsentEpoch":1,"consentEpoch":1,"revision":2,"acknowledgedRevision":0,"#,
            r#""lifecycle":{"rentalStartedAt":"2026-12-02T00:00:00+00:00","readyAt":null,"pairedAt":null,"setupSuccessAt":null,"firstStreamFrameAt":null,"destroyedAt":null,"observationComplete":true,"lastEventSequence":1,"#,
            r#""eventOrder":{"destroyed":null,"firstStreamFrame":null,"paired":null,"ready":null,"rentalStarted":1,"setupSuccess":null}},"#,
            r#""context":{"platform":"linux","appVersion":"0.1.0","collectorVersion":"fixture"},"hardwareSnapshot":{"gpuName":"GPU","rentedGpuCount":1,"country":"CA","region":"QC"},"jitterBuckets":[],"review":null,"rejected":false,"externalDisappearance":false}"#,
        );
        let j: Journal = serde_json::from_str(bytes).unwrap();
        assert!(j.valid());
        assert_eq!(serde_json::to_string(&j).unwrap(), bytes);
        assert_eq!(
            j.api_version().path(&format!("/sessions/{}", j.session_id)),
            "/v1/sessions/00000000-0000-4000-8000-000000000001"
        );
        let legacy: Value = serde_json::from_str(bytes).unwrap();
        let expected = json!({"schemaVersion": 1, "revision": 2, "consentEpoch": 1,
            "provider": "vast", "providerMachineId": "9007199254740993", "providerInstanceId": "9007199254740995",
            "providerOfferId": "3", "lifecycle": legacy["lifecycle"], "context": legacy["context"],
            "hardwareSnapshot": legacy["hardwareSnapshot"], "jitterBuckets": []});
        assert_eq!(
            serde_json::to_vec(&j.snapshot().unwrap()).unwrap(),
            serde_json::to_vec(&expected).unwrap()
        );
        assert!(j.acknowledges_snapshot(&json!({"revision": 2})));

        for invalid in [
            Value::Null,
            json!({"acceptedAt": "2026-12-02T00:00:00Z"}),
            json!({"executionBackend": "unknown", "acceptedAt": "2026-12-02T00:00:00Z"}),
        ] {
            let mut invalid_record = legacy.clone();
            invalid_record["runtimeV2"] = invalid;
            assert!(serde_json::from_value::<Journal>(invalid_record).is_err());
        }
    }

    #[test]
    fn new_v2_sessions_pin_backend_and_acknowledge_even_early_failure() {
        let now = Utc::now();
        let accepted = (now - chrono::Duration::seconds(1)).to_rfc3339();
        let future = (now + chrono::Duration::seconds(1)).to_rfc3339();
        let root = std::env::temp_dir().join(format!("noland-feedback-mixed-{}", Uuid::new_v4()));
        let path = root.join("outbox.json");
        let mut outbox = Outbox {
            installation_id: Some(Uuid::new_v4().to_string()),
            ..Default::default()
        };
        for (backend, instance) in [
            (ExecutionBackend::Kvm, 9_007_199_254_740_994),
            (ExecutionBackend::Docker, 9_007_199_254_740_995),
        ] {
            assert!(Journal::pending_v2(&offer(), 2, "fixture", backend, &future, now).is_none());
            let mut j =
                Journal::pending_v2(&offer(), 2, "fixture", backend, &accepted, now).unwrap();
            assert!(j.snapshot().is_none());
            assert!(j.confirm(instance, false));
            j.lifecycle.milestone("destroyed", &Utc::now().to_rfc3339());
            j.revision += 1;
            assert!(j.lifecycle.paired_at.is_none());
            assert!(!j.review_eligible());
            assert!(j.matches_authority(2, Some(&accepted)));
            assert!(!j.matches_authority(2, Some(&future)));
            assert!(j.valid());
            outbox.sessions.insert(j.session_id.clone(), j);
        }
        let mut old = Journal::pending(&offer(), 1, "fixture", now);
        assert!(old.confirm(13, true));
        outbox.sessions.insert(old.session_id.clone(), old);
        outbox.save(&path).unwrap();
        let restored = Outbox::load(&path).unwrap();
        for (id, j) in restored.sessions {
            let original = outbox.sessions.get(&id).unwrap();
            let snapshot = j.snapshot().unwrap();
            assert_eq!(original.snapshot(), Some(snapshot.clone()));
            let path = j.api_version().path(&format!("/sessions/{id}"));
            if let Some(backend) = j.runtime_backend() {
                assert_eq!(path, format!("/v2/sessions/{id}"));
                assert_eq!(snapshot["schemaVersion"], 2);
                assert_eq!(snapshot["executionBackend"], json!(backend));
                assert_eq!(
                    snapshot["providerInstanceId"].as_str(),
                    j.provider_instance_id.as_deref()
                );
                assert!(!snapshot.to_string().contains("runtimeV2"));
                assert!(!j.acknowledges_snapshot(&json!({"revision": j.revision})));
                assert!(!j.acknowledges_snapshot(
                    &json!({"schemaVersion": 2, "executionBackend": backend,
                    "sessionId": "wrong", "revision": j.revision, "setupOutcome": "failure"})
                ));
                assert!(j.acknowledges_snapshot(
                    &json!({"schemaVersion": 2, "executionBackend": backend,
                    "sessionId": id, "revision": j.revision, "setupOutcome": "failure"})
                ));
            } else {
                assert_eq!(path, format!("/v1/sessions/{id}"));
                assert_eq!(snapshot["schemaVersion"], 1);
                assert!(snapshot.get("executionBackend").is_none());
            }
        }
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn scoped_probe_queue_is_durable_bounded_and_requires_current_parent_ack() {
        use crate::services::feedback::capability::CapabilityReportingConsent;
        use chrono::SecondsFormat;
        use noland_network_contracts::runtime_qualification::{
            manifest, sha256_id, CapabilityCheck, CheckStatus, QualificationReceipt,
            RequiredProfile, VideoCodec,
        };
        let now_ms = capability::now_ms().unwrap();
        let started = DateTime::<Utc>::from_timestamp_millis((now_ms - 10_000) as i64).unwrap();
        let observed = now_ms - 1_000;
        let backend = ExecutionBackend::Kvm;
        let accepted = (started - chrono::Duration::seconds(1)).to_rfc3339();
        let mut j =
            Journal::pending_v2(&offer(), 2, "fixture", backend, &accepted, started).unwrap();
        assert!(j.confirm(9_007_199_254_740_995, true));
        let instance = j.provider_instance_id.clone().unwrap();
        let mut consent = CapabilityReportingConsent {
            installation_id: Uuid::new_v4().to_string(),
            session_id: j.session_id.clone(),
            provider_instance_id: instance.clone(),
            provider_credential_fingerprint: j.provider_credential_fingerprint.clone(),
            consent_epoch: 2,
            not_before_ms: observed - 1,
        };
        let profile = RequiredProfile {
            width: 1920,
            height: 1080,
            refresh_hz: 60,
            codec: VideoCodec::Hevc,
            hdr: false,
            microphone: false,
            settings_hash: sha256_id(b"settings"),
            template_config_hash: sha256_id(b"template"),
        };
        let environment = sha256_id(b"actual allocation");
        let actual = CurrentAllocation {
            provider_instance_id: &instance,
            backend,
            profile: &profile,
            image_digest: None,
            environment_fingerprint: &environment,
        };
        let receipt = || QualificationReceipt {
            probe_run_id: Uuid::new_v4(),
            provider_instance_id: instance.clone(),
            execution_backend: backend,
            required_profile_id: manifest().id.clone(),
            required_profile_hash: profile.hash(backend).unwrap(),
            image_digest: None,
            probe_version: manifest().probe_version.clone(),
            environment_fingerprint: environment.clone(),
            observed_at_ms: observed,
            expires_at_ms: now_ms + 60_000,
            checks: profile
                .required_checks()
                .into_iter()
                .map(|id| CapabilityCheck {
                    id: id.into(),
                    status: CheckStatus::Pass,
                    duration_ms: 5,
                })
                .collect(),
        };

        let mut invalid = receipt();
        invalid.environment_fingerprint = sha256_id(b"unverified environment");
        assert!(CapabilityRecord::from_probe(&consent, &actual, invalid, now_ms).is_none());
        consent.not_before_ms = observed + 1;
        assert!(CapabilityRecord::from_probe(&consent, &actual, receipt(), now_ms).is_none());
        consent.not_before_ms = observed - 1;
        let record = CapabilityRecord::from_probe(&consent, &actual, receipt(), now_ms).unwrap();
        let mut legacy = Journal::pending(&offer(), 2, "fixture", started);
        assert!(legacy.confirm(9_007_199_254_740_995, true));
        assert!(!legacy.stage_capability(record.clone(), now_ms));
        let snapshot = j.snapshot();
        assert!(j.stage_capability(record.clone(), now_ms));
        assert_eq!(j.snapshot(), snapshot);
        assert!(!j.stage_capability(record.clone(), now_ms));
        assert!(j.ready_capability(record.id(), now_ms).is_none());
        for _ in 1..MAX_RUNS_PER_SESSION {
            assert!(j.stage_capability(
                CapabilityRecord::from_probe(&consent, &actual, receipt(), now_ms).unwrap(),
                now_ms
            ));
        }
        assert!(!j.stage_capability(
            CapabilityRecord::from_probe(&consent, &actual, receipt(), now_ms).unwrap(),
            now_ms
        ));

        let root = std::env::temp_dir().join(format!("noland-feedback-probes-{}", Uuid::new_v4()));
        let path = root.join("outbox.json");
        let outbox = Outbox {
            installation_id: Some(consent.installation_id.clone()),
            sessions: BTreeMap::from([(j.session_id.clone(), j.clone())]),
            ..Default::default()
        };
        outbox.save(&path).unwrap();
        let mut restored = Outbox::load(&path)
            .unwrap()
            .sessions
            .remove(&j.session_id)
            .unwrap();
        assert!(restored.ready_capability(record.id(), now_ms).is_none());
        restored.acknowledged_revision = restored.revision;
        let (saved, verdict) = restored.ready_capability(record.id(), now_ms).unwrap();
        assert_eq!(saved, &record);
        let body = serde_json::to_value(&saved.report).unwrap();
        assert_eq!(body.as_object().unwrap().len(), 4);
        assert_eq!(body["consentEpoch"], 2);
        assert_eq!(body["reportedRevision"], 1);
        assert!(body["receipt"]["imageDigest"].is_null());
        assert!(!body.to_string().contains("providerCredentialFingerprint"));
        let mut ack = json!({"schemaVersion": 2, "sessionId": restored.session_id, "probeRunId": saved.id(),
            "reportedRevision": 1, "verdict": verdict, "expiresAtMs": saved.report.receipt.expires_at_ms});
        assert!(saved.acknowledges(&restored.session_id, verdict, &ack));
        ack["probeRunId"] = json!(Uuid::new_v4());
        assert!(!saved.acknowledges(&restored.session_id, verdict, &ack));
        assert!(restored
            .ready_capability(record.id(), record.report.receipt.expires_at_ms)
            .is_none());

        let mut expired = restored.clone();
        assert!(expired.expire_capabilities(record.report.receipt.expires_at_ms));
        assert!(expired.ready_capability(record.id(), now_ms).is_none());
        let mut earlier_destroy = restored.clone();
        let destroyed = DateTime::<Utc>::from_timestamp_millis((observed - 1) as i64)
            .unwrap()
            .to_rfc3339_opts(SecondsFormat::Millis, true);
        earlier_destroy.lifecycle.milestone("destroyed", &destroyed);
        assert!(earlier_destroy
            .ready_capability(record.id(), now_ms)
            .is_none());
        let mut new_owner = restored.clone();
        new_owner.rotate_provider_key(&provider_key_fingerprint("new-key"));
        new_owner.rotate_provider_key(&record.provider_credential_fingerprint);
        assert!(new_owner.ready_capability(record.id(), now_ms).is_none());
        restored.rotate_epoch(3);
        restored.acknowledged_revision = restored.revision;
        assert!(restored.next_capability(now_ms).is_none());
        assert!(!restored.stage_capability(record, now_ms));
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn atomic_roundtrip_and_corrupt_spool_fail_closed() {
        let root = std::env::temp_dir().join(format!("noland-feedback-{}", Uuid::new_v4()));
        let path = root.join("outbox.json");
        let outbox = Outbox::default();
        outbox.save(&path).unwrap();
        assert_eq!(Outbox::load(&path).unwrap().schema_version, 1);
        std::fs::write(&path, b"{broken").unwrap();
        assert!(Outbox::load(&path).is_err());
        std::fs::remove_dir_all(root).unwrap();
    }
}
