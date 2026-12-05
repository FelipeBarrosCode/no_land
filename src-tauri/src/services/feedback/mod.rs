//! Native feedback enrollment and collection. Only the rental boundary can create provider instances.
mod capability;
mod http;
mod journal;

pub use capability::CapabilityReportingConsent;

use std::{
    collections::{BTreeMap, HashSet},
    future::Future,
    ops::AsyncFnOnce,
    path::PathBuf,
    sync::atomic::{AtomicBool, Ordering},
    time::{Duration, Instant},
};

use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
use chrono::Utc;
use noland_network_contracts::{
    feedback::{
        valid_provider_id, JitterAccumulator, JitterObservation, MeasurementEvidence, RouteMode,
    },
    runtime_qualification::{CurrentAllocation, ExecutionBackend, QualificationReceipt},
};
use reqwest::{Method, Url};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tauri::{AppHandle, Manager};
use tokio::sync::{watch, Mutex};
use uuid::Uuid;

use super::{app_context::AppContext, secure_store};
use crate::{
    errors::{AppError, AppResult},
    models::{
        app_state::{OfferCandidate, PersistedAppState, TransportKind},
        feedback::{
            EnrollmentRequest, FeedbackControl, FeedbackProgramState, RuntimeCompatibilityScope,
            CURRENT_POLICY_VERSION, LEGACY_POLICY_VERSION,
        },
    },
};
use capability::CapabilityRecord;
use http::{ApiVersion, Failure, FeedbackHttp};
use journal::{Journal, Outbox, ReviewDraft, MAX_SESSIONS};

const SECRET_SERVICE: &str = "noland-connect.feedback.desktop.v1";
const CHECKPOINT_INTERVAL: Duration = Duration::from_secs(30);
const UPLOAD_INTERVAL: Duration = Duration::from_secs(60);
const FRAME_FRESHNESS: Duration = Duration::from_secs(2);
const MAX_CONSENT_EPOCH: u64 = 9_007_199_254_740_991;
const MAX_CAPABILITY_UPLOADS_PER_PASS: usize = 16;

#[derive(Clone, Copy, Default)]
struct WithdrawalIntent {
    generation: u64,
    requested: bool,
}

#[derive(Clone, Copy, Serialize)]
#[serde(rename_all = "snake_case")]
enum RentalEnrollment {
    Required,
    Pending,
    Unavailable,
    Ready,
}

#[derive(Clone, Copy)]
enum ParticipantAccess<'a> {
    Legacy(Option<u64>),
    RuntimeRead,
    RuntimeWrite(&'a Journal),
    RuntimeCapability {
        session_id: &'a str,
        record: &'a CapabilityRecord,
    },
}

impl ParticipantAccess<'_> {
    fn version(self) -> ApiVersion {
        match self {
            Self::Legacy(_) => ApiVersion::V1,
            Self::RuntimeRead | Self::RuntimeWrite(_) | Self::RuntimeCapability { .. } => {
                ApiVersion::V2
            }
        }
    }

    fn runtime_write(self) -> bool {
        matches!(self, Self::RuntimeWrite(_) | Self::RuntimeCapability { .. })
    }
}

struct ActiveStream {
    instance: u64,
    generation: u64,
    frames: u64,
    last_frame: Instant,
    started: Instant,
}

struct Runtime {
    initialized: bool,
    authorized: bool,
    storage_ok: bool,
    outbox: Outbox,
    accumulators: BTreeMap<String, JitterAccumulator>,
    streaming: Option<ActiveStream>,
    frame_cursor: Option<(u64, u64, u64)>,
    status: Option<String>,
    next_attempt: Instant,
    attempts: u32,
    control_blocked: bool,
    last_notices: Instant,
    last_upload: Instant,
    last_checkpoint: Instant,
}
impl Default for Runtime {
    fn default() -> Self {
        let now = Instant::now();
        Self {
            initialized: false,
            authorized: false,
            storage_ok: true,
            outbox: Outbox::default(),
            accumulators: BTreeMap::new(),
            streaming: None,
            frame_cursor: None,
            status: None,
            next_attempt: now,
            attempts: 0,
            control_blocked: false,
            last_notices: now.checked_sub(UPLOAD_INTERVAL).unwrap_or(now),
            last_upload: now.checked_sub(UPLOAD_INTERVAL).unwrap_or(now),
            last_checkpoint: now,
        }
    }
}

pub struct FeedbackProgramService {
    path: PathBuf,
    http: FeedbackHttp,
    runtime: Mutex<Runtime>,
    initialization: Mutex<()>,
    operation: Mutex<()>,
    reconciliation: Mutex<()>,
    stopped: AtomicBool,
    capture_allowed: std::sync::Arc<AtomicBool>,
    cancellation: watch::Sender<u64>,
    withdrawal: watch::Sender<WithdrawalIntent>,
}

