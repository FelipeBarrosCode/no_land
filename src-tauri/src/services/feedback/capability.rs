//! Native-only registry intake for a future real probe producer. Not a probe runner.
use chrono::Utc;
use noland_network_contracts::runtime_qualification::{
    CurrentAllocation, QualificationReceipt, RequiredProfile, Verdict,
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use uuid::Uuid;

pub(super) const MAX_RUNS_PER_SESSION: usize = 8; // Below the registry's 64-run limit.
pub(super) const MAX_OUTBOX_RUNS: usize = 64;
const MAX_REPORT_BYTES: usize = 8 * 1024;
const MAX_SAFE_INTEGER: u64 = 9_007_199_254_740_991;

/// Obtained before the actual probe. The caller must still know the actual allocation
/// and effective settings; a permit is not runtime admission or evidence of a probe.
#[allow(dead_code)] // No probe producer is wired to feedback yet.
pub struct CapabilityReportingConsent {
    pub(super) installation_id: String,
    pub(super) session_id: String,
    pub(super) provider_instance_id: String,
    pub(super) provider_credential_fingerprint: String,
    pub(super) consent_epoch: u64,
    pub(super) not_before_ms: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(super) struct CapabilityReport {
    reported_revision: u64,
    pub consent_epoch: u64,
    pub profile: RequiredProfile,
    pub receipt: QualificationReceipt,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(super) struct CapabilityRecord {
    pub report: CapabilityReport,
    // Local authority only, not part of CapabilityReport's HTTP body.
    pub provider_credential_fingerprint: String,
    pub terminal: bool,
}

impl CapabilityRecord {
    pub fn from_probe(
        consent: &CapabilityReportingConsent,
        expected: &CurrentAllocation<'_>,
        mut receipt: QualificationReceipt,
        now_ms: u64,
    ) -> Option<Self> {
        if expected.provider_instance_id != consent.provider_instance_id
            || receipt.observed_at_ms < consent.not_before_ms
            || receipt.validate(expected, now_ms).is_err()
        {
            return None;
        }
        receipt.checks.sort_by(|a, b| a.id.cmp(&b.id));
        let record = Self {
            report: CapabilityReport {
                // A real new measurement gets a new UUID. This client does not emit corrections.
                reported_revision: 1,
                consent_epoch: consent.consent_epoch,
                profile: expected.profile.clone(),
                receipt,
            },
            provider_credential_fingerprint: consent.provider_credential_fingerprint.clone(),
            terminal: false,
        };
        record.valid_record(record.id()).then_some(record)
    }

    pub fn id(&self) -> Uuid {
        self.report.receipt.probe_run_id
    }

    pub fn valid_record(&self, id: Uuid) -> bool {
        id == self.id()
            && id.get_version_num() == 4
            && id.get_variant() == uuid::Variant::RFC4122
            && self.report.reported_revision == 1
            && (1..=MAX_SAFE_INTEGER).contains(&self.report.consent_epoch)
            && self.report.receipt.observed_at_ms > 0
            && self.report.receipt.expires_at_ms <= MAX_SAFE_INTEGER
            && self.provider_credential_fingerprint.len() == 64
            && self
                .provider_credential_fingerprint
                .bytes()
                .all(|b| b.is_ascii_hexdigit())
            && serde_json::to_vec(&self.report).is_ok_and(|body| body.len() <= MAX_REPORT_BYTES)
    }

    pub fn pending_at(&self, epoch: u64, fingerprint: &str, now_ms: u64) -> bool {
        !self.terminal
            && self.report.consent_epoch == epoch
            && self.provider_credential_fingerprint == fingerprint
            && self.report.receipt.expires_at_ms > now_ms
    }

    pub fn acknowledges(&self, session_id: &str, verdict: Verdict, reply: &Value) -> bool {
        reply["schemaVersion"].as_u64() == Some(2)
            && reply["sessionId"].as_str() == Some(session_id)
            && reply["probeRunId"].as_str() == Some(self.id().hyphenated().to_string().as_str())
            && reply["reportedRevision"].as_u64() == Some(self.report.reported_revision)
            && reply["verdict"] == json!(verdict)
            && reply["expiresAtMs"].as_u64().is_some_and(|expires| {
                expires > self.report.receipt.observed_at_ms
                    && expires <= self.report.receipt.expires_at_ms
            })
    }
}

pub(super) fn now_ms() -> Option<u64> {
    u64::try_from(Utc::now().timestamp_millis()).ok()
}
