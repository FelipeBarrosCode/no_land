//! Full-pipeline admission is bound to the current allocation, not marketplace or historical evidence.
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{collections::BTreeSet, sync::OnceLock};
use uuid::Uuid;

pub const MAX_RECEIPT_AGE_MS: u64 = 86_400_000;
pub const MAX_CHECK_DURATION_MS: u32 = 600_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ExecutionBackend {
    Kvm,
    Docker,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VideoCodec {
    H264,
    Hevc,
    Av1,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Manifest {
    pub id: String,
    pub probe_version: String,
    pub required: Vec<String>,
    pub hdr: String,
    pub microphone: String,
}

pub fn manifest() -> &'static Manifest {
    static MANIFEST: OnceLock<Manifest> = OnceLock::new();
    MANIFEST.get_or_init(|| {
        serde_json::from_str(include_str!("runtime_qualification_v1.json"))
            .expect("embedded runtime qualification manifest must be valid")
    })
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RequiredProfile {
    pub width: u32,
    pub height: u32,
    pub refresh_hz: u32,
    pub codec: VideoCodec,
    pub hdr: bool,
    pub microphone: bool,
    /// Digest of the other effective settings and versioned component choices. Never upload the settings document.
    pub settings_hash: String,
    pub template_config_hash: String,
}

impl RequiredProfile {
    pub fn required_checks(&self) -> BTreeSet<&'static str> {
        let manifest = manifest();
        let mut ids: BTreeSet<_> = manifest.required.iter().map(String::as_str).collect();
        if self.hdr {
            ids.insert(&manifest.hdr);
        }
        if self.microphone {
            ids.insert(&manifest.microphone);
        }
        ids
    }

    pub fn hash(&self, backend: ExecutionBackend) -> Option<String> {
        if !(1..=16_384).contains(&self.width)
            || !(1..=16_384).contains(&self.height)
            || !(1..=1_000).contains(&self.refresh_hz)
            || !is_sha256(&self.settings_hash)
            || !is_sha256(&self.template_config_hash)
        {
            return None;
        }
        let manifest = manifest();
        // The array order and sorted check IDs are part of the cross-language wire contract.
        let bytes = serde_json::to_vec(&(
            &manifest.id,
            &manifest.probe_version,
            backend,
            (
                self.width,
                self.height,
                self.refresh_hz,
                self.codec,
                self.hdr,
                self.microphone,
                &self.settings_hash,
                &self.template_config_hash,
            ),
            self.required_checks(),
        ))
        .ok()?;
        Some(sha256_id(&bytes))
    }
}

pub fn sha256_id(bytes: &[u8]) -> String {
    format!("sha256:{}", hex::encode(Sha256::digest(bytes)))
}

pub fn is_sha256(value: &str) -> bool {
    value.strip_prefix("sha256:").is_some_and(|hex| {
        hex.len() == 64
            && hex
                .bytes()
                .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
    })
}

pub fn valid_image(backend: ExecutionBackend, digest: Option<&str>) -> bool {
    match backend {
        ExecutionBackend::Docker => digest.is_some_and(is_sha256),
        ExecutionBackend::Kvm => digest.is_none(),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CheckStatus {
    Pass,
    Unsupported,
    PermissionDenied,
    TransientError,
    NotTested,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct CapabilityCheck {
    pub id: String,
    pub status: CheckStatus,
    pub duration_ms: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Verdict {
    Compatible,
    Incompatible,
    Inconclusive,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct QualificationReceipt {
    pub probe_run_id: Uuid,
    pub provider_instance_id: String,
    pub execution_backend: ExecutionBackend,
    pub required_profile_id: String,
    pub required_profile_hash: String,
    pub image_digest: Option<String>,
    pub probe_version: String,
    pub environment_fingerprint: String,
    pub observed_at_ms: u64,
    pub expires_at_ms: u64,
    pub checks: Vec<CapabilityCheck>,
}

/// The caller obtains current identity from the actual allocation and effective settings, never the receipt itself.
pub struct CurrentAllocation<'a> {
    pub provider_instance_id: &'a str,
    pub backend: ExecutionBackend,
    pub profile: &'a RequiredProfile,
    pub image_digest: Option<&'a str>,
    pub environment_fingerprint: &'a str,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InvalidReceipt {
    Scope,
    Freshness,
    Checks,
}

impl QualificationReceipt {
    pub fn validate(
        &self,
        expected: &CurrentAllocation<'_>,
        now_ms: u64,
    ) -> Result<Verdict, InvalidReceipt> {
        let instance_is_canonical = self
            .provider_instance_id
            .parse::<i64>()
            .is_ok_and(|id| id > 0 && id.to_string() == self.provider_instance_id);
        if self.probe_run_id.get_version_num() != 4
            || self.probe_run_id.get_variant() != uuid::Variant::RFC4122
            || !instance_is_canonical
            || self.provider_instance_id != expected.provider_instance_id
            || self.execution_backend != expected.backend
            || self.required_profile_id != manifest().id
            || self.probe_version != manifest().probe_version
            || expected.profile.hash(expected.backend).as_deref()
                != Some(&self.required_profile_hash)
            || !valid_image(expected.backend, self.image_digest.as_deref())
            || self.image_digest.as_deref() != expected.image_digest
            || !is_sha256(&self.environment_fingerprint)
            || self.environment_fingerprint != expected.environment_fingerprint
        {
            return Err(InvalidReceipt::Scope);
        }
        if self.observed_at_ms == 0
            || self.observed_at_ms > now_ms
            || self.expires_at_ms <= now_ms
            || self.expires_at_ms.saturating_sub(self.observed_at_ms) > MAX_RECEIPT_AGE_MS
        {
            return Err(InvalidReceipt::Freshness);
        }
        let mut missing = expected.profile.required_checks();
        let mut verdict = Verdict::Compatible;
        for result in &self.checks {
            if result.duration_ms > MAX_CHECK_DURATION_MS || !missing.remove(result.id.as_str()) {
                return Err(InvalidReceipt::Checks);
            }
            match result.status {
                CheckStatus::Unsupported | CheckStatus::PermissionDenied => {
                    verdict = Verdict::Incompatible
                }
                CheckStatus::TransientError | CheckStatus::NotTested
                    if verdict == Verdict::Compatible =>
                {
                    verdict = Verdict::Inconclusive;
                }
                _ => {}
            }
        }
        if !missing.is_empty() {
            return Err(InvalidReceipt::Checks);
        }
        Ok(verdict)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture() -> (RequiredProfile, QualificationReceipt) {
        let profile = RequiredProfile {
            width: 1920,
            height: 1080,
            refresh_hz: 60,
            codec: VideoCodec::Hevc,
            hdr: true,
            microphone: false,
            settings_hash: sha256_id(b"fixture-effective-settings"),
            template_config_hash: sha256_id(b"fixture-template"),
        };
        let receipt = QualificationReceipt {
            probe_run_id: Uuid::new_v4(),
            provider_instance_id: "9007199254740993".into(),
            execution_backend: ExecutionBackend::Docker,
            required_profile_id: manifest().id.clone(),
            required_profile_hash: profile.hash(ExecutionBackend::Docker).unwrap(),
            image_digest: Some(sha256_id(b"fixture-image")),
            probe_version: manifest().probe_version.clone(),
            environment_fingerprint: sha256_id(b"fixture-environment"),
            observed_at_ms: 10_000,
            expires_at_ms: 20_000,
            checks: profile
                .required_checks()
                .into_iter()
                .map(|id| CapabilityCheck {
                    id: id.to_owned(),
                    status: CheckStatus::Pass,
                    duration_ms: 1,
                })
                .collect(),
        };
        (profile, receipt)
    }

    fn allocation<'a>(
        profile: &'a RequiredProfile,
        receipt: &'a QualificationReceipt,
    ) -> CurrentAllocation<'a> {
        CurrentAllocation {
            provider_instance_id: "9007199254740993",
            backend: ExecutionBackend::Docker,
            profile,
            image_digest: receipt.image_digest.as_deref(),
            environment_fingerprint: &receipt.environment_fingerprint,
        }
    }

    #[test]
    fn admission_requires_exact_fresh_scope_and_all_checks() {
        let (profile, receipt) = fixture();
        let mut allocation = allocation(&profile, &receipt);
        assert_eq!(
            receipt.validate(&allocation, 12_000),
            Ok(Verdict::Compatible)
        );
        assert_eq!(
            receipt.validate(&allocation, 20_000),
            Err(InvalidReceipt::Freshness)
        );
        assert_eq!(
            receipt.validate(&allocation, 9_999),
            Err(InvalidReceipt::Freshness)
        );
        let mut invalid = receipt.clone();
        invalid.checks.pop();
        assert_eq!(
            invalid.validate(&allocation, 12_000),
            Err(InvalidReceipt::Checks)
        );
        invalid.checks.push(invalid.checks[0].clone());
        assert_eq!(
            invalid.validate(&allocation, 12_000),
            Err(InvalidReceipt::Checks)
        );
        let mut invalid = receipt.clone();
        invalid.checks[0].id = "unrecognized".into();
        assert_eq!(
            invalid.validate(&allocation, 12_000),
            Err(InvalidReceipt::Checks)
        );
        invalid = receipt.clone();
        invalid.checks[0].status = CheckStatus::NotTested;
        assert_eq!(
            invalid.validate(&allocation, 12_000),
            Ok(Verdict::Inconclusive)
        );
        invalid.checks[1].status = CheckStatus::PermissionDenied;
        assert_eq!(
            invalid.validate(&allocation, 12_000),
            Ok(Verdict::Incompatible)
        );
        allocation.provider_instance_id = "17";
        assert_eq!(
            receipt.validate(&allocation, 12_000),
            Err(InvalidReceipt::Scope)
        );
        allocation.provider_instance_id = &receipt.provider_instance_id;
        allocation.backend = ExecutionBackend::Kvm;
        assert_eq!(
            receipt.validate(&allocation, 12_000),
            Err(InvalidReceipt::Scope)
        );
    }

    #[test]
    fn scope_changes_invalidate_old_passes() {
        let (mut profile, receipt) = fixture();
        profile.microphone = true;
        assert!(profile.required_checks().contains("microphone_forwarding"));
        assert_eq!(
            receipt.validate(&allocation(&profile, &receipt), 12_000),
            Err(InvalidReceipt::Scope)
        );
        let (profile, receipt) = fixture();
        let mut moved_allocation = allocation(&profile, &receipt);
        let moved = sha256_id(b"new driver or namespace");
        moved_allocation.environment_fingerprint = &moved;
        assert_eq!(
            receipt.validate(&moved_allocation, 12_000),
            Err(InvalidReceipt::Scope)
        );
        let mut reimaged = allocation(&profile, &receipt);
        let new_image = sha256_id(b"new pinned image");
        reimaged.image_digest = Some(&new_image);
        assert_eq!(
            receipt.validate(&reimaged, 12_000),
            Err(InvalidReceipt::Scope)
        );
    }

    #[test]
    fn matches_feedback_service_hash_fixture() {
        let data: serde_json::Value =
            serde_json::from_str(include_str!("runtime_qualification_fixture.json")).unwrap();
        assert_eq!(data["manifestId"], manifest().id);
        assert_eq!(data["probeVersion"], manifest().probe_version);
        let profile: RequiredProfile = serde_json::from_value(data["profile"].clone()).unwrap();
        assert_eq!(
            serde_json::to_value(profile.required_checks()).unwrap(),
            data["requiredCheckIds"]
        );
        assert_eq!(
            profile.hash(ExecutionBackend::Docker).unwrap(),
            data["profileHashes"]["docker"]
        );
        assert_eq!(
            profile.hash(ExecutionBackend::Kvm).unwrap(),
            data["profileHashes"]["kvm"]
        );
    }
}
