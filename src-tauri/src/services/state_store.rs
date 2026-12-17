use std::path::{Path, PathBuf};

use async_trait::async_trait;
use serde_json::{Map, Value};
use tokio::fs;

use crate::{
    errors::{AppError, AppResult},
    models::app_state::{
        ConnectionProvider, ExecutionBackend, NetworkEndpoint, PathAvailability, PersistedAppState,
        TransportKind, WireGuardSetupStatus, STATE_SCHEMA_VERSION,
    },
    utils::atomic_file::write_atomically,
};

#[async_trait]
pub trait StateStore: Send + Sync {
    async fn load_state(&self) -> AppResult<PersistedAppState>;
    async fn save_state(&self, state: &PersistedAppState) -> AppResult<()>;
    fn path(&self) -> &Path;
}

#[derive(Debug, Clone)]
pub struct JsonStateStore {
    state_path: PathBuf,
    current_version: u32,
}

impl JsonStateStore {
    pub fn new(state_path: PathBuf, current_version: u32) -> Self {
        Self {
            state_path,
            current_version,
        }
    }

    async fn ensure_parent_exists(&self) -> AppResult<()> {
        if let Some(parent) = self.state_path.parent() {
            fs::create_dir_all(parent).await?;
        }
        Ok(())
    }

    fn migrate_value(&self, raw_value: Value) -> AppResult<PersistedAppState> {
        let mut baseline = serde_json::to_value(PersistedAppState::default())?;
        reconcile_json(&mut baseline, &raw_value);

        // Consent is not a preferences object: never merge malformed fields with defaults.
        // A future root schema also cannot authorize collection in this client.
        let feedback = if raw_value
            .get("version")
            .and_then(Value::as_u64)
            .unwrap_or(0)
            <= u64::from(self.current_version)
        {
            raw_value
                .get("feedbackProgram")
                .cloned()
                .and_then(|value| {
                    serde_json::from_value::<crate::models::feedback::FeedbackProgramState>(value)
                        .ok()
                })
                .map(crate::models::feedback::FeedbackProgramState::validated)
                .unwrap_or_default()
        } else {
            Default::default()
        };
        baseline["feedbackProgram"] = serde_json::to_value(feedback)?;
        let mut migrated: PersistedAppState = serde_json::from_value(baseline)?;
        if let Some(offer) = &mut migrated.selected_offer {
            offer.candidate_key = offer.candidate_key();
        }
        let current_instance_id = migrated.instance.instance_id;
        let migrate_v5_runtime = self.current_version >= STATE_SCHEMA_VERSION
            && raw_value.get("version").and_then(Value::as_u64) == Some(5);
        let direct_endpoint = (!migrated.wireguard.endpoint_host.trim().is_empty()
            && migrated.wireguard.endpoint_port != 0)
            .then(|| NetworkEndpoint {
                host: migrated.wireguard.endpoint_host.clone(),
                port: migrated.wireguard.endpoint_port,
            });
        for server in &mut migrated.provisioned_servers {
            // V5 reached NVIDIA provisioning only after the VM gate. A record made
            // by importing the owned-instance list has no such provenance.
            if migrate_v5_runtime
                && server.execution_backend.is_none()
                && server.offer_id.is_some()
                && server.steps.instance_created
                && server.steps.nvidia_headless_configured
            {
                server.execution_backend = Some(ExecutionBackend::Kvm);
                if current_instance_id == Some(server.instance_id) {
                    migrated.instance.execution_backend = server.execution_backend;
                }
            }
            server.connection_provider = ConnectionProvider::Wireguard;
            server.embedded_moonlight_pipeline_enabled = true;
            if server.embedded_moonlight_host_id.trim().is_empty() {
                server.embedded_moonlight_host_id = format!("instance-{}", server.instance_id);
            }
            if Some(server.instance_id) == current_instance_id
                && server.network.direct.endpoint.is_none()
            {
                server.network.direct.endpoint = direct_endpoint.clone();
                if server.network.direct.endpoint.is_some()
                    && migrated.post_wireguard_setup.wireguard_setup_status
                        == WireGuardSetupStatus::Connected
                {
                    server.network.direct.availability = PathAvailability::Ready;
                    server.network.active_transport = Some(TransportKind::Direct);
                }
            }
        }
        migrated.connection_provider = ConnectionProvider::Wireguard;
        if migrated.ssh.ssh_username == "root" && migrated.ssh.ssh_password == "user" {
            migrated.ssh.ssh_password = "password".to_string();
        }
        migrated.version = self.current_version;
        migrated.server_preferences.template_hash =
            if migrated.server_preferences.template_hash.is_empty() {
                "566868bff8b15eef891ee706acbbb5e5".to_string()
            } else {
                migrated.server_preferences.template_hash
            };

        Ok(migrated)
    }