impl FeedbackProgramService {
    pub fn new(state_path: &std::path::Path) -> Self {
        Self {
            path: state_path.with_file_name("feedback").join("outbox-v1.json"),
            http: FeedbackHttp::new(),
            runtime: Mutex::new(Runtime::default()),
            initialization: Mutex::new(()),
            operation: Mutex::new(()),
            reconciliation: Mutex::new(()),
            stopped: AtomicBool::new(true),
            capture_allowed: std::sync::Arc::new(AtomicBool::new(false)),
            cancellation: watch::channel(0).0,
            withdrawal: watch::channel(WithdrawalIntent::default()).0,
        }
    }
    fn supported() -> bool {
        cfg!(any(
            target_os = "windows",
            target_os = "macos",
            target_os = "linux"
        ))
    }
    fn permits(&self, state: &FeedbackProgramState, rt: &Runtime) -> bool {
        !self.stopped.load(Ordering::SeqCst)
            && self.http.configured()
            && Self::supported()
            && state.enabled
            && state.accepted_collection_policy()
            && !state.collection_paused
            && !self.withdrawal.borrow().requested
            && rt.authorized
            && rt.storage_ok
    }
    pub fn try_reconciliation(&self) -> Option<tokio::sync::MutexGuard<'_, ()>> {
        self.reconciliation.try_lock().ok()
    }

    pub fn frame_permission(&self) -> std::sync::Arc<AtomicBool> {
        self.capture_allowed.clone()
    }

    pub fn publish_local_permission(&self, state: &FeedbackProgramState) {
        self.capture_allowed.store(
            self.locally_running()
                && state.enabled
                && state.accepted_collection_policy()
                && !state.collection_paused
                && !self.withdrawal.borrow().requested,
            Ordering::SeqCst,
        );
    }

    pub fn locally_running(&self) -> bool {
        !self.stopped.load(Ordering::SeqCst)
    }
    fn cancel_delivery(&self) {
        self.cancellation.send_modify(|n| *n = n.wrapping_add(1));
    }
    fn stop_now(&self) {
        self.stopped.store(true, Ordering::SeqCst);
        self.capture_allowed.store(false, Ordering::SeqCst);
        self.cancel_delivery();
    }

    fn request_withdrawal(&self) {
        self.withdrawal.send_modify(|intent| {
            intent.generation = intent.generation.wrapping_add(1);
            intent.requested = true;
        });
        self.stop_now();
    }

    fn clear_withdrawal_for_acceptance(&self, generation: u64) {
        self.withdrawal.send_if_modified(|intent| {
            if intent.generation != generation || !intent.requested {
                return false;
            }
            intent.requested = false;
            true
        });
    }

    /// Check at the new-rental side effect boundary, not on existing instance actions.
    pub async fn require_rental_enrollment(
        &self,
        context: &AppContext,
        execution_backend: ExecutionBackend,
    ) -> AppResult<()> {
        // Docker rentals are temporarily exempt; collection still requires consent.
        if execution_backend == ExecutionBackend::Docker {
            return Ok(());
        }
        match self.rental_enrollment(context).await {
            RentalEnrollment::Ready => Ok(()),
            RentalEnrollment::Required => Err(AppError::InvalidInput(
                "Accept the current Feedback Program terms before starting a new rental. Open Feedback Program to review them.".into(),
            )),
            RentalEnrollment::Pending => Err(AppError::InvalidInput(
                "A Feedback Program change is pending. Open Feedback Program before starting a new rental.".into(),
            )),
            RentalEnrollment::Unavailable => Err(AppError::InvalidInput(
                "Feedback Program enrollment could not be verified. Check local app storage and unlock the system credential store before starting a new rental.".into(),
            )),
        }
    }

    async fn rental_enrollment(&self, context: &AppContext) -> RentalEnrollment {
        self.check_rental_enrollment(context, rental_credentials_readable)
            .await
    }

    async fn check_rental_enrollment(
        &self,
        context: &AppContext,
        verify_credentials: impl AsyncFnOnce(&FeedbackProgramState) -> bool,
    ) -> RentalEnrollment {
        let mut state = {
            let memory = context.state.read().await;
            let state = &memory.feedback_program;
            if self.withdrawal.borrow().requested || !state.rental_enrollment() {
                return if state.pending_control_action.is_some()
                    || state.enrollment_status == "pending"
                    || state.receipt_status.as_deref() == Some("pending")
                {
                    RentalEnrollment::Pending
                } else {
                    RentalEnrollment::Required
                };
            }
            if !Self::supported() {
                return RentalEnrollment::Unavailable;
            }
            state.clone()
        };
        if !verify_credentials(&state).await {
            return RentalEnrollment::Unavailable;
        }
        // Do not hold the app state lock while a system credential prompt may be open.
        let memory = context.state.read().await;
        state.collection_paused = memory.feedback_program.collection_paused;
        if memory.feedback_program != state {
            return RentalEnrollment::Unavailable;
        }
        // StateStore::load_state migrates and writes. Verify the existing file read-only,
        // after the credential prompt and under the state lock to exclude in-process writes.
        let durable = tokio::fs::read(context.state_store.path()).await.ok();
        if self.withdrawal.borrow().requested
            || durable
                .as_deref()
                .and_then(|bytes| durable_feedback(bytes, context.config.state_schema_version))
                .as_ref()
                != Some(&state)
        {
            return RentalEnrollment::Unavailable;
        }
        RentalEnrollment::Ready
    }

    async fn initialize(&self, context: &AppContext) -> AppResult<()> {
        let _initialization = self.initialization.lock().await;
        if self.runtime.lock().await.initialized {
            return Ok(());
        }
        let state = context.load_state().await.feedback_program;
        // Status while off is local-only and does not even open the contribution spool/keyring.
        if !state.enabled || !self.http.configured() || !Self::supported() {
            return Ok(());
        }
        if !state.accepted_collection_policy() {
            self.stop_now();
            return Err(input("Feedback consent is incomplete or unsupported"));
        }
        let credential = secret_get(
            state
                .credential_ref
                .as_deref()
                .ok_or_else(|| input("Feedback credential reference is missing"))?,
        )
        .await?;
        let path = self.path.clone();
        let loaded = tokio::task::spawn_blocking(move || Outbox::load(&path))
            .await
            .map_err(|_| input("Feedback recovery task failed"))?;
        let mut rt = self.runtime.lock().await;
        let mut outbox = match loaded {
            Ok(outbox) => outbox,
            Err(error) => {
                rt.storage_ok = false;
                rt.initialized = true;
                self.stop_now();
                rt.status = Some(
                    "Feedback journal could not be recovered; collection is unavailable".into(),
                );
                return Err(error);
            }
        };
        if outbox.installation_id != state.installation_id {
            outbox = Outbox::default();
        }
        outbox.installation_id = state.installation_id.clone();
        for journal in outbox.sessions.values_mut() {
            journal.mark_gap();
        }
        self.commit(&mut rt, outbox).await?;
        rt.authorized = credential.as_deref().is_some_and(valid_secret);
        rt.initialized = true;
        if rt.authorized {
            rt.status = None;
        }
        if !rt.authorized {
            rt.status = Some(
                "Protected feedback credentials are unavailable; unlock the credential store"
                    .into(),
            );
        }
        self.stopped.store(
            !rt.authorized || self.withdrawal.borrow().requested,
            Ordering::SeqCst,
        );
        self.publish_local_permission(&state);
        Ok(())
    }

    async fn commit(&self, rt: &mut Runtime, outbox: Outbox) -> AppResult<()> {
        let path = self.path.clone();
        let saved = outbox.clone();
        let result = tokio::task::spawn_blocking(move || saved.save(&path))
            .await
            .map_err(|_| input("Feedback checkpoint task failed"))
            .and_then(|result| result);
        if result.is_err() {
            rt.storage_ok = false;
            self.stop_now();
            for journal in rt.outbox.sessions.values_mut() {
                journal.mark_gap();
            }
            rt.accumulators.clear();
            rt.status = Some("Feedback could not be saved; collection is paused. Renting, streaming, and destruction are unaffected".into());
        }
        result?;
        rt.storage_ok = true;
        rt.accumulators
            .retain(|id, _| outbox.sessions.contains_key(id));
        rt.outbox = outbox;
        Ok(())
    }

    pub async fn status(&self, context: &AppContext) -> Value {
        if self.initialize(context).await.is_err() {
            self.stop_now();
            let mut rt = self.runtime.lock().await;
            if rt.status.is_none() {
                rt.status = Some(
                    "Feedback recovery or protected storage is unavailable; collection is disabled"
                        .into(),
                );
            }
        }
        let enrollment = self.rental_enrollment(context).await;
        let state = context.load_state().await.feedback_program;
        let rt = self.runtime.lock().await;
        let mut value = serde_json::to_value(&state).unwrap_or_else(|_| json!({}));
        value["enabled"] = json!(self.permits(&state, &rt));
        value["rentalEnrollment"] = json!(enrollment);
        value["configured"] = json!(self.http.configured());
        value["supported"] = json!(Self::supported());
        value["pendingSessions"] = json!(rt.outbox.pending_count());
        value["statusMessage"] = json!(if !self.http.configured() {
            Some(
                "Feedback is unavailable: this build has no valid NOLAND_FEEDBACK_API_URL"
                    .to_string(),
            )
        } else if let Some(message) = &rt.status {
            Some(message.clone())
        } else if state.pending_control_action.is_some() {
            Some(
                "Collection follows the saved local choice; server synchronization is pending"
                    .into(),
            )
        } else if state.enrollment_status == "pending" {
            Some("Proof-bound enrollment recovery is pending; no rentals are being tracked".into())
        } else if state.collection_paused {
            Some("The feedback operator has paused collection".into())
        } else {
            None
        });
        value["jitterSupported"] = json!(Self::supported());
        value["jitterStatus"] = json!("Only fresh watermarked received-RTT reports during frame-active streaming after a full 60-second warmup qualify. Legacy agents and missing evidence produce N/A.");
        value
    }

    pub async fn notices(&self) -> AppResult<Value> {
        self.fetch_program(ApiVersion::V2).await
    }

    async fn fetch_program(&self, version: ApiVersion) -> AppResult<Value> {
        let document = self
            .http
            .versioned(version, Method::GET, "/program", None, None, None)
            .await
            .map_err(as_app_error)?;
        validate_program(&document, version)?;
        Ok(document)
    }

    async fn refresh_collection_pause(
        &self,
        context: &AppContext,
        state: &FeedbackProgramState,
    ) -> AppResult<()> {
        let mut cancelled = self.cancellation.subscribe();
        if !state.enabled
            || !state.accepted_collection_policy()
            || self.withdrawal.borrow().requested
            || self.stopped.load(Ordering::SeqCst)
        {
            return Err(input("Automatic feedback refresh is disabled"));
        }
        // An explicit preview of v2 must not affect an installation still collecting under v1.
        let version = if state.current_policy() {
            ApiVersion::V2
        } else {
            ApiVersion::V1
        };
        let document = tokio::select! { biased;
            _ = cancelled.changed() => return Err(input("Automatic feedback refresh was cancelled")),
            result = self.fetch_program(version) => result?,
        };
        let paused = !enrollment_available(&document);
        if paused != state.collection_paused {
            if paused {
                self.cancel_delivery();
                self.checkpoint(true).await;
            }
            context
                .update_state(|s| s.feedback_program.collection_paused = paused)
                .await?;
        }
        Ok(())
    }

    pub async fn enroll(
        &self,
        context: &AppContext,
        request: Option<EnrollmentRequest>,
    ) -> AppResult<Value> {
        let generation = self.withdrawal.borrow().generation;
        let _operation = self.operation.lock().await;
        let current = context.load_state().await.feedback_program;
        if !Self::supported() {
            return Err(input(
                "Feedback enrollment requires a supported desktop platform",
            ));
        }

        let control = if let Some(mut request) = request {
            if enrollment_api(&request) != Some(ApiVersion::V2) {
                return Err(input("Read and explicitly accept the current Feedback Program notices before joining"));
            }
            if current.pending_control_action.is_some()
                || current.enrollment_status == "pending"
                || current.enrollment_proof_ref.is_some()
                || (current.receipt_id.is_some()
                    && current.receipt_status.as_deref() != Some("completed"))
            {
                return Err(input(
                    "Finish the pending Feedback Program request before enrolling again",
                ));
            }
            if current.rental_enrollment() && !self.withdrawal.borrow().requested {
                return Err(input(
                    "This installation has already accepted the current Feedback Program terms",
                ));
            }
            validate_profile(&mut request)?;
            if !enrollment_available(&self.notices().await?) {
                return Err(input("Feedback enrollment is currently unavailable"));
            }
            if self.withdrawal.borrow().generation != generation {
                return Err(input(
                    "An intervening withdrawal cancelled Feedback Program acceptance",
                ));
            }
            let control = if current.enrolled() {
                if request.optional_profile != json!({}) {
                    return Err(input(
                        "Optional profile fields can only be provided at first enrollment",
                    ));
                }
                // Import any legacy protected entries before saving a v2 acknowledgement.
                for reference in [&current.credential_ref, &current.deletion_code_ref]
                    .into_iter()
                    .flatten()
                {
                    secret_get(reference).await?;
                }
                if !rental_credentials_readable(&current).await {
                    return Err(input("Protected feedback credentials are unavailable"));
                }
                let control = new_control(
                    "accept_v2",
                    current.consent_epoch,
                    true,
                    request.optional_context_enabled,
                );
                self.cancel_delivery();
                context
                    .update_state(|s| {
                        s.feedback_program.pending_control_action = Some(control.clone())
                    })
                    .await?;
                Some(control)
            } else {
                self.stage_first_enrollment(context, request, current.receipt_token_ref)
                    .await?;
                None
            };
            // Clear only an earlier local stop, never a withdrawal that raced this request.
            self.clear_withdrawal_for_acceptance(generation);
            control
        } else if let Some(control) = current
            .pending_control_action
            .as_ref()
            .filter(|control| control.is_v2_acceptance())
        {
            if control.withdraw_after_acknowledgement || self.withdrawal.borrow().requested {
                return Err(input("A feedback withdrawal is pending"));
            }
            Some(control.clone())
        } else if current.enrollment_status == "pending"
            && current.pending_control_action.is_none()
            && current.enrollment_proof_ref.is_some()
            && !self.withdrawal.borrow().requested
        {
            None
        } else {
            return Err(input("There is no saved enrollment acceptance to retry"));
        };
        self.reset_retry().await;
        let result = if let Some(control) = control {
            self.synchronize_control(context, control).await
        } else {
            self.finish_enrollment(context).await
        };
        if let Err(failure) = result {
            if !failure.retryable {
                self.runtime.lock().await.control_blocked = true;
            }
            self.defer(&failure).await;
            return Err(as_app_error(failure));
        }
        Ok(self.status(context).await)
    }

    async fn stage_first_enrollment(
        &self,
        context: &AppContext,
        request: EnrollmentRequest,
        old_receipt: Option<String>,
    ) -> AppResult<()> {
        let proof = URL_SAFE_NO_PAD.encode(rand::random::<[u8; 32]>());
        let reference = new_reference();
        secret_put(
            &reference,
            &json!({"proof": proof, "request": request}).to_string(),
        )
        .await?;
        // All reference names, including response destinations, are durable before the first POST.
        let state = FeedbackProgramState {
            installation_id: Some(Uuid::new_v4().to_string()),
            enrollment_status: "pending".into(),
            credential_ref: Some(new_reference()),
            deletion_code_ref: Some(new_reference()),
            enrollment_request_id: Some(Uuid::new_v4().to_string()),
            enrollment_proof_ref: Some(reference.clone()),
            enrollment_started_at: Some(Utc::now().to_rfc3339()),
            ..Default::default()
        };
        if let Err(error) = context.update_state(|s| s.feedback_program = state).await {
            let _ = secret_delete(&reference).await;
            return Err(error);
        }
        if let Some(reference) = old_receipt {
            let _ = secret_delete(&reference).await;
        }
        Ok(())
    }

    async fn finish_enrollment(&self, context: &AppContext) -> Result<(), Failure> {
        let state = context.load_state().await.feedback_program;
        let (proof, request) = pending_enrollment(&state).await.map_err(|_| Failure::local("Enrollment recovery proof is missing, expired, or locked; no identity can be recovered from installation ID alone"))?;
        let version = enrollment_api(&request).ok_or_else(|| {
            Failure::local("Saved enrollment has no supported explicit acceptance")
        })?;
        let payload = json!({"installationId": state.installation_id, "requestId": state.enrollment_request_id, "recoveryProof": proof,
            "privacyVersion": request.privacy_version, "termsVersion": request.terms_version, "participationAccepted": true,
            "optionalContextEnabled": request.optional_context_enabled, "optionalProfile": request.optional_profile});
        let response = self
            .http
            .versioned(
                version,
                Method::POST,
                "/enrollments",
                None,
                Some(&payload),
                state.enrollment_request_id.as_deref(),
            )
            .await?;
        let user = required_uuid(&response, "userId").map_err(protocol_failure)?;
        let credential = required_secret(&response, "credential").map_err(protocol_failure)?;
        let code = required_secret(&response, "deletionCode").map_err(protocol_failure)?;
        let epoch = response["consentEpoch"]
            .as_u64()
            .filter(|n| *n > 0 && *n <= MAX_CONSENT_EPOCH)
            .ok_or_else(|| Failure::local("Enrollment returned an invalid consent epoch"))?;
        let at = accepted_timestamp(&response, version)?;
        let credential_ref = state
            .credential_ref
            .as_deref()
            .ok_or_else(|| Failure::local("Enrollment credential destination is missing"))?;
        let deletion_ref = state
            .deletion_code_ref
            .as_deref()
            .ok_or_else(|| Failure::local("Enrollment deletion destination is missing"))?;
        secret_put_pair(credential_ref, &credential, deletion_ref, &code)
            .await
            .map_err(persistence_failure)?;
        context
            .update_state(|s| {
                let feedback = &mut s.feedback_program;
                let withdrawing =
                    feedback.pending_control_action.is_some() || self.withdrawal.borrow().requested;
                feedback.enabled = !withdrawing;
                feedback.enrollment_status = "enrolled".into();
                feedback.user_id = Some(user);
                feedback.consent_epoch = epoch;
                feedback.privacy_version = Some(request.privacy_version);
                feedback.terms_version = Some(request.terms_version);
                feedback.consented_at = Some(at);
                feedback.v2_participation_accepted = version == ApiVersion::V2;
                feedback.optional_context_enabled =
                    request.optional_context_enabled && !withdrawing;
                feedback.enrollment_request_id = None;
                feedback.enrollment_started_at = None;
                feedback.enrollment_proof_ref = None;
                if let Some(control) = &mut feedback.pending_control_action {
                    control.expected_epoch = epoch;
                } else if withdrawing {
                    feedback.pending_control_action = Some(withdraw_control(epoch));
                }
            })
            .await
            .map_err(persistence_failure)?;
        if let Some(reference) = state.enrollment_proof_ref {
            let _ = secret_delete(&reference).await;
        }
        let mut rt = self.runtime.lock().await;
        rt.initialized = false;
        rt.control_blocked = false;
        rt.status = None;
        Ok(())
    }

    pub async fn consent(
        &self,
        context: &AppContext,
        enabled: bool,
        optional: bool,
    ) -> AppResult<Value> {
        if !enabled {
            self.request_withdrawal();
        } else {
            self.cancel_delivery();
        }
        let _operation = self.operation.lock().await;
        let state = context.load_state().await.feedback_program;
        if !state.enrolled() {
            return Err(input("Feedback is not enrolled on this installation"));
        }
        if enabled
            && (!state.enabled
                || !state.accepted_collection_policy()
                || self.withdrawal.borrow().requested)
        {
            return Err(input(
                "Rejoining requires explicit acceptance of the current Feedback Program terms",
            ));
        }
        if let Some(control) = &state.pending_control_action {
            if control.kind == "consent"
                && control.enabled == enabled
                && control.optional_context_enabled == (optional && enabled)
                && self.runtime.lock().await.control_blocked
            {
                self.reset_retry().await;
                return Ok(self.status(context).await);
            }
            // A retry of the exact choice is harmless. A withdrawal may supersede an unsynchronized scope/rejoin.
            if control.kind == "delete" || enabled {
                return Err(input(
                    "Resolve the pending privacy control before rejoining or changing scope",
                ));
            }
            if !control.enabled {
                self.reset_retry().await;
                return Ok(self.status(context).await);
            }
            context
                .update_state(|s| {
                    s.feedback_program.enabled = false;
                    s.feedback_program.optional_context_enabled = false;
                    if let Some(control) = &mut s.feedback_program.pending_control_action {
                        control.withdraw_after_acknowledgement = true;
                    }
                })
                .await?;
            self.clear_outbox().await?;
            self.reset_retry().await;
            return Ok(self.status(context).await);
        }
        let control = new_control("consent", state.consent_epoch, enabled, optional);
        context
            .update_state(|s| {
                if !enabled {
                    s.feedback_program.enabled = false;
                }
                s.feedback_program.optional_context_enabled = optional && enabled;
                s.feedback_program.pending_control_action = Some(control);
            })
            .await?;
        if !enabled {
            self.clear_outbox().await?;
        }
        self.reset_retry().await;
        Ok(self.status(context).await)
    }

    pub async fn delete(&self, context: &AppContext) -> AppResult<Value> {
        self.request_withdrawal();
        let _operation = self.operation.lock().await;
        let state = context.load_state().await.feedback_program;
        if state.receipt_id.is_some() && state.pending_control_action.is_none() {
            return Ok(self.status(context).await);
        }
        if state.credential_ref.is_none()
            && state.deletion_code_ref.is_none()
            && state.enrollment_proof_ref.is_none()
        {
            return Err(input(
                "No protected ownership credential is available for deletion",
            ));
        }
        let control = state
            .pending_control_action
            .filter(|c| c.kind == "delete")
            .unwrap_or(FeedbackControl {
                kind: "delete".into(),
                request_id: Uuid::new_v4().to_string(),
                expected_epoch: state.consent_epoch.max(1),
                enabled: false,
                optional_context_enabled: false,
                withdraw_after_acknowledgement: false,
            });
        context
            .update_state(|s| {
                s.feedback_program.enabled = false;
                s.feedback_program.optional_context_enabled = false;
                s.feedback_program.pending_control_action = Some(control);
                if s.feedback_program.receipt_token_ref.is_none() {
                    s.feedback_program.receipt_token_ref = Some(new_reference());
                }
            })
            .await?;
        self.clear_outbox().await?;
        self.reset_retry().await;
        Ok(self.status(context).await)
    }
    async fn reset_retry(&self) {
        let mut rt = self.runtime.lock().await;
        rt.next_attempt = Instant::now();
        rt.attempts = 0;
        rt.control_blocked = false;
        rt.status = None;
    }
    async fn clear_outbox(&self) -> AppResult<()> {
        let mut rt = self.runtime.lock().await;
        rt.accumulators.clear();
        rt.streaming = None;
        rt.frame_cursor = None;
        if self.path.exists() {
            self.commit(&mut rt, Outbox::default()).await?;
        } else {
            rt.outbox = Outbox::default();
        }
        Ok(())
    }

    fn participant_allowed(
        &self,
        snapshot: &PersistedAppState,
        rt: &Runtime,
        access: ParticipantAccess<'_>,
    ) -> bool {
        let state = &snapshot.feedback_program;
        if state.pending_control_action.is_some() || self.withdrawal.borrow().requested {
            return false;
        }
        if let ParticipantAccess::RuntimeRead = access {
            // Registry reads don't require v2 acceptance or an available intake/spool.
            return self.http.configured()
                && Self::supported()
                && state.enabled
                && state.accepted_collection_policy();
        }
        self.permits(state, rt)
            && rt.next_attempt <= Instant::now()
            && match access {
                ParticipantAccess::Legacy(epoch) => {
                    epoch.is_none_or(|epoch| epoch == state.consent_epoch)
                }
                ParticipantAccess::RuntimeWrite(journal) => {
                    runtime_consent_matches(state, rt, journal)
                        && rt
                            .outbox
                            .sessions
                            .get(&journal.session_id)
                            .is_some_and(|live| {
                                !live.rejected
                                    && live.runtime_backend() == journal.runtime_backend()
                                    && runtime_consent_matches(state, rt, live)
                            })
                }
                ParticipantAccess::RuntimeCapability { session_id, record } => {
                    let fingerprint =
                        journal::provider_key_fingerprint(&snapshot.credentials.vast_api_key);
                    capability::now_ms().is_some_and(|now| {
                        rt.outbox.sessions.get(session_id).is_some_and(|live| {
                            runtime_consent_matches(state, rt, live)
                                && !snapshot.credentials.vast_api_key.trim().is_empty()
                                && record.provider_credential_fingerprint == fingerprint
                                && live
                                    .ready_capability(record.id(), now)
                                    .is_some_and(|(saved, _)| saved == record)
                        })
                    })
                }
                ParticipantAccess::RuntimeRead => unreachable!(),
            }
    }

    async fn participant(
        &self,
        context: &AppContext,
        method: Method,
        path: &str,
        body: Option<&Value>,
        access: ParticipantAccess<'_>,
        review_revision: Option<u64>,
    ) -> Result<Value, Failure> {
        let mut cancel = self.cancellation.subscribe();
        let snapshot = context.load_state().await;
        let state = &snapshot.feedback_program;
        {
            let rt = self.runtime.lock().await;
            if !self.participant_allowed(&snapshot, &rt, access) {
                return Err(Failure::local("Feedback is disabled, in backoff, unavailable, or awaiting consent synchronization"));
            }
        }
        let token = if access.runtime_write() {
            let mut token = None;
            if !matches!(
                self.check_rental_enrollment(context, async |state| {
                    token = rental_credentials(state)
                        .await
                        .map(|(credential, _)| credential);
                    token.is_some()
                })
                .await,
                RentalEnrollment::Ready
            ) {
                return Err(Failure::local(
                    "Current runtime feedback consent could not be verified",
                ));
            }
            token.ok_or_else(|| Failure::local("Feedback credential is missing"))?
        } else {
            secret_get(
                state
                    .credential_ref
                    .as_deref()
                    .ok_or_else(|| Failure::local("Feedback credential is missing"))?,
            )
            .await
            .map_err(|_| Failure::local("Protected feedback credential is unavailable"))?
            .filter(|token| valid_secret(token))
            .ok_or_else(|| Failure::local("Feedback credential is missing"))?
        };
        // Check consent again after possibly slow keyring access, immediately before the request.
        let latest = context.load_state().await;
        let current = &latest.feedback_program;
        if current.consent_epoch != state.consent_epoch
            || current.installation_id != state.installation_id
            || current.user_id != state.user_id
            || current.credential_ref != state.credential_ref
            || !self.participant_allowed(&latest, &*self.runtime.lock().await, access)
            || cancel.has_changed().unwrap_or(true)
        {
            return Err(Failure::local(
                "Feedback request cancelled by a privacy choice",
            ));
        }
        let request = async {
            if let Some(revision) = review_revision {
                self.http.delete_review(path, &token, revision).await
            } else {
                self.http
                    .versioned(access.version(), method, path, Some(&token), body, None)
                    .await
            }
        };
        let mut result = tokio::select! { biased;
            _ = cancel.changed() => Err(Failure::local("Feedback request cancelled by a privacy choice")),
            result = request => result,
        };
        if let Err(failure) = &mut result {
            // A rolling deployment may not have the v2 write route yet. Retain the
            // bounded record for retry on the same route, never retry on v1.
            if access.runtime_write() && failure.status == Some(404) {
                failure.retryable = true;
            }
            if matches!(failure.status, Some(401 | 403)) {
                self.stop_now();
                let _ = context
                    .update_state(|s| s.feedback_program.enabled = false)
                    .await;
                let mut rt = self.runtime.lock().await;
                rt.authorized = false;
                rt.status = Some("Feedback authorization is no longer valid; contributions are suspended, but deletion remains available".into());
            }
            if failure.retryable {
                self.defer(failure).await;
            }
        }
        result
    }

    pub async fn machine_summaries(
        &self,
        context: &AppContext,
        mut ids: Vec<String>,
    ) -> AppResult<Value> {
        self.initialize(context).await?;
        ids.sort();
        ids.dedup();
        if ids.is_empty() || ids.len() > 100 || ids.iter().any(|id| !valid_provider_id(id)) {
            return Err(input(
                "Provide between 1 and 100 canonical decimal machine IDs",
            ));
        }
        self.participant(
            context,
            Method::POST,
            "/machines/summaries",
            Some(&json!({"provider": "vast", "machineIds": ids})),
            ParticipantAccess::Legacy(None),
            None,
        )
        .await
        .map_err(as_app_error)
    }
    pub async fn machine_summaries_scoped(
        &self,
        context: &AppContext,
        ids: Vec<String>,
        backend: ExecutionBackend,
    ) -> AppResult<Value> {
        validate_scoped_machine_ids(&ids)?;
        let result = self
            .participant(
                context,
                Method::POST,
                "/machines/summaries",
                Some(&json!({"provider": "vast", "machineIds": ids, "executionBackend": backend})),
                ParticipantAccess::RuntimeRead,
                None,
            )
            .await
            .map_err(as_app_error)?;
        if result["schemaVersion"].as_u64() != Some(2)
            || result["executionBackend"] != json!(backend)
            || !ordered_machine_results(&ids, &result["summaries"])
        {
            return Err(input(
                "Feedback summaries returned a different runtime scope",
            ));
        }
        Ok(result)
    }

    /// Historical evidence only; no consumer may use this to admit or deny a rental.
    #[allow(dead_code)] // Native advisory consumer is not wired yet.
    pub async fn machine_runtime_compatibility(
        &self,
        context: &AppContext,
        ids: Vec<String>,
        scope: RuntimeCompatibilityScope,
    ) -> AppResult<Value> {
        validate_scoped_machine_ids(&ids)?;
        if !scope.valid() {
            return Err(input("Invalid runtime compatibility lookup scope"));
        }
        let result = self
            .participant(
                context,
                Method::POST,
                "/machines/compatibility",
                Some(&json!({"provider": "vast", "machineIds": ids, "scope": scope})),
                ParticipantAccess::RuntimeRead,
                None,
            )
            .await
            .map_err(as_app_error)?;
        if result["schemaVersion"].as_u64() != Some(2)
            || result["provider"].as_str() != Some("vast")
            || result["source"].as_str() != Some("client_reported")
            || result["scope"] != json!(scope)
            || !ordered_machine_results(&ids, &result["compatibility"])
        {
            return Err(input(
                "Feedback evidence returned a different runtime scope",
            ));
        }
        Ok(result)
    }

    pub async fn machine_reviews(
        &self,
        context: &AppContext,
        id: String,
        cursor: Option<String>,
        limit: Option<u32>,
    ) -> AppResult<Value> {
        self.initialize(context).await?;
        if !valid_provider_id(&id) || cursor.as_ref().is_some_and(|c| c.len() > 2_048) {
            return Err(input("Invalid feedback review page"));
        }
        let mut path = format!(
            "/machines/{id}/reviews?limit={}",
            limit.unwrap_or(20).clamp(1, 50)
        );
        if let Some(cursor) = cursor {
            path.push_str("&cursor=");
            path.push_str(&urlencoding::encode(&cursor));
        }
        self.participant(
            context,
            Method::GET,
            &path,
            None,
            ParticipantAccess::Legacy(None),
            None,
        )
        .await
        .map_err(as_app_error)
    }
    pub async fn moderate(
        &self,
        context: &AppContext,
        id: String,
        reason: Option<String>,
    ) -> AppResult<Value> {
        self.initialize(context).await?;
        if Uuid::parse_str(&id).is_err() {
            return Err(input("Invalid review ID"));
        }
        let (action, body) = if let Some(reason) = reason {
            let reason = reason.trim();
            if reason.is_empty()
                || reason.chars().count() > 500
                || reason.chars().any(char::is_control)
            {
                return Err(input(
                    "Report reason must contain 1–500 plain-text characters",
                ));
            }
            ("reports", json!({"reason": reason}))
        } else {
            ("block-author", json!({}))
        };
        self.participant(
            context,
            Method::POST,
            &format!("/reviews/{id}/{action}"),
            Some(&body),
            ParticipantAccess::Legacy(None),
            None,
        )
        .await
        .map_err(as_app_error)
    }

    pub async fn begin_rental_with_backend(
        &self,
        context: &AppContext,
        offer: &OfferCandidate,
        execution_backend: ExecutionBackend,
    ) -> Option<String> {
        let snapshot = context.load_state().await;
        let state = snapshot.feedback_program;
        let mut rt = self.runtime.lock().await;
        if !state.rental_enrollment()
            || !self.permits(&state, &rt)
            || state.pending_control_action.is_some()
        {
            return None;
        }
        if !rt.outbox.sessions.is_empty() && rt.outbox.installation_id != state.installation_id {
            return None;
        }
        let mut next = rt.outbox.clone();
        next.make_room();
        if next.sessions.len() >= MAX_SESSIONS {
            rt.status = Some("Feedback journal is full; this rental will not contribute".into());
            return None;
        }
        let Some(journal) = Journal::pending_v2(
            offer,
            state.consent_epoch,
            &snapshot.credentials.vast_api_key,
            execution_backend,
            state.consented_at.as_deref()?,
            Utc::now(),
        ) else {
            rt.status = Some("Feedback cannot track a rental timestamped before its accepted notices; check the system clock".into());
            return None;
        };
        let id = journal.session_id.clone();
        next.installation_id = state.installation_id;
        next.sessions.insert(id.clone(), journal);
        self.commit(&mut rt, next).await.ok().map(|_| id)
    }

    /// Future native reporter only. An absent permit affects reporting, never local qualification.
    #[allow(dead_code)]
    pub async fn capability_reporting_consent(
        &self,
        context: &AppContext,
        provider_instance_id: &str,
    ) -> Option<CapabilityReportingConsent> {
        if !valid_provider_id(provider_instance_id)
            || !matches!(
                self.rental_enrollment(context).await,
                RentalEnrollment::Ready
            )
        {
            return None;
        }
        let snapshot = context.load_state().await;
        let state = &snapshot.feedback_program;
        let provider_key = &snapshot.credentials.vast_api_key;
        let fingerprint = journal::provider_key_fingerprint(provider_key);
        let rt = self.runtime.lock().await;
        if provider_key.trim().is_empty()
            || state.pending_control_action.is_some()
            || !self.permits(state, &rt)
        {
            return None;
        }
        let journal = rt.outbox.sessions.values().find(|j| {
            j.provider_instance_id.as_deref() == Some(provider_instance_id)
                && j.provider_credential_fingerprint == fingerprint
                && j.lifecycle.destroyed_at.is_none()
                && !j.rejected
                && !j.external_disappearance
                && runtime_consent_matches(state, &rt, j)
                && j.snapshot().is_some()
        })?;
        Some(CapabilityReportingConsent {
            installation_id: state.installation_id.clone()?,
            session_id: journal.session_id.clone(),
            provider_instance_id: provider_instance_id.into(),
            provider_credential_fingerprint: fingerprint,
            consent_epoch: state.consent_epoch,
            not_before_ms: capability::now_ms()?,
        })
    }

    /// State and evidence are checked together before atomically queuing a report. No HTTP here.
    #[allow(dead_code)]
    pub async fn stage_capability_report(
        &self,
        context: &AppContext,
        consent: &CapabilityReportingConsent,
        actual_allocation: &CurrentAllocation<'_>,
        receipt: QualificationReceipt,
    ) -> AppResult<()> {
        if !matches!(
            self.rental_enrollment(context).await,
            RentalEnrollment::Ready
        ) {
            return Err(input(
                "Current runtime feedback consent could not be verified",
            ));
        }
        let snapshot = context.load_state().await;
        let state = &snapshot.feedback_program;
        let provider_key = &snapshot.credentials.vast_api_key;
        let mut rt = self.runtime.lock().await;
        if !self.permits(state, &rt)
            || state.pending_control_action.is_some()
            || state.consent_epoch != consent.consent_epoch
            || state.installation_id.as_deref() != Some(consent.installation_id.as_str())
            || provider_key.trim().is_empty()
            || journal::provider_key_fingerprint(provider_key)
                != consent.provider_credential_fingerprint
        {
            return Err(input(
                "Feedback consent or rental ownership changed during the probe",
            ));
        }
        let now =
            capability::now_ms().ok_or_else(|| input("Feedback probe time is unavailable"))?;
        let record = CapabilityRecord::from_probe(consent, actual_allocation, receipt, now)
            .ok_or_else(|| input("Feedback probe scope, checks or timestamps were invalid"))?;
        let mut next = rt.outbox.clone();
        let journal = next
            .sessions
            .get_mut(&consent.session_id)
            .filter(|j| runtime_consent_matches(state, &rt, j))
            .ok_or_else(|| input("The probe has no currently consented v2 rental journal"))?;
        if !journal.stage_capability(record, now) {
            return Err(input(
                "Feedback probe is out of scope, already saved, or over the journal limit",
            ));
        }
        if !next.fits() {
            return Err(input("No feedback journal space for an additional probe"));
        }
        self.commit(&mut rt, next).await
    }

    pub async fn confirm_rental(
        &self,
        context: &AppContext,
        pending: Option<&str>,
        instance_id: u64,
    ) {
        self.confirm_rental_with_recovery(context, pending, instance_id, false)
            .await;
    }
    pub async fn confirm_rental_with_recovery(
        &self,
        context: &AppContext,
        pending: Option<&str>,
        instance_id: u64,
        recovered: bool,
    ) {
        let Some(pending) = pending else {
            return;
        };
        let state = context.load_state().await.feedback_program;
        let mut rt = self.runtime.lock().await;
        if !self.permits(&state, &rt) {
            return;
        }
        let id = instance_id.to_string();
        let mut next = rt.outbox.clone();
        if next
            .sessions
            .values()
            .any(|j| j.provider_instance_id.as_deref() == Some(id.as_str()))
        {
            return;
        }
        let Some(journal) = next.sessions.get_mut(pending).filter(|j| {
            j.matches_authority(state.consent_epoch, state.consented_at.as_deref())
                && (j.api_version() == ApiVersion::V1 || state.rental_enrollment())
        }) else {
            return;
        };
        if journal.confirm(instance_id, recovered) {
            let _ = self.commit(&mut rt, next).await;
        }
    }
    pub async fn abandon_unconfirmed(&self, context: &AppContext, id: Option<&str>) {
        let Some(id) = id else {
            return;
        };
        let state = context.load_state().await.feedback_program;
        let mut rt = self.runtime.lock().await;
        if !self.permits(&state, &rt) {
            return;
        }
        let mut next = rt.outbox.clone();
        if next
            .sessions
            .get(id)
            .is_some_and(|j| j.provider_instance_id.is_none())
        {
            next.sessions.remove(id);
            let _ = self.commit(&mut rt, next).await;
        }
    }

    pub async fn confirmed_pairing(&self, context: &AppContext, instance: u64) {
        let state = context.load_state().await.feedback_program;
        let mut rt = self.runtime.lock().await;
        if !self.permits(&state, &rt) {
            return;
        }
        let mut next = rt.outbox.clone();
        if let Some(journal) = next.sessions.values_mut().find(|journal| {
            journal.provider_instance_id.as_deref() == Some(instance.to_string().as_str())
                && !journal.rejected
                && !journal.external_disappearance
        }) {
            if journal
                .lifecycle
                .ready_and_paired(false, true, &Utc::now().to_rfc3339())
            {
                journal.revision += 1;
                let _ = self.commit(&mut rt, next).await;
            }
        }
    }

    /// Observes committed native state, including automatic and manual pairing paths.
    pub async fn observe_state(&self, state: &PersistedAppState) {
        let mut rt = self.runtime.lock().await;
        if !self.permits(&state.feedback_program, &rt) {
            return;
        }
        let mut next = rt.outbox.clone();
        let mut changed = false;
        let at = Utc::now().to_rfc3339();
        for journal in next
            .sessions
            .values_mut()
            .filter(|j| j.lifecycle.destroyed_at.is_none() && !j.rejected)
        {
            let Some(id) = journal
                .provider_instance_id
                .as_deref()
                .and_then(|id| id.parse::<u64>().ok())
            else {
                continue;
            };
            let server = state
                .provisioned_servers
                .iter()
                .find(|s| s.instance_id == id);
            let current = state.instance.instance_id == Some(id);
            let machine = server.and_then(|s| s.machine_id.as_ref()).or_else(|| {
                if current {
                    state.instance.machine_id.as_ref()
                } else {
                    None
                }
            });
            let mut updated = false;
            if let Some(machine) = machine.filter(|id| valid_provider_id(id)) {
                if journal
                    .provider_machine_id
                    .as_ref()
                    .is_some_and(|old| old != machine)
                {
                    journal.rejected = true;
                    journal.lifecycle.observation_complete = false;
                    updated = true;
                    rt.status = Some(
                        "Conflicting provider machine identity was excluded from feedback".into(),
                    );
                } else if journal.provider_machine_id.is_none() {
                    journal.provider_machine_id = Some(machine.clone());
                    updated = true;
                }
            }
            if let Some(accumulator) = rt.accumulators.get_mut(&journal.session_id) {
                accumulator.route_changed(route_for(state, id), Instant::now());
            }
            let post = state.post_wireguard_setup.current_instance_id == Some(id);
            let ready = server.is_some_and(|s| s.steps.instance_ready)
                || (post && state.post_wireguard_setup.setup_complete);
            let paired = server
                .is_some_and(|s| s.steps.pairing_completed || s.embedded_moonlight_paired)
                || (post && state.post_wireguard_setup.paired);
            if !journal.external_disappearance && !journal.rejected {
                updated |= journal.lifecycle.ready_and_paired(ready, paired, &at);
            }
            if updated {
                journal.revision += 1;
                changed = true;
            }
        }
        if changed {
            let _ = self.commit(&mut rt, next).await;
        }
    }

    pub async fn attach_references(&self, context: &AppContext, instance_id: u64) {
        let id = instance_id.to_string();
        let reference = {
            let rt = self.runtime.lock().await;
            rt.outbox
                .sessions
                .values()
                .find(|j| j.provider_instance_id.as_deref() == Some(id.as_str()))
                .map(|j| j.session_id.clone())
        };
        let Some(reference) = reference else {
            return;
        };
        let _ = context
            .update_state(|s| {
                let journal_ref = format!("feedback/outbox-v1.json#{reference}");
                if s.instance.instance_id == Some(instance_id) {
                    s.instance.feedback_session_id = Some(reference.clone());
                    s.instance.feedback_journal_ref = Some(journal_ref.clone());
                }
                if let Some(server) = s
                    .provisioned_servers
                    .iter_mut()
                    .find(|server| server.instance_id == instance_id)
                {
                    server.feedback_session_id = Some(reference);
                    server.feedback_journal_ref = Some(journal_ref);
                }
            })
            .await;
    }
    pub async fn review_eligible(&self, context: &AppContext, instance: &str) -> bool {
        let state = context.load_state().await.feedback_program;
        let rt = self.runtime.lock().await;
        self.permits(&state, &rt)
            && valid_provider_id(instance)
            && rt.outbox.sessions.values().any(|j| {
                j.provider_instance_id.as_deref() == Some(instance)
                    && j.review_eligible()
                    && j.lifecycle.destroyed_at.is_none()
            })
    }
    pub async fn stage_review(
        &self,
        context: &AppContext,
        instance: String,
        score: Option<u8>,
        comment: Option<String>,
    ) -> AppResult<Value> {
        let comment = comment
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());
        if score.is_some_and(|s| !(1..=10).contains(&s))
            || comment
                .as_deref()
                .is_some_and(|s| !journal::valid_comment(s))
        {
            return Err(input(
                "Review requires an integer score from 1–10 and at most 2000 plain-text characters",
            ));
        }
        if !self.review_eligible(context, &instance).await {
            return Err(input(
                "This rental has no eligible enrolled first-frame observation",
            ));
        }
        let state = context.load_state().await.feedback_program;
        let mut rt = self.runtime.lock().await;
        if !self.permits(&state, &rt) {
            return Err(input("Feedback is disabled"));
        }
        let mut next = rt.outbox.clone();
        let journal = next
            .sessions
            .values_mut()
            .find(|j| {
                j.provider_instance_id.as_deref() == Some(instance.as_str())
                    && j.lifecycle.destroyed_at.is_none()
            })
            .ok_or_else(|| input("Active feedback rental journal is missing"))?;
        let revision = journal.review.as_ref().map(|r| r.revision + 1).unwrap_or(1);
        // Both nulls intentionally cancel any previous draft with an independently revisioned tombstone.
        journal.review = Some(ReviewDraft {
            revision,
            score,
            comment,
            acknowledged_revision: 0,
            rejected: false,
        });
        self.commit(&mut rt, next).await?;
        Ok(json!({"staged": true, "reviewRevision": revision}))
    }

    pub async fn observe_runtime(
        &self,
        context: &AppContext,
        instance: Option<u64>,
        generation: u64,
        streaming: bool,
        frames: u64,
    ) {
        let state = context.load_state().await.feedback_program;
        let mut rt = self.runtime.lock().await;
        if !self.permits(&state, &rt) {
            return;
        }
        let now = Instant::now();
        let counter_reset = instance.is_some_and(|instance| {
            rt.frame_cursor
                .is_some_and(|(old_instance, old_generation, old_frames)| {
                    old_instance == instance && old_generation == generation && frames < old_frames
                })
        });
        let advanced = instance.is_some_and(|instance| {
            frames > 0
                && rt
                    .frame_cursor
                    .is_none_or(|(old_instance, old_generation, old_frames)| {
                        old_instance != instance
                            || old_generation != generation
                            || frames != old_frames
                    })
        });
        if let Some(instance) = instance {
            rt.frame_cursor = Some((instance, generation, frames));
        }
        let same = rt.streaming.as_ref().is_some_and(|s| {
            Some(s.instance) == instance && s.generation == generation && streaming
        });
        let gap = rt
            .streaming
            .as_ref()
            .is_some_and(|s| now.saturating_duration_since(s.last_frame) > FRAME_FRESHNESS);
        if !same || gap || counter_reset {
            if let Some(next) = checkpoint_accumulators(&rt) {
                let _ = self.commit(&mut rt, next).await;
            }
            for accumulator in rt.accumulators.values_mut() {
                accumulator.stop();
            }
            rt.streaming =
                instance
                    .filter(|_| streaming && advanced)
                    .map(|instance| ActiveStream {
                        instance,
                        generation,
                        frames,
                        last_frame: now,
                        started: now,
                    });
        } else if let Some(active) = &mut rt.streaming {
            if frames > active.frames {
                active.frames = frames;
                active.last_frame = now;
            }
        }
        if let Some(instance) = instance.filter(|_| streaming && frames > 0) {
            let mut next = rt.outbox.clone();
            if let Some(journal) = next.sessions.values_mut().find(|j| {
                j.provider_instance_id.as_deref() == Some(instance.to_string().as_str())
                    && j.lifecycle.destroyed_at.is_none()
                    && !j.external_disappearance
                    && !j.rejected
            }) {
                if journal
                    .lifecycle
                    .milestone("firstStreamFrame", &Utc::now().to_rfc3339())
                {
                    journal.revision += 1;
                    let _ = self.commit(&mut rt, next).await;
                }
            }
        }
    }
    pub async fn can_measure(&self, context: &AppContext, instance: u64) -> bool {
        let state = context.load_state().await.feedback_program;
        let Ok(rt) = self.runtime.try_lock() else {
            return false;
        };
        self.permits(&state, &rt)
            && rt.outbox.sessions.values().any(|j| {
                j.provider_instance_id.as_deref() == Some(instance.to_string().as_str())
                    && j.lifecycle.destroyed_at.is_none()
                    && !j.rejected
                    && !j.external_disappearance
            })
    }
    pub async fn observe_jitter(
        &self,
        context: &AppContext,
        instance: u64,
        monitor: Uuid,
        evidence: &MeasurementEvidence,
        jitter: f64,
        measured_at: Instant,
        route: RouteMode,
    ) {
        let state = context.load_state().await.feedback_program;
        // Operational monitoring must never wait on feedback disk I/O.
        let Ok(mut rt) = self.runtime.try_lock() else {
            return;
        };
        if !self.permits(&state, &rt)
            || rt
                .streaming
                .as_ref()
                .is_none_or(|s| s.instance != instance || s.last_frame.elapsed() > FRAME_FRESHNESS)
        {
            return;
        }
        let Some(journal) = rt
            .outbox
            .sessions
            .values()
            .find(|j| {
                j.provider_instance_id.as_deref() == Some(instance.to_string().as_str())
                    && j.lifecycle.destroyed_at.is_none()
                    && j.lifecycle.first_stream_frame_at.is_some()
                    && !j.rejected
                    && !j.external_disappearance
            })
            .cloned()
        else {
            return;
        };
        let stream_started = rt
            .streaming
            .as_ref()
            .map(|s| s.started)
            .unwrap_or(measured_at);
        let accumulator = rt
            .accumulators
            .entry(journal.session_id)
            .or_insert_with(|| JitterAccumulator::restore(journal.jitter_buckets));
        accumulator.start(monitor, measured_at.max(stream_started), route);
        accumulator.observe(JitterObservation {
            evidence,
            jitter_ms: jitter,
            measured_at,
            received_at: Instant::now(),
            observed_at: Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true),
            route,
        });
    }
    pub async fn checkpoint(&self, stop: bool) {
        let mut rt = self.runtime.lock().await;
        if self.stopped.load(Ordering::SeqCst) || !rt.initialized {
            return;
        }
        if let Some(next) = checkpoint_accumulators(&rt) {
            let _ = self.commit(&mut rt, next).await;
        }
        if stop {
            for accumulator in rt.accumulators.values_mut() {
                accumulator.stop();
            }
            rt.streaming = None;
        }
        rt.last_checkpoint = Instant::now();
    }
    async fn observation_gap(&self) {
        self.checkpoint(true).await;
        let mut rt = self.runtime.lock().await;
        if self.stopped.load(Ordering::SeqCst) || !rt.initialized {
            return;
        }
        let mut next = rt.outbox.clone();
        let mut changed = false;
        for journal in next.sessions.values_mut() {
            changed |= journal.mark_gap();
        }
        if changed {
            let _ = self.commit(&mut rt, next).await;
        }
    }

    pub async fn confirmed_destroy(&self, context: &AppContext, instance: u64) {
        self.finalize(context, instance, false).await;
    }
    pub async fn confirmed_external_destroy(&self, context: &AppContext, instance: u64) {
        self.finalize(context, instance, true).await;
    }
    async fn finalize(&self, context: &AppContext, instance: u64, external: bool) {
        self.checkpoint(false).await;
        let state = context.load_state().await.feedback_program;
        let mut rt = self.runtime.lock().await;
        if !self.permits(&state, &rt) {
            return;
        }
        let mut next = rt.outbox.clone();
        if let Some(journal) = next
            .sessions
            .values_mut()
            .find(|j| j.provider_instance_id.as_deref() == Some(instance.to_string().as_str()))
        {
            if external {
                journal.mark_gap();
                journal.external_disappearance = true;
                journal.review = None;
            }
            if journal
                .lifecycle
                .milestone("destroyed", &Utc::now().to_rfc3339())
            {
                journal.revision += 1;
            }
            if let Some(accumulator) = rt.accumulators.get_mut(&journal.session_id) {
                accumulator.stop();
            }
            let _ = self.commit(&mut rt, next).await;
            rt.last_upload = Instant::now()
                .checked_sub(UPLOAD_INTERVAL)
                .unwrap_or_else(Instant::now);
        }
    }
    pub async fn reconcile_missing(&self, context: &AppContext, owned: &HashSet<u64>) {
        self.checkpoint(false).await;
        let snapshot = context.load_state().await;
        let fingerprint = journal::provider_key_fingerprint(&snapshot.credentials.vast_api_key);
        let state = snapshot.feedback_program;
        let mut rt = self.runtime.lock().await;
        if !self.permits(&state, &rt) {
            return;
        }
        let mut next = rt.outbox.clone();
        let mut changed = false;
        for j in next.sessions.values_mut() {
            let present = j
                .provider_instance_id
                .as_ref()
                .and_then(|id| id.parse::<u64>().ok())
                .is_some_and(|id| owned.contains(&id));
            if present && j.provider_credential_fingerprint != fingerprint {
                // Positive ownership evidence permits a key rotation; absence from
                // an unrelated account never proves this rental was destroyed.
                j.rotate_provider_key(&fingerprint);
                changed = true;
            }
            if j.provider_credential_fingerprint != fingerprint {
                continue;
            }
            if j.external_disappearance
                && j.lifecycle.destroyed_at.is_none()
                && j.provider_instance_id
                    .as_ref()
                    .and_then(|id| id.parse::<u64>().ok())
                    .is_some_and(|id| owned.contains(&id))
            {
                j.external_disappearance = false;
                j.revision += 1;
                changed = true;
            }
            if j.provider_instance_id
                .as_ref()
                .and_then(|id| id.parse::<u64>().ok())
                .is_some_and(|id| !owned.contains(&id))
                && j.lifecycle.destroyed_at.is_none()
                && !j.external_disappearance
            {
                j.mark_gap();
                j.external_disappearance = true;
                j.review = None;
                j.revision += 1;
                changed = true;
                if let Some(accumulator) = rt.accumulators.get_mut(&j.session_id) {
                    accumulator.stop();
                }
            }
        }
        if changed {
            let _ = self.commit(&mut rt, next).await;
        }
    }
    pub async fn tracked_instances(&self, context: &AppContext) -> Vec<u64> {
        let snapshot = context.load_state().await;
        let fingerprint = journal::provider_key_fingerprint(&snapshot.credentials.vast_api_key);
        let state = snapshot.feedback_program;
        let rt = self.runtime.lock().await;
        if !self.permits(&state, &rt) {
            return Vec::new();
        }
        rt.outbox
            .sessions
            .values()
            .filter(|j| {
                j.lifecycle.destroyed_at.is_none()
                    && j.provider_credential_fingerprint == fingerprint
            })
            .filter_map(|j| j.provider_instance_id.as_ref()?.parse().ok())
            .collect()
    }

    async fn synchronize_control(
        &self,
        context: &AppContext,
        control: FeedbackControl,
    ) -> Result<(), Failure> {
        let state = context.load_state().await.feedback_program;
        if state.pending_control_action.as_ref() != Some(&control) {
            return Ok(());
        }
        if control.kind == "delete" {
            if state.enrollment_proof_ref.is_some() {
                let recovered_credential = match state.credential_ref.as_deref() {
                    Some(reference) => secret_get(reference).await.map_err(persistence_failure)?,
                    None => None,
                };
                if recovered_credential
                    .as_deref()
                    .is_none_or(|token| !valid_secret(token))
                {
                    self.finish_enrollment(context).await?;
                    return Ok(());
                }
                // A partial protected response may already hold the bearer even
                // after enrollment-proof expiry. That ownership still permits DELETE /me.
            }
            if state.receipt_id.is_none() {
                let code = match state.deletion_code_ref.as_deref() {
                    Some(reference) => secret_get(reference).await.map_err(persistence_failure)?,
                    None => None,
                };
                let response = if let Some(code) = code {
                    // Recovery deletion is retry-safe even after participant revocation or a lost DELETE response.
                    self.http
                        .request(
                            Method::POST,
                            "/deletions",
                            None,
                            Some(&json!({"deletionCode": code, "requestId": control.request_id})),
                            Some(&control.request_id),
                        )
                        .await?
                } else {
                    let token = secret_get(state.credential_ref.as_deref().ok_or_else(|| {
                        Failure::local("Deletion ownership credential is missing")
                    })?)
                    .await
                    .map_err(persistence_failure)?
                    .ok_or_else(|| Failure::local("Deletion ownership credential is missing"))?;
                    self.http
                        .request(
                            Method::DELETE,
                            "/me",
                            Some(&token),
                            None,
                            Some(&control.request_id),
                        )
                        .await?
                };
                let receipt = required_uuid(&response, "receiptId").map_err(protocol_failure)?;
                let token = required_secret(&response, "statusToken").map_err(protocol_failure)?;
                let status = deletion_status(&response)?;
                let reference = state
                    .receipt_token_ref
                    .clone()
                    .ok_or_else(|| Failure::local("Protected receipt destination is missing"))?;
                secret_put(&reference, &token)
                    .await
                    .map_err(persistence_failure)?;
                context
                    .update_state(|s| {
                        s.feedback_program.enabled = false;
                        s.feedback_program.enrollment_status = "deleted".into();
                        s.feedback_program.receipt_id = Some(receipt);
                        s.feedback_program.receipt_status = Some(status);
                        // Keep the control until protected cleanup also succeeds, across crashes/restarts.
                    })
                    .await
                    .map_err(persistence_failure)?;
            }
            self.cleanup_deleted(context).await?;
            return Ok(());
        }
        let token = secret_get(
            state
                .credential_ref
                .as_deref()
                .ok_or_else(|| Failure::local("Feedback credential is missing"))?,
        )
        .await
        .map_err(persistence_failure)?
        .ok_or_else(|| Failure::local("Feedback credential is missing"))?;
        let (version, body) = consent_request(&control);
        let response = self
            .http
            .versioned(
                version,
                Method::PUT,
                "/me/consent",
                Some(&token),
                Some(&body),
                Some(&control.request_id),
            )
            .await?;
        let (epoch, accepted_at) = consent_acknowledgement(&response, &control)?;
        let keep_journals = state.enabled
            && control.enabled
            && !control.withdraw_after_acknowledgement
            && !self.withdrawal.borrow().requested;
        if keep_journals {
            // Never replace an unreadable historical spool with an empty in-memory one.
            let _ = self.initialize(context).await;
            let mut rt = self.runtime.lock().await;
            if rt.initialized && rt.storage_ok {
                let mut next = rt.outbox.clone();
                for j in next.sessions.values_mut() {
                    j.rotate_epoch(epoch);
                }
                self.commit(&mut rt, next)
                    .await
                    .map_err(persistence_failure)?;
            }
        } else {
            self.clear_outbox().await.map_err(persistence_failure)?;
        }
        context
            .update_state(|s| {
                let feedback = &mut s.feedback_program;
                let withdrawing = control.enabled
                    && (control.withdraw_after_acknowledgement
                        || self.withdrawal.borrow().requested);
                if let Some(at) = accepted_at {
                    feedback.privacy_version = Some(CURRENT_POLICY_VERSION.into());
                    feedback.terms_version = Some(CURRENT_POLICY_VERSION.into());
                    feedback.consented_at = Some(at);
                    feedback.v2_participation_accepted = true;
                    feedback.collection_paused = false;
                }
                feedback.consent_epoch = epoch;
                feedback.enabled = control.enabled && !withdrawing;
                feedback.optional_context_enabled =
                    control.optional_context_enabled && !withdrawing;
                feedback.pending_control_action = withdrawing.then(|| withdraw_control(epoch));
            })
            .await
            .map_err(persistence_failure)?;
        let mut rt = self.runtime.lock().await;
        rt.authorized = true;
        rt.status = None;
        // Rejoining never repopulates old rentals. Only begin_rental can create a new journal.
        rt.initialized = true;
        self.stopped.store(
            !control.enabled
                || control.withdraw_after_acknowledgement
                || self.withdrawal.borrow().requested
                || !rt.storage_ok,
            Ordering::SeqCst,
        );
        drop(rt);
        self.publish_local_permission(&context.load_state().await.feedback_program);
        Ok(())
    }
    async fn cleanup_deleted(&self, context: &AppContext) -> Result<(), Failure> {
        let state = context.load_state().await.feedback_program;
        self.clear_outbox().await.map_err(persistence_failure)?;
        for reference in [
            &state.credential_ref,
            &state.deletion_code_ref,
            &state.enrollment_proof_ref,
        ]
        .into_iter()
        .flatten()
        {
            secret_delete(reference)
                .await
                .map_err(persistence_failure)?;
        }
        context
            .update_state(|s| {
                let f = &mut s.feedback_program;
                f.credential_ref = None;
                f.deletion_code_ref = None;
                f.enrollment_proof_ref = None;
                f.enrollment_request_id = None;
                f.enrollment_started_at = None;
                f.user_id = None;
                f.installation_id = None;
                f.optional_context_enabled = false;
                f.pending_control_action = None;
                for server in &mut s.provisioned_servers {
                    server.feedback_session_id = None;
                    server.feedback_journal_ref = None;
                }
                s.instance.feedback_session_id = None;
                s.instance.feedback_journal_ref = None;
            })
            .await
            .map_err(persistence_failure)?;
        self.runtime.lock().await.authorized = false;
        Ok(())
    }
    async fn poll_receipt(&self, context: &AppContext) -> Result<(), Failure> {
        let state = context.load_state().await.feedback_program;
        let (Some(receipt), Some(reference)) = (&state.receipt_id, &state.receipt_token_ref) else {
            return Ok(());
        };
        if state.receipt_status.as_deref() == Some("completed") {
            return Ok(());
        }
        let token = secret_get(reference)
            .await
            .map_err(persistence_failure)?
            .ok_or_else(|| Failure::local("Protected deletion status capability is missing"))?;
        let response = self
            .http
            .request(
                Method::GET,
                &format!("/deletions/{receipt}"),
                Some(&token),
                None,
                None,
            )
            .await?;
        let status = deletion_status(&response)?;
        context
            .update_state(|s| s.feedback_program.receipt_status = Some(status))
            .await
            .map_err(persistence_failure)?;
        Ok(())
    }

    async fn deliver(&self, context: &AppContext) -> Result<(), Failure> {
        let state = context.load_state().await.feedback_program;
        if let Some(control) = state.pending_control_action {
            return self.synchronize_control(context, control).await;
        }
        if state.enrollment_status == "pending" && state.enrollment_proof_ref.is_some() {
            self.finish_enrollment(context).await?;
            self.initialize(context)
                .await
                .map_err(persistence_failure)?;
            return Ok(());
        }
        if state.receipt_id.is_some() {
            return self.poll_receipt(context).await;
        }
        if state.enabled && self.runtime.lock().await.last_notices.elapsed() >= UPLOAD_INTERVAL {
            // The previously accepted enrollment is the permission for this foreground/background refresh.
            // A timeout does not pause local measurement; only a valid explicit pause does.
            self.refresh_collection_pause(context, &state).await.map_err(|_| Failure { message: "Feedback availability refresh failed; local consented measurements remain queued".into(), status: None, retryable: true, retry_after: None })?;
            self.runtime.lock().await.last_notices = Instant::now();
        }
        let state = context.load_state().await.feedback_program;
        {
            let mut rt = self.runtime.lock().await;
            let mut next = rt.outbox.clone();
            if next.prune() {
                self.commit(&mut rt, next)
                    .await
                    .map_err(persistence_failure)?;
                rt.status = Some("Expired feedback is no longer queued".into());
            }
        }
        let mut jobs = {
            let rt = self.runtime.lock().await;
            if !self.permits(&state, &rt) || rt.last_upload.elapsed() < UPLOAD_INTERVAL {
                return Ok(());
            }
            rt.outbox
                .sessions
                .values()
                .filter(|j| {
                    !j.rejected
                        && j.matches_authority(state.consent_epoch, state.consented_at.as_deref())
                        && (j.api_version() == ApiVersion::V1 || state.rental_enrollment())
                        && j.snapshot().is_some()
                })
                .cloned()
                .collect::<Vec<_>>()
        };
        jobs.sort_by_key(|j| j.api_version() == ApiVersion::V2);
        let mut runtime_sessions = Vec::new();
        for j in jobs.into_iter().take(MAX_SESSIONS) {
            if j.api_version() == ApiVersion::V2 {
                runtime_sessions.push(j.session_id.clone());
            }
            if j.revision > j.acknowledged_revision {
                let access = match j.api_version() {
                    ApiVersion::V1 => ParticipantAccess::Legacy(Some(j.consent_epoch)),
                    ApiVersion::V2 => ParticipantAccess::RuntimeWrite(&j),
                };
                let response = self
                    .participant(
                        context,
                        Method::PUT,
                        &format!("/sessions/{}", j.session_id),
                        j.snapshot().as_ref(),
                        access,
                        None,
                    )
                    .await;
                match response {
                    Ok(value) if j.acknowledges_snapshot(&value) => {
                        let mut rt = self.runtime.lock().await;
                        let mut next = rt.outbox.clone();
                        if let Some(current) = next.sessions.get_mut(&j.session_id) {
                            current.acknowledged_revision =
                                current.acknowledged_revision.max(j.revision);
                        }
                        self.commit(&mut rt, next)
                            .await
                            .map_err(persistence_failure)?;
                    }
                    Ok(_) => {
                        return Err(Failure::local(
                            "Feedback session acknowledgement does not match the saved snapshot",
                        ))
                    }
                    Err(failure) => {
                        self.reject_permanent(&j.session_id, false, &failure).await;
                        return Err(failure);
                    }
                }
            }
            if j.lifecycle.destroyed_at.is_some() && j.review_eligible() {
                if let Some(review) = j
                    .review
                    .as_ref()
                    .filter(|r| !r.rejected && r.revision > r.acknowledged_revision)
                {
                    let path = format!("/sessions/{}/review", j.session_id);
                    let response = if review.score.is_none() && review.comment.is_none() {
                        self.participant(
                            context,
                            Method::DELETE,
                            &path,
                            None,
                            ParticipantAccess::Legacy(Some(j.consent_epoch)),
                            Some(review.revision),
                        )
                        .await
                    } else {
                        self.participant(context, Method::PUT, &path, Some(&json!({"revision": review.revision, "score": review.score, "comment": review.comment})), ParticipantAccess::Legacy(Some(j.consent_epoch)), None).await
                    };
                    match response {
                        Ok(value)
                            if value["reviewRevision"]
                                .as_u64()
                                .or_else(|| value["revision"].as_u64())
                                == Some(review.revision) =>
                        {
                            let mut rt = self.runtime.lock().await;
                            let mut next = rt.outbox.clone();
                            if let Some(current) = next
                                .sessions
                                .get_mut(&j.session_id)
                                .and_then(|j| j.review.as_mut())
                            {
                                if current.revision == review.revision {
                                    current.acknowledged_revision = review.revision;
                                }
                            }
                            self.commit(&mut rt, next)
                                .await
                                .map_err(persistence_failure)?;
                        }
                        Ok(_) => {
                            return Err(Failure::local(
                                "Review acknowledgement has the wrong revision",
                            ))
                        }
                        Err(failure) => {
                            self.reject_permanent(&j.session_id, true, &failure).await;
                            return Err(failure);
                        }
                    }
                }
            }
        }
        let mut remaining = MAX_CAPABILITY_UPLOADS_PER_PASS;
        for session_id in runtime_sessions {
            while remaining > 0 && self.deliver_capability(context, &session_id).await? {
                remaining -= 1;
            }
        }
        self.runtime.lock().await.last_upload = Instant::now();
        Ok(())
    }

    async fn deliver_capability(
        &self,
        context: &AppContext,
        session_id: &str,
    ) -> Result<bool, Failure> {
        let Some(now) = capability::now_ms() else {
            return Ok(false);
        };
        let job = self
            .runtime
            .lock()
            .await
            .outbox
            .sessions
            .get(session_id)
            .and_then(|j| j.next_capability(now))
            .map(|(record, verdict)| (record.clone(), verdict));
        let Some((record, verdict)) = job else {
            return Ok(false);
        };
        let body = serde_json::to_value(&record.report)
            .map_err(|_| Failure::local("Could not encode the saved feedback probe"))?;
        let path = format!("/sessions/{session_id}/capabilities/{}", record.id());
        let response = self
            .participant(
                context,
                Method::PUT,
                &path,
                Some(&body),
                ParticipantAccess::RuntimeCapability {
                    session_id,
                    record: &record,
                },
                None,
            )
            .await;
        let rejection = match response {
            Ok(reply) if record.acknowledges(session_id, verdict, &reply) => None,
            Ok(_) => {
                return Err(Failure::local(
                    "Feedback probe acknowledgement does not match the saved report",
                ))
            }
            // The latest journal or authority may have changed during credential verification.
            Err(failure) if failure.status.is_none() && !failure.retryable => return Ok(false),
            Err(failure) if !failure.retryable && !matches!(failure.status, Some(401 | 403)) => {
                Some(failure.message)
            }
            Err(failure) => return Err(failure),
        };
        let mut rt = self.runtime.lock().await;
        let mut next = rt.outbox.clone();
        if next
            .sessions
            .get_mut(session_id)
            .is_some_and(|j| j.finish_capability(&record))
        {
            self.commit(&mut rt, next)
                .await
                .map_err(persistence_failure)?;
            if let Some(message) = rejection {
                rt.status = Some(message);
            }
        }
        Ok(true)
    }

    async fn reject_permanent(&self, session: &str, review: bool, failure: &Failure) {
        if failure.retryable
            || failure.status.is_none()
            || matches!(failure.status, Some(401 | 403))
        {
            return;
        }
        let mut rt = self.runtime.lock().await;
        let mut next = rt.outbox.clone();
        if let Some(j) = next.sessions.get_mut(session) {
            if review {
                if let Some(r) = &mut j.review {
                    r.rejected = true;
                }
            } else {
                j.rejected = true;
            }
        }
        let _ = self.commit(&mut rt, next).await;
    }
    async fn defer(&self, failure: &Failure) {
        let mut rt = self.runtime.lock().await;
        rt.status = Some(failure.message.clone());
        rt.attempts = rt.attempts.saturating_add(1);
        let delay = if failure.retryable {
            Duration::from_secs(
                (5_u64 * (1_u64 << rt.attempts.min(8))).min(900)
                    + u64::from(rand::random::<u8>() % 5),
            )
        } else {
            Duration::from_secs(900)
        };
        rt.next_attempt = Instant::now() + failure.retry_after.unwrap_or(delay).max(delay);
    }

    pub async fn foreground(&self, context: &AppContext) {
        if self.initialize(context).await.is_err() {
            self.stop_now();
        }
        let mut rt = self.runtime.lock().await;
        // Never bypass Retry-After just because a window regains focus.
        if rt.attempts == 0 {
            rt.next_attempt = Instant::now();
        }
    }
    pub fn start(app: AppHandle, context: AppContext) {
        let sampling_app = app.clone();
        let sampling_context = context.clone();
        tauri::async_runtime::spawn(async move {
            let mut tick = tokio::time::interval(Duration::from_millis(250));
            tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            let mut previous = (Instant::now(), Utc::now());
            loop {
                tick.tick().await;
                let now = (Instant::now(), Utc::now());
                let wall = now.1.signed_duration_since(previous.1).num_milliseconds();
                let mono = now.0.saturating_duration_since(previous.0).as_millis() as i64;
                if mono > 3_000 || (wall - mono).abs() > 3_000 {
                    sampling_context.feedback.observation_gap().await;
                }
                previous = now;
                sample_runtime(&sampling_app, &sampling_context).await;
                if sampling_context
                    .feedback
                    .runtime
                    .lock()
                    .await
                    .last_checkpoint
                    .elapsed()
                    >= CHECKPOINT_INTERVAL
                {
                    sampling_context.feedback.checkpoint(false).await;
                }
            }
        });
        tauri::async_runtime::spawn(async move {
            context.feedback.foreground(&context).await;
            let mut tick = tokio::time::interval(Duration::from_secs(1));
            tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            loop {
                tick.tick().await;
                let service = &context.feedback;
                if service.runtime.lock().await.last_checkpoint.elapsed() >= CHECKPOINT_INTERVAL {
                    service.checkpoint(false).await;
                }
                let Some(_operation) = service.operation.try_lock().ok() else {
                    continue;
                };
                {
                    let rt = service.runtime.lock().await;
                    if rt.next_attempt > Instant::now() || rt.control_blocked {
                        continue;
                    }
                }
                let state = context.load_state().await.feedback_program;
                if !service.http.configured()
                    || !Self::supported()
                    || (!state.enabled
                        && state.pending_control_action.is_none()
                        && state.enrollment_proof_ref.is_none()
                        && (state.receipt_id.is_none()
                            || state.receipt_status.as_deref() == Some("completed")))
                {
                    continue;
                }
                match service.deliver(&context).await {
                    Ok(()) => {
                        let mut rt = service.runtime.lock().await;
                        rt.attempts = 0;
                        rt.next_attempt = Instant::now()
                            + if state.receipt_id.is_some() {
                                Duration::from_secs(60)
                            } else {
                                Duration::from_secs(1)
                            };
                    }
                    Err(failure) => {
                        if !failure.retryable
                            && (state.pending_control_action.is_some()
                                || state.enrollment_proof_ref.is_some())
                        {
                            service.runtime.lock().await.control_blocked = true;
                        }
                        service.defer(&failure).await;
                    }
                }
            }
        });
    }
}

