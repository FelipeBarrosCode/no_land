use std::sync::Arc;
use std::{
    collections::HashMap,
    sync::atomic::{AtomicBool, AtomicU64, Ordering},
    time::Instant,
};

use tauri::{AppHandle, Emitter};
use tokio::sync::{Mutex, RwLock};
use tracing::{error, warn};

use crate::{
    errors::{AppError, AppResult},
    models::{
        app_state::{OfferCandidate, PersistedAppState},
        events::{
            ProvisioningEvent, SharedStorageProgressEvent, SharedStorageRestoreCompletedEvent,
        },
    },
};

use super::{app_config::AppConfig, state_store::StateStore};

#[path = "active_agent_operations.rs"]
mod active_operations;
pub use active_operations::ActiveAgentOperation;
use active_operations::ActiveAgentOperations;

#[derive(Clone)]
pub struct AppContext {
    pub config: AppConfig,
    pub state_store: Arc<dyn StateStore>,
    pub state: Arc<RwLock<PersistedAppState>>,
    /// Captured and advanced under `state`'s lock so restored settings cannot
    /// revive an in-flight catalog read from an earlier account/profile scope.
    pub(crate) storage_catalog_epoch: Arc<AtomicU64>,
    pub http_client: reqwest::Client,
    pub feedback: Arc<super::feedback::FeedbackProgramService>,
    pub provisioning_logs: Arc<RwLock<Vec<ProvisioningEvent>>>,
    pub offer_cache: Arc<RwLock<Vec<OfferCandidate>>>,
    pub(super) docker_test_cache:
        Arc<parking_lot::Mutex<super::docker_test_rental::DockerTestCache>>,

    pub orchestration_guard: Arc<Mutex<bool>>,
    pub quit_rental_cleanup: Arc<AtomicBool>,
    /// Native target of the current provisioning job; zero until Vast assigns one.
    /// Target changes are serialized by `orchestration_guard`.
    pub provisioning_instance_id: Arc<AtomicU64>,
    pub provisioning_epoch: Arc<AtomicU64>,
    pub cancel_requested: Arc<AtomicBool>,
    pub pending_start: Arc<Mutex<Option<OrchestrationStartRequest>>>,
    pub wireguard_mutation_in_progress: Arc<AtomicBool>,
    /// True while Moonlight is connecting, streaming, or reconnecting. This
    /// prevents background transport maintenance from changing a manually
    /// selected path underneath an active stream.
    pub stream_network_active: Arc<AtomicBool>,
    pub network_allocation_lock: Arc<Mutex<()>>,
    pub connection_decisions: Arc<Mutex<HashMap<u64, ConnectionDecisionState>>>,
    pub shared_storage_progress: tokio::sync::broadcast::Sender<SharedStorageProgressEvent>,
    pub shared_storage_restore_completed:
        tokio::sync::broadcast::Sender<SharedStorageRestoreCompletedEvent>,
    active_agent_operations: Arc<RwLock<ActiveAgentOperations>>,
    pub(crate) spend_stop_jobs: Arc<std::sync::Mutex<super::spend_tracker::BudgetStopJobs>>,
    pub(crate) spend_stop_slots: Arc<tokio::sync::Semaphore>,
}

#[derive(Debug, Clone)]
pub struct ConnectionDecisionState {
    pub observed_active: Option<noland_network_contracts::state::TransportKind>,
    pub candidate: Option<noland_network_contracts::state::TransportKind>,
    pub consecutive_wins: u8,
    pub last_transport_change: Option<Instant>,
}

impl Default for ConnectionDecisionState {
    fn default() -> Self {
        Self {
            observed_active: None,
            candidate: None,
            consecutive_wins: 0,
            last_transport_change: None,
        }
    }
}

pub struct WireGuardMutationGuard {
    flag: Arc<AtomicBool>,
}

impl Drop for WireGuardMutationGuard {
    fn drop(&mut self) {
        self.flag.store(false, Ordering::SeqCst);
    }
}

#[derive(Debug, Clone)]
pub enum OrchestrationStartRequest {
    SelectedOffer,
    ExistingInstance(u64),
    ApprovedRental(ApprovedRental),
}

#[derive(Debug, Clone)]
pub struct ApprovedRental {
    pub offer: OfferCandidate,
    pub storage_gb: u32,
    pub max_hourly_price: f64,
    pub fingerprint: String,
}

pub fn rental_fingerprint(offer: &OfferCandidate, state: &PersistedAppState) -> String {
    noland_mcp::policy::fingerprint(&serde_json::json!({
        "offer":offer,"storageGb":state.server_preferences.storage_gb,"template":state.server_preferences.template_hash,
        "account":noland_mcp::policy::fingerprint(&state.credentials.vast_api_key),
        "customSetupRevision":state.custom_setup.revision,
    }).to_string())
}

