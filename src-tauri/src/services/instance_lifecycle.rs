use std::{
    collections::{HashMap, HashSet},
    future::Future,
    path::Path,
    sync::atomic::Ordering,
    time::{Duration, Instant},
};

use serde::{Deserialize, Serialize};
use serde_json::Value;
use tracing::{info, warn};

use crate::{
    errors::{AppError, AppResult},
    models::{
        app_state::{
            ExecutionBackend, InstanceState, MoonlightState, OrchestrationState,
            PostWireGuardSetupState, ProvisionedServerState, WireGuardState,
        },
        vast::VastInstance,
    },
};

use super::{
    app_context::AppContext,
    remote_exec::RemoteExec,
    shared_storage::shared_storage_manager::SharedStorageManager,
    vast_api::VastApiClient,
    wireguard::{remove_local_wireguard_config, teardown_local_wireguard_client},
};

/// The destruction reservation is independent of the old action's guard.
/// Its Drop cannot accidentally reopen admission while the delete is in flight.
#[derive(Default)]
struct LifecycleReservations {
    actions: HashMap<(u64, ActionAccess), String>,
    destroying: HashSet<u64>,
}

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub(crate) enum ActionAccess {
    Exclusive,
    CloudDeletion,
    StorageTransfer,
    Stream,
    FileTransfer,
    WorkspaceTransfer,
}

impl ActionAccess {
    fn compatible(self, other: Self) -> bool {
        matches!(
            (self, other),
            (
                Self::Stream,
                Self::CloudDeletion
                    | Self::StorageTransfer
                    | Self::FileTransfer
                    | Self::WorkspaceTransfer
            ) | (
                Self::CloudDeletion
                    | Self::StorageTransfer
                    | Self::FileTransfer
                    | Self::WorkspaceTransfer,
                Self::Stream
            ) | (Self::CloudDeletion, Self::WorkspaceTransfer)
                | (Self::WorkspaceTransfer, Self::CloudDeletion)
        )
    }
}

impl LifecycleReservations {
    fn reserve(&mut self, instance_id: u64, action: &str, access: ActionAccess) -> AppResult<()> {
        self.check_not_destroying(instance_id)?;
        if let Some((_, running)) = self
            .actions
            .iter()
            .filter(|((instance, _), _)| *instance == instance_id)
            .filter(|((_, held), _)| !access.compatible(*held))
            .min_by_key(|((_, held), _)| {
                !matches!(
                    held,
                    ActionAccess::CloudDeletion | ActionAccess::StorageTransfer
                )
            })
        {
            return Err(AppError::InstanceBusy(format!(
                "{action} cannot run on rental {instance_id} while {running} is in progress."
            )));
        }
        self.actions.insert((instance_id, access), action.into());
        Ok(())
    }

    fn check_not_destroying(&self, instance_id: u64) -> AppResult<()> {
        if self.destroying.contains(&instance_id) {
            return Err(AppError::Command(
                "This instance is already being destroyed.".into(),
            ));
        }
        Ok(())
    }

    fn reserve_destroy(&mut self, instance_id: u64) -> AppResult<()> {
        self.check_not_destroying(instance_id)?;
        if self
            .actions
            .contains_key(&(instance_id, ActionAccess::CloudDeletion))
        {
            return Err(AppError::Command(
                "Cloud deletion is in progress. Wait for it to finish before destroying this rental.".into(),
            ));
        }
        self.destroying.insert(instance_id);
        Ok(())
    }
}

#[cfg(test)]
mod reservation_tests {
    use super::{ActionAccess, LifecycleReservations};

    #[test]
    fn confirmed_destroy_reserves_a_busy_target_without_releasing_its_action() {
        let mut locks = LifecycleReservations::default();
        locks
            .reserve(42, "storage backup", ActionAccess::Exclusive)
            .unwrap();
        assert!(locks.reserve_destroy(42).is_ok());
        assert!(locks.reserve_destroy(42).is_err());
        locks.actions.remove(&(42, ActionAccess::Exclusive));
        assert!(locks.check_not_destroying(42).is_err());
        assert!(locks.check_not_destroying(43).is_ok());
        locks.destroying.remove(&42);
        assert!(locks.check_not_destroying(42).is_ok());
    }

    #[test]
    fn cloud_deletion_overlaps_compatible_actions_in_either_order() {
        for compatible in [ActionAccess::Stream, ActionAccess::WorkspaceTransfer] {
            for (first, second) in [
                (ActionAccess::CloudDeletion, compatible),
                (compatible, ActionAccess::CloudDeletion),
            ] {
                let mut locks = LifecycleReservations::default();
                locks.reserve(42, "first", first).unwrap();
                locks.reserve(42, "second", second).unwrap();
                assert!(locks
                    .reserve(42, "backup", ActionAccess::Exclusive)
                    .is_err());
                assert!(locks.reserve(42, "duplicate", compatible).is_err());
                assert!(locks.reserve_destroy(42).is_err());
                locks.actions.remove(&(42, compatible));
                assert!(locks
                    .reserve(42, "backup", ActionAccess::Exclusive)
                    .is_err());
                locks.reserve(42, "replacement", compatible).unwrap();
                locks
                    .reserve(43, "backup", ActionAccess::Exclusive)
                    .unwrap();
            }
        }
    }

    #[test]
    fn streaming_and_storage_transfers_do_not_block_each_other() {
        for transfer in [
            ActionAccess::StorageTransfer,
            ActionAccess::FileTransfer,
            ActionAccess::WorkspaceTransfer,
        ] {
            for (first, second) in [
                (transfer, ActionAccess::Stream),
                (ActionAccess::Stream, transfer),
            ] {
                let mut locks = LifecycleReservations::default();
                locks.reserve(42, "first", first).unwrap();
                locks.reserve(42, "second", second).unwrap();
                assert!(locks.reserve(42, "duplicate", transfer).is_err());
                assert!(locks
                    .reserve(42, "reboot", ActionAccess::Exclusive)
                    .is_err());
                locks.actions.remove(&(42, ActionAccess::Stream));
                locks
                    .reserve(42, "reconnect", ActionAccess::Stream)
                    .unwrap();
            }
        }
    }
}

static LIFECYCLE_ACTIONS: std::sync::OnceLock<std::sync::Mutex<LifecycleReservations>> =
    std::sync::OnceLock::new();

fn get_lifecycle_actions() -> &'static std::sync::Mutex<LifecycleReservations> {
    LIFECYCLE_ACTIONS.get_or_init(|| std::sync::Mutex::new(LifecycleReservations::default()))
}

pub(crate) struct DestroyActionGuard {
    instance_id: u64,
}

impl Drop for DestroyActionGuard {
    fn drop(&mut self) {
        if let Ok(mut actions) = get_lifecycle_actions().lock() {
            actions.destroying.remove(&self.instance_id);
        }
    }
}

/// Shared by UI, MCP, and scheduled lifecycle actions. RAII also releases a
/// reservation if a caller is cancelled or fails before its final await.
pub struct InstanceActionGuard {
    instance_id: u64,
    access: ActionAccess,
}

impl InstanceActionGuard {
    pub(crate) fn instance_id(&self) -> u64 {
        self.instance_id
    }
}