fn checkpoint_accumulators(rt: &Runtime) -> Option<Outbox> {
    let mut next = rt.outbox.clone();
    let mut changed = false;
    for (id, accumulator) in &rt.accumulators {
        if let Some(j) = next.sessions.get_mut(id) {
            if j.jitter_buckets != accumulator.buckets() {
                j.jitter_buckets = accumulator.buckets().to_vec();
                j.revision += 1;
                changed = true;
            }
        }
    }
    changed.then_some(next)
}

/// Bounded waiting on native hooks, not cancellation of a half-written journal.
/// A slow disk task may finish later; the provider operation is never held hostage to it.
pub async fn native_task<T: Send + 'static>(
    future: impl Future<Output = T> + Send + 'static,
) -> Option<T> {
    let task = tokio::spawn(future);
    tokio::time::timeout(Duration::from_millis(500), task)
        .await
        .ok()
        .and_then(Result::ok)
}
pub async fn observe_persisted_state(context: AppContext, state: PersistedAppState) {
    if !context.feedback.locally_running() {
        return;
    }
    let _ = native_task(async move {
        context.feedback.observe_state(&state).await;
    })
    .await;
}
pub async fn sample_runtime(app: &AppHandle, context: &AppContext) {
    if !context.feedback.locally_running() {
        return;
    }
    let moonlight = app.state::<crate::moonlight::composition::MoonlightManager>();
    let stats = moonlight.runtime.latest_statistics();
    let instance = stats
        .active_host_id
        .as_deref()
        .and_then(|host| host.strip_prefix("instance-"))
        .and_then(|id| id.parse::<u64>().ok());
    let current = moonlight
        .active_stream_instance_id
        .lock()
        .ok()
        .and_then(|id| *id);
    let valid = stats.state == "streaming"
        && stats.sampled_at.elapsed() < FRAME_FRESHNESS
        && instance.is_some()
        && instance == current;
    context
        .feedback
        .observe_runtime(
            context,
            instance,
            stats.session_generation,
            valid,
            stats.feedback_video_frame_count,
        )
        .await;
}
pub async fn before_teardown(app: &AppHandle, context: &AppContext) {
    if !context.feedback.locally_running() {
        return;
    }
    let app = app.clone();
    let context = context.clone();
    let _ = native_task(async move {
        sample_runtime(&app, &context).await;
        context.feedback.checkpoint(true).await;
    })
    .await;
}
pub fn route_for(state: &PersistedAppState, instance: u64) -> RouteMode {
    match state
        .provisioned_servers
        .iter()
        .find(|s| s.instance_id == instance)
        .and_then(|s| s.network.active_transport)
    {
        Some(TransportKind::Direct) => RouteMode::Direct,
        Some(TransportKind::CloudflareTurn) => RouteMode::Relay,
        _ => RouteMode::Mixed,
    }
}

