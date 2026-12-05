use noland_network_contracts::runtime_qualification::{
    is_sha256, manifest, valid_image, ExecutionBackend,
};
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::Value;
use uuid::Uuid;

pub const LEGACY_POLICY_VERSION: &str = "1";
pub const CURRENT_POLICY_VERSION: &str = "2";

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct FeedbackProgramState {
    pub schema_version: u32,
    pub enabled: bool,
    pub enrollment_status: String,
    pub installation_id: Option<String>,
    pub user_id: Option<String>,
    pub credential_ref: Option<String>,
    pub deletion_code_ref: Option<String>,
    pub consent_epoch: u64,
    pub privacy_version: Option<String>,
    pub terms_version: Option<String>,
    pub consented_at: Option<String>,
    // Written only after the acknowledgement of an explicit v2 acceptance.
    #[serde(default, skip_serializing_if = "is_false")]
    pub v2_participation_accepted: bool,
    pub optional_context_enabled: bool,
    pub pending_control_action: Option<FeedbackControl>,
    #[serde(default)]
    pub enrollment_request_id: Option<String>,
    #[serde(default)]
    pub enrollment_proof_ref: Option<String>,
    #[serde(default)]
    pub enrollment_started_at: Option<String>,
    #[serde(default)]
    pub receipt_id: Option<String>,
    #[serde(default)]
    pub receipt_status: Option<String>,
    #[serde(default)]
    pub receipt_token_ref: Option<String>,
    #[serde(default)]
    pub collection_paused: bool,
}

