//! Recover a possibly accepted paid request before another is allowed. This is
//! provider safety state, independent of feedback enrollment or journal health.
use super::{
    app_context::AppContext,
    feedback::native_task,
    runtime_backend,
    vast_api::{VastApiClient, DOCKER_STORAGE_MAX_GB, DOCKER_STORAGE_MIN_GB},
};
use crate::{
    errors::{AppError, AppResult},
    models::{
        app_state::{
            normalize_docker_template_hash, ExecutionBackend, OfferCandidate,
            ProviderCreationAttempt, ProviderLaunchIntent, ProvisionedServerState,
            ServerPreferences,
        },
        vast::VastInstance,
    },
    services::platform_credentials::validate_desktop_username,
};
use sha2::{Digest, Sha256};
use std::sync::atomic::Ordering;
use uuid::Uuid;
pub(super) fn provider_key_fingerprint(key: &str) -> String {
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
        runtime_backend::require_new_rental(offer.execution_backend)?;
        let intent = ProviderLaunchIntent {
            setup_steps: vec![],
            execution_backend: offer.execution_backend,
            template_hash: template_hash.to_owned(),
            storage_gb,
            candidate_key: offer.candidate_key(),
            desktop_username: None,
            docker_test: None,
        };
        Self::prepare_intent(context, offer, provider_key, intent, None).await
    }

    pub(super) async fn prepare_intent(
        context: &AppContext,
        offer: &OfferCandidate,
        provider_key: &str,
        mut launch_intent: ProviderLaunchIntent,
        quoted_preferences: Option<&ServerPreferences>,
    ) -> AppResult<ProviderCreationAttempt> {
        let snapshot = context.load_state().await;
        if snapshot.credentials.vast_api_key != provider_key {
            return Err(AppError::Cancelled);
        }
        validate_desktop_username(&snapshot.credentials.app_username)
            .map_err(AppError::InvalidInput)?;
        if launch_intent
            .desktop_username
            .as_ref()
            .is_some_and(|username| username != &snapshot.credentials.app_username)
        {
            return Err(AppError::InvalidInput(
                "The desktop username changed before creating the rental. Review the username and try again; no paid request was sent.".into(),
            ));
        }
        launch_intent.desktop_username = Some(snapshot.credentials.app_username.clone());
        if snapshot.pending_provider_creation.is_some() {
            return Err(ambiguous());
        }
        require_creation_intent(&launch_intent, quoted_preferences)?;
        if launch_intent.execution_backend != offer.execution_backend
            || launch_intent.candidate_key != offer.candidate_key()
        {
            return Err(AppError::InvalidInput(
                "The rental offer does not match the approved launch intent.".into(),
            ));
        }
        let execution_backend = launch_intent.execution_backend;
        launch_intent.setup_steps = snapshot.custom_setup.for_backend(execution_backend);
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
        let label = if execution_backend == ExecutionBackend::Docker {
            "No Land Docker test"
        } else {
            "Noland Connect"
        };
        let attempt = ProviderCreationAttempt {
            provider_label: format!("{label} {request_id}"),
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
                    && state.custom_setup == snapshot.custom_setup
                    && state.credentials.vast_api_key == provider_key
                    && settings_match(
                        &state.server_preferences,
                        attempt.launch_intent.as_ref().expect("prepared intent"),
                        quoted_preferences,
                    )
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
        Self::submit_intent(context, attempt, Some(env_vars), None).await
    }

    pub(super) async fn submit_intent(
        context: &AppContext,
        attempt: &ProviderCreationAttempt,
        env_vars: Option<serde_json::Value>,
        quoted_preferences: Option<&ServerPreferences>,
    ) -> AppResult<VastInstance> {
        let admission = async {
            let intent = attempt.launch_intent.as_ref().ok_or_else(ambiguous)?;
            require_creation_intent(intent, quoted_preferences)?;
            let state = context.load_state().await;
            if context.cancel_requested.load(Ordering::SeqCst)
                || context.quit_rental_cleanup.load(Ordering::SeqCst)
            {
                return Err(AppError::Cancelled);
            }
            if state.pending_provider_creation.as_ref() != Some(attempt)
                || attempt.confirmed_instance_id.is_some()
                || provider_key_fingerprint(&state.credentials.vast_api_key) != attempt.credential_fingerprint
                || !settings_match(&state.server_preferences, intent, quoted_preferences)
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
                intent,
                &attempt.provider_label,
                env_vars,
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
                    if let Some(intent) = state
                        .pending_provider_creation
                        .take()
                        .and_then(|a| a.launch_intent)
                    {
                        if let Some(server) = state
                            .provisioned_servers
                            .iter_mut()
                            .find(|s| s.instance_id == instance)
                        {
                            server.setup_steps = intent.setup_steps;
                        }
                    }
                }
            })
            .await?;
        Ok(())
    }

    pub(super) async fn record_docker_test(
        context: &AppContext,
        attempt: &ProviderCreationAttempt,
        instance: &VastInstance,
        recovered: bool,
    ) -> AppResult<()> {
        if instance.has_runtime_metadata()
            && instance.execution_backend() != Some(ExecutionBackend::Docker)
            || matches!((&attempt.machine_id, &instance.machine_id), (Some(expected), Some(actual)) if expected != actual)
        {
            return Err(AppError::Provisioning(format!(
                "Vast accepted rental {}, but its backend or machine does not match the test. Check Rented Servers. No replacement was requested.", instance.id
            )));
        }
        // Hydration can lag the paid response. Keep the confirmed ID in the durable attempt
        // until the owned instance has actually reported its backend.
        if instance.execution_backend() != Some(ExecutionBackend::Docker) {
            return Ok(());
        }
        let desktop_username = attempt
            .launch_intent
            .as_ref()
            .and_then(|intent| intent.desktop_username.clone());
        let mut recorded = false;
        context
            .update_state(|state| {
                if provider_key_fingerprint(&state.credentials.vast_api_key)
                    != attempt.credential_fingerprint
                    || !state
                        .pending_provider_creation
                        .as_ref()
                        .is_some_and(|current| {
                            current.request_id == attempt.request_id
                                && is_docker_test(current)
                                && current
                                    .confirmed_instance_id
                                    .is_none_or(|id| id == instance.id)
                        })
                {
                    return;
                }
                let index = state
                    .provisioned_servers
                    .iter()
                    .position(|record| record.instance_id == instance.id)
                    .unwrap_or_else(|| {
                        state
                            .provisioned_servers
                            .push(ProvisionedServerState::new(instance.id));
                        state.provisioned_servers.len() - 1
                    });
                let record = &mut state.provisioned_servers[index];
                record.execution_backend = Some(ExecutionBackend::Docker);
                if let Some(intent) = &attempt.launch_intent {
                    record.setup_steps.clone_from(&intent.setup_steps);
                }
                if desktop_username.is_some() {
                    record.desktop_username = desktop_username.clone();
                }
                record.offer_id = Some(attempt.offer_id);
                record.machine_id = instance
                    .machine_id
                    .clone()
                    .or_else(|| attempt.machine_id.clone());
                record.status = instance.status.clone();
                record.ssh_host = instance.ssh_host.clone();
                record.ssh_port = instance.ssh_port;
                record.ssh_command = instance.ssh_command.clone();
                record.hourly_price = instance.hourly_price;
                record.compute_hourly_price = instance.compute_hourly_price;
                record.storage_hourly_price = instance.storage_hourly_price;
                record.steps.instance_created = true;
                state.pending_provider_creation = None;
                recorded = true;
            })
            .await?;
        if !recorded {
            return Err(ambiguous());
        }
        let context = context.clone();
        let session = attempt.feedback_session_id.clone();
        let id = instance.id;
        let _ = native_task(async move {
            if recovered {
                context
                    .feedback
                    .confirm_rental_with_recovery(&context, session.as_deref(), id, true)
                    .await;
            }
            context.feedback.attach_references(&context, id).await;
        })
        .await;
        Ok(())
    }

    pub(crate) async fn reconcile_docker_test(
        context: &AppContext,
        owned: &[VastInstance],
        provider_key: &str,
    ) -> AppResult<()> {
        let Ok(guard) = context.orchestration_guard.try_lock() else {
            return Ok(());
        };
        if *guard || context.quit_rental_cleanup.load(Ordering::SeqCst) {
            return Ok(());
        }
        let Some(attempt) = context
            .load_state()
            .await
            .pending_provider_creation
            .filter(is_docker_test)
        else {
            return Ok(());
        };
        if attempt.credential_fingerprint != provider_key_fingerprint(provider_key) {
            return Ok(());
        }
        if let Ok(instance) = match_allocation(owned.iter().cloned(), &attempt) {
            Self::record_docker_test(context, &attempt, &instance, true).await?;
        }
        Ok(())
    }

    pub async fn recover(
        context: &AppContext,
        api: &VastApiClient,
    ) -> AppResult<Option<VastInstance>> {
        let Some(attempt) = context.load_state().await.pending_provider_creation else {
            return Ok(None);
        };
        require_kvm_recovery(&attempt)?;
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
        let desktop_username = attempt
            .launch_intent
            .as_ref()
            .and_then(|intent| intent.desktop_username.clone());
        let recovered = instance.clone();
        context
            .update_state(|state| {
                // Never copy machine/offer identity from whichever rental happened to be active before this one.
                state.instance = Default::default();
                state.instance.instance_id = Some(recovered.id);
                state.instance.execution_backend = recovered.execution_backend();
                state.instance.desktop_username = desktop_username.clone();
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
                if let Some(intent) = &attempt.launch_intent {
                    server.setup_steps.clone_from(&intent.setup_steps);
                }
                if desktop_username.is_some() {
                    server.desktop_username = desktop_username.clone();
                }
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

fn require_creation_intent(
    intent: &ProviderLaunchIntent,
    quoted_preferences: Option<&ServerPreferences>,
) -> AppResult<()> {
    match (&intent.docker_test, quoted_preferences) {
        (None, None) => runtime_backend::require_new_rental(intent.execution_backend),
        (Some(profile), Some(_))
            if intent.execution_backend == ExecutionBackend::Docker
                && profile.approved_hourly_microusd > 0
                && super::vast_api::is_container_launch_mode(&profile.launch_mode) =>
        {
            Ok(())
        }
        _ => Err(AppError::InvalidInput(
            "The approved rental profile is invalid.".into(),
        )),
    }
}

fn settings_match(
    current: &ServerPreferences,
    intent: &ProviderLaunchIntent,
    quoted: Option<&ServerPreferences>,
) -> bool {
    match intent.execution_backend {
        ExecutionBackend::Kvm => {
            current.template_hash == intent.template_hash
                && current.storage_gb == intent.storage_gb
                && quoted.is_none_or(|expected| current == expected)
        }
        ExecutionBackend::Docker => {
            // Docker's approved disk size belongs to this intent, not to the saved defaults.
            quoted == Some(current)
                && normalize_docker_template_hash(&current.docker_template_hash)
                    .is_some_and(|hash| !hash.is_empty() && hash == intent.template_hash)
                && (DOCKER_STORAGE_MIN_GB..=DOCKER_STORAGE_MAX_GB).contains(&intent.storage_gb)
        }
    }
}

pub(crate) fn is_docker_test(attempt: &ProviderCreationAttempt) -> bool {
    attempt
        .launch_intent
        .as_ref()
        .is_some_and(|intent| intent.execution_backend == ExecutionBackend::Docker)
}

pub(crate) fn require_kvm_recovery(attempt: &ProviderCreationAttempt) -> AppResult<()> {
    if is_docker_test(attempt) {
        return Err(AppError::InvalidInput("A Docker test rental is still being reconciled. Check Rented Servers before requesting another rental.".into()));
    }
    Ok(())
}

fn match_allocation(
    instances: impl IntoIterator<Item = VastInstance>,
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
    use crate::services::{
        app_config::AppConfig, app_context::AppContext, state_store::JsonStateStore,
    };
    use serde_json::json;
    use std::{
        collections::VecDeque,
        sync::{Arc, Mutex as StdMutex},
    };
    use tempfile::TempDir;
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        net::{TcpListener, TcpStream},
        task::JoinHandle,
    };

    const FIXTURE_KEY: &str = "synthetic-provider-key";

    struct ScriptedReply {
        status: String,
        body: String,
        close_without_response: bool,
    }

    impl ScriptedReply {
        fn json(status: &str, body: serde_json::Value) -> Self {
            Self {
                status: status.into(),
                body: body.to_string(),
                close_without_response: false,
            }
        }

        fn close() -> Self {
            Self {
                status: String::new(),
                body: String::new(),
                close_without_response: true,
            }
        }
    }

    #[derive(Clone, Debug)]
    struct RecordedRequest {
        method: String,
        path: String,
        body: String,
    }

    struct ScriptedProvider {
        base_url: String,
        requests: Arc<StdMutex<Vec<RecordedRequest>>>,
        task: JoinHandle<()>,
    }

    impl ScriptedProvider {
        async fn start(replies: Vec<ScriptedReply>) -> Self {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let base_url = format!("http://{}", listener.local_addr().unwrap());
            let requests = Arc::new(StdMutex::new(Vec::new()));
            let recorded = requests.clone();
            let replies = Arc::new(StdMutex::new(VecDeque::from(replies)));
            let task = tokio::spawn(async move {
                loop {
                    let Ok((mut stream, _)) = listener.accept().await else {
                        break;
                    };
                    let Some(request) = read_request(&mut stream).await else {
                        continue;
                    };
                    recorded.lock().unwrap().push(request);
                    let reply = replies.lock().unwrap().pop_front().unwrap_or_else(|| {
                        ScriptedReply::json("500 Internal Server Error", json!({}))
                    });
                    if reply.close_without_response {
                        continue;
                    }
                    let response = format!(
                        "HTTP/1.1 {}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        reply.status,
                        reply.body.len(),
                        reply.body,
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

        fn requests(&self) -> Vec<RecordedRequest> {
            self.requests.lock().unwrap().clone()
        }
    }

    impl Drop for ScriptedProvider {
        fn drop(&mut self) {
            self.task.abort();
        }
    }

    async fn read_request(stream: &mut TcpStream) -> Option<RecordedRequest> {
        let mut bytes = Vec::new();
        let header_end = loop {
            if let Some(position) = bytes.windows(4).position(|part| part == b"\r\n\r\n") {
                break position;
            }
            let mut chunk = [0; 4096];
            let count = stream.read(&mut chunk).await.ok()?;
            if count == 0 {
                return None;
            }
            bytes.extend_from_slice(&chunk[..count]);
        };
        let headers = String::from_utf8_lossy(&bytes[..header_end]).into_owned();
        let content_length = headers
            .lines()
            .find_map(|line| {
                let (name, value) = line.split_once(':')?;
                name.eq_ignore_ascii_case("content-length")
                    .then(|| value.trim().parse::<usize>().ok())
                    .flatten()
            })
            .unwrap_or(0);
        let body_start = header_end + 4;
        while bytes.len() < body_start + content_length {
            let mut chunk = [0; 4096];
            let count = stream.read(&mut chunk).await.ok()?;
            if count == 0 {
                return None;
            }
            bytes.extend_from_slice(&chunk[..count]);
        }
        let mut request_line = headers.lines().next()?.split_whitespace();
        let method = request_line.next()?.to_string();
        let path = request_line.next()?.to_string();
        let body =
            String::from_utf8_lossy(&bytes[body_start..body_start + content_length]).to_string();
        Some(RecordedRequest { method, path, body })
    }

    struct TestFixture {
        _root: TempDir,
        context: AppContext,
        provider: ScriptedProvider,
    }

    async fn fixture(replies: Vec<ScriptedReply>) -> TestFixture {
        let root = tempfile::tempdir().unwrap();
        let provider = ScriptedProvider::start(replies).await;
        let config = AppConfig {
            vast_base_url: provider.base_url.clone(),
            ..AppConfig::default()
        };
        let state_path = root.path().join("state.json");
        let store = Arc::new(JsonStateStore::new(state_path, config.state_schema_version));
        let mut state = crate::models::app_state::PersistedAppState::default();
        state.credentials.vast_api_key = FIXTURE_KEY.into();
        state.credentials.app_username = "synthetic-player".into();
        state.server_preferences.storage_gb = 50;
        state.server_preferences.template_hash = "synthetic-kvm-template".into();
        let mut context = AppContext::new(config, store, state);
        context.http_client = reqwest::Client::builder().no_proxy().build().unwrap();
        TestFixture {
            _root: root,
            context,
            provider,
        }
    }

    fn offer(backend: ExecutionBackend) -> OfferCandidate {
        OfferCandidate {
            id: 81,
            candidate_key: String::new(),
            execution_backend: backend,
            machine_id: Some("71".into()),
            host_id: Some(5),
            host_label: "Synthetic provider host".into(),
            location_label: "Synthetic region".into(),
            city: "Synthetic city".into(),
            region: "Synthetic region".into(),
            country: "ZZ".into(),
            latitude: 0.0,
            longitude: 0.0,
            reliability: 0.99,
            gpu_name: "Synthetic GPU".into(),
            gpu_ram_mb: 8192,
            gpu_count: 1,
            cpu_name: "Synthetic CPU".into(),
            cpu_cores: 8.0,
            internet_down_mbps: 100.0,
            internet_up_mbps: 50.0,
            hourly_price: 0.25,
            compute_hourly_price: 0.2,
            storage_hourly_price: 0.05,
            available_storage_gb: 200,
            estimated_distance_km: 1.0,
            score: 1.0,
            time_remaining_hours: 0.0,
            is_verified: true,
            is_datacenter: false,
            offer_type: "on-demand".into(),
            has_static_ip: false,
            has_avx: false,
        }
    }

    fn kvm_intent(
        offer: &OfferCandidate,
        preferences: &crate::models::app_state::ServerPreferences,
    ) -> ProviderLaunchIntent {
        ProviderLaunchIntent {
            setup_steps: vec![],
            execution_backend: ExecutionBackend::Kvm,
            template_hash: preferences.template_hash.clone(),
            storage_gb: preferences.storage_gb,
            candidate_key: offer.candidate_key(),
            desktop_username: None,
            docker_test: None,
        }
    }

    async fn prepare_kvm_attempt(
        fixture: &TestFixture,
    ) -> (OfferCandidate, ProviderCreationAttempt) {
        let offer = offer(ExecutionBackend::Kvm);
        let preferences = fixture.context.load_state().await.server_preferences;
        let attempt = ProviderCreationService::prepare_intent(
            &fixture.context,
            &offer,
            FIXTURE_KEY,
            kvm_intent(&offer, &preferences),
            None,
        )
        .await
        .expect("synthetic KVM attempt is durably prepared");
        (offer, attempt)
    }

    #[tokio::test]
    async fn custom_setup_survives_kvm_confirmation_and_later_queue_edits() {
        let fixture = fixture(vec![]).await;
        let context = &fixture.context;
        let queue = crate::services::custom_setup::dispatch(
            context,
            "create",
            serde_json::json!({
                "revision":0,"step":{"name":"Original","description":"","kvm":true,"docker":false,
                "enabled":true,"script":"echo before","interpreter":"bash","root":false,
                "timeout":30,"retries":0,"stopOnError":false}
            }),
            None,
        )
        .await
        .unwrap();
        let (_, attempt) = prepare_kvm_attempt(&fixture).await;
        ProviderCreationService::accepted(context, &attempt, 42).await;
        context
            .update_state(|state| {
                state.custom_setup = Default::default();
                state
                    .provisioned_servers
                    .push(ProvisionedServerState::new(42));
            })
            .await
            .unwrap();
        ProviderCreationService::complete(context, 42)
            .await
            .unwrap();
        let state = context.state_store.load_state().await.unwrap();
        assert_eq!(
            serde_json::to_value(&state.provisioned_servers[0].setup_steps).unwrap(),
            queue["steps"]
        );
        assert!(state.pending_provider_creation.is_none());
    }

    #[tokio::test]
    async fn desktop_username_is_frozen_in_the_paid_creation_intent() {
        let fixture = fixture(Vec::new()).await;
        let (_offer, attempt) = prepare_kvm_attempt(&fixture).await;

        assert_eq!(
            attempt
                .launch_intent
                .as_ref()
                .and_then(|intent| intent.desktop_username.as_deref()),
            Some("synthetic-player")
        );

        fixture
            .context
            .update_state(|state| state.credentials.app_username = "changed-player".into())
            .await
            .unwrap();
        let persisted = fixture.context.state_store.load_state().await.unwrap();
        assert_eq!(
            persisted
                .pending_provider_creation
                .as_ref()
                .and_then(|attempt| attempt.launch_intent.as_ref())
                .and_then(|intent| intent.desktop_username.as_deref()),
            Some("synthetic-player"),
            "a profile edit must not change the username bound to an already-approved rental"
        );
    }

    #[tokio::test]
    async fn invalid_desktop_username_blocks_rental_intent_before_provider_request() {
        let fixture = fixture(Vec::new()).await;
        fixture
            .context
            .update_state(|state| state.credentials.app_username = "Player.Name".into())
            .await
            .unwrap();
        let offer = offer(ExecutionBackend::Kvm);
        let preferences = fixture.context.load_state().await.server_preferences;

        let result = ProviderCreationService::prepare_intent(
            &fixture.context,
            &offer,
            FIXTURE_KEY,
            kvm_intent(&offer, &preferences),
            None,
        )
        .await;

        assert!(result.is_err());
        assert!(fixture.provider.requests().is_empty());
        assert!(fixture
            .context
            .state_store
            .load_state()
            .await
            .unwrap()
            .pending_provider_creation
            .is_none());
    }

    fn list_reply(instances: serde_json::Value) -> ScriptedReply {
        ScriptedReply::json("200 OK", json!({"instances": instances}))
    }

    fn provider_instance(
        id: u64,
        label: &str,
        machine_id: u64,
        runtype: &str,
    ) -> serde_json::Value {
        json!({
            "id": id,
            "label": label,
            "machine_id": machine_id,
            "status": "running",
            "image_runtype": runtype,
        })
    }

    #[test]
    fn only_docker_can_use_quoted_storage_and_every_saved_preference_is_bound() {
        let saved = ServerPreferences::default();
        let mut intent = ProviderLaunchIntent {
            setup_steps: vec![],
            execution_backend: ExecutionBackend::Docker,
            template_hash: saved.docker_template_hash.clone(),
            storage_gb: 175,
            candidate_key: "vast:docker:23:on-demand".into(),
            desktop_username: None,
            docker_test: Some(crate::models::app_state::DockerTestLaunch {
                launch_mode: "jupyter".into(),
                template_config_hash: "fixture".into(),
                approved_hourly_microusd: 125_000,
            }),
        };
        assert!(settings_match(&saved, &intent, Some(&saved)));
        assert!(!settings_match(&saved, &intent, None));
        for changed in [
            ServerPreferences {
                storage_gb: 175,
                ..saved.clone()
            },
            ServerPreferences {
                template_hash: "changed KVM template".into(),
                ..saved.clone()
            },
            ServerPreferences {
                require_static_ip: true,
                ..saved.clone()
            },
        ] {
            assert!(!settings_match(&changed, &intent, Some(&saved)));
        }
        intent.storage_gb = DOCKER_STORAGE_MAX_GB + 1;
        assert!(!settings_match(&saved, &intent, Some(&saved)));

        intent.execution_backend = ExecutionBackend::Kvm;
        intent.docker_test = None;
        intent.template_hash.clone_from(&saved.template_hash);
        intent.storage_gb = 175;
        assert!(!settings_match(&saved, &intent, Some(&saved)));
        assert!(!settings_match(&saved, &intent, None));
        intent.storage_gb = saved.storage_gb;
        assert!(settings_match(&saved, &intent, None));
    }

    #[tokio::test]
    async fn reconcile_docker_test_persists_allocation_without_replacing_active_kvm() {
        use crate::{
            models::app_state::{DockerTestLaunch, PersistedAppState},
            services::{app_config::AppConfig, state_store::JsonStateStore},
        };
        use std::sync::Arc;
        let config = AppConfig::default();
        let path = std::env::temp_dir().join(format!("docker-recovery-{}.json", Uuid::new_v4()));
        let store = Arc::new(JsonStateStore::new(
            path.clone(),
            config.state_schema_version,
        ));
        let mut state = PersistedAppState::default();
        state.credentials.vast_api_key = "fixture".into();
        state.instance.instance_id = Some(7);
        state.instance.execution_backend = Some(ExecutionBackend::Kvm);
        let intent = ProviderLaunchIntent {
            setup_steps: vec![],
            execution_backend: ExecutionBackend::Docker,
            template_hash: state.server_preferences.docker_template_hash.clone(),
            storage_gb: state.server_preferences.storage_gb,
            candidate_key: "vast:docker:23:on-demand".into(),
            desktop_username: Some("synthetic-player".into()),
            docker_test: Some(DockerTestLaunch {
                launch_mode: "jupyter".into(),
                template_config_hash: "fixture".into(),
                approved_hourly_microusd: 3,
            }),
        };
        let attempt = ProviderCreationAttempt {
            request_id: Uuid::new_v4().to_string(),
            credential_fingerprint: provider_key_fingerprint("fixture"),
            offer_id: 23,
            machine_id: Some("71".into()),
            provider_label: "No Land Docker test fixture".into(),
            requested_at: "2026-11-20T00:00:00Z".into(),
            confirmed_instance_id: None,
            feedback_session_id: None,
            launch_intent: Some(intent),
        };
        state.pending_provider_creation = Some(attempt.clone());
        let context = AppContext::new(config, store, state);
        let wrong = VastInstance::from_value(
            &json!({"id": 8, "machine_id": 71, "label": "unrelated", "runtype": "jupyter"}),
        )
        .unwrap();
        let matched = VastInstance::from_value(&json!({"id": 9, "machine_id": 71, "label": attempt.provider_label, "runtype": "jupyter"})).unwrap();
        assert!(require_kvm_recovery(&attempt).is_err());
        ProviderCreationService::reconcile_docker_test(&context, &[wrong.clone()], "fixture")
            .await
            .unwrap();
        assert!(context
            .load_state()
            .await
            .pending_provider_creation
            .is_some());
        ProviderCreationService::reconcile_docker_test(&context, &[wrong, matched], "fixture")
            .await
            .unwrap();
        let saved = context.state_store.load_state().await.unwrap();
        assert!(saved.pending_provider_creation.is_none());
        assert_eq!(saved.instance.instance_id, Some(7));
        assert_eq!(
            saved.instance.execution_backend,
            Some(ExecutionBackend::Kvm)
        );
        assert_eq!(saved.provisioned_servers.len(), 1);
        let record = &saved.provisioned_servers[0];
        assert_eq!(record.instance_id, 9);
        assert_eq!(record.offer_id, Some(23));
        assert_eq!(record.execution_backend, Some(ExecutionBackend::Docker));
        assert_eq!(record.desktop_username.as_deref(), Some("synthetic-player"));
        assert!(record.steps.instance_created && !record.steps.pairing_completed);
        tokio::fs::remove_file(path).await.unwrap();
    }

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

    // BE-S02-F003-T001 — prepared intent is durable before submit; drift rejects before PUT.
    #[tokio::test]
    async fn be_s02_f003_t001_persists_intent_and_rejects_changed_kvm_account_or_settings() {
        for (variant, changed) in [("V01", "account"), ("V02", "storage"), ("V03", "template")] {
            let fixture = fixture(Vec::new()).await;
            let (offer, attempt) = prepare_kvm_attempt(&fixture).await;
            let durable = fixture.context.state_store.load_state().await.unwrap();
            assert_eq!(
                durable.pending_provider_creation.as_ref(),
                Some(&attempt),
                "BE-S02-F003-T001-{variant}: approval is durable before the provider request"
            );
            assert!(
                fixture.provider.requests().is_empty(),
                "BE-S02-F003-T001-{variant}: prepare does not send a paid request"
            );

            fixture
                .context
                .update_state(|state| match changed {
                    "account" => state.credentials.vast_api_key = "changed-synthetic-key".into(),
                    "storage" => state.server_preferences.storage_gb = 51,
                    "template" => {
                        state.server_preferences.template_hash = "changed-template".into()
                    }
                    _ => unreachable!(),
                })
                .await
                .unwrap();
            let result =
                ProviderCreationService::submit_intent(&fixture.context, &attempt, None, None)
                    .await;
            assert!(
                result.is_err(),
                "BE-S02-F003-T001-{variant}: changed {changed} rejects the saved approval"
            );
            assert!(
                fixture.provider.requests().is_empty(),
                "BE-S02-F003-T001-{variant}: rejection happens before any provider request"
            );
            assert!(
                fixture
                    .context
                    .state_store
                    .load_state()
                    .await
                    .unwrap()
                    .pending_provider_creation
                    .is_none(),
                "BE-S02-F003-T001-{variant}: rejected unconfirmed intent is cleared"
            );
            drop(offer);
        }

        // V04 — a Docker quote is bound to the full saved preference object.
        let fixture = fixture(Vec::new()).await;
        let offer = offer(ExecutionBackend::Docker);
        let preferences = fixture.context.load_state().await.server_preferences;
        let quoted_preferences = preferences.clone();
        let intent = ProviderLaunchIntent {
            setup_steps: vec![],
            execution_backend: ExecutionBackend::Docker,
            template_hash: preferences.docker_template_hash.clone(),
            storage_gb: 175,
            candidate_key: offer.candidate_key(),
            desktop_username: None,
            docker_test: Some(crate::models::app_state::DockerTestLaunch {
                launch_mode: "jupyter".into(),
                template_config_hash: "synthetic-template-config".into(),
                approved_hourly_microusd: 125_000,
            }),
        };
        let attempt = ProviderCreationService::prepare_intent(
            &fixture.context,
            &offer,
            FIXTURE_KEY,
            intent,
            Some(&quoted_preferences),
        )
        .await
        .unwrap();
        assert_eq!(
            fixture
                .context
                .state_store
                .load_state()
                .await
                .unwrap()
                .pending_provider_creation
                .as_ref(),
            Some(&attempt),
            "BE-S02-F003-T001-V04: Docker approval is durable before submit"
        );
        fixture
            .context
            .update_state(|state| state.server_preferences.require_avx = true)
            .await
            .unwrap();
        assert!(ProviderCreationService::submit_intent(
            &fixture.context,
            &attempt,
            None,
            Some(&quoted_preferences),
        )
        .await
        .is_err());
        assert!(
            fixture.provider.requests().is_empty(),
            "BE-S02-F003-T001-V04: changed Docker preferences reject before PUT"
        );
    }

    // BE-S02-F003-T002 — distinguish definite rejection, ambiguity, and accepted-ID checkpoint.
    #[tokio::test]
    async fn be_s02_f003_t002_retains_ambiguous_create_and_checkpoints_confirmed_id() {
        let scenarios = [
            (
                "V01",
                vec![ScriptedReply::json(
                    "400 Bad Request",
                    json!({"error": "synthetic rejection"}),
                )],
            ),
            (
                "V02",
                vec![ScriptedReply::json(
                    "408 Request Timeout",
                    json!({"error": "synthetic timeout"}),
                )],
            ),
            (
                "V03",
                vec![ScriptedReply::json(
                    "503 Service Unavailable",
                    json!({"error": "synthetic server failure"}),
                )],
            ),
            (
                "V04",
                vec![ScriptedReply::json("200 OK", json!({"success": true}))],
            ),
            ("V05", vec![ScriptedReply::close()]),
            (
                "V06",
                vec![
                    ScriptedReply::json("200 OK", json!({"success": true, "new_contract": 81})),
                    ScriptedReply::json(
                        "503 Service Unavailable",
                        json!({"error": "synthetic hydration failure"}),
                    ),
                ],
            ),
        ];

        for (variant, replies) in scenarios {
            let fixture = fixture(replies).await;
            let (offer, attempt) = prepare_kvm_attempt(&fixture).await;
            let result =
                ProviderCreationService::submit_intent(&fixture.context, &attempt, None, None)
                    .await;
            let requests = fixture.provider.requests();
            assert_eq!(
                requests.first().map(|request| request.method.as_str()),
                Some("PUT"),
                "BE-S02-F003-T002-{variant}: one create request is sent after preparation"
            );
            assert_eq!(
                requests[0].path,
                format!("/api/v0/asks/{}/", offer.id),
                "BE-S02-F003-T002-{variant}: exact synthetic offer is submitted"
            );
            let payload: serde_json::Value = serde_json::from_str(&requests[0].body).unwrap();
            assert_eq!(payload["disk"], 50);
            assert_eq!(payload["label"], attempt.provider_label);

            let saved = fixture.context.state_store.load_state().await.unwrap();
            if variant == "V01" {
                assert!(result.is_err());
                assert!(
                    saved.pending_provider_creation.is_none(),
                    "BE-S02-F003-T002-V01: definite rejection clears only the unconfirmed attempt"
                );
                assert_eq!(requests.len(), 1);
            } else if variant == "V06" {
                let instance = result.expect("accepted creation returns a pending placeholder");
                assert_eq!(instance.id, 81);
                assert!(instance.is_loading());
                assert_eq!(
                    saved
                        .pending_provider_creation
                        .as_ref()
                        .and_then(|pending| pending.confirmed_instance_id),
                    Some(81),
                    "BE-S02-F003-T002-V06: callback checkpoints ID before failed hydration"
                );
                assert_eq!(requests.len(), 2);
                assert_eq!(requests[1].method, "GET");
                assert_eq!(requests[1].path, "/api/v0/instances/81/");
                assert_eq!(
                    requests
                        .iter()
                        .filter(|request| request.method == "PUT")
                        .count(),
                    1,
                    "BE-S02-F003-T002-V06: failed detail hydration never retries the paid create"
                );
            } else {
                assert!(
                    result.is_err(),
                    "BE-S02-F003-T002-{variant}: ambiguous outcome is not reported as success"
                );
                assert!(
                    saved.pending_provider_creation.is_some(),
                    "BE-S02-F003-T002-{variant}: ambiguous create retains its durable block"
                );
                assert_eq!(requests.len(), 1);
            }
        }
    }

    // BE-S02-F003-T003 — recovery adopts only the exact unique allocation, never an active fallback.
    #[tokio::test]
    async fn be_s02_f003_t003_recovers_only_the_matching_provider_allocation() {
        let attempt_label = "synthetic pending allocation";
        let scenarios = [
            (
                "V01",
                vec![provider_instance(81, attempt_label, 71, "vm")],
                None,
                Some(81),
            ),
            ("V02", vec![], None, None),
            (
                "V03",
                vec![
                    provider_instance(81, attempt_label, 71, "vm"),
                    provider_instance(82, attempt_label, 71, "vm"),
                ],
                None,
                None,
            ),
            (
                "V04",
                vec![provider_instance(81, attempt_label, 72, "vm")],
                None,
                None,
            ),
            (
                "V05",
                vec![
                    provider_instance(81, "different provider label", 71, "vm"),
                    provider_instance(82, attempt_label, 71, "vm"),
                ],
                Some(81),
                Some(81),
            ),
            (
                "V06",
                vec![provider_instance(81, attempt_label, 71, "jupyter")],
                None,
                None,
            ),
        ];

        for (variant, instances, confirmed_id, expected_id) in scenarios {
            let fixture = fixture(vec![list_reply(json!(instances))]).await;
            let _ = prepare_kvm_attempt(&fixture).await;
            fixture
                .context
                .update_state(|state| {
                    let pending = state.pending_provider_creation.as_mut().unwrap();
                    pending.provider_label = attempt_label.into();
                    pending.confirmed_instance_id = confirmed_id;
                })
                .await
                .unwrap();
            let api = VastApiClient::new(
                fixture.context.http_client.clone(),
                fixture.provider.base_url.clone(),
                FIXTURE_KEY.into(),
            );
            let recovered = ProviderCreationService::recover(&fixture.context, &api).await;
            let requests = fixture.provider.requests();
            assert_eq!(
                requests.len(),
                1,
                "BE-S02-F003-T003-{variant}: one inventory read"
            );
            assert_eq!(requests[0].method, "GET");
            assert_eq!(requests[0].path, "/api/v1/instances/");
            assert!(
                requests.iter().all(|request| request.method != "PUT"),
                "BE-S02-F003-T003-{variant}: recovery never submits a paid request"
            );
            let saved = fixture.context.state_store.load_state().await.unwrap();
            if let Some(expected_id) = expected_id {
                let recovered = recovered
                    .unwrap_or_else(|error| panic!("BE-S02-F003-T003-{variant}: {error}"))
                    .expect("matching allocation is recovered");
                assert_eq!(recovered.id, expected_id);
                assert_eq!(saved.instance.instance_id, Some(expected_id));
                assert_eq!(
                    saved.instance.execution_backend,
                    Some(ExecutionBackend::Kvm)
                );
                assert_eq!(
                    saved.instance.desktop_username.as_deref(),
                    Some("synthetic-player")
                );
                assert_eq!(saved.instance.machine_id.as_deref(), Some("71"));
                assert_eq!(saved.instance.offer_id, Some(81));
                assert!(saved.pending_provider_creation.is_none());
                let server = saved
                    .provisioned_servers
                    .iter()
                    .find(|server| server.instance_id == expected_id)
                    .expect("recovery creates the matching provisioned-server record");
                assert_eq!(server.offer_id, Some(81));
                assert_eq!(server.execution_backend, Some(ExecutionBackend::Kvm));
                assert_eq!(server.desktop_username.as_deref(), Some("synthetic-player"));
                assert!(server.steps.instance_created);
            } else {
                assert!(
                    recovered.is_err(),
                    "BE-S02-F003-T003-{variant}: ambiguous inventory is not adopted"
                );
                assert!(
                    saved.pending_provider_creation.is_some(),
                    "BE-S02-F003-T003-{variant}: pending attempt remains recoverable"
                );
                if variant == "V06" {
                    assert_eq!(
                        saved
                            .pending_provider_creation
                            .as_ref()
                            .and_then(|pending| pending.confirmed_instance_id),
                        Some(81),
                        "backend mismatch pins the observed provider ID for safe follow-up"
                    );
                }
            }
        }
    }

    // BE-S02-F003-T004 — only explicit confirmation plus a fresh empty provider list clears.
    #[tokio::test]
    async fn be_s02_f003_t004_clears_only_after_explicit_fresh_absence_confirmation() {
        let scenarios = [
            ("V01", false, false, false, "empty"),
            ("V02", true, true, false, "empty"),
            ("V03", true, true, true, "empty"),
            ("V04", true, false, false, "present"),
            ("V05", true, false, false, "empty"),
            ("V06", true, false, false, "error"),
            ("V07", true, false, false, "changed-key"),
        ];

        for (variant, confirmed_absent, wrong_request, confirmed_id, provider_response) in scenarios
        {
            let replies = match provider_response {
                "present" => vec![list_reply(json!([provider_instance(
                    81, "pending", 71, "vm"
                )]))],
                "error" => vec![ScriptedReply::json(
                    "503 Service Unavailable",
                    json!({"error": "synthetic inventory failure"}),
                )],
                _ if matches!(variant, "V04" | "V05") => vec![list_reply(json!([]))],
                _ => Vec::new(),
            };
            let fixture = fixture(replies).await;
            let (_offer, attempt) = prepare_kvm_attempt(&fixture).await;
            let provider_label = "pending";
            fixture
                .context
                .update_state(|state| {
                    let pending = state.pending_provider_creation.as_mut().unwrap();
                    pending.provider_label = provider_label.into();
                    if confirmed_id {
                        pending.confirmed_instance_id = Some(81);
                    }
                    if provider_response == "changed-key" {
                        state.credentials.vast_api_key = "changed-synthetic-key".into();
                    }
                })
                .await
                .unwrap();
            let request_id = if wrong_request {
                "different-request-id"
            } else {
                attempt.request_id.as_str()
            };
            let result = ProviderCreationService::clear_unconfirmed(
                &fixture.context,
                request_id,
                confirmed_absent,
            )
            .await;
            let requests = fixture.provider.requests();
            let expected_gets = usize::from(matches!(variant, "V04" | "V05" | "V06"));
            assert_eq!(
                requests.len(),
                expected_gets,
                "BE-S02-F003-T004-{variant}: provider inventory is read only after preflight checks"
            );
            assert!(
                requests.iter().all(|request| request.method == "GET"),
                "BE-S02-F003-T004-{variant}: clearing never issues a paid PUT"
            );
            let saved = fixture.context.state_store.load_state().await.unwrap();
            if variant == "V05" {
                assert!(
                    result.is_ok(),
                    "BE-S02-F003-T004-V05: explicit fresh absence clears the pending attempt"
                );
                assert!(saved.pending_provider_creation.is_none());
            } else {
                assert!(
                    result.is_err(),
                    "BE-S02-F003-T004-{variant}: this row cannot clear the attempt"
                );
                let pending = saved
                    .pending_provider_creation
                    .as_ref()
                    .expect("rejected clear preserves the pending attempt");
                if confirmed_id {
                    assert_eq!(pending.confirmed_instance_id, Some(81));
                }
            }
        }
    }
}