fn input(message: &str) -> AppError {
    AppError::Command(message.into())
}
fn as_app_error(failure: Failure) -> AppError {
    input(&failure.message)
}
fn protocol_failure(_: AppError) -> Failure {
    Failure::local("Feedback returned an incomplete or invalid acknowledgement")
}
fn persistence_failure(_: AppError) -> Failure {
    Failure { message: "Feedback protected or durable storage is unavailable; pending control is retained for recovery".into(), status: None, retryable: true, retry_after: None }
}
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct DurableFeedback {
    version: u32,
    feedback_program: FeedbackProgramState,
}

fn durable_feedback(bytes: &[u8], expected_version: u32) -> Option<FeedbackProgramState> {
    let state: DurableFeedback = serde_json::from_slice(bytes).ok()?;
    (state.version == expected_version).then(|| state.feedback_program.validated())
}

async fn rental_credentials_readable(state: &FeedbackProgramState) -> bool {
    rental_credentials(state).await.is_some()
}

async fn rental_credentials(state: &FeedbackProgramState) -> Option<(String, String)> {
    let credential = state.credential_ref.clone()?;
    let deletion = state.deletion_code_ref.clone()?;
    tokio::task::spawn_blocking(move || {
        secure_store::get_current_pair(SECRET_SERVICE, &credential, &deletion)
            .ok()
            .flatten()
            .filter(|(token, code)| token != code && valid_secret(token) && valid_secret(code))
    })
    .await
    .ok()
    .flatten()
}

