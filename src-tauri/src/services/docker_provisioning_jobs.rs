//! Account-scoped Docker job journal. Historical stages are observations, never skip tokens.
use std::{
    collections::HashMap,
    future::Future,
    path::PathBuf,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, OnceLock,
    },
    time::Duration,
};

use futures_util::FutureExt;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tauri::{AppHandle, Manager};
use tokio::sync::Mutex;

use super::ProvisionStage;
use crate::{
    errors::{AppError, AppResult, FrontendError},
    models::app_state::PersistedAppState,
    moonlight::composition::MoonlightManager,
    services::{
        app_context::{AppContext, OrchestrationStartRequest},
        instance_lifecycle::InstanceLifecycleService,
        orchestration::OrchestrationService,
    },
    utils::atomic_file::write_atomically,
};

#[derive(Clone, Copy, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) enum Action {
    Status,
    Start,
    Resume,
    Stop,
}

#[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) enum Status {
    NotStarted,
    Running,
    StopRequested,
    Cancelled,
    Failed,
    Interrupted,
    Succeeded,
}

impl Status {
    fn active(self) -> bool {
        matches!(self, Self::Running | Self::StopRequested)
    }
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct JobError {
    pub code: String,
    pub message: String,
    pub retryable: bool,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Snapshot {
    pub version: u32,
    pub instance_id: String,
    pub operation_id: String,
    pub revision: u64,
    pub status: Status,
    pub stage: Option<ProvisionStage>,
    pub completed_stages: Vec<ProvisionStage>,
    #[serde(default)]
    pub(super) rental_architecture: Option<super::artifacts::RentalArch>,
    pub started_at: Option<String>,
    pub updated_at: String,
    pub error: Option<JobError>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub custom_setup_warning: Option<String>,
    pub persistence_error: bool,
}

impl Snapshot {
    fn empty(id: u64) -> Self {
        Self {
            version: 1,
            instance_id: id.to_string(),
            operation_id: String::new(),
            revision: 0,
            status: Status::NotStarted,
            stage: None,
            completed_stages: Vec::new(),
            rental_architecture: None,
            started_at: None,
            updated_at: now(),
            error: None,
            custom_setup_warning: None,
            persistence_error: false,
        }
    }
}

fn now() -> String {
    chrono::Utc::now().to_rfc3339()
}

struct Job {
    path: PathBuf,
    snapshot: Mutex<Snapshot>,
    active: AtomicBool,
    stop: AtomicBool,
}

static JOBS: OnceLock<Mutex<HashMap<PathBuf, Arc<Job>>>> = OnceLock::new();

fn jobs() -> &'static Mutex<HashMap<PathBuf, Arc<Job>>> {
    JOBS.get_or_init(Default::default)
}

async fn save(path: PathBuf, snapshot: Snapshot) -> AppResult<()> {
    tokio::task::spawn_blocking(move || {
        let bytes = serde_json::to_vec(&snapshot)?;
        write_atomically(&path, &bytes).map_err(|_| {
            AppError::State(
                "Could not persist Docker provisioning status. Check local app-data storage."
                    .into(),
            )
        })
    })
    .await
    .map_err(|_| AppError::State("Docker status writer stopped".into()))?
}

async fn job(context: &AppContext, key: &str, id: u64) -> AppResult<Arc<Job>> {
    // The fingerprint partitions authorization scopes; no credential is written to the journal.
    let scope = hex::encode(Sha256::digest(key.trim().as_bytes()));
    let directory = context
        .state_store
        .path()
        .parent()
        .ok_or_else(|| AppError::State("App data is unavailable".into()))?;
    let path = directory
        .join("docker-provisioning-v1")
        .join(scope)
        .join(format!("{id}.json"));
    let mut jobs = jobs().lock().await;
    if let Some(job) = jobs.get(&path) {
        return Ok(job.clone());
    }
    let mut snapshot = match tokio::fs::metadata(&path).await {
        Ok(metadata) if metadata.is_file() && metadata.len() <= 64 * 1024 => {
            serde_json::from_slice::<Snapshot>(&tokio::fs::read(&path).await?).map_err(|_| {
                AppError::State("Docker provisioning journal is invalid; it was preserved.".into())
            })?
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Snapshot::empty(id),
        _ => {
            return Err(AppError::State(
                "Docker provisioning journal is unreadable or oversized; it was preserved.".into(),
            ))
        }
    };
    if snapshot.version != 1 || snapshot.instance_id != id.to_string() {
        return Err(AppError::State(
            "Docker provisioning journal scope/version mismatch; it was preserved.".into(),
        ));
    }
    if snapshot.status.active() {
        snapshot.status = Status::Interrupted;
        snapshot.revision += 1;
        snapshot.updated_at = now();
        snapshot.error = Some(JobError { code: "interrupted".into(), message: "The app stopped before provisioning finished. Resume explicitly to revalidate each stage.".into(), retryable: true });
        if save(path.clone(), snapshot.clone()).await.is_err() {
            snapshot.persistence_error = true;
        }
    }
    let job = Arc::new(Job {
        path: path.clone(),
        snapshot: Mutex::new(snapshot),
        active: AtomicBool::new(false),
        stop: AtomicBool::new(false),
    });
    jobs.insert(path, job.clone());
    Ok(job)
}

/// All actions use the existing registered command; status never starts remote work.
pub(crate) async fn command(
    app: AppHandle,
    context: AppContext,
    id: u64,
    action: Action,
    operation_id: Option<String>,
) -> AppResult<Snapshot> {
    let initial = context.load_state().await;
    if initial.credentials.vast_api_key.trim().is_empty() {
        return Err(AppError::Authentication);
    }
    let job = job(&context, &initial.credentials.vast_api_key, id).await?;
    let result = match action {
        Action::Status => Ok(job.snapshot.lock().await.clone()),
        Action::Stop => {
            let mut snapshot = job.snapshot.lock().await;
            require_operation(&snapshot, operation_id.as_deref())?;
            if job.active.load(Ordering::SeqCst) && snapshot.status.active() {
                job.stop.store(true, Ordering::SeqCst);
                crate::services::custom_setup::cancel_active(id);
                snapshot.status = Status::StopRequested;
                snapshot.revision += 1;
                snapshot.updated_at = now();
                // A disk error must not undo an accepted stop request.
                snapshot.persistence_error =
                    save(job.path.clone(), snapshot.clone()).await.is_err();
            }
            Ok(snapshot.clone())
        }
        Action::Start | Action::Resume => {
            start(
                app,
                context.clone(),
                job,
                initial.clone(),
                id,
                action,
                operation_id.as_deref(),
            )
            .await
        }
    };
    if context.load_state().await.credentials.vast_api_key != initial.credentials.vast_api_key {
        return Err(AppError::Cancelled);
    }
    result
}

fn require_operation(snapshot: &Snapshot, expected: Option<&str>) -> AppResult<()> {
    if snapshot.operation_id.is_empty() || expected != Some(snapshot.operation_id.as_str()) {
        return Err(AppError::InvalidInput(
            "Docker job changed. Read its current status before stopping or resuming.".into(),
        ));
    }
    Ok(())
}

async fn start(
    app: AppHandle,
    context: AppContext,
    job: Arc<Job>,
    initial: PersistedAppState,
    id: u64,
    action: Action,
    expected: Option<&str>,
) -> AppResult<Snapshot> {
    let mut snapshot = job.snapshot.lock().await;
    if matches!(action, Action::Resume) {
        require_operation(&snapshot, expected)?;
    }
    if job.active.load(Ordering::SeqCst)
        || (!matches!(action, Action::Resume) && snapshot.status != Status::NotStarted)
    {
        return Ok(snapshot.clone());
    }
    // No network or filesystem work while holding the shared admission mutex.
    let mut guard = context.orchestration_guard.try_lock().map_err(|_| {
        AppError::Provisioning(
            "Another machine operation is starting. Try again when it finishes.".into(),
        )
    })?;
    if *guard || context.is_stream_network_active() {
        return Err(AppError::Provisioning(
            "Stop the current provisioning or streaming operation before provisioning Docker."
                .into(),
        ));
    }
    if context.quit_rental_cleanup.load(Ordering::SeqCst) {
        return Err(AppError::Cancelled);
    }
    InstanceLifecycleService::ensure_actions_idle()?;
    InstanceLifecycleService::ensure_not_destroying(id)?;
    *guard = true;
    context.provisioning_instance_id.store(id, Ordering::SeqCst);
    context.cancel_requested.store(false, Ordering::SeqCst);
    let epoch = context.provisioning_epoch.fetch_add(1, Ordering::SeqCst) + 1;
    job.stop.store(false, Ordering::SeqCst);
    job.active.store(true, Ordering::SeqCst);
    drop(guard);
    let lease = Lease {
        inner: Some((app.clone(), context.clone(), job.clone(), id, epoch)),
    };
    let mut next = Snapshot::empty(id);
    next.operation_id = uuid::Uuid::new_v4().to_string();
    next.revision = snapshot.revision + 1;
    next.status = Status::Running;
    next.started_at = Some(now());
    // Keep v1 journals readable: stages are serialized names, not ordinal positions.
    // A fresh attempt revalidates everything, including InstallCompatibilityRuntime
    // and InstallDefaultApps for older journals. Never seed completed_stages from
    // history: even a previously succeeded job must run newly introduced stages.
    if let Err(error) = save(job.path.clone(), next.clone()).await {
        drop(snapshot);
        lease.release().await;
        return Err(error);
    }
    *snapshot = next.clone();
    drop(snapshot);
    let run = Run {
        context,
        initial,
        job,
        instance_id: id,
        epoch,
        authorization_lost: AtomicBool::new(false),
    };
    tauri::async_runtime::spawn(async move {
        let manager = app.state::<MoonlightManager>();
        let result = std::panic::AssertUnwindSafe(Box::pin(super::run(&run, manager.inner())))
            .catch_unwind().await.unwrap_or_else(|_| Err(AppError::State("Docker provisioning worker stopped unexpectedly. Resume to revalidate its stages.".into())));
        run.finish(result).await;
        lease.release().await;
    });
    Ok(next)
}

/// Called only after the confirmed rental command. A setup failure must not disguise
/// a successful paid allocation as a failed rental or cause a replacement allocation.
pub(crate) async fn after_rental(app: AppHandle, context: AppContext, id: u64, expected_key: &str) {
    let initial = context.load_state().await;
    if initial.credentials.vast_api_key != expected_key {
        return;
    }
    let result = match job(&context, expected_key, id).await {
        Ok(job) => start(app, context.clone(), job, initial, id, Action::Start, None).await,
        Err(error) => Err(error),
    };
    if result.is_err() {
        if context.load_state().await.credentials.vast_api_key != expected_key {
            return;
        }
        if let Ok(job) = job(&context, expected_key, id).await {
            let mut snapshot = job.snapshot.lock().await;
            if !job.active.load(Ordering::SeqCst) && snapshot.status == Status::NotStarted {
                snapshot.operation_id = uuid::Uuid::new_v4().to_string();
                snapshot.status = Status::Failed;
                snapshot.revision += 1;
                snapshot.updated_at = now();
                snapshot.error = Some(JobError { code: "start_failed".into(), message: "The rental was accepted, but provisioning could not start. Resume this rental; do not rent a replacement.".into(), retryable: true });
                snapshot.persistence_error =
                    save(job.path.clone(), snapshot.clone()).await.is_err();
            }
        }
        // Do not log provider responses/credentials from admission errors.
        tracing::warn!(
            instance_id = id,
            "Docker rental accepted but provisioning admission failed"
        );
    }
}

pub(super) struct Run {
    pub context: AppContext,
    pub initial: PersistedAppState,
    pub instance_id: u64,
    job: Arc<Job>,
    epoch: u64,
    authorization_lost: AtomicBool,
}

impl Run {
    pub async fn check_authorization(&self) -> AppResult<()> {
        let current = self.context.load_state().await;
        let before = &self.initial.credentials;
        let after = &current.credentials;
        if before.vast_api_key != after.vast_api_key
            || before.app_username != after.app_username
            || before.app_password != after.app_password
            || self.context.provisioning_epoch.load(Ordering::SeqCst) != self.epoch
        {
            self.authorization_lost.store(true, Ordering::SeqCst);
        }
        if self.authorization_lost.load(Ordering::SeqCst) {
            return Err(AppError::Cancelled);
        }
        Ok(())
    }

    pub async fn check_boundary(&self) -> AppResult<()> {
        self.check_authorization().await?;
        if self.job.stop.load(Ordering::SeqCst)
            || self.context.cancel_requested.load(Ordering::SeqCst)
            || self.context.quit_rental_cleanup.load(Ordering::SeqCst)
        {
            return Err(AppError::Cancelled);
        }
        InstanceLifecycleService::ensure_not_destroying(self.instance_id)
    }

    pub(super) async fn update(&self, change: impl FnOnce(&mut Snapshot)) -> AppResult<()> {
        self.check_authorization().await?;
        let mut current = self.job.snapshot.lock().await;
        let mut next = current.clone();
        change(&mut next);
        next.revision += 1;
        next.updated_at = now();
        next.persistence_error = false;
        save(self.job.path.clone(), next.clone()).await?;
        *current = next;
        Ok(())
    }

    pub async fn stage<T>(
        &self,
        stage: ProvisionStage,
        work: impl Future<Output = AppResult<T>>,
    ) -> AppResult<T> {
        self.check_boundary().await?;
        self.update(|snapshot| snapshot.stage = Some(stage)).await?;
        let mut work = Box::pin(work);
        // Latch account changes while work is in flight, but drain mutating SSH work:
        // dropping SSH does not prove the remote package manager has stopped.
        let observe_authorization = async {
            loop {
                tokio::time::sleep(Duration::from_millis(200)).await;
                if self.check_authorization().await.is_err() {
                    break;
                }
            }
        };
        let result = tokio::select! {
            result = &mut work => result,
            _ = observe_authorization => { let _ = work.await; return Err(AppError::Cancelled); }
        };
        self.check_authorization().await?;
        let value = result?;
        self.update(|snapshot| snapshot.completed_stages.push(stage))
            .await?;
        self.check_boundary().await?;
        Ok(value)
    }

    async fn finish(&self, result: AppResult<()>) {
        let result = match self.check_boundary().await {
            Err(error) => Err(error),
            Ok(()) => result,
        };
        let mut snapshot = self.job.snapshot.lock().await;
        snapshot.revision += 1;
        snapshot.updated_at = now();
        snapshot.status = match &result {
            Ok(()) => Status::Succeeded,
            Err(AppError::Cancelled) => Status::Cancelled,
            Err(_) => Status::Failed,
        };
        snapshot.error = result.err().map(|error| {
            let frontend = match error {
                AppError::Api(_) | AppError::Io(_) | AppError::Serialization(_) => FrontendError {
                    code: "request_failed".into(), message: "A provider or local I/O request failed. Check access and resume to revalidate the stages.".into(), details: None, retryable: true,
                },
                other => other.into(),
            };
            let mut message = frontend.details.unwrap_or(frontend.message);
            for secret in [&self.initial.credentials.vast_api_key, &self.initial.credentials.app_password] {
                if !secret.is_empty() { message = message.replace(secret.as_str(), "[redacted]"); }
            }
            if frontend.code == "cancelled" { message = "Provisioning stopped. Completed stages were retained as history; Resume revalidates them. The rental was not destroyed.".into(); }
            JobError { code: frontend.code, message: message.chars().take(2048).collect(), retryable: frontend.retryable }
        });
        if snapshot.status == Status::Succeeded {
            snapshot.stage = Some(ProvisionStage::Complete);
            snapshot.completed_stages.push(ProvisionStage::Complete);
        }
        // This path belongs to the originally authorized account even after a switch.
        // Never write terminal state into the new account's app state or journal.
        snapshot.persistence_error = save(self.job.path.clone(), snapshot.clone()).await.is_err();
    }
}

struct Lease {
    inner: Option<(AppHandle, AppContext, Arc<Job>, u64, u64)>,
}
impl Lease {
    async fn release(mut self) {
        if let Some(inner) = self.inner.take() {
            release(inner).await;
        }
    }
}
impl Drop for Lease {
    fn drop(&mut self) {
        if let Some(inner) = self.inner.take() {
            tauri::async_runtime::spawn(release(inner));
        }
    }
}

async fn release((app, context, job, id, epoch): (AppHandle, AppContext, Arc<Job>, u64, u64)) {
    {
        let mut snapshot = job.snapshot.lock().await;
        if snapshot.status.active() {
            snapshot.status = Status::Interrupted;
            snapshot.revision += 1;
            snapshot.updated_at = now();
            snapshot.error = Some(JobError { code: "interrupted".into(), message: "The provisioning worker stopped before recording an outcome. Resume explicitly to revalidate the rental.".into(), retryable: true });
            snapshot.persistence_error = save(job.path.clone(), snapshot.clone()).await.is_err();
        }
    }
    let pending = {
        let mut guard = context.orchestration_guard.lock().await;
        if context.provisioning_epoch.load(Ordering::SeqCst) != epoch
            || context.provisioning_instance_id.load(Ordering::SeqCst) != id
        {
            job.active.store(false, Ordering::SeqCst);
            return;
        }
        context.provisioning_instance_id.store(0, Ordering::SeqCst);
        context.cancel_requested.store(false, Ordering::SeqCst);
        *guard = false;
        job.active.store(false, Ordering::SeqCst);
        context.pending_start.lock().await.take()
    };
    // Honor an explicit KVM switch queued by the existing orchestration API.
    if let Some(pending) = pending {
        let result = match pending {
            OrchestrationStartRequest::SelectedOffer => {
                OrchestrationService::start_play_flow(app, context).await
            }
            OrchestrationStartRequest::ExistingInstance(id) => {
                OrchestrationService::start_play_for_existing_instance(app, context, id).await
            }
            OrchestrationStartRequest::ApprovedRental(rental) => {
                OrchestrationService::start_approved_rental(app, context, rental).await
            }
        };
        if result.is_err() {
            tracing::warn!("Queued provisioning could not start after Docker stopped");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::services::{app_config::AppConfig, state_store::JsonStateStore};
    use std::{path::Path, sync::Arc};
    use tempfile::TempDir;

    const ACCOUNT_A: &str = "synthetic-account-a";
    const ACCOUNT_B: &str = "synthetic-account-b";

    struct Fixture {
        root: TempDir,
        context: AppContext,
    }

    fn context_for(root: &Path, api_key: &str) -> AppContext {
        let app_data = root.join("app-data");
        std::fs::create_dir_all(&app_data).unwrap();
        let config = AppConfig::default();
        let store = Arc::new(JsonStateStore::new(
            app_data.join("state.json"),
            config.state_schema_version,
        ));
        let mut state = PersistedAppState::default();
        state.credentials.vast_api_key = api_key.into();
        AppContext::new(config, store, state)
    }

    fn fixture(root: TempDir, api_key: &str) -> Fixture {
        let context = context_for(root.path(), api_key);
        Fixture { root, context }
    }

    fn journal_path(root: &Path, api_key: &str, instance_id: u64) -> PathBuf {
        root.join("app-data")
            .join("docker-provisioning-v1")
            .join(hex::encode(Sha256::digest(api_key.trim().as_bytes())))
            .join(format!("{instance_id}.json"))
    }

    fn snapshot(instance_id: u64, status: Status, revision: u64) -> Snapshot {
        let mut snapshot = Snapshot::empty(instance_id);
        snapshot.operation_id = "op-current".into();
        snapshot.revision = revision;
        snapshot.status = status;
        snapshot.updated_at = "2026-12-04T00:00:00Z".into();
        snapshot
    }

    async fn clear_test_jobs(root: &Path) {
        let prefix = root.join("app-data").join("docker-provisioning-v1");
        jobs()
            .lock()
            .await
            .retain(|path, _| !path.starts_with(&prefix));
    }

    #[test]
    fn v1_journal_without_compatibility_runtime_remains_readable() {
        let old = serde_json::json!({
            "version": 1, "instanceId": "42", "operationId": "old-operation", "revision": 30,
            "status": "succeeded", "stage": "complete",
            "completedStages": ["verifyRental", "waitForSsh", "prepareContainer", "prepareNvidia",
                "installSunshine", "installRelay", "configureDesktop", "startSunshine",
                "installDefaultApps", "startRelay", "pairMoonlight", "complete"],
            "startedAt": null, "updatedAt": "2026-12-04T00:00:00Z",
            "error": null, "persistenceError": false
        });
        let mut snapshot: Snapshot = serde_json::from_value(old).unwrap();
        assert!(snapshot.status == Status::Succeeded);
        assert!(!snapshot
            .completed_stages
            .contains(&ProvisionStage::InstallCompatibilityRuntime));
        snapshot
            .completed_stages
            .push(ProvisionStage::InstallCompatibilityRuntime);
        let saved = serde_json::to_value(&snapshot).unwrap();
        assert_eq!(saved["version"], 1);
        assert_eq!(saved["completedStages"][12], "installCompatibilityRuntime");
        let restored: Snapshot = serde_json::from_value(saved).unwrap();
        assert!(restored
            .completed_stages
            .contains(&ProvisionStage::InstallCompatibilityRuntime));
    }

    #[tokio::test]
    async fn be_s02_f005_t001_restart_interrupts_active_journals_without_crossing_account_scope() {
        for (variant, status, expected_status) in [
            ("V01", Status::Running, Status::Interrupted),
            ("V02", Status::StopRequested, Status::Interrupted),
            ("V03", Status::Succeeded, Status::Succeeded),
        ] {
            let fixture = fixture(tempfile::tempdir().unwrap(), ACCOUNT_A);
            let path = journal_path(fixture.root.path(), ACCOUNT_A, 42);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            let before = snapshot(42, status, 17);
            let before_bytes = serde_json::to_vec(&before).unwrap();
            std::fs::write(&path, &before_bytes).unwrap();

            let loaded = job(&fixture.context, ACCOUNT_A, 42)
                .await
                .unwrap_or_else(|error| panic!("BE-S02-F005-T001-{variant}: {error}"));
            let actual = loaded.snapshot.lock().await.clone();
            assert!(
                actual.status == expected_status,
                "BE-S02-F005-T001-{variant}: unexpected restart status"
            );
            if status.active() {
                assert_eq!(actual.revision, 18, "BE-S02-F005-{variant}");
                let error = actual.error.expect("active journal records retry guidance");
                assert_eq!(error.code, "interrupted");
                assert!(error.retryable);
                assert!(error.message.to_lowercase().contains("resume"));
                let persisted: Snapshot =
                    serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
                assert_eq!(persisted.revision, actual.revision);
                assert!(
                    persisted.status == Status::Interrupted,
                    "BE-S02-F005-{variant}: Interrupted status is durable"
                );
                assert_eq!(persisted.error.unwrap().code, "interrupted");
            } else {
                assert_eq!(
                    actual.revision, before.revision,
                    "terminal history is untouched"
                );
                assert_eq!(
                    std::fs::read(&path).unwrap(),
                    before_bytes,
                    "terminal journal bytes remain unchanged"
                );
            }
            assert_eq!(
                fixture.context.load_state().await.credentials.vast_api_key,
                ACCOUNT_A,
                "journal recovery does not mutate app state"
            );
            clear_test_jobs(fixture.root.path()).await;
        }

        for (variant, contents) in [
            (
                "V04",
                serde_json::to_vec(&snapshot(43, Status::Running, 8)).unwrap(),
            ),
            ("V05", b"{ malformed journal".to_vec()),
            ("V06", vec![b' '; 64 * 1024 + 1]),
        ] {
            let fixture = fixture(tempfile::tempdir().unwrap(), ACCOUNT_A);
            let path = journal_path(fixture.root.path(), ACCOUNT_A, 42);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(&path, &contents).unwrap();

            assert!(
                job(&fixture.context, ACCOUNT_A, 42).await.is_err(),
                "BE-S02-F005-T001-{variant}: invalid journal is rejected"
            );
            assert_eq!(
                std::fs::read(&path).unwrap(),
                contents,
                "BE-S02-F005-T001-{variant}: rejected journal bytes are preserved"
            );
            assert_eq!(
                fixture.context.load_state().await.credentials.vast_api_key,
                ACCOUNT_A,
                "rejected journal does not mutate app state"
            );
            clear_test_jobs(fixture.root.path()).await;
        }

        let fixture_a = fixture(tempfile::tempdir().unwrap(), ACCOUNT_A);
        let path_a = journal_path(fixture_a.root.path(), ACCOUNT_A, 42);
        std::fs::create_dir_all(path_a.parent().unwrap()).unwrap();
        let original = serde_json::to_vec(&snapshot(42, Status::Running, 9)).unwrap();
        std::fs::write(&path_a, &original).unwrap();
        let context_b = context_for(fixture_a.root.path(), ACCOUNT_B);
        let path_b = journal_path(fixture_a.root.path(), ACCOUNT_B, 42);

        let account_b_job = job(&context_b, ACCOUNT_B, 42)
            .await
            .expect("account B reads only its own journal scope");
        assert!(
            account_b_job.snapshot.lock().await.status == Status::NotStarted,
            "account B receives an empty job in its own scope"
        );
        assert_eq!(
            context_b.load_state().await.credentials.vast_api_key,
            ACCOUNT_B
        );
        assert!(!path_b.exists(), "account B lookup creates no journal");
        assert_eq!(
            std::fs::read(&path_a).unwrap(),
            original,
            "account A journal is neither read nor rewritten by account B"
        );
        clear_test_jobs(fixture_a.root.path()).await;
    }

    #[test]
    fn be_s02_f005_t002_requires_the_exact_current_operation_id() {
        let current = snapshot(81, Status::Running, 23);
        let original = serde_json::to_vec(&current).unwrap();

        for (case, supplied) in [
            ("missing", None),
            ("stale-stop", Some("old-operation")),
            ("stale-resume", Some("different-operation")),
            ("empty", Some("")),
        ] {
            assert!(
                require_operation(&current, supplied).is_err(),
                "BE-S02-F005-T002-{case}: missing or stale operation ID is rejected"
            );
            assert_eq!(
                serde_json::to_vec(&current).unwrap(),
                original,
                "BE-S02-F005-T002-{case}: rejected ID does not mutate journal state"
            );
        }
        assert!(
            require_operation(&current, Some("op-current")).is_ok(),
            "BE-S02-F005-T002-V02: exact current operation ID is accepted"
        );
        assert_eq!(serde_json::to_vec(&current).unwrap(), original);
    }
}