    async fn load_existing_root_map(&self) -> AppResult<Map<String, Value>> {
        if !fs::try_exists(&self.state_path).await? {
            return Ok(Map::new());
        }

        let contents = fs::read_to_string(&self.state_path).await?;
        let raw_value: Value = serde_json::from_str(&contents).map_err(|error| {
            AppError::Serialization(format!(
                "Failed to parse state file at {}: {error}",
                self.state_path.display()
            ))
        })?;

        match raw_value {
            Value::Object(map) => Ok(map),
            _ => Err(AppError::Serialization(format!(
                "State file at {} is not a JSON object",
                self.state_path.display()
            ))),
        }
    }
}

#[async_trait]
impl StateStore for JsonStateStore {
    async fn load_state(&self) -> AppResult<PersistedAppState> {
        self.ensure_parent_exists().await?;

        if !fs::try_exists(&self.state_path).await? {
            let state = PersistedAppState::default();
            self.save_state(&state).await?;
            return Ok(state);
        }

        let contents = fs::read_to_string(&self.state_path).await?;
        let raw_value: Value = serde_json::from_str(&contents).map_err(|error| {
            AppError::Serialization(format!(
                "Failed to parse state file at {} (file preserved): {error}",
                self.state_path.display()
            ))
        })?;
        if !raw_value.is_object() {
            return Err(AppError::Serialization(
                "Persisted state must be a JSON object; existing file was preserved".into(),
            ));
        }
        let migrated = self.migrate_value(raw_value)?;
        self.save_state(&migrated).await?;
        Ok(migrated)
    }

    async fn save_state(&self, state: &PersistedAppState) -> AppResult<()> {
        self.ensure_parent_exists().await?;

        let mut root_map = self.load_existing_root_map().await?;

        let next_value = serde_json::to_value(state)?;
        let mut next_map = match next_value {
            Value::Object(map) => map,
            _ => {
                return Err(AppError::Serialization(
                    "PersistedAppState did not serialize to a JSON object".to_string(),
                ))
            }
        };

        // Keep the legacy slot until the keychain wrapper has safely migrated
        // it, then explicitly overwrite it with the scrubbed projection.
        next_map.insert(
            "sharedStorageCredentials".into(),
            serde_json::to_value(&state.shared_storage_credentials)?,
        );
        for (key, value) in next_map {
            root_map.insert(key, value);
        }

        let body = serde_json::to_vec_pretty(&Value::Object(root_map))?;
        let state_path = self.state_path.clone();
        tokio::task::spawn_blocking(move || write_atomically(&state_path, &body))
            .await
            .map_err(|error| {
                AppError::State(format!("Atomic state writer task failed: {error}"))
            })??;
        Ok(())
    }

    fn path(&self) -> &Path {
        &self.state_path
    }
}