fn runtime_consent_matches(state: &FeedbackProgramState, rt: &Runtime, journal: &Journal) -> bool {
    state.rental_enrollment()
        && rt.outbox.installation_id == state.installation_id
        && journal.api_version() == ApiVersion::V2
        && journal.matches_authority(state.consent_epoch, state.consented_at.as_deref())
}

fn validate_scoped_machine_ids(ids: &[String]) -> AppResult<()> {
    let mut seen = HashSet::new();
    if ids.is_empty()
        || ids.len() > 100
        || ids
            .iter()
            .any(|id| !valid_provider_id(id) || !seen.insert(id))
    {
        return Err(input(
            "Provide between 1 and 100 distinct canonical decimal machine IDs",
        ));
    }
    Ok(())
}

fn ordered_machine_results(ids: &[String], rows: &Value) -> bool {
    rows.as_array().is_some_and(|rows| {
        rows.len() == ids.len()
            && rows
                .iter()
                .zip(ids)
                .all(|(row, id)| row["providerMachineId"].as_str() == Some(id.as_str()))
    })
}

fn new_control(kind: &str, epoch: u64, enabled: bool, optional: bool) -> FeedbackControl {
    FeedbackControl {
        kind: kind.into(),
        request_id: Uuid::new_v4().to_string(),
        expected_epoch: epoch,
        enabled,
        optional_context_enabled: enabled && optional,
        withdraw_after_acknowledgement: false,
    }
}