impl AppContext {
    /// Resolve the desktop account bound to this machine, falling back to the
    /// configured legacy account for machines created before identity persistence.
    pub async fn desktop_username_for_instance(&self, instance_id: u64) -> String {
        let state = self.state.read().await;
        state
            .provisioned_servers
            .iter()
            .find(|server| server.instance_id == instance_id)
            .and_then(|server| server.desktop_username.clone())
            .or_else(|| {
                (state.instance.instance_id == Some(instance_id))
                    .then(|| state.instance.desktop_username.clone())
                    .flatten()
            })
            .unwrap_or_else(|| self.config.audio_target_user.clone())
    }

    pub async fn desktop_username_for_active_instance(&self) -> String {
        let state = self.state.read().await;
        state
            .instance
            .desktop_username
            .clone()
            .or_else(|| {
                state.instance.instance_id.and_then(|instance_id| {
                    state
                        .provisioned_servers
                        .iter()
                        .find(|server| server.instance_id == instance_id)
                        .and_then(|server| server.desktop_username.clone())
                })
            })
            .unwrap_or_else(|| self.config.audio_target_user.clone())
    }

    pub fn new(
        config: AppConfig,
        state_store: Arc<dyn StateStore>,
        initial_state: PersistedAppState,
    ) -> Self {
        let feedback = Arc::new(super::feedback::FeedbackProgramService::new(
            state_store.path(),
        ));
        Self {
            config,
            state_store,
            feedback,
            state: Arc::new(RwLock::new(initial_state)),
            storage_catalog_epoch: Arc::new(AtomicU64::new(0)),
            http_client: reqwest::Client::new(),
            provisioning_logs: Arc::new(RwLock::new(Vec::new())),
            offer_cache: Arc::new(RwLock::new(Vec::new())),
            docker_test_cache: Arc::default(),

            orchestration_guard: Arc::new(Mutex::new(false)),
            quit_rental_cleanup: Arc::new(AtomicBool::new(false)),
            provisioning_instance_id: Arc::new(AtomicU64::new(0)),
            provisioning_epoch: Arc::new(AtomicU64::new(0)),
            cancel_requested: Arc::new(AtomicBool::new(false)),
            pending_start: Arc::new(Mutex::new(None)),
            wireguard_mutation_in_progress: Arc::new(AtomicBool::new(false)),
            stream_network_active: Arc::new(AtomicBool::new(false)),
            network_allocation_lock: Arc::new(Mutex::new(())),
            connection_decisions: Arc::new(Mutex::new(HashMap::new())),
            shared_storage_progress: tokio::sync::broadcast::channel(64).0,
            shared_storage_restore_completed: tokio::sync::broadcast::channel(16).0,
            active_agent_operations: Arc::new(RwLock::new(ActiveAgentOperations::default())),
            spend_stop_jobs: Arc::new(std::sync::Mutex::new(Default::default())),
            spend_stop_slots: Arc::new(tokio::sync::Semaphore::new(2)),
        }
    }

    pub fn set_stream_network_active(&self, active: bool) {
        self.stream_network_active.store(active, Ordering::SeqCst);
    }

    pub async fn active_agent_operation(
        &self,
        instance_id: u64,
        kind: Option<&str>,
    ) -> Option<ActiveAgentOperation> {
        self.active_agent_operations
            .read()
            .await
            .get(instance_id, kind)
    }

    pub async fn retain_agent_operation(&self, operation: ActiveAgentOperation) {
        self.active_agent_operations.write().await.retain(operation);
    }

    pub async fn agent_operation_by_id(
        &self,
        instance_id: u64,
        operation_id: &str,
    ) -> Option<ActiveAgentOperation> {
        self.active_agent_operations
            .read()
            .await
            .get_by_id(instance_id, operation_id)
    }

    pub async fn clear_agent_operation(&self, instance_id: u64, operation_id: &str) {
        self.active_agent_operations
            .write()
            .await
            .clear(instance_id, operation_id);
    }

    pub fn is_stream_network_active(&self) -> bool {
        self.stream_network_active.load(Ordering::SeqCst)
    }

    pub fn try_begin_wireguard_mutation(&self) -> Option<WireGuardMutationGuard> {
        self.wireguard_mutation_in_progress
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .ok()
            .map(|_| WireGuardMutationGuard {
                flag: self.wireguard_mutation_in_progress.clone(),
            })
    }