impl Default for FeedbackProgramState {
    fn default() -> Self {
        Self {
            schema_version: 1,
            enabled: false,
            enrollment_status: "not_enrolled".into(),
            installation_id: None,
            user_id: None,
            credential_ref: None,
            deletion_code_ref: None,
            consent_epoch: 0,
            privacy_version: None,
            terms_version: None,
            consented_at: None,
            v2_participation_accepted: false,
            optional_context_enabled: false,
            pending_control_action: None,
            enrollment_request_id: None,
            enrollment_proof_ref: None,
            enrollment_started_at: None,
            receipt_id: None,
            receipt_status: None,
            receipt_token_ref: None,
            collection_paused: false,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct FeedbackControl {
    pub kind: String,
    pub request_id: String,
    pub expected_epoch: u64,
    pub enabled: bool,
    pub optional_context_enabled: bool,
    /// A local withdrawal cannot rewrite an in-flight idempotent scope-change payload.
    #[serde(default)]
    pub withdraw_after_acknowledgement: bool,
}

impl FeedbackControl {
    pub fn is_v2_acceptance(&self) -> bool {
        self.kind == "accept_v2"
    }
}

impl FeedbackProgramState {
    pub fn current_policy(&self) -> bool {
        self.privacy_version.as_deref() == Some(CURRENT_POLICY_VERSION)
            && self.terms_version.as_deref() == Some(CURRENT_POLICY_VERSION)
    }

    pub fn enrolled(&self) -> bool {
        self.schema_version == 1
            && self.enrollment_status == "enrolled"
            && self.consent_epoch > 0
            && self.consent_epoch <= 9_007_199_254_740_991
            && valid_uuid(self.installation_id.as_deref())
            && valid_uuid(self.user_id.as_deref())
            && self.credential_ref.as_deref().is_some_and(valid_reference)
            && self
                .deletion_code_ref
                .as_deref()
                .is_some_and(valid_reference)
            && (self.current_policy()
                || (self.privacy_version.as_deref() == Some(LEGACY_POLICY_VERSION)
                    && self.terms_version.as_deref() == Some(LEGACY_POLICY_VERSION)))
            && self
                .consented_at
                .as_ref()
                .is_some_and(|s| chrono::DateTime::parse_from_rfc3339(s).is_ok())
    }

    pub fn accepted_collection_policy(&self) -> bool {
        self.enrolled() && (!self.current_policy() || self.v2_participation_accepted)
    }

    pub fn rental_enrollment(&self) -> bool {
        self.enabled
            && self.enrolled()
            && self.current_policy()
            && self.v2_participation_accepted
            && self.credential_ref != self.deletion_code_ref
            && self.enrollment_request_id.is_none()
            && self.enrollment_proof_ref.is_none()
            && self.enrollment_started_at.is_none()
            && self.receipt_id.is_none()
            && self.receipt_status.is_none()
            && self.receipt_token_ref.is_none()
            && self.pending_control_action.as_ref().is_none_or(|control| {
                // An optional-context-only change need not wait for the network.
                control.kind == "consent"
                    && control.enabled
                    && !control.withdraw_after_acknowledgement
                    && control.expected_epoch == self.consent_epoch
            })
    }

    pub fn validated(self) -> Self {
        let refs = [
            &self.credential_ref,
            &self.deletion_code_ref,
            &self.enrollment_proof_ref,
            &self.receipt_token_ref,
        ];
        if self.schema_version != 1
            || !matches!(
                self.enrollment_status.as_str(),
                "not_enrolled" | "pending" | "enrolled" | "deleted"
            )
            || self
                .receipt_id
                .as_deref()
                .is_some_and(|id| Uuid::parse_str(id).is_err())
            || self
                .enrollment_request_id
                .as_deref()
                .is_some_and(|id| Uuid::parse_str(id).is_err())
            || self
                .installation_id
                .as_deref()
                .is_some_and(|id| Uuid::parse_str(id).is_err())
            || self
                .user_id
                .as_deref()
                .is_some_and(|id| Uuid::parse_str(id).is_err())
            || (self
                .receipt_status
                .as_deref()
                .is_some_and(|status| !matches!(status, "pending" | "completed")))
            || refs
                .iter()
                .any(|r| r.as_deref().is_some_and(|r| !valid_reference(r)))
            || (self.enabled && !self.enrolled())
            || self.pending_control_action.as_ref().is_some_and(|c| {
                !matches!(c.kind.as_str(), "consent" | "accept_v2" | "delete")
                    || Uuid::parse_str(&c.request_id).is_err()
                    || (c.kind != "delete"
                        && (c.expected_epoch == 0 || c.expected_epoch != self.consent_epoch))
                    || (c.is_v2_acceptance() && (!c.enabled || !self.enrolled()))
                    || (c.kind == "delete" && (c.enabled || c.optional_context_enabled))
            })
        {
            return Self::default();
        }
        self
    }
}

fn is_false(value: &bool) -> bool {
    !*value
}

pub fn valid_reference(value: &str) -> bool {
    value
        .strip_prefix("secure-store://feedback/")
        .is_some_and(|suffix| Uuid::parse_str(suffix).is_ok())
}

fn valid_uuid(value: Option<&str>) -> bool {
    value.is_some_and(|s| Uuid::parse_str(s).is_ok())
}

pub fn deserialize_program<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<FeedbackProgramState, D::Error> {
    let raw = Value::deserialize(deserializer)?;
    Ok(serde_json::from_value::<FeedbackProgramState>(raw)
        .map(FeedbackProgramState::validated)
        .unwrap_or_default())
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct EnrollmentRequest {
    pub privacy_version: String,
    pub terms_version: String,
    pub participation_accepted: bool,
    pub optional_context_enabled: bool,
    #[serde(default)]
    pub optional_profile: Value,
}

/// Exact scope for an advisory lookup. A missing environment stays null, not an inferred digest.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RuntimeCompatibilityScope {
    pub execution_backend: ExecutionBackend,
    pub required_profile_id: String,
    pub required_profile_hash: String,
    pub image_digest: Option<String>,
    pub probe_version: String,
    pub environment_fingerprint: Option<String>,
}

impl RuntimeCompatibilityScope {
    pub fn valid(&self) -> bool {
        self.required_profile_id == manifest().id
            && self.probe_version == manifest().probe_version
            && is_sha256(&self.required_profile_hash)
            && valid_image(self.execution_backend, self.image_digest.as_deref())
            && self
                .environment_fingerprint
                .as_deref()
                .is_none_or(is_sha256)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn rental_requires_current_explicit_enabled_acceptance_but_not_collection_health() {
        let mut state = FeedbackProgramState {
            enrollment_status: "enrolled".into(),
            enabled: true,
            installation_id: Some(Uuid::new_v4().to_string()),
            user_id: Some(Uuid::new_v4().to_string()),
            credential_ref: Some(format!("secure-store://feedback/{}", Uuid::new_v4())),
            deletion_code_ref: Some(format!("secure-store://feedback/{}", Uuid::new_v4())),
            consent_epoch: 1,
            consented_at: Some("2026-12-02T12:00:00Z".into()),
            privacy_version: Some("1".into()),
            terms_version: Some("1".into()),
            ..Default::default()
        };
        assert!(state.accepted_collection_policy());
        assert!(!state.rental_enrollment());
        state.privacy_version = Some("2".into());
        state.terms_version = Some("2".into());
        assert!(!state.rental_enrollment());
        state.v2_participation_accepted = true;
        state.collection_paused = true;
        assert!(state.rental_enrollment());
        assert!(serde_json::from_value::<FeedbackProgramState>(
            serde_json::to_value(&state).unwrap()
        )
        .unwrap()
        .validated()
        .rental_enrollment());
        state.enabled = false;
        assert!(!state.rental_enrollment());
        state.enabled = true;
        let mut scope = FeedbackControl {
            kind: "consent".into(),
            request_id: Uuid::new_v4().to_string(),
            expected_epoch: 1,
            enabled: true,
            optional_context_enabled: false,
            withdraw_after_acknowledgement: false,
        };
        state.pending_control_action = Some(scope.clone());
        assert!(state.rental_enrollment());
        scope.withdraw_after_acknowledgement = true;
        state.pending_control_action = Some(scope.clone());
        assert!(!state.rental_enrollment());
        for kind in ["consent", "delete", "accept_v2"] {
            scope.kind = kind.into();
            scope.withdraw_after_acknowledgement = false;
            scope.enabled = kind == "accept_v2";
            state.pending_control_action = Some(scope.clone());
            assert!(!state.rental_enrollment(), "pending {kind}");
        }
        state.pending_control_action = None;
        state.terms_version = Some("1".into());
        assert!(!state.rental_enrollment());
    }

    #[test]
    fn malformed_or_future_consent_cannot_enable_feedback() {
        for value in [
            serde_json::json!({"schemaVersion": 2, "enabled": true}),
            serde_json::json!({"enabled": true}),
            Value::Null,
        ] {
            let state = serde_json::from_value::<FeedbackProgramState>(value)
                .map(FeedbackProgramState::validated)
                .unwrap_or_default();
            assert!(!state.enabled);
            assert!(state.installation_id.is_none());
        }
    }
}