fn withdraw_control(epoch: u64) -> FeedbackControl {
    new_control("consent", epoch, false, false)
}

fn consent_request(control: &FeedbackControl) -> (ApiVersion, Value) {
    let mut body = json!({"requestId": control.request_id, "expectedEpoch": control.expected_epoch,
        "enabled": control.enabled, "optionalContextEnabled": control.optional_context_enabled});
    let version = if control.is_v2_acceptance() {
        body["privacyVersion"] = json!(CURRENT_POLICY_VERSION);
        body["termsVersion"] = json!(CURRENT_POLICY_VERSION);
        body["participationAccepted"] = json!(true);
        ApiVersion::V2
    } else {
        ApiVersion::V1
    };
    (version, body)
}

fn consent_acknowledgement(
    response: &Value,
    control: &FeedbackControl,
) -> Result<(u64, Option<String>), Failure> {
    let epoch = response["consentEpoch"]
        .as_u64()
        .filter(|n| *n > control.expected_epoch && *n <= MAX_CONSENT_EPOCH)
        .ok_or_else(|| Failure::local("Consent response has no advancing epoch"))?;
    if response["enabled"].as_bool() != Some(control.enabled)
        || response["optionalContextEnabled"].as_bool() != Some(control.optional_context_enabled)
    {
        return Err(Failure::local(
            "Consent response does not acknowledge the saved choice",
        ));
    }
    let accepted_at = control
        .is_v2_acceptance()
        .then(|| accepted_timestamp(response, ApiVersion::V2))
        .transpose()?;
    Ok((epoch, accepted_at))
}