    pub fn begin_wireguard_mutation(&self) -> AppResult<WireGuardMutationGuard> {
        self.try_begin_wireguard_mutation().ok_or_else(|| {
            AppError::Command(
                "A managed tunnel operation is already running. Wait for it to finish before retrying."
                    .to_string(),
            )
        })
    }

    pub async fn update_state<F>(&self, update: F) -> AppResult<PersistedAppState>
    where
        F: FnOnce(&mut PersistedAppState),
    {
        let mut state = self.state.write().await;
        let mut next_state = state.clone();
        update(&mut next_state);
        self.state_store.save_state(&next_state).await?;
        self.invalidate_docker_test_cache(&state, &next_state);
        self.invalidate_storage_catalog(&state, &next_state);
        *state = next_state.clone();
        // This observer never changes app state or blocks the rental on feedback errors.
        // Keep state-lock ordering consistent: publish first, release, then checkpoint feedback.
        self.feedback
            .publish_local_permission(&next_state.feedback_program);
        drop(state);
        super::feedback::observe_persisted_state(self.clone(), next_state.clone()).await;
        Ok(next_state)
    }

    pub async fn load_state(&self) -> PersistedAppState {
        self.state.read().await.clone()
    }

    pub async fn reload_state_from_disk(&self) -> AppResult<PersistedAppState> {
        // Loading also migrates/saves the document. Serialize the entire reload
        // with updates so an older snapshot cannot erase a just-saved choice.
        let mut state = self.state.write().await;
        let fresh_state = self.state_store.load_state().await?;
        self.invalidate_docker_test_cache(&state, &fresh_state);
        self.invalidate_storage_catalog(&state, &fresh_state);
        *state = fresh_state.clone();
        self.feedback
            .publish_local_permission(&fresh_state.feedback_program);
        Ok(fresh_state)
    }

    // Both callers hold the state write lock and invoke this before publishing.
    fn invalidate_storage_catalog(&self, current: &PersistedAppState, next: &PersistedAppState) {
        if super::shared_storage::local_catalog::catalog_state_changed(current, next) {
            self.storage_catalog_epoch.fetch_add(1, Ordering::SeqCst);
        }
    }

    // Invalidate while the state write lock is still held, so a request cannot
    // publish against the old settings or revive approvals by changing them back.
    fn invalidate_docker_test_cache(&self, current: &PersistedAppState, next: &PersistedAppState) {
        if current.server_preferences != next.server_preferences
            || current.credentials.vast_api_key != next.credentials.vast_api_key
        {
            *self.docker_test_cache.lock() = Default::default();
        }
    }

    pub async fn emit_progress(&self, app: &AppHandle, mut event: ProvisioningEvent) {
        let target = self.provisioning_instance_id.load(Ordering::SeqCst);
        event.instance_id = (target != 0).then_some(target);
        {
            let mut logs = self.provisioning_logs.write().await;
            logs.insert(0, event.clone());
            logs.truncate(500);
        }

        if let Err(error) = app.emit("orchestration:progress", event.clone()) {
            warn!("failed to emit orchestration progress: {error}");
        }

        if event.is_error {
            error!("{}", event.message);
            if let Some(details) = event.details {
                error!("{details}");
            }
        }
    }

    pub fn emit_shared_storage_progress(&self, event: SharedStorageProgressEvent) {
        let _ = self.shared_storage_progress.send(event);
    }

    pub fn emit_shared_storage_restore_completed(&self, event: SharedStorageRestoreCompletedEvent) {
        let _ = self.shared_storage_restore_completed.send(event);
    }
}

#[cfg(test)]
mod desktop_username_tests {
    use super::*;
    use crate::{
        models::app_state::ProvisionedServerState,
        services::{app_config::AppConfig, state_store::JsonStateStore},
    };

    #[tokio::test]
    async fn desktop_username_lookup_is_machine_scoped_and_legacy_safe() {
        let root = tempfile::tempdir().unwrap();
        let config = AppConfig::default();
        let store = Arc::new(JsonStateStore::new(
            root.path().join("state.json"),
            config.state_schema_version,
        ));
        let mut state = PersistedAppState::default();
        let mut server = ProvisionedServerState::new(42);
        server.desktop_username = Some("profile_player".into());
        state.provisioned_servers.push(server);
        state.instance.instance_id = Some(42);
        state.instance.desktop_username = Some("profile_player".into());
        let context = AppContext::new(config, store, state);

        assert_eq!(
            context.desktop_username_for_instance(42).await,
            "profile_player"
        );
        assert_eq!(
            context.desktop_username_for_instance(99).await,
            context.config.audio_target_user
        );
        assert_eq!(
            context.desktop_username_for_active_instance().await,
            "profile_player"
        );
    }
}