impl Drop for InstanceActionGuard {
    fn drop(&mut self) {
        if let Ok(mut actions) = get_lifecycle_actions().lock() {
            actions.actions.remove(&(self.instance_id, self.access));
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SunshineSetting {
    pub key: String,
    pub value: Value,
    pub label: String,
    pub description: Option<String>,
    pub category: String,
    pub value_type: String,
    pub requires_restart: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SunshineSettingsResponse {
    pub settings: Vec<SunshineSetting>,
    pub raw: HashMap<String, Value>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SunshineSettingsUpdatePayload {
    pub settings: HashMap<String, Value>,
}

pub struct InstanceLifecycleService;

impl InstanceLifecycleService {
    async fn sunshine_backend(context: &AppContext, id: u64) -> AppResult<ExecutionBackend> {
        let state = context.load_state().await;
        if let Some(backend) = state
            .provisioned_servers
            .iter()
            .find(|server| server.instance_id == id)
            .and_then(|server| server.execution_backend)
        {
            return Ok(backend);
        }
        let key = state.credentials.vast_api_key;
        if key.is_empty() {
            return Err(AppError::Authentication);
        }
        let vast = VastApiClient::new(
            context.http_client.clone(),
            context.config.vast_base_url.clone(),
            key.clone(),
        );
        let instances = tokio::time::timeout(Duration::from_secs(10), vast.list_instances())
            .await
            .map_err(|_| {
                AppError::Timeout("Vast rental ownership verification timed out".into())
            })??;
        if context.load_state().await.credentials.vast_api_key != key {
            return Err(AppError::Cancelled);
        }
        let mut matches = instances.iter().filter(|instance| instance.id == id);
        let backend = matches.next().and_then(VastInstance::execution_backend);
        match (backend, matches.next()) {
            (Some(backend), None) => Ok(backend),
            _ => Err(AppError::InvalidInput(
                "Vast did not confirm the selected rental's execution backend.".into(),
            )),
        }
    }

    async fn resolve_sunshine_api_target(
        context: &AppContext,
        instance_id: u64,
    ) -> AppResult<(String, u16)> {
        let state = context.state.read().await;
        let provisioned = state
            .provisioned_servers
            .iter()
            .find(|server| server.instance_id == instance_id);

        let host = provisioned
            .and_then(|server| {
                [
                    Some(server.wireguard_server_ip.as_str()),
                    Some(server.moonlight_host_address.as_str()),
                ]
                .into_iter()
                .flatten()
                .map(str::trim)
                .find(|value| !value.is_empty())
                .map(ToOwned::to_owned)
            })
            .or_else(|| {
                if state.instance.instance_id != Some(instance_id) {
                    return None;
                }
                let candidate = state.wireguard.server_ip.trim();
                (!candidate.is_empty()).then(|| candidate.to_string())
            })
            .or_else(|| {
                if state.post_wireguard_setup.current_instance_id != Some(instance_id) {
                    return None;
                }
                let candidate = state.post_wireguard_setup.moonlight_host.trim();
                (!candidate.is_empty()).then(|| candidate.to_string())
            })
            .ok_or_else(|| {
                AppError::InvalidInput(
                    "WireGuard tunnel not established. Cannot reach Sunshine API.".to_string(),
                )
            })?;

        Ok((host, 47990))
    }

    pub async fn reconcile_owned_instances(
        context: &AppContext,
        owned_instances: &[VastInstance],
        provider_key: &str,
    ) -> AppResult<()> {
        if context.load_state().await.credentials.vast_api_key != provider_key {
            return Err(AppError::Cancelled);
        }
        let owned_instance_ids: HashSet<u64> =
            owned_instances.iter().map(|instance| instance.id).collect();
        let feedback_context = context.clone();
        let feedback_owned = owned_instance_ids.clone();
        let explicitly_destroyed: Vec<u64> = owned_instances
            .iter()
            .filter(|instance| {
                matches!(
                    instance.status.to_ascii_lowercase().as_str(),
                    "destroyed" | "deleted"
                )
            })
            .map(|instance| instance.id)
            .collect();
        let feedback_key = provider_key.to_string();
        let _ = super::feedback::native_task(async move {
            if !feedback_context.feedback.locally_running() {
                return;
            }
            let Some(_reconciliation) = feedback_context.feedback.try_reconciliation() else {
                return;
            };
            if feedback_context.load_state().await.credentials.vast_api_key != feedback_key {
                return;
            }
            feedback_context
                .feedback
                .reconcile_missing(&feedback_context, &feedback_owned)
                .await;
            let api = VastApiClient::new(
                feedback_context.http_client.clone(),
                feedback_context.config.vast_base_url.clone(),
                feedback_key.clone(),
            );
            for id in feedback_context
                .feedback
                .tracked_instances(&feedback_context)
                .await
            {
                let confirmed = if explicitly_destroyed.contains(&id) {
                    true
                } else if !feedback_owned.contains(&id) {
                    // A complete successful list plus a targeted authenticated 404 is
                    // positive removal evidence. Timeouts and malformed lists are not.
                    matches!(
                        tokio::time::timeout(Duration::from_secs(5), api.get_instance(id)).await,
                        Ok(Err(AppError::NotFound(_)))
                    )
                } else {
                    false
                };
                if confirmed
                    && feedback_context.load_state().await.credentials.vast_api_key == feedback_key
                {
                    feedback_context
                        .feedback
                        .confirmed_external_destroy(&feedback_context, id)
                        .await;
                }
            }
        })
        .await;
        Self::remove_local_instances_missing_from_owned_set(context, &owned_instance_ids).await?;

        context
            .update_state(|state| {
                if state.credentials.vast_api_key != provider_key {
                    return;
                }
                for instance in owned_instances {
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
                    record.execution_backend = super::runtime_backend::effective_backend(
                        instance,
                        record.execution_backend,
                    );
                    if state.instance.instance_id == Some(instance.id) {
                        state.instance.execution_backend = record.execution_backend;
                        record.offer_id = state.instance.offer_id.or(record.offer_id);
                    }
                    if instance.machine_id.is_some() {
                        record.machine_id = instance.machine_id.clone();
                    }
                    if state.instance.instance_id == Some(instance.id)
                        && instance.machine_id.is_some()
                    {
                        state.instance.machine_id = instance.machine_id.clone();
                    }
                    record.status = instance.status.clone();
                    record.ssh_host = instance.ssh_host.clone();
                    record.ssh_port = instance.ssh_port;
                    record.ssh_command = instance.ssh_command.clone();
                    record.hourly_price = instance.hourly_price;
                    record.compute_hourly_price = instance.compute_hourly_price;
                    record.storage_hourly_price = instance.storage_hourly_price;

                    if !instance.wireguard_host_ip.trim().is_empty() {
                        record.wireguard_server_ip = instance.wireguard_host_ip.trim().to_string();
                        if record.moonlight_host_address.trim().is_empty() {
                            record.moonlight_host_address =
                                instance.wireguard_host_ip.trim().to_string();
                        }
                    }
                }
            })
            .await?;

        Ok(())
    }

    async fn remove_local_instances_missing_from_owned_set(
        context: &AppContext,
        owned_instance_ids: &HashSet<u64>,
    ) -> AppResult<()> {
        let (removed_records, should_clear_active_instance, should_clear_post_wireguard_setup) = {
            let state = context.state.read().await;
            let removed = state
                .provisioned_servers
                .iter()
                .filter(|record| !owned_instance_ids.contains(&record.instance_id))
                .cloned()
                .collect::<Vec<ProvisionedServerState>>();
            let clear_active = state
                .instance
                .instance_id
                .map(|instance_id| !owned_instance_ids.contains(&instance_id))
                .unwrap_or(false);
            let clear_post_wireguard = state
                .post_wireguard_setup
                .current_instance_id
                .map(|instance_id| !owned_instance_ids.contains(&instance_id))
                .unwrap_or(false);
            (removed, clear_active, clear_post_wireguard)
        };

        for record in &removed_records {
            if record.wireguard_config_path.trim().is_empty() {
                continue;
            }

            let config_path = Path::new(&record.wireguard_config_path);
            if let Err(error) = teardown_local_wireguard_client(config_path) {
                warn!(
                    instance_id = record.instance_id,
                    config_path = %config_path.display(),
                    "Failed to stop local WireGuard tunnel during owned-instance reconciliation cleanup: {}",
                    error
                );
            }

            remove_local_wireguard_config(config_path)?;
        }

        if removed_records.is_empty()
            && !should_clear_active_instance
            && !should_clear_post_wireguard_setup
        {
            return Ok(());
        }

        info!(
            removed_instances = removed_records.len(),
            clear_active_instance = should_clear_active_instance,
            clear_post_wireguard_setup = should_clear_post_wireguard_setup,
            "Reconciling local instance state against Vast.ai owned instances"
        );

        context
            .update_state(|state| {
                state
                    .provisioned_servers
                    .retain(|record| owned_instance_ids.contains(&record.instance_id));

                if should_clear_active_instance {
                    state.instance = InstanceState::default();
                    state.wireguard = WireGuardState::default();
                    state.moonlight = MoonlightState::default();
                    state.selected_offer = None;
                    state.orchestration_state = OrchestrationState::Idle;
                }

                if should_clear_post_wireguard_setup {
                    state.post_wireguard_setup = PostWireGuardSetupState::default();
                }
            })
            .await?;

        Ok(())
    }

    async fn fetch_sunshine_raw_config(
        host: &str,
        port: u16,
        sunshine_username: &str,
        sunshine_password: &str,
    ) -> AppResult<HashMap<String, Value>> {
        if sunshine_username.trim().is_empty() || sunshine_password.trim().is_empty() {
            return Err(AppError::InvalidInput(
                "Sunshine username and password are required.".to_string(),
            ));
        }

        let client = sunshine_api_client()?;
        let endpoint = format!("https://{host}:{port}/api/config");
        let response = client
            .get(&endpoint)
            .basic_auth(sunshine_username, Some(sunshine_password))
            .send()
            .await
            .map_err(|error| {
                AppError::Provisioning(format!(
                    "Failed to reach Sunshine config endpoint on {endpoint}: {error}"
                ))
            })?;

        if !response.status().is_success() {
            let status = response.status();
            let body = response.text().await.unwrap_or_default();
            return Err(AppError::Provisioning(format!(
                "Sunshine config request failed with {status}: {body}"
            )));
        }

        response.json().await.map_err(|error| {
            AppError::Serialization(format!("Invalid Sunshine config payload: {error}"))
        })
    }

    async fn post_sunshine_raw_config(
        host: &str,
        port: u16,
        payload: &HashMap<String, Value>,
        sunshine_username: &str,
        sunshine_password: &str,
    ) -> AppResult<()> {
        if sunshine_username.trim().is_empty() || sunshine_password.trim().is_empty() {
            return Err(AppError::InvalidInput(
                "Sunshine username and password are required.".to_string(),
            ));
        }

        let json_body = serde_json::to_string(payload)
            .map_err(|e| AppError::Serialization(format!("Failed to serialize settings: {e}")))?;

        let client = sunshine_api_client()?;
        let endpoint = format!("https://{host}:{port}/api/config");
        let response = client
            .post(&endpoint)
            .basic_auth(sunshine_username, Some(sunshine_password))
            .header("Content-Type", "application/json")
            .body(json_body)
            .send()
            .await
            .map_err(|error| {
                AppError::Provisioning(format!(
                    "Failed to reach Sunshine config update endpoint on {endpoint}: {error}"
                ))
            })?;

        if !response.status().is_success() {
            let status = response.status();
            let body = response.text().await.unwrap_or_default();
            return Err(AppError::Provisioning(format!(
                "Sunshine config update failed with {status}: {body}"
            )));
        }

        Ok(())
    }

    /// Acquire a lifecycle action lock for an instance.
    pub(crate) async fn begin_action(
        context: &AppContext,
        instance_id: u64,
        action: &str,
    ) -> AppResult<InstanceActionGuard> {
        Self::begin_compatible_action(context, instance_id, action, ActionAccess::Exclusive).await
    }

    pub(crate) async fn begin_compatible_action(
        context: &AppContext,
        instance_id: u64,
        action: &str,
        access: ActionAccess,
    ) -> AppResult<InstanceActionGuard> {
        let provisioning = context.orchestration_guard.lock().await;
        if context.quit_rental_cleanup.load(Ordering::SeqCst) {
            return Err(AppError::Command(
                "No Land is destroying rentals before quitting.".into(),
            ));
        }
        if *provisioning {
            return Err(AppError::Command("Provisioning is running; wait for its current stage before another machine mutation".into()));
        }
        let mut actions = get_lifecycle_actions()
            .lock()
            .map_err(|_| AppError::State("Instance action lock is unavailable".into()))?;
        actions.reserve(instance_id, action, access)?;
        Ok(InstanceActionGuard {
            instance_id,
            access,
        })
    }

    pub(crate) fn ensure_actions_idle() -> AppResult<()> {
        super::docker_play::ensure_play_idle()?;
        let actions = get_lifecycle_actions()
            .lock()
            .map_err(|_| AppError::State("Instance action lock is unavailable".into()))?;
        if actions.actions.is_empty() && actions.destroying.is_empty() {
            Ok(())
        } else {
            Err(AppError::Command(
                "A cloud-PC action is running. Wait for it before starting provisioning.".into(),
            ))
        }
    }

    /// Pause a provisioned instance. Runs backup first if available.
    pub async fn pause_instance(context: &AppContext, instance_id: u64) -> AppResult<()> {
        Self::pause_instance_inner(context, instance_id, None)
            .await
            .map(|_| ())
    }

    pub(crate) async fn pause_instance_for_budget(
        context: &AppContext,
        instance_id: u64,
        policy: &super::spend_tracker::BudgetStopPolicy,
    ) -> AppResult<bool> {
        Self::pause_instance_inner(context, instance_id, Some(policy)).await
    }

    async fn pause_instance_inner(
        context: &AppContext,
        instance_id: u64,
        policy: Option<&super::spend_tracker::BudgetStopPolicy>,
    ) -> AppResult<bool> {
        let _action = Self::begin_action(context, instance_id, "pause").await?;

        let result = async {
            let api_key = {
                let state = context.state.read().await;
                if policy.is_some_and(|policy| !policy.authorized(&state, instance_id)) {
                    return Ok(false);
                }
                state.credentials.vast_api_key.clone()
            };
            if api_key.trim().is_empty() {
                return Err(AppError::InvalidInput("Vast API key is missing.".into()));
            }
            // Run backup first if shared storage is configured
            Self::maybe_run_backup_first(context, instance_id).await?;

            {
                let state = context.state.read().await;
                // Backup may take minutes. Recheck authorization immediately
                // before the destructive request and never retarget credentials.
                if policy.is_some_and(|policy| !policy.authorized(&state, instance_id)) {
                    return Ok(false);
                }
                if state.credentials.vast_api_key.trim() != api_key.trim() {
                    return Err(AppError::Cancelled);
                }
            }

            let vast = VastApiClient::new(
                context.http_client.clone(),
                context.config.vast_base_url.clone(),
                api_key.clone(),
            );

            vast.pause_instance(instance_id).await?;
            context
                .update_state(|state| {
                    if state.credentials.vast_api_key.trim() != api_key.trim() {
                        return;
                    }
                    let now = chrono::Utc::now();
                    state
                        .spend
                        .record_instance_transition(instance_id, false, now);
                    if policy.is_some_and(|policy| {
                        crate::models::spend::month_key(now) == policy.month()
                    }) {
                        // Only a confirmed successful pause earns the restart override.
                        state.spend.mark_auto_stopped(instance_id);
                    }
                })
                .await?;
            info!(instance_id = instance_id, "Instance paused successfully");
            Ok(true)
        }
        .await;

        result
    }

    pub(crate) fn ensure_not_destroying(instance_id: u64) -> AppResult<()> {
        get_lifecycle_actions()
            .lock()
            .map_err(|_| AppError::State("Instance action lock is unavailable".into()))?
            .check_not_destroying(instance_id)
    }

    pub(crate) async fn reserve_destroy(
        context: &AppContext,
        instance_id: u64,
    ) -> AppResult<DestroyActionGuard> {
        if instance_id == 0 {
            return Err(AppError::InvalidInput(
                "Select an existing rental to destroy.".into(),
            ));
        }
        let provisioning = context.orchestration_guard.lock().await;
        let same_target =
            *provisioning && context.provisioning_instance_id.load(Ordering::SeqCst) == instance_id;
        get_lifecycle_actions()
            .lock()
            .map_err(|_| AppError::State("Instance action lock is unavailable".into()))?
            .reserve_destroy(instance_id)?;
        let reservation = DestroyActionGuard { instance_id };
        if same_target {
            context.cancel_requested.store(true, Ordering::SeqCst);
            // Do not immediately restart the stopped setup or start a queued rental.
            context.pending_start.lock().await.take();
        } else {
            let mut pending = context.pending_start.lock().await;
            if matches!(pending.as_ref(), Some(super::app_context::OrchestrationStartRequest::ExistingInstance(id)) if *id == instance_id)
            {
                pending.take();
            }
        }
        drop(provisioning);
        if same_target {
            // Let the stage release its local state writers before applying DELETE
            // and removing the instance. Unrelated provisioning need not finish.
            tokio::time::timeout(Duration::from_secs(180), async {
                while context.provisioning_instance_id.load(Ordering::SeqCst) == instance_id {
                    tokio::time::sleep(Duration::from_millis(150)).await;
                }
            }).await.map_err(|_| AppError::Command("Provisioning has not reached a safe stop yet. No destroy request was sent. Try again when the current stage stops.".into()))?;
        }
        Ok(reservation)
    }

    /// Keep the reservation through cleanup, but send DELETE before waiting on
    /// the local session. A stale session must not delay the provider request.
    pub(crate) async fn destroy_instance(
        context: &AppContext,
        action: DestroyActionGuard,
        expected_provider_key: &str,
        teardown_after_confirmation: impl Future<Output = ()>,
    ) -> AppResult<()> {
        let instance_id = action.instance_id;

        let result = async {
            let state = context.load_state().await;
            let wireguard_config_path = state.provisioned_servers.iter()
                .find(|record| record.instance_id == instance_id)
                .map(|record| record.wireguard_config_path.clone())
                .filter(|path| !path.trim().is_empty())
                .or_else(|| (state.instance.instance_id == Some(instance_id))
                    .then(|| state.wireguard.config_path.clone()))
                .unwrap_or_default();
            let api_key = state.credentials.vast_api_key;
            if expected_provider_key != api_key {
                return Err(AppError::Cancelled);
            }
            if api_key.trim().is_empty() {
                return Err(AppError::InvalidInput("Vast API key is missing.".into()));
            }
            let vast = VastApiClient::new(
                context.http_client.clone(),
                context.config.vast_base_url.clone(),
                api_key.clone(),
            );
            vast.destroy_instance(instance_id).await?;
            let cleanup_started = Instant::now();
            teardown_after_confirmation.await;
            let feedback_context = context.clone();
            let _ = super::feedback::native_task(async move {
                feedback_context.feedback.confirmed_destroy(&feedback_context, instance_id).await;
            }).await;

            // A successful DELETE is authoritative for this ID, not for the
            // rest of the inventory (which another provisioning job may change).
            let provisioning = context.orchestration_guard.lock().await;
            let other_provisioning = *provisioning;
            let latest = context.load_state().await;
            let same_account = latest.credentials.vast_api_key.trim() == api_key.trim();
            if same_account && !wireguard_config_path.trim().is_empty()
                && !latest.provisioned_servers.iter().any(|record| {
                    record.instance_id != instance_id && record.wireguard_config_path == wireguard_config_path
                })
                && (latest.instance.instance_id == Some(instance_id)
                    || latest.wireguard.config_path != wireguard_config_path)
            {
                let config_path = Path::new(&wireguard_config_path);
                if let Err(error) = teardown_local_wireguard_client(config_path) {
                    warn!(instance_id, %error, "Failed to stop the destroyed instance's WireGuard tunnel");
                }
                if let Err(error) = remove_local_wireguard_config(config_path) {
                    warn!(instance_id, %error, "Failed to remove the destroyed instance's WireGuard configuration");
                }
            }
            if let Err(error) = context.update_state(|state| {
                if state.credentials.vast_api_key.trim() != api_key.trim() { return; }
                state.spend.record_instance_destroyed(instance_id, chrono::Utc::now());
                super::provider_creation::resolve_confirmed_destruction(state, &api_key, instance_id);
                state.provisioned_servers.retain(|record| record.instance_id != instance_id);
                if state.instance.instance_id == Some(instance_id) {
                    state.instance = InstanceState::default();
                    state.wireguard = WireGuardState::default();
                    state.moonlight = MoonlightState::default();
                    if !other_provisioning {
                        state.selected_offer = None;
                        state.orchestration_state = OrchestrationState::Idle;
                    }
                }
                if state.post_wireguard_setup.current_instance_id == Some(instance_id) {
                    state.post_wireguard_setup = PostWireGuardSetupState::default();
                }
            }).await {
                warn!(instance_id, %error, "Provider confirmed destruction but local cleanup could not be saved");
            }
            drop(provisioning);

            info!(instance_id, cleanup_ms = cleanup_started.elapsed().as_millis() as u64, "Instance destroyed successfully");
            Ok(())
        }
        .await;

        result
    }

    /// Run backup before pause if shared storage is configured.
    async fn maybe_run_backup_first(context: &AppContext, instance_id: u64) -> AppResult<()> {
        let state = context.state.read().await;
        let provisioning_completed = state
            .provisioned_servers
            .iter()
            .find(|record| record.instance_id == instance_id)
            .is_some_and(|record| {
                record.steps.post_provision_completed
                    || record.steps.pairing_completed
                    || matches!(
                        record.last_state,
                        crate::models::app_state::OrchestrationState::Ready
                    )
            });
        let ss_enabled = state.shared_storage.settings.enabled;
        let has_credentials = !state
            .shared_storage
            .settings
            .backblaze_key_id
            .trim()
            .is_empty()
            && !state
                .shared_storage
                .settings
                .backblaze_application_key
                .trim()
                .is_empty();
        let api_key = state.credentials.vast_api_key.clone();
        let has_profile = !state.shared_storage_profiles.is_empty();
        drop(state);

        if !provisioning_completed {
            info!(
                instance_id = instance_id,
                "Provisioning never completed; skipping pre-action backup"
            );
            return Ok(());
        }

        if !has_profile && (!ss_enabled || !has_credentials) {
            info!(
                instance_id = instance_id,
                "Shared storage not configured, skipping pre-action backup"
            );
            return Ok(());
        }

        info!(
            instance_id = instance_id,
            "Running backup before instance lifecycle action"
        );

        if api_key.trim().is_empty() {
            return Err(AppError::InvalidInput(
                "Vast API key is missing for pre-action backup.".to_string(),
            ));
        }

        // Build RemoteExec for the target instance (not global active instance).
        let vast = VastApiClient::new(
            context.http_client.clone(),
            context.config.vast_base_url.clone(),
            api_key,
        );
        let remote = build_remote_exec_for_instance(context, &vast, instance_id).await?;
        let target_user = context.desktop_username_for_instance(instance_id).await;

        SharedStorageManager::seal_before_stop(context, &remote, instance_id, &target_user).await?;

        info!(
            instance_id = instance_id,
            "Pre-action backup completed successfully"
        );
        Ok(())
    }

    /// Get Sunshine settings from the provisioned instance via its REST API.
    pub async fn get_sunshine_settings(
        context: &AppContext,
        instance_id: u64,
        sunshine_username: &str,
        sunshine_password: &str,
    ) -> AppResult<SunshineSettingsResponse> {
        let raw = match Self::sunshine_backend(context, instance_id).await? {
            ExecutionBackend::Docker => {
                super::docker_display::sunshine_settings(
                    context,
                    instance_id,
                    "sunshine-read",
                    sunshine_username,
                    sunshine_password,
                    &HashMap::new(),
                )
                .await?
            }
            ExecutionBackend::Kvm => {
                let (host, port) = Self::resolve_sunshine_api_target(context, instance_id).await?;
                Self::fetch_sunshine_raw_config(&host, port, sunshine_username, sunshine_password)
                    .await?
            }
        };

        let settings = raw
            .iter()
            .map(|(key, value)| SunshineSetting {
                key: key.clone(),
                value: value.clone(),
                label: friendly_label(key),
                description: description_for_key(key).map(|s| s.to_string()),
                category: category_for_key(key).to_string(),
                value_type: infer_value_type(value),
                requires_restart: requires_restart(key),
            })
            .collect();

        Ok(SunshineSettingsResponse { settings, raw })
    }

    /// Update Sunshine settings on the provisioned instance.
    pub async fn update_sunshine_settings(
        context: &AppContext,
        instance_id: u64,
        payload: SunshineSettingsUpdatePayload,
        sunshine_username: &str,
        sunshine_password: &str,
    ) -> AppResult<()> {
        if Self::sunshine_backend(context, instance_id).await? == ExecutionBackend::Docker {
            super::docker_display::sunshine_settings(
                context,
                instance_id,
                "sunshine-save",
                sunshine_username,
                sunshine_password,
                &payload.settings,
            )
            .await?;
            return Ok(());
        }
        let (server_ip, port) = Self::resolve_sunshine_api_target(context, instance_id).await?;

        Self::post_sunshine_raw_config(
            &server_ip,
            port,
            &payload.settings,
            sunshine_username,
            sunshine_password,
        )
        .await?;

        info!("Sunshine settings updated successfully");
        Ok(())
    }

    pub async fn reset_sunshine_settings(
        context: &AppContext,
        instance_id: u64,
        sunshine_username: &str,
        sunshine_password: &str,
    ) -> AppResult<()> {
        if Self::sunshine_backend(context, instance_id).await? == ExecutionBackend::Docker {
            super::docker_display::sunshine_settings(
                context,
                instance_id,
                "sunshine-reset",
                sunshine_username,
                sunshine_password,
                &HashMap::new(),
            )
            .await?;
            return Ok(());
        }
        let (server_ip, port) = Self::resolve_sunshine_api_target(context, instance_id).await?;

        let mut current =
            Self::fetch_sunshine_raw_config(&server_ip, port, sunshine_username, sunshine_password)
                .await?;

        current.insert(
            "port".to_string(),
            Value::from(context.config.sunshine.port),
        );
        current.insert("origin_web_ui_allowed".to_string(), Value::from("all"));
        current.insert("system_tray".to_string(), Value::from("disabled"));
        current.insert("upnp".to_string(), Value::from("off"));
        current.insert(
            "encoder".to_string(),
            Value::from(context.config.sunshine.encoder.clone()),
        );
        current.insert(
            "av1_mode".to_string(),
            Value::from(context.config.sunshine.av1_mode),
        );
        current.insert(
            "hevc_mode".to_string(),
            Value::from(context.config.sunshine.hevc_mode),
        );
        current.insert(
            "nvenc_preset".to_string(),
            Value::from(context.config.sunshine.nvenc_preset),
        );
        current.insert(
            "fec_percentage".to_string(),
            Value::from(context.config.sunshine.fec_percentage),
        );
        current.insert(
            "ping_timeout".to_string(),
            Value::from(context.config.sunshine.ping_timeout),
        );

        Self::post_sunshine_raw_config(
            &server_ip,
            port,
            &current,
            sunshine_username,
            sunshine_password,
        )
        .await?;

        info!("Sunshine settings reset to provision defaults successfully");
        Ok(())
    }

    pub async fn save_instance_to_shared_storage(
        context: &AppContext,
        instance_id: u64,
    ) -> AppResult<crate::models::app_state::BackupStatusResponse> {
        super::runtime_backend::require_streaming_backend(context, instance_id).await?;
        let _action = Self::begin_compatible_action(
            context,
            instance_id,
            "storage backup",
            ActionAccess::StorageTransfer,
        )
        .await?;
        let api_key = {
            let state = context.state.read().await;
            state.credentials.vast_api_key.clone()
        };
        if api_key.trim().is_empty() {
            return Err(AppError::InvalidInput("Vast API key is missing.".into()));
        }
        let vast = VastApiClient::new(
            context.http_client.clone(),
            context.config.vast_base_url.clone(),
            api_key,
        );
        let remote = build_remote_exec_for_instance(context, &vast, instance_id).await?;
        let target_user = context.desktop_username_for_instance(instance_id).await;
        SharedStorageManager::trigger_backup(
            context,
            &remote,
            instance_id,
            &target_user,
            &["*".to_string()],
            "manual",
        )
        .await?;
        SharedStorageManager::get_backup_status(context).await
    }

    pub async fn sync_instance_from_shared_storage(
        context: &AppContext,
        instance_id: u64,
    ) -> AppResult<String> {
        let _ = (context, instance_id);
        Err(AppError::InvalidInput(
            "Shared storage now only restores files you explicitly select in the interface. Open Sync and choose the files or folders you want."
                .to_string(),
        ))
    }

    pub async fn list_shared_storage_objects(
        context: &AppContext,
        instance_id: u64,
    ) -> AppResult<Vec<crate::models::app_state::SharedStorageObjectEntry>> {
        info!(
            instance_id = instance_id,
            "instance lifecycle list_shared_storage_objects start"
        );
        if super::shared_storage::docker_upload::selected(context, instance_id).await {
            let remote = super::shared_storage::docker_upload::remote(context, instance_id).await?;
            return super::shared_storage::docker_upload::catalog(context, &remote, instance_id)
                .await;
        }
        super::runtime_backend::require_streaming_backend(context, instance_id).await?;
        super::shared_storage::browse::list(
            context,
            instance_id,
            super::shared_storage::browse::BrowseTarget::Cloud,
        )
        .await
    }

    pub async fn sync_instance_from_shared_storage_selected(
        context: &AppContext,
        instance_id: u64,
        selected_paths: Vec<String>,
    ) -> AppResult<String> {
        if super::shared_storage::docker_upload::selected(context, instance_id).await {
            let _action = Self::begin_compatible_action(
                context,
                instance_id,
                "storage restore",
                ActionAccess::StorageTransfer,
            )
            .await?;
            let remote = super::shared_storage::docker_upload::remote(context, instance_id).await?;
            return super::shared_storage::docker_upload::restore(
                context,
                &remote,
                instance_id,
                &selected_paths,
            )
            .await;
        }
        super::runtime_backend::require_streaming_backend(context, instance_id).await?;
        let _action = Self::begin_compatible_action(
            context,
            instance_id,
            "storage restore",
            ActionAccess::StorageTransfer,
        )
        .await?;
        info!(
            instance_id = instance_id,
            selected_count = selected_paths.len(),
            "instance lifecycle sync_selected start"
        );
        let api_key = {
            let state = context.state.read().await;
            state.credentials.vast_api_key.clone()
        };

        if api_key.trim().is_empty() {
            return Err(AppError::InvalidInput(
                "Vast API key is missing.".to_string(),
            ));
        }

        let vast = VastApiClient::new(
            context.http_client.clone(),
            context.config.vast_base_url.clone(),
            api_key,
        );

        let remote = build_remote_exec_for_instance(context, &vast, instance_id).await?;
        let target_user = context.desktop_username_for_instance(instance_id).await;
        let result = SharedStorageManager::restore_selected_paths(
            context,
            &remote,
            instance_id,
            &target_user,
            &selected_paths,
        )
        .await;
        if result.is_ok() {
            info!(
                instance_id = instance_id,
                "instance lifecycle sync_selected complete"
            );
        }
        result
    }

    pub async fn list_instance_exportable_objects(
        context: &AppContext,
        instance_id: u64,
    ) -> AppResult<Vec<crate::models::app_state::SharedStorageObjectEntry>> {
        if super::shared_storage::docker_upload::selected(context, instance_id).await {
            let remote = super::shared_storage::docker_upload::remote(context, instance_id).await?;
            return super::shared_storage::docker_upload::list(context, &remote, instance_id).await;
        }
        super::runtime_backend::require_streaming_backend(context, instance_id).await?;
        super::shared_storage::browse::list(
            context,
            instance_id,
            super::shared_storage::browse::BrowseTarget::RemotePc,
        )
        .await
    }

    pub async fn save_instance_to_shared_storage_selected(
        context: &AppContext,
        instance_id: u64,
        selected_paths: Vec<String>,
    ) -> AppResult<String> {
        if super::shared_storage::docker_upload::selected(context, instance_id).await {
            let _action = Self::begin_compatible_action(
                context,
                instance_id,
                "storage backup",
                ActionAccess::StorageTransfer,
            )
            .await?;
            let remote = super::shared_storage::docker_upload::remote(context, instance_id).await?;
            return super::shared_storage::docker_upload::upload(
                context,
                &remote,
                instance_id,
                &selected_paths,
                crate::models::app_state::BackupPerformanceMode::Fast,
            )
            .await;
        }
        super::runtime_backend::require_streaming_backend(context, instance_id).await?;
        let _action = Self::begin_compatible_action(
            context,
            instance_id,
            "storage backup",
            ActionAccess::StorageTransfer,
        )
        .await?;
        let api_key = {
            let state = context.state.read().await;
            state.credentials.vast_api_key.clone()
        };
        if api_key.trim().is_empty() {
            return Err(AppError::InvalidInput(
                "Vast API key is missing.".to_string(),
            ));
        }

        let vast = VastApiClient::new(
            context.http_client.clone(),
            context.config.vast_base_url.clone(),
            api_key,
        );

        let remote = build_remote_exec_for_instance(context, &vast, instance_id).await?;
        let target_user = context.desktop_username_for_instance(instance_id).await;
        SharedStorageManager::backup_selected_paths(
            context,
            &remote,
            instance_id,
            &target_user,
            &selected_paths,
        )
        .await
    }

    pub async fn cancel_shared_storage_operation(
        context: &AppContext,
        instance_id: u64,
        operation_id: Option<&str>,
    ) -> AppResult<String> {
        let docker = super::shared_storage::docker_upload::selected(context, instance_id).await;
        if !docker {
            super::runtime_backend::require_streaming_backend(context, instance_id).await?;
        }
        let operation = match operation_id {
            Some(id) => context.agent_operation_by_id(instance_id, id).await,
            None => context.active_agent_operation(instance_id, None).await,
        }
        .ok_or_else(|| AppError::InvalidInput("No shared storage operation is running.".into()))?;
        if operation.instance_id != instance_id {
            return Err(AppError::InvalidInput(
                "The running shared storage operation belongs to a different instance.".into(),
            ));
        }
        if docker {
            let remote = super::shared_storage::docker_upload::remote(context, instance_id).await?;
            return super::shared_storage::docker_upload::cancel(
                context,
                &remote,
                instance_id,
                &operation.operation_id,
            )
            .await;
        }
        // A user's cancellation intent must also veto the local lifecycle
        // continuation if the cancel RPC is lost or races terminal completion.
        if operation.kind == "seal" {
            SharedStorageManager::request_seal_cancellation(instance_id, &operation.operation_id);
        }
        let api_key = {
            let state = context.state.read().await;
            state.credentials.vast_api_key.clone()
        };
        if api_key.trim().is_empty() {
            return Err(AppError::InvalidInput("Vast API key is missing.".into()));
        }
        let vast = VastApiClient::new(
            context.http_client.clone(),
            context.config.vast_base_url.clone(),
            api_key,
        );
        let remote = build_remote_exec_for_instance(context, &vast, instance_id).await?;
        info!(
            instance_id,
            operation_id = %operation.operation_id,
            kind = %operation.kind,
            "cancelling shared storage operation"
        );
        let result = crate::services::shared_storage::agent_runtime::call_agent_raw(
            &remote,
            "CancelOperation",
            serde_json::json!({"operation_id": operation.operation_id}),
        )
        .await?;
        Ok(result.to_string())
    }

    pub async fn storage_deletion(
        context: &AppContext,
        instance_id: u64,
        target: &str,
        selected_paths: Option<&[String]>,
        plan_id: Option<&str>,
    ) -> AppResult<serde_json::Value> {
        if super::shared_storage::docker_upload::selected(context, instance_id).await {
            if target != "cloud" {
                return Err(AppError::InvalidInput(
                    "Deleting installed applications from a Docker rental is not supported.".into(),
                ));
            }
            let _action = Self::begin_compatible_action(
                context,
                instance_id,
                "cloud storage deletion",
                ActionAccess::CloudDeletion,
            )
            .await?;
            let remote = super::shared_storage::docker_upload::remote(context, instance_id).await?;
            return SharedStorageManager::docker_cloud_deletion(
                context,
                &remote,
                instance_id,
                selected_paths,
                plan_id,
            )
            .await;
        }
        super::runtime_backend::require_streaming_backend(context, instance_id).await?;
        let access = if target == "cloud" {
            ActionAccess::CloudDeletion
        } else {
            ActionAccess::Exclusive
        };
        let _action =
            Self::begin_compatible_action(context, instance_id, "storage deletion", access).await?;
        let api_key = context.state.read().await.credentials.vast_api_key.clone();
        if api_key.trim().is_empty() {
            return Err(AppError::InvalidInput("Vast API key is missing.".into()));
        }
        let vast = VastApiClient::new(
            context.http_client.clone(),
            context.config.vast_base_url.clone(),
            api_key,
        );
        let remote = build_remote_exec_for_instance(context, &vast, instance_id).await?;
        SharedStorageManager::deletion_request(
            context,
            &remote,
            instance_id,
            &context.desktop_username_for_instance(instance_id).await,
            target,
            selected_paths,
            plan_id,
        )
        .await
    }
}

pub async fn build_remote_exec_for_instance(
    context: &AppContext,
    vast: &VastApiClient,
    instance_id: u64,
) -> AppResult<RemoteExec> {
    let state = context.state.read().await.clone();
    let private_key_path = state.ssh.private_key_path.clone();
    if private_key_path.trim().is_empty() {
        return Err(AppError::InvalidInput(
            "SSH private key path is empty. Run provisioning first.".to_string(),
        ));
    }

    let ssh_user = if state.ssh.ssh_username.trim().is_empty() {
        context.config.ssh_user.clone()
    } else {
        state.ssh.ssh_username.clone()
    };
    let ssh_password = state.ssh.ssh_password.clone();

    let instance = vast.get_instance(instance_id).await?;
    let ssh_host = if instance.public_ip.trim().is_empty() {
        instance.ssh_host.clone()
    } else {
        instance.public_ip.clone()
    };
    if ssh_host.trim().is_empty() || instance.ssh_port == 0 {
        return Err(AppError::InvalidInput(format!(
            "Instance {} SSH details are unavailable.",
            instance_id
        )));
    }

    Ok(RemoteExec {
        ssh_user,
        ssh_host,
        ssh_port: instance.ssh_port,
        private_key_path,
        ssh_password,
    })
}

fn sunshine_api_client() -> AppResult<reqwest::Client> {
    reqwest::Client::builder()
        .timeout(Duration::from_secs(20))
        .danger_accept_invalid_certs(true)
        .build()
        .map_err(|error| AppError::Command(format!("Failed to build Sunshine API client: {error}")))
}

fn category_for_key(key: &str) -> &'static str {
    match key {
        "locale"
        | "sunshine_name"
        | "min_log_level"
        | "global_prep_cmd"
        | "notify_pre_releases"
        | "system_tray" => "General",
        "controller"
        | "gamepad"
        | "ds4_back_as_touchpad_click"
        | "motion_as_ds4"
        | "touchpad_as_ds4"
        | "ds5_inputtino_randomize_mac"
        | "back_button_timeout"
        | "keyboard"
        | "key_repeat_delay"
        | "key_repeat_frequency"
        | "always_send_scancodes"
        | "key_rightalt_to_key_win"
        | "mouse"
        | "high_resolution_scrolling"
        | "native_pen_touch"
        | "keybindings" => "Input",
        "audio_sink"
        | "virtual_sink"
        | "stream_audio"
        | "install_steam_audio_drivers"
        | "adapter_name"
        | "output_name"
        | "dd_configuration_option"
        | "dd_resolution_option"
        | "dd_manual_resolution"
        | "dd_refresh_rate_option"
        | "dd_manual_refresh_rate"
        | "dd_hdr_option"
        | "dd_wa_hdr_toggle_delay"
        | "dd_config_revert_delay"
        | "dd_config_revert_on_disconnect"
        | "dd_mode_remapping"
        | "max_bitrate"
        | "minimum_fps_target" => "Audio/Video",
        "upnp"
        | "address_family"
        | "address"
        | "port"
        | "origin_web_ui_allowed"
        | "external_ip"
        | "lan_encryption_mode"
        | "wan_encryption_mode"
        | "ping_timeout" => "Network",
        "file_apps" | "credentials_file" | "log_path" | "pkey" | "cert" | "file_state" => {
            "Config Files"
        }
        "fec_percentage" | "qp" | "min_threads" | "hevc_mode" | "av1_mode" | "capture"
        | "encoder" => "Advanced",
        "nvenc_preset"
        | "nvenc_twopass"
        | "nvenc_spatial_aq"
        | "nvenc_vbv_increase"
        | "nvenc_realtime_hags"
        | "nvenc_latency_over_power"
        | "nvenc_opengl_vulkan_on_dxgi"
        | "nvenc_h264_cavlc" => "NVIDIA NVENC",
        "qsv_preset" | "qsv_coder" | "qsv_slow_hevc" => "Intel QuickSync",
        "amd_usage" | "amd_rc" | "amd_enforce_hrd" | "amd_quality" | "amd_preanalysis"
        | "amd_vbaq" | "amd_coder" => "AMD AMF",
        "vt_coder" | "vt_software" | "vt_realtime" => "VideoToolbox",
        "vaapi_strict_rc_buffer" => "VA-API",
        "sw_preset" | "sw_tune" => "Software Encoder",
        _ => "Other",
    }
}

fn friendly_label(key: &str) -> String {
    let mapping: HashMap<&str, &str> = [
        ("nvenc_preset", "NVENC Preset"),
        ("hevc_mode", "HEVC Mode"),
        ("av1_mode", "AV1 Mode"),
        ("capture", "Capture Method"),
        ("encoder", "Encoder"),
        ("output_name", "Display Output"),
        ("audio_sink", "Audio Sink"),
        ("ping_timeout", "Ping Timeout"),
        ("port", "Sunshine Port"),
        ("address", "Bind Address"),
        ("system_tray", "System Tray"),
        ("upnp", "UPnP"),
        ("fec_percentage", "FEC Percentage"),
        ("origin_web_ui_allowed", "Web UI Access"),
        ("min_log_level", "Min Log Level"),
        ("sunshine_name", "Sunshine Name"),
        ("key_repeat_delay", "Key Repeat Delay"),
        ("key_repeat_frequency", "Key Repeat Frequency"),
        ("back_button_timeout", "Back Button Timeout"),
        ("high_resolution_scrolling", "High Resolution Scrolling"),
        ("gamepad", "Gamepad Type"),
        ("native_pen_touch", "Native Pen/Touch"),
        ("adapter_name", "Video Adapter"),
        ("dd_configuration_option", "Display Configuration"),
        ("dd_resolution_option", "Display Resolution"),
        ("dd_refresh_rate_option", "Display Refresh Rate"),
        ("max_bitrate", "Max Bitrate"),
        ("minimum_fps_target", "Minimum FPS Target"),
        ("qp", "QP"),
        ("min_threads", "Min Threads"),
        ("locale", "Locale"),
    ]
    .into_iter()
    .collect();

    mapping.get(key).map(|s| s.to_string()).unwrap_or_else(|| {
        key.split('_')
            .map(|word| {
                let mut chars = word.chars();
                match chars.next() {
                    None => String::new(),
                    Some(first) => first.to_uppercase().collect::<String>() + chars.as_str(),
                }
            })
            .collect::<Vec<_>>()
            .join(" ")
    })
}

fn description_for_key(key: &str) -> Option<&'static str> {
    match key {
        "locale" => Some("Locale used by the Sunshine web UI."),
        "sunshine_name" => Some("Name shown to Moonlight clients."),
        "min_log_level" => Some("Minimum Sunshine log level."),
        "global_prep_cmd" => Some("Commands executed before and after app launch."),
        "notify_pre_releases" => Some("Enable Sunshine pre-release update notifications."),
        "nvenc_preset" => {
            Some("NVENC encoding quality preset (lower = faster, higher = better quality).")
        }
        "nvenc_twopass" => Some("NVENC two-pass mode selection."),
        "nvenc_spatial_aq" => Some("Enable NVENC spatial adaptive quantization."),
        "nvenc_vbv_increase" => Some("Increase NVENC VBV buffer target."),
        "nvenc_realtime_hags" => Some("Enable NVENC real-time scheduling with HAGS on Windows."),
        "nvenc_latency_over_power" => Some("Favor lower latency over power efficiency."),
        "nvenc_opengl_vulkan_on_dxgi" => Some("Use DXGI device for OpenGL/Vulkan encode path."),
        "nvenc_h264_cavlc" => Some("Use CAVLC entropy coding for H.264."),
        "hevc_mode" => Some("HEVC encoding mode: 0 = disabled, 1 = enabled, 2 = auto."),
        "av1_mode" => Some("AV1 encoding mode: 0 = disabled, 1 = enabled, 2 = auto."),
        "capture" => Some("Screen capture backend: nvfbc, kms, or x11."),
        "encoder" => Some("Video encoder: nvenc, vaapi, software."),
        "qsv_preset" => Some("Intel QuickSync preset."),
        "qsv_coder" => Some("Intel QuickSync entropy coder mode."),
        "qsv_slow_hevc" => Some("Use slower HEVC path for QuickSync when enabled."),
        "amd_usage" => Some("AMD AMF usage profile."),
        "amd_rc" => Some("AMD AMF rate-control mode."),
        "amd_enforce_hrd" => Some("Force HRD constraints on AMD AMF encoder."),
        "amd_quality" => Some("AMD AMF quality mode."),
        "amd_preanalysis" => Some("Enable AMD AMF pre-analysis."),
        "amd_vbaq" => Some("Enable AMD variance-based adaptive quantization."),
        "amd_coder" => Some("AMD AMF entropy coder mode."),
        "vt_coder" => Some("VideoToolbox entropy coder mode."),
        "vt_software" => Some("Allow VideoToolbox software encoding fallback."),
        "vt_realtime" => Some("Use VideoToolbox real-time encode mode."),
        "vaapi_strict_rc_buffer" => Some("Use strict VA-API rate-control buffering."),
        "sw_preset" => Some("Software encoder preset."),
        "sw_tune" => Some("Software encoder tuning profile."),
        "audio_sink" => Some("PulseAudio/PipeWire sink name for audio capture."),
        "virtual_sink" => Some("Virtual sink used to stream audio while muting host speakers."),
        "stream_audio" => Some("Enable or disable audio streaming."),
        "install_steam_audio_drivers" => {
            Some("Install Steam Streaming Speakers drivers on Windows.")
        }
        "output_name" => Some("Display output identifier Sunshine should stream."),
        "dd_configuration_option" => Some("Windows display device validation/configuration mode."),
        "dd_resolution_option" => Some("Display resolution management mode."),
        "dd_manual_resolution" => Some("Manual resolution when display mode is set to manual."),
        "dd_refresh_rate_option" => Some("Display refresh-rate management mode."),
        "dd_manual_refresh_rate" => Some("Manual refresh rate when display mode is manual."),
        "dd_hdr_option" => Some("Windows HDR handling mode for streamed display."),
        "dd_wa_hdr_toggle_delay" => Some("Delay before applying HDR toggle workaround."),
        "dd_config_revert_delay" => Some("Delay before reverting temporary display configuration."),
        "dd_config_revert_on_disconnect" => {
            Some("Revert display configuration automatically on disconnect.")
        }
        "dd_mode_remapping" => Some("Custom display mode remapping rules."),
        "ping_timeout" => Some("Milliseconds before disconnecting idle clients."),
        "port" => Some("TCP port Sunshine listens on for Moonlight connections."),
        "address" => Some("Bind address used by Sunshine server."),
        "address_family" => Some("Address family preference (IPv4/IPv6)."),
        "fec_percentage" => Some("Forward Error Correction percentage for stream resilience."),
        "system_tray" => Some("Show Sunshine in the system tray and send desktop notifications."),
        "upnp" => Some("Automatically open ports via UPnP (not recommended for cloud VMs)."),
        "origin_web_ui_allowed" => {
            Some("Which origins can access the Web UI: pc, lan, wan, or all.")
        }
        "external_ip" => Some("External IP override for Sunshine network advertisements."),
        "lan_encryption_mode" => Some("Encryption mode for LAN clients."),
        "wan_encryption_mode" => Some("Encryption mode for WAN clients."),
        "controller" => Some("Allow controller input from clients."),
        "gamepad" => Some("Virtual gamepad type: auto, ds4, ds5, x360, xone, switch."),
        "ds4_back_as_touchpad_click" => Some("Map DS4 back/select to touchpad click."),
        "motion_as_ds4" => Some("Treat motion-capable controllers as DS4 in auto mode."),
        "touchpad_as_ds4" => Some("Treat touchpad-capable controllers as DS4 in auto mode."),
        "ds5_inputtino_randomize_mac" => Some("Randomize virtual DS5 MAC address on Linux."),
        "keyboard" => Some("Allow keyboard input from clients."),
        "always_send_scancodes" => {
            Some("Always send keyboard scancodes (Windows compatibility setting).")
        }
        "key_rightalt_to_key_win" => Some("Map right Alt key to Windows key."),
        "mouse" => Some("Allow mouse input from clients."),
        "max_bitrate" => Some("Maximum streaming bitrate in kbps."),
        "file_apps" => Some("Path to Sunshine apps configuration file."),
        "credentials_file" => Some("Path to Sunshine credentials file."),
        "log_path" => Some("Path for Sunshine logs."),
        "pkey" => Some("TLS private key path."),
        "cert" => Some("TLS certificate path."),
        "file_state" => Some("Path to Sunshine runtime state file."),
        _ => None,
    }
}

fn infer_value_type(value: &Value) -> String {
    match value {
        Value::Bool(_) => "boolean".to_string(),
        Value::Number(n) if n.is_i64() || n.is_u64() => "integer".to_string(),
        Value::Number(_) => "float".to_string(),
        Value::Array(_) => "array".to_string(),
        _ => "string".to_string(),
    }
}

#[cfg(test)]
mod destruction_integration_tests {
    use std::{
        path::PathBuf,
        sync::{
            atomic::{AtomicBool, Ordering},
            Arc,
        },
        time::Duration,
    };

    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        net::{TcpListener, TcpStream},
        sync::oneshot,
        task::JoinHandle,
    };

    use crate::{
        models::app_state::{PersistedAppState, ProvisionedServerState},
        services::{
            app_config::AppConfig,
            app_context::{AppContext, OrchestrationStartRequest},
            state_store::{JsonStateStore, StateStore},
        },
    };

    use super::InstanceLifecycleService;

    struct RecordedRequest {
        line: String,
        authorization: Option<String>,
    }

    struct LocalProvider {
        base_url: String,
        request: Option<oneshot::Receiver<RecordedRequest>>,
        release_response: Option<oneshot::Sender<()>>,
        task: JoinHandle<()>,
    }

    impl LocalProvider {
        async fn start(status: &'static str, body: &'static str, hold_response: bool) -> Self {
            let listener = TcpListener::bind("127.0.0.1:0")
                .await
                .expect("BE-S01-F001 local provider binds only to loopback");
            let base_url = format!("http://{}", listener.local_addr().unwrap());
            let (request_tx, request_rx) = oneshot::channel();
            let (release_tx, release_rx) = oneshot::channel();

            let task = tokio::spawn(async move {
                let (mut stream, _) = listener
                    .accept()
                    .await
                    .expect("local provider accepts the expected request");
                let raw = read_request(&mut stream).await;
                let mut lines = raw.lines();
                let line = lines.next().unwrap_or_default().to_string();
                let authorization = lines.find_map(|line| {
                    let (name, value) = line.split_once(':')?;
                    name.eq_ignore_ascii_case("authorization")
                        .then(|| value.trim().to_string())
                });
                let _ = request_tx.send(RecordedRequest {
                    line,
                    authorization,
                });

                if hold_response {
                    let _ = release_rx.await;
                }

                let response = format!(
                    "HTTP/1.1 {status}\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(response.as_bytes()).await;
            });

            Self {
                base_url,
                request: Some(request_rx),
                release_response: hold_response.then_some(release_tx),
                task,
            }
        }

        async fn take_request(&mut self) -> RecordedRequest {
            self.request
                .take()
                .expect("provider request is read once")
                .await
                .expect("destroy request reaches the loopback provider")
        }

        fn release_response(&mut self) {
            if let Some(release) = self.release_response.take() {
                let _ = release.send(());
            }
        }

        async fn finish(&mut self) {
            tokio::time::timeout(Duration::from_secs(2), &mut self.task)
                .await
                .expect("BE-S01-F001 local provider finishes after its one request")
                .expect("local provider task does not panic");
        }
    }

    impl Drop for LocalProvider {
        fn drop(&mut self) {
            self.task.abort();
        }
    }

    async fn read_request(stream: &mut TcpStream) -> String {
        let mut bytes = Vec::with_capacity(2048);
        loop {
            let mut chunk = [0_u8; 2048];
            let count = stream
                .read(&mut chunk)
                .await
                .expect("read loopback HTTP request");
            assert_ne!(count, 0, "request closes before its headers are complete");
            bytes.extend_from_slice(&chunk[..count]);

            let Some(header_end) = bytes.windows(4).position(|part| part == b"\r\n\r\n") else {
                continue;
            };
            let header = std::str::from_utf8(&bytes[..header_end]).unwrap();
            let content_length = header
                .lines()
                .filter_map(|line| line.split_once(':'))
                .find_map(|(name, value)| {
                    name.eq_ignore_ascii_case("content-length")
                        .then(|| value.trim().parse::<usize>().unwrap())
                })
                .unwrap_or(0);
            if bytes.len() >= header_end + 4 + content_length {
                return String::from_utf8(bytes).unwrap();
            }
        }
    }

    struct LifecycleFixture {
        _root: tempfile::TempDir,
        context: AppContext,
        store: Arc<JsonStateStore>,
    }

    async fn fixture(base_url: &str, initial_state: PersistedAppState) -> LifecycleFixture {
        let root = tempfile::tempdir().expect("unique lifecycle test state directory");
        let state_path: PathBuf = root.path().join("state.json");
        let mut config = AppConfig::default();
        config.vast_base_url = base_url.to_string();
        let store = Arc::new(JsonStateStore::new(state_path, config.state_schema_version));
        store
            .save_state(&initial_state)
            .await
            .expect("persist synthetic state before the service call");
        let mut context = AppContext::new(config, store.clone(), initial_state);
        context.http_client = reqwest::Client::builder()
            .no_proxy()
            .build()
            .expect("construct a proxy-free test HTTP client");
        LifecycleFixture {
            _root: root,
            context,
            store,
        }
    }

    fn rental_state(
        provider_key: &str,
        active_instance: u64,
        rentals: &[u64],
    ) -> PersistedAppState {
        let mut state = PersistedAppState::default();
        state.credentials.vast_api_key = provider_key.to_string();
        state.instance.instance_id = Some(active_instance);
        state.instance.status = "running".to_string();
        state.provisioned_servers = rentals
            .iter()
            .copied()
            .map(ProvisionedServerState::new)
            .collect();
        state
    }

    fn assert_delete_request(request: RecordedRequest, instance_id: u64, key: &str) {
        assert_eq!(
            request.line,
            format!("DELETE /api/v0/instances/{instance_id}/ HTTP/1.1"),
            "BE-S01-F001 must send one target-specific DELETE"
        );
        assert_eq!(
            request.authorization.as_deref(),
            Some(format!("Bearer {key}").as_str()),
            "BE-S01-F001 must use only the synthetic account credential"
        );
    }

    async fn assert_persisted_state(
        fixture: &LifecycleFixture,
        expected: &PersistedAppState,
        case_id: &str,
    ) {
        let memory = fixture.context.load_state().await;
        let durable = fixture
            .store
            .load_state()
            .await
            .expect("read isolated test state from disk");
        assert_eq!(
            serde_json::to_value(memory).unwrap(),
            serde_json::to_value(expected).unwrap(),
            "{case_id}: in-memory state must match the expected state"
        );
        assert_eq!(
            serde_json::to_value(durable).unwrap(),
            serde_json::to_value(expected).unwrap(),
            "{case_id}: durable state must match the expected state"
        );
    }

    // BE-S01-F001-T004 — destroying rental 43 must not cancel or wait for provisioning rental 42.
    #[tokio::test]
    async fn be_s01_f001_t004_destroy_unrelated_rental_without_cancelling_provisioning() {
        let mut provider = LocalProvider::start("204 No Content", "", false).await;
        let state = rental_state("synthetic-account-43", 42, &[42, 43]);
        let fixture = fixture(&provider.base_url, state).await;
        *fixture.context.orchestration_guard.lock().await = true;
        fixture
            .context
            .provisioning_instance_id
            .store(42, Ordering::SeqCst);
        *fixture.context.pending_start.lock().await =
            Some(OrchestrationStartRequest::ExistingInstance(43));

        let teardown_ran = Arc::new(AtomicBool::new(false));
        let teardown_probe = teardown_ran.clone();
        let result = tokio::time::timeout(Duration::from_secs(3), async {
            let reservation =
                InstanceLifecycleService::reserve_destroy(&fixture.context, 43).await?;
            assert!(
                !fixture.context.cancel_requested.load(Ordering::SeqCst),
                "BE-S01-F001-T004: unrelated destruction must not cancel target 42"
            );
            assert_eq!(
                fixture
                    .context
                    .provisioning_instance_id
                    .load(Ordering::SeqCst),
                42,
                "BE-S01-F001-T004: active provisioning identity is preserved"
            );
            assert!(fixture.context.pending_start.lock().await.is_none());
            InstanceLifecycleService::destroy_instance(
                &fixture.context,
                reservation,
                "synthetic-account-43",
                async move {
                    teardown_probe.store(true, Ordering::SeqCst);
                },
            )
            .await
        })
        .await
        .expect("BE-S01-F001-T004: unrelated destroy does not wait for target 42");
        result.expect("synthetic 204 response confirms destruction");

        let request = provider.take_request().await;
        assert_delete_request(request, 43, "synthetic-account-43");
        provider.finish().await;
        assert!(teardown_ran.load(Ordering::SeqCst));
        assert!(
            !fixture.context.cancel_requested.load(Ordering::SeqCst),
            "BE-S01-F001-T004: cancel_requested remains false"
        );
        assert!(
            *fixture.context.orchestration_guard.lock().await,
            "BE-S01-F001-T004: provisioning remains active"
        );
        assert_eq!(
            fixture
                .context
                .provisioning_instance_id
                .load(Ordering::SeqCst),
            42
        );
        let resulting_state = fixture.context.load_state().await;
        assert_eq!(resulting_state.instance.instance_id, Some(42));
        assert!(resulting_state
            .provisioned_servers
            .iter()
            .any(|rental| rental.instance_id == 42));
        assert!(!resulting_state
            .provisioned_servers
            .iter()
            .any(|rental| rental.instance_id == 43));
    }

    async fn provider_failure_preserves_state_and_releases_reservation(
        status: &'static str,
        body: &'static str,
        scenario: &'static str,
        instance_id: u64,
    ) {
        let mut provider = LocalProvider::start(status, body, false).await;
        let provider_key = format!("synthetic-account-{instance_id}");
        let initial_state = rental_state(&provider_key, instance_id, &[instance_id]);
        let fixture = fixture(&provider.base_url, initial_state.clone()).await;
        let reservation = InstanceLifecycleService::reserve_destroy(&fixture.context, instance_id)
            .await
            .expect("reserve synthetic rental before provider failure");

        let teardown_ran = Arc::new(AtomicBool::new(false));
        let teardown_probe = teardown_ran.clone();
        let result = tokio::time::timeout(
            Duration::from_secs(3),
            InstanceLifecycleService::destroy_instance(
                &fixture.context,
                reservation,
                &provider_key,
                async move {
                    teardown_probe.store(true, Ordering::SeqCst);
                },
            ),
        )
        .await
        .unwrap_or_else(|_| {
            panic!("BE-S01-F001-T005 ({scenario}): local provider request timed out")
        });
        assert!(
            result.is_err(),
            "BE-S01-F001-T005 ({scenario}): provider failure must be returned"
        );
        assert!(
            !teardown_ran.load(Ordering::SeqCst),
            "BE-S01-F001-T005 ({scenario}): teardown is forbidden before positive provider confirmation"
        );
        assert_persisted_state(&fixture, &initial_state, "BE-S01-F001-T005").await;

        let retry = InstanceLifecycleService::reserve_destroy(&fixture.context, instance_id)
            .await
            .unwrap_or_else(|error| {
                panic!("BE-S01-F001-T005 ({scenario}): reservation released for retry: {error}")
            });
        drop(retry);

        let request = provider.take_request().await;
        assert_delete_request(request, instance_id, &provider_key);
        provider.finish().await;
    }

    // BE-S01-F001-T005 — a terminal HTTP 200 without success is not confirmation.
    #[tokio::test]
    async fn be_s01_f001_t005_false_ack_preserves_state_and_allows_retry() {
        provider_failure_preserves_state_and_releases_reservation(
            "200 OK",
            r#"{"success":false}"#,
            "HTTP 200 with success=false",
            4201,
        )
        .await;
    }

    // BE-S01-F001-T005 — an HTTP server error must not trigger local cleanup.
    #[tokio::test]
    async fn be_s01_f001_t005_server_error_preserves_state_and_allows_retry() {
        provider_failure_preserves_state_and_releases_reservation(
            "503 Service Unavailable",
            r#"{"error":"synthetic failure"}"#,
            "HTTP 503",
            4202,
        )
        .await;
    }

    // BE-S01-F001-T006 — a confirmed DELETE clears only the selected rental, after acknowledgement.
    #[tokio::test]
    async fn be_s01_f001_t006_confirmed_delete_cleans_only_the_selected_rental() {
        let mut provider = LocalProvider::start("204 No Content", "", true).await;
        let mut initial_state = rental_state("synthetic-account-42", 42, &[42, 43]);
        initial_state.instance.feedback_session_id = Some("synthetic-session-42".into());
        initial_state.moonlight.configured = true;
        initial_state.moonlight.session_state = "streaming".into();
        initial_state.post_wireguard_setup.current_instance_id = Some(42);
        let fixture = fixture(&provider.base_url, initial_state.clone()).await;
        let reservation = InstanceLifecycleService::reserve_destroy(&fixture.context, 42)
            .await
            .expect("reserve selected synthetic rental");
        let teardown_ran = Arc::new(AtomicBool::new(false));
        let teardown_probe = teardown_ran.clone();
        let context = fixture.context.clone();
        let destroy = tokio::spawn(async move {
            InstanceLifecycleService::destroy_instance(
                &context,
                reservation,
                "synthetic-account-42",
                async move {
                    teardown_probe.store(true, Ordering::SeqCst);
                },
            )
            .await
        });

        let request = provider.take_request().await;
        assert_delete_request(request, 42, "synthetic-account-42");
        assert!(
            !teardown_ran.load(Ordering::SeqCst),
            "BE-S01-F001-T006: teardown waits for provider acknowledgement"
        );
        assert_persisted_state(&fixture, &initial_state, "BE-S01-F001-T006-before-ack").await;

        provider.release_response();
        let result = tokio::time::timeout(Duration::from_secs(3), destroy)
            .await
            .expect("BE-S01-F001-T006: held local acknowledgement is bounded")
            .expect("destroy task does not panic");
        result.expect("204 No Content positively confirms provider deletion");
        provider.finish().await;
        assert!(teardown_ran.load(Ordering::SeqCst));

        let resulting_state = fixture.context.load_state().await;
        assert_eq!(
            resulting_state.credentials.vast_api_key,
            "synthetic-account-42"
        );
        assert_eq!(resulting_state.instance.instance_id, None);
        assert_eq!(resulting_state.instance.feedback_session_id, None);
        assert!(!resulting_state.moonlight.configured);
        assert_eq!(resulting_state.moonlight.session_state, "idle");
        assert_eq!(
            resulting_state.post_wireguard_setup.current_instance_id,
            None
        );
        assert_eq!(
            resulting_state
                .provisioned_servers
                .iter()
                .map(|rental| rental.instance_id)
                .collect::<Vec<_>>(),
            vec![43],
            "BE-S01-F001-T006: unrelated rental 43 remains"
        );
        let durable_state = fixture.store.load_state().await.unwrap();
        assert_eq!(durable_state.instance.instance_id, None);
        assert_eq!(
            durable_state
                .provisioned_servers
                .iter()
                .map(|rental| rental.instance_id)
                .collect::<Vec<_>>(),
            vec![43],
            "BE-S01-F001-T006: selected-target cleanup is persisted"
        );
    }

    // BE-S01-F001-T007 — an account switch while DELETE is pending suppresses stale-account cleanup.
    #[tokio::test]
    async fn be_s01_f001_t007_account_switch_during_delete_preserves_new_account_state() {
        let mut provider = LocalProvider::start("204 No Content", "", true).await;
        let account_a_state = rental_state("synthetic-account-A", 4207, &[4207]);
        let fixture = fixture(&provider.base_url, account_a_state).await;
        let reservation = InstanceLifecycleService::reserve_destroy(&fixture.context, 4207)
            .await
            .expect("reserve account A rental");
        let context = fixture.context.clone();
        let destroy = tokio::spawn(async move {
            InstanceLifecycleService::destroy_instance(
                &context,
                reservation,
                "synthetic-account-A",
                async {},
            )
            .await
        });

        let request = provider.take_request().await;
        assert_delete_request(request, 4207, "synthetic-account-A");

        let mut account_b_state = rental_state("synthetic-account-B", 99, &[99]);
        account_b_state.instance.feedback_session_id = Some("synthetic-session-B".into());
        account_b_state.provisioned_servers[0].feedback_journal_ref =
            Some("synthetic-journal-B".into());
        fixture
            .context
            .update_state(|state| *state = account_b_state.clone())
            .await
            .expect("switch to synthetic account B while provider response is held");
        assert_persisted_state(&fixture, &account_b_state, "BE-S01-F001-T007-before-ack").await;

        provider.release_response();
        let result = tokio::time::timeout(Duration::from_secs(3), destroy)
            .await
            .expect("BE-S01-F001-T007: held local acknowledgement is bounded")
            .expect("destroy task does not panic");
        result.expect("provider confirms DELETE authorized with account A");
        provider.finish().await;
        assert_persisted_state(&fixture, &account_b_state, "BE-S01-F001-T007-after-ack").await;
    }
}

fn requires_restart(key: &str) -> bool {
    matches!(
        key,
        "port" | "address" | "upnp" | "capture" | "encoder" | "audio_sink" | "adapter_name"
    )
}