fn new_reference() -> String {
    format!("secure-store://feedback/{}", Uuid::new_v4())
}
async fn secret_get(reference: &str) -> AppResult<Option<String>> {
    if !crate::models::feedback::valid_reference(reference) {
        return Err(input("Invalid protected feedback reference"));
    }
    let reference = reference.to_string();
    tokio::task::spawn_blocking(move || secure_store::get(SECRET_SERVICE, &reference))
        .await
        .map_err(|_| input("Protected feedback store task failed"))?
}
async fn secret_put(reference: &str, value: &str) -> AppResult<()> {
    if !crate::models::feedback::valid_reference(reference) {
        return Err(input("Invalid protected feedback reference"));
    }
    let reference = reference.to_string();
    let value = value.to_string();
    tokio::task::spawn_blocking(move || secure_store::put(SECRET_SERVICE, &reference, &value))
        .await
        .map_err(|_| input("Protected feedback store task failed"))?
}
async fn secret_put_pair(a: &str, av: &str, b: &str, bv: &str) -> AppResult<()> {
    if !crate::models::feedback::valid_reference(a) || !crate::models::feedback::valid_reference(b)
    {
        return Err(input("Invalid protected feedback reference"));
    }
    let values = BTreeMap::from([
        (a.to_string(), Some(av.to_string())),
        (b.to_string(), Some(bv.to_string())),
    ]);
    tokio::task::spawn_blocking(move || secure_store::update(SECRET_SERVICE, &values))
        .await
        .map_err(|_| input("Protected feedback store task failed"))?
}
async fn secret_delete(reference: &str) -> AppResult<()> {
    if !crate::models::feedback::valid_reference(reference) {
        return Err(input("Invalid protected feedback reference"));
    }
    let reference = reference.to_string();
    tokio::task::spawn_blocking(move || secure_store::delete(SECRET_SERVICE, &reference))
        .await
        .map_err(|_| input("Protected feedback cleanup task failed"))?
}
async fn pending_enrollment(
    state: &FeedbackProgramState,
) -> AppResult<(String, EnrollmentRequest)> {
    let start = state
        .enrollment_started_at
        .as_deref()
        .and_then(|at| chrono::DateTime::parse_from_rfc3339(at).ok())
        .ok_or_else(|| input("Enrollment recovery timestamp is invalid"))?;
    let age = Utc::now().timestamp() - start.timestamp();
    if !(0..24 * 60 * 60).contains(&age) {
        return Err(input("Enrollment recovery expires after 24 hours"));
    }
    if state
        .enrollment_request_id
        .as_deref()
        .is_none_or(|id| Uuid::parse_str(id).is_err())
        || state
            .installation_id
            .as_deref()
            .is_none_or(|id| Uuid::parse_str(id).is_err())
    {
        return Err(input("Enrollment recovery identity is invalid"));
    }
    let protected = secret_get(
        state
            .enrollment_proof_ref
            .as_deref()
            .ok_or_else(|| input("Enrollment proof reference is missing"))?,
    )
    .await?
    .ok_or_else(|| input("Enrollment proof is missing"))?;
    let saved: Value =
        serde_json::from_str(&protected).map_err(|_| input("Enrollment proof is invalid"))?;
    let proof = saved["proof"]
        .as_str()
        .filter(|proof| {
            URL_SAFE_NO_PAD
                .decode(proof)
                .is_ok_and(|bytes| bytes.len() == 32)
        })
        .ok_or_else(|| input("Enrollment proof is invalid"))?
        .to_string();
    let request = serde_json::from_value(saved["request"].clone())
        .map_err(|_| input("Enrollment choices could not be recovered"))?;
    Ok((proof, request))
}
fn required_uuid(value: &Value, key: &str) -> AppResult<String> {
    value[key]
        .as_str()
        .filter(|v| Uuid::parse_str(v).is_ok())
        .map(str::to_string)
        .ok_or_else(|| input("Feedback returned an invalid identifier"))
}
fn valid_secret(value: &str) -> bool {
    value.len() >= 32
        && value.len() <= 2_048
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}
fn required_secret(value: &Value, key: &str) -> AppResult<String> {
    value[key]
        .as_str()
        .filter(|v| valid_secret(v))
        .map(str::to_string)
        .ok_or_else(|| input("Feedback returned an invalid protected credential"))
}
fn deletion_status(value: &Value) -> Result<String, Failure> {
    value["status"]
        .as_str()
        .filter(|v| matches!(*v, "pending" | "completed"))
        .map(str::to_string)
        .ok_or_else(|| Failure::local("Deletion returned an invalid status"))
}
fn policy_version(api: ApiVersion) -> &'static str {
    match api {
        ApiVersion::V1 => LEGACY_POLICY_VERSION,
        ApiVersion::V2 => CURRENT_POLICY_VERSION,
    }
}