fn reconcile_json(target: &mut Value, source: &Value) {
    match (target, source) {
        (Value::Object(target_map), Value::Object(source_map)) => {
            for (key, source_value) in source_map {
                match target_map.get_mut(key) {
                    Some(target_value) => reconcile_json(target_value, source_value),
                    None => {
                        // Preserve unknown top-level fields when saving later, but never let
                        // unknown fields influence typed deserialization of PersistedAppState.
                        target_map.insert(key.clone(), source_value.clone());
                    }
                }
            }
        }
        (Value::Array(target_array), Value::Array(source_array)) => {
            if let Some(template) = target_array.first().cloned() {
                *target_array = source_array
                    .iter()
                    .map(|source_item| {
                        let mut item = template.clone();
                        reconcile_json(&mut item, source_item);
                        item
                    })
                    .collect();
            } else {
                *target_array = source_array.clone();
            }
        }
        (target_slot @ Value::Null, source_value) => {
            *target_slot = source_value.clone();
        }
        (target_slot @ Value::Bool(_), source_value @ Value::Bool(_))
        | (target_slot @ Value::Number(_), source_value @ Value::Number(_))
        | (target_slot @ Value::String(_), source_value @ Value::String(_)) => {
            *target_slot = source_value.clone();
        }
        // If an older or manually edited state file has the wrong shape for a
        // known field, keep the current default for that field instead of making
        // the whole state fail to deserialize and resetting the user.
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn v5_preserves_provisioned_vm_provenance_but_leaves_unclassified_imports_unknown() {
        use crate::models::app_state::{ExecutionBackend, STATE_SCHEMA_VERSION};
        let mut state = PersistedAppState {
            version: 5,
            ..Default::default()
        };
        let mut vm = ProvisionedServerState::new(37);
        vm.offer_id = Some(730);
        vm.steps.instance_created = true;
        vm.steps.nvidia_headless_configured = true;
        state
            .provisioned_servers
            .extend([vm, ProvisionedServerState::new(38)]);
        state.instance.instance_id = Some(37);
        let store = JsonStateStore::new(PathBuf::new(), STATE_SCHEMA_VERSION);
        let migrated = store
            .migrate_value(serde_json::to_value(state).unwrap())
            .unwrap();
        assert_eq!(migrated.version, STATE_SCHEMA_VERSION);
        assert_eq!(
            migrated.provisioned_servers[0].execution_backend,
            Some(ExecutionBackend::Kvm)
        );
        assert_eq!(
            migrated.instance.execution_backend,
            Some(ExecutionBackend::Kvm)
        );
        assert_eq!(migrated.provisioned_servers[1].execution_backend, None);
    }
    use std::path::PathBuf;

    use serde_json::json;
    use tokio::fs;

    use super::{JsonStateStore, StateStore};
    use crate::models::app_state::{
        ConnectionProvider, OrchestrationState, PersistedAppState, ProvisionedServerState,
        TransportKind, WireGuardSetupStatus,
    };

    fn temp_state_path(name: &str) -> PathBuf {
        let base = std::env::temp_dir().join(format!(
            "noland-json-state-store-{name}-{}",
            std::process::id()
        ));
        std::fs::create_dir_all(&base).unwrap();
        base.join("state.json")
    }

    #[tokio::test]
    async fn docker_template_hash_defaults_and_persists_separately_from_kvm() {
        use crate::models::app_state::{
            normalize_docker_template_hash, ServerPreferencesUpdate, STATE_SCHEMA_VERSION,
        };

        let path = temp_state_path("docker-template-hash");
        let store = JsonStateStore::new(path.clone(), STATE_SCHEMA_VERSION);
        fs::write(
            &path,
            r#"{"version":6,"serverPreferences":{"templateHash":"custom-kvm-template"}}"#,
        )
        .await
        .unwrap();
        let mut state = store.load_state().await.unwrap();
        assert_eq!(
            state.server_preferences.template_hash,
            "custom-kvm-template"
        );
        assert_eq!(
            state.server_preferences.docker_template_hash,
            "08f28529944b227aeb7e1370be6609f5"
        );

        let mut legacy_update = serde_json::to_value(&state.server_preferences).unwrap();
        legacy_update
            .as_object_mut()
            .unwrap()
            .remove("dockerTemplateHash");
        assert!(
            serde_json::from_value::<ServerPreferencesUpdate>(legacy_update)
                .unwrap()
                .docker_template_hash
                .is_none()
        );

        state.server_preferences.docker_template_hash =
            normalize_docker_template_hash(" ABCDEF0123456789ABCDEF0123456789 ").unwrap();
        store.save_state(&state).await.unwrap();
        let mut reloaded = store.load_state().await.unwrap();
        assert_eq!(
            reloaded.server_preferences.template_hash,
            "custom-kvm-template"
        );
        assert_eq!(
            reloaded.server_preferences.docker_template_hash,
            "abcdef0123456789abcdef0123456789"
        );

        reloaded.server_preferences.docker_template_hash =
            normalize_docker_template_hash(" ").unwrap();
        store.save_state(&reloaded).await.unwrap();
        let cleared = store.load_state().await.unwrap();
        assert!(cleared.server_preferences.docker_template_hash.is_empty());
        assert_eq!(
            cleared.server_preferences.template_hash,
            "custom-kvm-template"
        );
        assert!(normalize_docker_template_hash("abc").is_none());
        assert!(normalize_docker_template_hash("gabcdef0123456789abcdef012345678").is_none());
        assert!(normalize_docker_template_hash("08f28529944b227aeb7e1370be6609f5a").is_none());
        fs::remove_file(path).await.unwrap();
    }

    #[test]
    fn feedback_consent_is_never_repaired_by_preferences_reconciliation() {
        let store = JsonStateStore::new(PathBuf::from("state.json"), 5);
        let malformed = json!({"version":4,"onboardingCompleted":true,"credentials":{"appUsername":"preserved"},
            "feedbackProgram":{"schemaVersion":1,"enabled":true,"optionalContextEnabled":true}});
        let migrated = store.migrate_value(malformed).unwrap();
        assert!(migrated.onboarding_completed);
        assert_eq!(migrated.credentials.app_username, "preserved");
        assert!(!migrated.feedback_program.enabled);
        assert!(migrated.feedback_program.installation_id.is_none());
        let mut future = serde_json::to_value(PersistedAppState::default()).unwrap();
        future["version"] = json!(999);
        future["feedbackProgram"]["enabled"] = json!(true);
        assert!(
            !store
                .migrate_value(future)
                .unwrap()
                .feedback_program
                .enabled
        );
    }

    #[test]
    fn every_state_enables_embedded_moonlight_for_existing_servers() {
        let store = JsonStateStore::new(PathBuf::from("state.json"), 2);
        let mut state = PersistedAppState::default();
        state.version = 2;
        let mut server = ProvisionedServerState::new(42);
        server.embedded_moonlight_pipeline_enabled = false;
        server.embedded_moonlight_host_id.clear();
        state.provisioned_servers.push(server);

        let migrated = store
            .migrate_value(serde_json::to_value(state).unwrap())
            .unwrap();
        let migrated_server = migrated.provisioned_servers.first().unwrap();

        assert_eq!(migrated.version, 2);
        assert!(migrated_server.embedded_moonlight_pipeline_enabled);
        assert_eq!(migrated_server.embedded_moonlight_host_id, "instance-42");
    }

    #[test]
    fn retired_provider_state_maps_to_managed_tunnel_state() {
        let store = JsonStateStore::new(PathBuf::from("state.json"), 2);
        let migrated = store
            .migrate_value(json!({
                "version": 2,
                "connectionProvider": "tailscale",
                "orchestrationState": "TailscaleConnected"
            }))
            .unwrap();

        assert_eq!(migrated.connection_provider, ConnectionProvider::Wireguard);
        assert_eq!(
            migrated.orchestration_state,
            OrchestrationState::WireGuardConnected
        );
    }

    #[test]
    fn v2_active_tunnel_migrates_to_a_verified_direct_transport() {
        let store = JsonStateStore::new(PathBuf::from("state.json"), 3);
        let mut state = PersistedAppState::default();
        state.version = 2;
        state.instance.instance_id = Some(42);
        state.wireguard.endpoint_host = "203.0.113.20".to_string();
        state.wireguard.endpoint_port = 51820;
        state.post_wireguard_setup.wireguard_setup_status = WireGuardSetupStatus::Connected;
        state
            .provisioned_servers
            .push(ProvisionedServerState::new(42));

        let migrated = store
            .migrate_value(serde_json::to_value(state).unwrap())
            .unwrap();
        let network = &migrated.provisioned_servers[0].network;
        assert_eq!(migrated.version, 3);
        assert_eq!(network.active_transport, Some(TransportKind::Direct));
        assert_eq!(
            network.direct.endpoint.as_ref().unwrap().host,
            "203.0.113.20"
        );
        assert_eq!(network.direct.endpoint.as_ref().unwrap().port, 51820);
    }

    #[tokio::test]
    async fn invalid_state_is_preserved_and_load_fails() {
        let path = temp_state_path("recover-invalid");
        fs::write(&path, b"{ truncated").await.unwrap();

        let store = JsonStateStore::new(path.clone(), 3);
        assert!(store.load_state().await.is_err());
        assert_eq!(fs::read(&path).await.unwrap(), b"{ truncated");
        assert!(store
            .save_state(&PersistedAppState::default())
            .await
            .is_err());
        assert_eq!(fs::read(&path).await.unwrap(), b"{ truncated");
    }

    #[tokio::test]
    async fn non_object_state_is_not_overwritten_with_defaults() {
        let path = temp_state_path("preserve-non-object");
        fs::write(&path, b"[]").await.unwrap();
        let store = JsonStateStore::new(path.clone(), 3);
        assert!(store.load_state().await.is_err());
        assert!(store
            .save_state(&PersistedAppState::default())
            .await
            .is_err());
        assert_eq!(fs::read(&path).await.unwrap(), b"[]");
    }

    #[tokio::test]
    async fn incompatible_state_fields_are_reconciled_without_resetting_user_state() {
        let path = temp_state_path("reconcile-incompatible");
        fs::write(
            &path,
            serde_json::to_vec(&json!({
                "version": 1,
                "onboardingCompleted": true,
                "credentials": {
                    "appUsername": "felipe",
                    "appPassword": "secret",
                    "vastApiKey": "vast-key"
                },
                "moonlightPreferences": {
                    "width": "invalid",
                    "height": 1664
                },
                "serverPreferences": {
                    "storageGb": "bad",
                    "templateHash": "abc123"
                }
            }))
            .unwrap(),
        )
        .await
        .unwrap();

        let store = JsonStateStore::new(path.clone(), 3);
        let recovered = store.load_state().await.unwrap();

        assert!(recovered.onboarding_completed);
        assert_eq!(recovered.credentials.app_username, "felipe");
        assert_eq!(recovered.credentials.vast_api_key, "vast-key");
        assert_eq!(recovered.version, 3);
        assert_eq!(
            recovered.moonlight_preferences.width,
            PersistedAppState::default().moonlight_preferences.width
        );
        assert_eq!(recovered.moonlight_preferences.height, 1664);
        assert_eq!(
            recovered.server_preferences.storage_gb,
            PersistedAppState::default().server_preferences.storage_gb
        );
        assert_eq!(recovered.server_preferences.template_hash, "abc123");
    }

    #[tokio::test]
    async fn save_state_preserves_moonlight_category() {
        let path = temp_state_path("preserve-moonlight");
        fs::write(
            &path,
            serde_json::to_vec_pretty(&json!({
                "version": 1,
                "moonligConf": {
                    "schemaVersion": 1,
                    "hosts": {
                        "instance-1": {
                            "hostId": "instance-1"
                        }
                    }
                }
            }))
            .unwrap(),
        )
        .await
        .unwrap();

        let store = JsonStateStore::new(path.clone(), 1);
        let mut state = PersistedAppState::default();
        state.onboarding_completed = true;
        store.save_state(&state).await.unwrap();

        let root: serde_json::Value =
            serde_json::from_slice(&fs::read(&path).await.unwrap()).unwrap();
        assert_eq!(
            root.get("moonligConf")
                .and_then(|value| value.get("hosts"))
                .and_then(|value| value.get("instance-1"))
                .and_then(|value| value.get("hostId"))
                .and_then(|value| value.as_str()),
            Some("instance-1")
        );
        assert_eq!(
            root.get("onboardingCompleted")
                .and_then(|value| value.as_bool()),
            Some(true)
        );
    }
}