fn enrollment_api(request: &EnrollmentRequest) -> Option<ApiVersion> {
    [ApiVersion::V1, ApiVersion::V2]
        .into_iter()
        .find(|&version| {
            request.participation_accepted
                && request.privacy_version == policy_version(version)
                && request.terms_version == policy_version(version)
        })
}

fn acknowledged_policy(value: &Value, version: ApiVersion) -> bool {
    value["privacyVersion"].as_str() == Some(policy_version(version))
        && value["termsVersion"].as_str() == Some(policy_version(version))
}

fn accepted_timestamp(response: &Value, version: ApiVersion) -> Result<String, Failure> {
    if !acknowledged_policy(response, version) {
        return Err(Failure::local(
            "The service acknowledged different feedback policies",
        ));
    }
    response["consentedAt"]
        .as_str()
        .filter(|at| chrono::DateTime::parse_from_rfc3339(at).is_ok())
        .map(str::to_string)
        .ok_or_else(|| Failure::local("The service returned an invalid consent timestamp"))
}

fn enrollment_available(document: &Value) -> bool {
    document["available"].as_bool() == Some(true)
        && document["collectionPaused"].as_bool() == Some(false)
}

fn validate_program(document: &Value, version: ApiVersion) -> AppResult<()> {
    let schema = match version {
        ApiVersion::V1 => 1,
        ApiVersion::V2 => 2,
    };
    if document["schemaVersion"].as_u64() != Some(schema)
        || !acknowledged_policy(document, version)
        || !document["available"].is_boolean()
        || !document["collectionPaused"].is_boolean()
        || !document["metrics"].is_array()
        || document["disclosure"]
            .as_str()
            .is_none_or(|s| s.trim().is_empty())
    {
        return Err(input("Feedback notices are incomplete or unsupported"));
    }
    if document["available"].as_bool() == Some(true)
        && (document["contact"]
            .as_str()
            .is_none_or(|s| s.trim().is_empty())
            || ["privacyUrl", "termsUrl", "deletionUrl"].iter().any(|key| {
                document[key]
                    .as_str()
                    .and_then(|s| Url::parse(s).ok())
                    .is_none_or(|url| {
                        url.scheme() != "https"
                            || url.host_str().is_none()
                            || !url.username().is_empty()
                            || url.password().is_some()
                    })
            }))
    {
        return Err(input(
            "Feedback publication/operator details are not configured",
        ));
    }
    Ok(())
}
fn validate_profile(request: &mut EnrollmentRequest) -> AppResult<()> {
    if !request.optional_context_enabled || request.optional_profile.is_null() {
        request.optional_profile = json!({});
    }
    let profile = request
        .optional_profile
        .as_object_mut()
        .ok_or_else(|| input("Optional profile must be an object"))?;
    for (key, value) in profile.iter_mut() {
        let max = match key.as_str() {
            "country" => 2,
            "region" => 80,
            "connectionCategory" | "bandwidthTier" => 32,
            _ => return Err(input("Unsupported optional profile field")),
        };
        if value.is_null() {
            continue;
        }
        let text = value
            .as_str()
            .ok_or_else(|| input("Optional profile values must be text or null"))?
            .trim();
        if text.chars().count() > max
            || text.chars().any(char::is_control)
            || (key == "country"
                && !text.is_empty()
                && (text.len() != 2 || !text.bytes().all(|b| b.is_ascii_uppercase())))
        {
            return Err(input("Invalid optional profile value"));
        }
        *value = if text.is_empty() {
            Value::Null
        } else {
            Value::String(text.to_string())
        };
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn default_is_off_and_an_enabled_bit_alone_never_authorizes() {
        let service = FeedbackProgramService::new(std::path::Path::new("state.json"));
        let mut state = FeedbackProgramState::default();
        state.enabled = true;
        assert!(!service.permits(&state, &Runtime::default()));
    }
    #[test]
    fn optional_profile_is_allowlisted_and_blank_is_valid() {
        let mut request = EnrollmentRequest {
            privacy_version: "1".into(),
            terms_version: "1".into(),
            participation_accepted: true,
            optional_context_enabled: true,
            optional_profile: json!({"country": "", "region": "", "connectionCategory": "fiber"}),
        };
        validate_profile(&mut request).unwrap();
        assert!(request.optional_profile["country"].is_null());
        request.optional_profile = json!({"ssid": "sensitive"});
        assert!(validate_profile(&mut request).is_err());
        request.optional_context_enabled = false;
        validate_profile(&mut request).unwrap();
        assert_eq!(request.optional_profile, json!({}));
    }
    #[test]
    fn public_notices_can_be_unavailable_without_invented_contact_or_domain() {
        let document = json!({"schemaVersion":1,"available":false,"collectionPaused":true,"privacyVersion":"1","termsVersion":"1","disclosure":"Not published","metrics":[],"contact":null});
        assert!(validate_program(&document, ApiVersion::V1).is_ok());
        assert!(validate_program(&document, ApiVersion::V2).is_err());
        let mut available = document;
        available["schemaVersion"] = json!(2);
        available["privacyVersion"] = json!("2");
        assert!(validate_program(&available, ApiVersion::V2).is_err());
        available["termsVersion"] = json!("2");
        assert!(validate_program(&available, ApiVersion::V2).is_ok());
        assert!(!enrollment_available(&available));
        available["available"] = json!(true);
        assert!(validate_program(&available, ApiVersion::V2).is_err());
    }

    #[test]
    fn prior_proof_replays_only_under_its_original_contract() {
        let mut request = EnrollmentRequest {
            privacy_version: "1".into(),
            terms_version: "1".into(),
            participation_accepted: true,
            optional_context_enabled: false,
            optional_profile: json!({}),
        };
        assert_eq!(enrollment_api(&request), Some(ApiVersion::V1));
        request.terms_version = "2".into();
        assert_eq!(enrollment_api(&request), None);
        request.privacy_version = "2".into();
        assert_eq!(enrollment_api(&request), Some(ApiVersion::V2));
        request.participation_accepted = false;
        assert_eq!(enrollment_api(&request), None);
    }

    #[test]
    fn acceptance_requires_v2_ack_while_withdrawal_and_scope_use_unmodified_v1() {
        let accept = new_control("accept_v2", 8, true, false);
        let (version, body) = consent_request(&accept);
        assert_eq!(version, ApiVersion::V2);
        assert_eq!(
            body,
            json!({"requestId": accept.request_id, "expectedEpoch": 8, "enabled": true,
            "optionalContextEnabled": false, "privacyVersion": "2", "termsVersion": "2", "participationAccepted": true})
        );
        let mut response =
            json!({"consentEpoch": 9, "enabled": true, "optionalContextEnabled": false});
        assert!(consent_acknowledgement(&response, &accept).is_err());
        response["privacyVersion"] = json!("2");
        response["termsVersion"] = json!("2");
        assert!(consent_acknowledgement(&response, &accept).is_err());
        response["consentedAt"] = json!("2026-12-02T12:00:00Z");
        assert_eq!(
            consent_acknowledgement(&response, &accept).unwrap(),
            (9, Some("2026-12-02T12:00:00Z".into()))
        );
        for control in [withdraw_control(8), new_control("consent", 8, true, true)] {
            let (version, body) = consent_request(&control);
            assert_eq!(version, ApiVersion::V1);
            assert_eq!(
                body,
                json!({"requestId": control.request_id, "expectedEpoch": 8,
                "enabled": control.enabled, "optionalContextEnabled": control.optional_context_enabled})
            );
            let reply = json!({"consentEpoch": 9, "enabled": control.enabled, "optionalContextEnabled": control.optional_context_enabled});
            assert_eq!(
                consent_acknowledgement(&reply, &control).unwrap(),
                (9, None)
            );
        }
    }

    #[tokio::test]
    async fn rental_gate_checks_durable_state_and_credentials_without_the_collector_or_api() {
        use crate::services::{app_config::AppConfig, state_store::JsonStateStore};
        use std::sync::Arc;

        let config = AppConfig::default();
        let path = std::env::temp_dir().join(format!("feedback-gate-{}.json", Uuid::new_v4()));
        let snapshot = PersistedAppState {
            version: config.state_schema_version,
            feedback_program: FeedbackProgramState {
                enabled: true,
                enrollment_status: "enrolled".into(),
                installation_id: Some(Uuid::new_v4().to_string()),
                user_id: Some(Uuid::new_v4().to_string()),
                credential_ref: Some(new_reference()),
                deletion_code_ref: Some(new_reference()),
                consent_epoch: 3,
                privacy_version: Some(CURRENT_POLICY_VERSION.into()),
                terms_version: Some(CURRENT_POLICY_VERSION.into()),
                consented_at: Some("2026-12-02T12:00:00Z".into()),
                v2_participation_accepted: true,
                collection_paused: true,
                ..Default::default()
            },
            ..Default::default()
        };
        let file = serde_json::to_vec(&snapshot).unwrap();
        let store = Arc::new(JsonStateStore::new(
            path.clone(),
            config.state_schema_version,
        ));
        let context = AppContext::new(config, store, snapshot);
        let service = &context.feedback;
        let readable = async |_: &FeedbackProgramState| true;
        assert!(matches!(
            service.check_rental_enrollment(&context, readable).await,
            RentalEnrollment::Unavailable
        ));
        tokio::fs::write(&path, &file).await.unwrap();
        assert!(!service.locally_running());
        assert!(matches!(
            service.check_rental_enrollment(&context, readable).await,
            RentalEnrollment::Ready
        ));
        let locked = async |_: &FeedbackProgramState| false;
        assert!(matches!(
            service.check_rental_enrollment(&context, locked).await,
            RentalEnrollment::Unavailable
        ));
        let corrupt_during_read = async |_: &FeedbackProgramState| {
            tokio::fs::write(&path, b"corrupt").await.unwrap();
            true
        };
        assert!(matches!(
            service
                .check_rental_enrollment(&context, corrupt_during_read)
                .await,
            RentalEnrollment::Unavailable
        ));
        tokio::fs::write(&path, &file).await.unwrap();
        let withdrawal = async |_: &FeedbackProgramState| {
            service.request_withdrawal();
            true
        };
        assert!(!matches!(
            service.check_rental_enrollment(&context, withdrawal).await,
            RentalEnrollment::Ready
        ));
        assert_eq!(tokio::fs::read(&path).await.unwrap(), file);
        tokio::fs::remove_file(path).await.unwrap();
    }

    #[test]
    fn authority_read_rejects_missing_malformed_and_future_state() {
        assert!(durable_feedback(b"not JSON", 5).is_none());
        assert!(durable_feedback(br#"{"version":5}"#, 5).is_none());
        assert!(durable_feedback(br#"{"version":6,"feedbackProgram":null}"#, 5).is_none());
        let off = FeedbackProgramState::default();
        let body = serde_json::to_vec(&json!({"version":5,"feedbackProgram": off})).unwrap();
        assert_eq!(durable_feedback(&body, 5), Some(off));
        assert!(durable_feedback(&body, 4).is_none());
    }
}
