use std::{collections::BTreeMap, path::Path, time::Duration};

use base64::Engine;
use futures_util::{stream, StreamExt};
use tracing::warn;

use crate::{
    errors::{AppError, AppResult},
    models::launch_library::{
        LaunchCloudCatalogState, LaunchLibraryItem, LaunchLibraryResponse, LaunchTargetState,
    },
    services::{
        app_context::AppContext,
        remote_exec::RemoteExec,
        runtime_manager,
        shared_storage::{
            agent_handoff::{AgentAppRecord, AgentCatalogAppRecord},
            docker_upload,
            local_catalog::CatalogReadRequest,
            shared_storage_manager::SharedStorageManager,
        },
    },
};

#[derive(Debug, Clone)]
pub(crate) struct LaunchLibraryEntry {
    pub item: LaunchLibraryItem,
    pub canonical_executable: Option<String>,
    pub desktop_entry_id: Option<String>,
    pub steam_app_id: Option<u32>,
    pub launcher: Option<String>,
    pub personal_state_overlay_bundle_id: Option<String>,
}

impl LaunchLibraryEntry {
    pub(crate) fn complete_bundle_for_restore(&self) -> Option<&str> {
        if self.item.target_state != LaunchTargetState::Missing {
            return None;
        }
        self.item.latest_bundle_id.as_deref()
    }

    fn set_target_state(&mut self, state: LaunchTargetState) {
        self.item.target_state = state;
        self.item.restore_required = self.complete_bundle_for_restore().is_some();
        self.item.launchable = state == LaunchTargetState::Verified || self.item.restore_required;
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum LaunchPlan {
    Runtime(String),
    Steam(u32),
    Desktop(String),
    Executable(String),
}

pub(crate) async fn docker_launch_library(
    context: &AppContext,
    instance_id: u64,
    request: &CatalogReadRequest,
) -> AppResult<LaunchLibraryResponse> {
    let (catalog, inventory) = tokio::select! {
        _ = request.cancelled() => return Err(AppError::Cancelled),
        result = async {
            let target = DockerLaunchTarget::connect(context, instance_id).await?;
            Ok::<_, AppError>(tokio::join!(
                docker_upload::launch_catalog_records(context, &target.remote, instance_id),
                tokio::time::timeout(Duration::from_secs(30), docker_inventory(context, instance_id, &target)),
            ))
        } => result?,
    };
    request.check()?;
    let mut restored_workspaces = Vec::new();
    let (cloud_catalog_state, catalog_unavailable_reason, items) = match catalog {
        Ok(None) => (
            LaunchCloudCatalogState::NotChecked,
            Some("Select an active Shared Storage profile to see its backups.".into()),
            Vec::new(),
        ),
        Ok(Some(records)) => {
            let state = if records.is_empty() {
                LaunchCloudCatalogState::Empty
            } else {
                LaunchCloudCatalogState::Available
            };
            restored_workspaces.extend(records.iter().filter_map(|record| {
                let workspace = DockerLegacyWorkspace::from_catalog(record)?;
                Some((record.app_id.clone(), workspace))
            }));
            let items = merge_launch_library(Vec::new(), records)
                .into_iter()
                .map(|entry| LaunchLibraryItem {
                    launch_method: "unavailable".into(),
                    ..entry.item
                })
                .collect();
            (state, None, items)
        }
        Err(error) => {
            warn!(instance_id, %error, "Docker state-agent cloud catalog is unavailable");
            (
                LaunchCloudCatalogState::Failed,
                Some("Shared Storage could not be read from this rental. Check the connection and try again.".into()),
                Vec::new(),
            )
        }
    };
    let mut response = LaunchLibraryResponse {
        instance_id,
        launch_pc_available: true,
        cloud_catalog_state,
        catalog_read_only: true,
        catalog_unavailable_reason,
        inventory_unavailable_reason: None,
        items,
    };
    match inventory
        .map_err(|_| AppError::Timeout("Docker inventory timed out".into()))
        .and_then(|result| result)
    {
        Ok(mut entries) => {
            response.catalog_read_only = false;
            for (app_id, workspace) in restored_workspaces {
                if entries.iter().any(|entry| {
                    entry.item.app_id == app_id
                        && entry.item.target_state == LaunchTargetState::Verified
                }) {
                    continue;
                }
                if let Some(runtime) = workspace.find_runtime(&entries) {
                    if runtime.item.target_state == LaunchTargetState::Verified {
                        let mut item = runtime.clone();
                        let runtime_id = item.item.app_id.clone();
                        item.item.app_id = app_id.clone();
                        entries.retain(|entry| {
                            entry.item.app_id != app_id && entry.item.app_id != runtime_id
                        });
                        entries.push(item);
                    }
                }
            }
            response.items =
                merge_catalog_items(entries.into_iter().map(|entry| entry.item), response.items);
            for item in &mut response.items {
                item.restore_required = item.in_shared_storage
                    && item.latest_bundle_id.is_some()
                    && item.target_state != LaunchTargetState::Verified;
            }
        }
        Err(error) => {
            warn!(instance_id, %error, "Docker launch inventory is unavailable");
            response.inventory_unavailable_reason =
                Some("Software on this Docker rental could not be checked.".into());
        }
    }
    Ok(response)
}

/// The legacy archive path is derived the same way as Docker's restore root.
/// The archived registry is only a source of metadata; it is never copied
/// into the destination runtime registry.
pub(crate) struct DockerLegacyWorkspace {
    name: String,
    archive_id: String,
    source_executable: String,
}

impl DockerLegacyWorkspace {
    pub(crate) fn from_catalog(record: &AgentCatalogAppRecord) -> Option<Self> {
        Self::from_backup(
            &record.app_id,
            &record.display_name,
            record.canonical_executable.as_deref()?,
        )
    }

    pub(crate) fn from_backup(app_id: &str, name: &str, path: &str) -> Option<Self> {
        let (_, anchor) = path.rsplit_once("/noland-runtime/app-data/")?;
        let (source_id, tail) = anchor.split_once('/')?;
        if !path.starts_with('/')
            || uuid::Uuid::parse_str(source_id).ok()?.to_string() != source_id
            || noland_runtime_contracts::storage::validate_relative(tail).is_err()
            || name.is_empty()
            || name == "."
            || name == ".."
            || name.contains(['/', '\\'])
            || name.chars().any(char::is_control)
        {
            return None;
        }
        Some(Self {
            name: name.into(),
            archive_id: blake3::hash(app_id.as_bytes()).to_hex().to_string(),
            source_executable: path.into(),
        })
    }

    fn find_runtime<'a>(
        &self,
        entries: &'a [LaunchLibraryEntry],
    ) -> Option<&'a LaunchLibraryEntry> {
        let parent = Path::new("/opt/noland/runtime/session/Games")
            .join(&self.name)
            .join("runtime-import")
            .join(&self.archive_id)
            .join("noland-runtime/workspaces");
        let mut matching = entries.iter().filter(|entry| {
            if !entry.item.app_id.starts_with("noland:runtime:") {
                return false;
            }
            let Some(relative) = entry
                .canonical_executable
                .as_deref()
                .and_then(|path| Path::new(path).strip_prefix(&parent).ok())
                .and_then(Path::to_str)
            else {
                return false;
            };
            let Some((id, relative)) = relative.split_once('/') else {
                return false;
            };
            uuid::Uuid::parse_str(id).is_ok()
                && relative.strip_prefix("view/").is_some_and(|entry| {
                    noland_runtime_contracts::storage::validate_relative(entry).is_ok()
                })
        });
        let entry = matching.next()?;
        matching.next().is_none().then_some(entry)
    }

    pub(crate) async fn register(
        &self,
        context: &AppContext,
        remote: &RemoteExec,
        instance_id: u64,
    ) -> AppResult<bool> {
        let pin = runtime_manager::docker_pin(context, instance_id)?;
        let result = runtime_manager::run_docker(
            remote,
            &pin,
            instance_id,
            &[
                "library-import",
                &self.name,
                &self.archive_id,
                &self.source_executable,
            ],
        )
        .await?;
        result["imported"]
            .as_bool()
            .ok_or_else(|| AppError::State("Missing runtime import confirmation".into()))
    }
}

pub(crate) fn merge_catalog_items(
    inventory: impl IntoIterator<Item = LaunchLibraryItem>,
    catalog: Vec<LaunchLibraryItem>,
) -> Vec<LaunchLibraryItem> {
    let mut items: BTreeMap<_, _> = inventory
        .into_iter()
        .map(|item| (item.app_id.clone(), item))
        .collect();
    for cloud in catalog {
        if let Some(local) = items.get_mut(&cloud.app_id) {
            local.in_shared_storage = true;
            local.latest_bundle_id = cloud.latest_bundle_id;
            local.source_labels.push("Shared Storage".into());
            local.aliases = unique_aliases(
                std::mem::take(&mut local.aliases)
                    .into_iter()
                    .chain(cloud.aliases)
                    .chain([cloud.display_name])
                    .collect(),
                &local.display_name,
            );
        } else {
            items.insert(cloud.app_id.clone(), cloud);
        }
    }
    let mut items = items.into_values().collect::<Vec<_>>();
    items.sort_by_cached_key(|item| item.display_name.to_ascii_lowercase());
    items
}

struct DockerLaunchTarget {
    remote: RemoteExec,
    pin: std::path::PathBuf,
}

impl DockerLaunchTarget {
    async fn connect(context: &AppContext, instance_id: u64) -> AppResult<Self> {
        Ok(Self {
            remote: docker_upload::remote(context, instance_id).await?,
            pin: runtime_manager::docker_pin(context, instance_id)?,
        })
    }

    async fn inventory(
        &self,
        context: &AppContext,
        instance_id: u64,
    ) -> AppResult<Vec<LaunchLibraryEntry>> {
        let (records, runtime) = tokio::join!(
            docker_upload::launch_app_records(context, &self.remote, instance_id),
            runtime_manager::docker_status(&self.remote, &self.pin, instance_id),
        );
        let mut records = records?;
        match runtime.and_then(runtime_manager::RuntimeStatus::registered_apps) {
            Ok(apps) => records.extend(runtime_app_records(apps, "noland:runtime:")),
            Err(error) => {
                warn!(instance_id, %error, "Docker runtime applications could not be listed")
            }
        }
        Ok(merge_launch_library(records, Vec::new()))
    }
}

fn docker_launch_route(entry: &LaunchLibraryEntry) -> Option<(&'static str, String)> {
    if let Some(id) = entry.item.app_id.strip_prefix("noland:runtime:") {
        return uuid::Uuid::parse_str(id)
            .ok()
            .map(|id| ("runtime", id.to_string()));
    }
    match launch_plan(entry) {
        Some(LaunchPlan::Steam(id)) => Some(("steam", id.to_string())),
        _ => entry
            .desktop_entry_id
            .as_ref()
            .filter(|id| valid_desktop_id(id))
            .map(|id| ("desktop", id.clone())),
    }
}

async fn docker_verified_targets(
    remote: &RemoteExec,
    pin: &Path,
    instance_id: u64,
    entries: &mut [LaunchLibraryEntry],
) -> AppResult<()> {
    for batch in entries.chunks_mut(100) {
        let mut candidates = batch
            .iter_mut()
            .filter_map(|entry| {
                let route = docker_launch_route(entry)?;
                Some((entry, route))
            })
            .collect::<Vec<_>>();
        if candidates.is_empty() {
            continue;
        }
        let routes = serde_json::to_string(
            &candidates
                .iter()
                .map(|(_, route)| route)
                .collect::<Vec<_>>(),
        )
        .map_err(|error| AppError::Serialization(error.to_string()))?;
        let result =
            runtime_manager::run_docker(remote, pin, instance_id, &["library-check", &routes])
                .await?;
        let states: Vec<LaunchTargetState> = serde_json::from_value(result)
            .map_err(|error| AppError::Serialization(error.to_string()))?;
        if states.len() != candidates.len() {
            return Err(AppError::State(
                "Incomplete Docker launch verification".into(),
            ));
        }
        for ((entry, (route, _)), state) in candidates.drain(..).zip(states) {
            entry.set_target_state(state);
            entry.item.installed = state != LaunchTargetState::Missing;
            entry.item.launch_method = route.into();
        }
    }
    Ok(())
}

async fn docker_inventory(
    context: &AppContext,
    instance_id: u64,
    target: &DockerLaunchTarget,
) -> AppResult<Vec<LaunchLibraryEntry>> {
    let mut entries = target.inventory(context, instance_id).await?;
    docker_verified_targets(&target.remote, &target.pin, instance_id, &mut entries).await?;
    Ok(entries)
}

pub(crate) struct DockerSoftwareLaunch {
    target: DockerLaunchTarget,
    instance_id: u64,
    route: &'static str,
    id: String,
}

impl DockerSoftwareLaunch {
    pub(crate) async fn recent_operations(
        &self,
        context: &AppContext,
        app_id: &str,
    ) -> AppResult<serde_json::Value> {
        docker_upload::launch_app_recent_operations(
            context,
            &self.target.remote,
            self.instance_id,
            app_id,
        )
        .await
    }

    pub(crate) async fn launch(self) -> AppResult<()> {
        runtime_manager::run_docker(
            &self.target.remote,
            &self.target.pin,
            self.instance_id,
            &["library-launch", self.route, &self.id],
        )
        .await?;
        Ok(())
    }
}

pub(crate) async fn prepare_docker_software_launch(
    context: &AppContext,
    instance_id: u64,
    app_id: &str,
) -> AppResult<DockerSoftwareLaunch> {
    let target = DockerLaunchTarget::connect(context, instance_id).await?;
    let entries = target.inventory(context, instance_id).await?;
    let mut entry = if let Some(entry) = entries
        .iter()
        .find(|entry| entry.item.app_id == app_id && docker_launch_route(entry).is_some())
    {
        entry.clone()
    } else {
        let catalog =
            docker_upload::launch_catalog_records(context, &target.remote, instance_id).await?;
        catalog
            .as_ref()
            .and_then(|records| records.iter().find(|record| record.app_id == app_id))
            .and_then(DockerLegacyWorkspace::from_catalog)
            .and_then(|workspace| workspace.find_runtime(&entries))
            .cloned()
            .ok_or_else(|| {
                AppError::InvalidInput(
                    "This application is not registered to launch on the Docker rental.".into(),
                )
            })?
    };
    docker_verified_targets(
        &target.remote,
        &target.pin,
        instance_id,
        std::slice::from_mut(&mut entry),
    )
    .await?;
    let (route, id) = docker_launch_route(&entry)
        .filter(|_| entry.item.target_state == LaunchTargetState::Verified)
        .ok_or_else(|| {
            AppError::InvalidInput(
                "This application has no verified launch target on the Docker rental.".into(),
            )
        })?;
    Ok(DockerSoftwareLaunch {
        target,
        instance_id,
        route,
        id,
    })
}

pub(crate) async fn load_launch_library(
    context: &AppContext,
    remote: &RemoteExec,
    target_user: &str,
    instance_id: u64,
    launch_pc_available: bool,
) -> AppResult<LaunchLibraryResponse> {
    let (cloud_catalog_state, inventory_available, mut entries) =
        load_launch_entries(context, remote, target_user, instance_id).await?;
    stream::iter(&mut entries)
        .for_each_concurrent(4, |entry| check_launch_target(remote, target_user, entry))
        .await;
    Ok(LaunchLibraryResponse {
        instance_id,
        launch_pc_available,
        cloud_catalog_state,
        catalog_read_only: false,
        catalog_unavailable_reason: None,
        inventory_unavailable_reason: (!inventory_available)
            .then(|| "Software on this KVM rental could not be listed.".into()),
        items: entries.into_iter().map(|entry| entry.item).collect(),
    })
}

pub(crate) async fn load_launch_entries(
    context: &AppContext,
    remote: &RemoteExec,
    target_user: &str,
    instance_id: u64,
) -> AppResult<(LaunchCloudCatalogState, bool, Vec<LaunchLibraryEntry>)> {
    // Keep direct/shared callers (including MCP) outside VM bootstrap unless
    // this instance has an admitted KVM backend. Catalog reads can install agents.
    super::runtime_backend::require_streaming_backend(context, instance_id).await?;
    let (local, runtime, catalog) = tokio::join!(
        SharedStorageManager::list_agent_app_records(remote, target_user),
        runtime_manager::apps(remote, target_user),
        async {
            if context
                .state
                .read()
                .await
                .shared_storage_profiles
                .iter()
                .filter(|profile| profile.active)
                .count()
                == 1
            {
                SharedStorageManager::list_agent_catalog_records(context, remote, target_user).await
            } else {
                Err(AppError::InvalidInput(
                    "Select one active Shared Storage profile.".into(),
                ))
            }
        },
    );
    let inventory_available = local.is_ok();
    let mut local = local.unwrap_or_else(|error| {
        warn!(instance_id, %error, "KVM launch inventory is unavailable");
        Vec::new()
    });
    // Optional companion failures must not make the normal library unavailable.
    match runtime {
        Ok(apps) => local.extend(runtime_app_records(apps, "runtime:")),
        Err(error) => {
            warn!(%error, "Optional runtime library unavailable; keeping native/Steam routes")
        }
    }
    let (state, entries) = merge_with_cloud_catalog(instance_id, local, catalog);
    Ok((state, inventory_available, entries))
}

fn runtime_app_records(
    apps: Vec<runtime_manager::RuntimeApp>,
    prefix: &str,
) -> impl Iterator<Item = AgentAppRecord> + '_ {
    apps.into_iter()
        .filter(|app| app.profile == noland_runtime_contracts::PROFILE)
        .map(move |app| AgentAppRecord {
            app_id: format!("{prefix}{}", app.id),
            display_name: app.name,
            canonical_executable: Some(app.file),
            desktop_entry_id: None,
            steam_app_id: None,
            launcher: Some("noland-runtime".into()),
            aliases: Vec::new(),
            icon_path: None,
        })
}

fn merge_with_cloud_catalog(
    instance_id: u64,
    local: Vec<AgentAppRecord>,
    catalog: AppResult<Vec<AgentCatalogAppRecord>>,
) -> (LaunchCloudCatalogState, Vec<LaunchLibraryEntry>) {
    let (state, records) = match catalog {
        Ok(records) if records.is_empty() => (LaunchCloudCatalogState::Empty, records),
        Ok(records) => (LaunchCloudCatalogState::Available, records),
        Err(error) => {
            warn!(instance_id, %error, "Shared-storage catalog is unavailable; returning installed launch apps only");
            (LaunchCloudCatalogState::Failed, Vec::new())
        }
    };
    (state, merge_launch_library(local, records))
}

pub(crate) async fn launch_remote_software(
    remote: &RemoteExec,
    target_user: &str,
    entry: &LaunchLibraryEntry,
) -> AppResult<()> {
    let plan = if let Some(plan) = launch_plan(entry) {
        Some(plan)
    } else if needs_steam_title_lookup(entry) {
        match resolve_steam_app_id_by_title(entry).await {
            Ok(Some(app_id)) => Some(LaunchPlan::Steam(app_id)),
            Ok(None) => {
                warn!(
                    title = %entry.item.display_name,
                    "Steam title lookup returned no exact game match"
                );
                None
            }
            Err(error) => {
                warn!(
                    title = %entry.item.display_name,
                    %error,
                    "Steam title lookup failed; continuing with executable fallback"
                );
                None
            }
        }
    } else {
        None
    };

    if let Some(plan) = plan {
        if let LaunchPlan::Steam(app_id) = &plan {
            ensure_remote_steam_appmanifest(remote, target_user, entry, *app_id).await?;
        }
        let output = run_launch_plan(remote, target_user, &plan).await?;
        if output.status_code == 0 {
            return Ok(());
        }

        let details = [output.stderr.trim(), output.stdout.trim()]
            .into_iter()
            .find(|value| !value.is_empty())
            .unwrap_or("remote launcher returned no details")
            .to_string();
        if matches!(plan, LaunchPlan::Steam(_) | LaunchPlan::Runtime(_)) {
            return Err(AppError::Command(format!(
                "Could not launch {} through its selected route: {}",
                entry.item.display_name, details
            )));
        }
        if let Some(fallback_executable) =
            search_remote_executable(remote, target_user, entry).await?
        {
            let fallback_plan = LaunchPlan::Executable(fallback_executable);
            let fallback_output = run_launch_plan(remote, target_user, &fallback_plan).await?;
            if fallback_output.status_code == 0 {
                return Ok(());
            }
            let fallback_details = [fallback_output.stderr.trim(), fallback_output.stdout.trim()]
                .into_iter()
                .find(|value| !value.is_empty())
                .unwrap_or("fallback executable launcher returned no details");
            return Err(AppError::Command(format!(
                "Could not launch {} with its primary launcher ({details}) or fallback executable search ({fallback_details}).",
                entry.item.display_name,
            )));
        }

        return Err(AppError::Command(format!(
            "Could not launch {}: {}",
            entry.item.display_name, details
        )));
    }

    if let Some(fallback_executable) = search_remote_executable(remote, target_user, entry).await? {
        let fallback_output = run_launch_plan(
            remote,
            target_user,
            &LaunchPlan::Executable(fallback_executable),
        )
        .await?;
        if fallback_output.status_code == 0 {
            return Ok(());
        }
        let details = [fallback_output.stderr.trim(), fallback_output.stdout.trim()]
            .into_iter()
            .find(|value| !value.is_empty())
            .unwrap_or("fallback executable launcher returned no details");
        return Err(AppError::Command(format!(
            "Could not launch {} from its discovered executable: {}",
            entry.item.display_name, details
        )));
    }

    Err(AppError::InvalidInput(format!(
        "{} cannot be launched automatically because no Steam ID, desktop entry, or executable was discovered. Launch it from the streamed desktop instead.",
        entry.item.display_name
    )))
}

fn merge_launch_library(
    local: Vec<AgentAppRecord>,
    catalog: Vec<AgentCatalogAppRecord>,
) -> Vec<LaunchLibraryEntry> {
    let mut merged = BTreeMap::<String, LaunchLibraryEntry>::new();
    for app in local {
        let display_name = non_empty_or(&app.display_name, &app.app_id);
        let mut entry = LaunchLibraryEntry {
            item: LaunchLibraryItem {
                app_id: app.app_id,
                display_name: display_name.clone(),
                aliases: unique_aliases(app.aliases, &display_name),
                installed: true,
                target_state: LaunchTargetState::Unknown,
                in_shared_storage: false,
                latest_bundle_id: None,
                source_labels: vec!["Detected on this PC".to_string()],
                launchable: false,
                launch_method: String::new(),
                restore_required: false,
                artwork_key: display_name.clone(),
            },
            canonical_executable: app.canonical_executable,
            desktop_entry_id: app.desktop_entry_id,
            steam_app_id: app.steam_app_id,
            launcher: app.launcher,
            personal_state_overlay_bundle_id: None,
        };
        refresh_launch_metadata(&mut entry);
        merged.insert(entry.item.app_id.clone(), entry);
    }

    for app in catalog {
        if let Some(existing) = merged.get_mut(&app.app_id) {
            existing.personal_state_overlay_bundle_id =
                app.personal_state_overlay_bundle_id().map(str::to_owned);
            existing.item.in_shared_storage = true;
            // A personal-state snapshot can restore settings but cannot make a
            // missing application launchable. Launch cards must use a complete
            // application head only.
            existing.item.latest_bundle_id = app.latest_complete_bundle_id;
            existing
                .item
                .source_labels
                .push("Shared storage".to_string());
            if !app.display_name.trim().is_empty()
                && app.display_name != existing.item.display_name
                && !existing.item.aliases.contains(&app.display_name)
            {
                existing.item.aliases.push(app.display_name.clone());
            }
            for alias in app.aliases {
                let alias = alias.trim().to_string();
                if !alias.is_empty()
                    && alias != existing.item.display_name
                    && !existing.item.aliases.contains(&alias)
                {
                    existing.item.aliases.push(alias);
                }
            }
            if existing.canonical_executable.is_none() {
                existing.canonical_executable = app.canonical_executable;
            }
            if existing.desktop_entry_id.is_none() {
                existing.desktop_entry_id = app.desktop_entry_id;
            }
            if existing.steam_app_id.is_none() {
                existing.steam_app_id = app.steam_app_id;
            }
            if existing.launcher.is_none() {
                existing.launcher = app.launcher;
            }
            refresh_launch_metadata(existing);
            continue;
        }

        let display_name = non_empty_or(&app.display_name, &app.app_id);
        let personal_state_overlay_bundle_id =
            app.personal_state_overlay_bundle_id().map(str::to_owned);
        let mut entry = LaunchLibraryEntry {
            item: LaunchLibraryItem {
                app_id: app.app_id,
                display_name: display_name.clone(),
                aliases: unique_aliases(app.aliases, &display_name),
                installed: false,
                target_state: LaunchTargetState::Unknown,
                in_shared_storage: true,
                latest_bundle_id: app.latest_complete_bundle_id,
                source_labels: vec!["Shared storage".to_string()],
                launchable: false,
                launch_method: String::new(),
                restore_required: false,
                artwork_key: display_name.clone(),
            },
            canonical_executable: app.canonical_executable,
            desktop_entry_id: app.desktop_entry_id,
            steam_app_id: app.steam_app_id,
            launcher: app.launcher,
            personal_state_overlay_bundle_id,
        };
        refresh_launch_metadata(&mut entry);
        merged.insert(entry.item.app_id.clone(), entry);
    }

    let mut entries = merged.into_values().collect::<Vec<_>>();
    entries.sort_by(|left, right| {
        left.item
            .display_name
            .to_ascii_lowercase()
            .cmp(&right.item.display_name.to_ascii_lowercase())
            .then_with(|| left.item.app_id.cmp(&right.item.app_id))
    });
    entries
}

fn refresh_launch_metadata(entry: &mut LaunchLibraryEntry) {
    repair_entry_launch_metadata(entry);
    entry.item.launch_method = launch_method_for_entry(entry).unwrap_or_default();
}

fn repair_entry_launch_metadata(entry: &mut LaunchLibraryEntry) {
    entry.canonical_executable = normalized_non_empty(entry.canonical_executable.take());
    entry.desktop_entry_id = normalized_non_empty(entry.desktop_entry_id.take());
    entry.launcher = normalized_launcher(entry.launcher.take());
    entry.steam_app_id = entry
        .steam_app_id
        .or_else(|| parse_steam_app_id(&entry.item.app_id, entry.launcher.as_deref()));
    if entry.launcher.is_none() && steamish_entry(entry) {
        entry.launcher = Some("steam".to_string());
    }
}

pub(crate) async fn check_launch_target(
    remote: &RemoteExec,
    target_user: &str,
    entry: &mut LaunchLibraryEntry,
) {
    let state = match verify_entry_launch_target(remote, target_user, entry).await {
        Ok(state) => state,
        Err(error) => {
            warn!(app_id = %entry.item.app_id, %error, "Could not verify launch target");
            LaunchTargetState::Unknown
        }
    };
    entry.set_target_state(state);
}

async fn verify_entry_launch_target(
    remote: &RemoteExec,
    target_user: &str,
    entry: &mut LaunchLibraryEntry,
) -> AppResult<LaunchTargetState> {
    if launch_plan(entry).is_none() && needs_steam_title_lookup(entry) {
        entry.steam_app_id = tokio::time::timeout(
            Duration::from_secs(10),
            resolve_steam_app_id_by_title(entry),
        )
        .await
        .map_err(|_| AppError::Timeout("Steam title lookup did not finish".into()))??;
        refresh_launch_metadata(entry);
    }
    let Some(plan) = launch_plan(entry) else {
        return Ok(LaunchTargetState::Unknown);
    };
    let (route, target) = match plan {
        LaunchPlan::Runtime(id) => ("runtime", id),
        LaunchPlan::Executable(executable) => ("executable", executable),
        LaunchPlan::Desktop(desktop_id) => ("desktop", desktop_id),
        LaunchPlan::Steam(app_id) => ("steam", app_id.to_string()),
    };
    let script = format!(
        "python3 - {route} {target} {executable} {steam_dir} <<'PY'\n{LAUNCH_TARGET_PROBE}\nPY",
        target = shell_quote(&target),
        executable = shell_quote(entry.canonical_executable.as_deref().unwrap_or_default()),
        steam_dir = shell_quote(&steam_install_dir_hint(
            entry,
            entry.steam_app_id.unwrap_or(0)
        )),
    );
    let output = run_remote_user_script(
        remote,
        target_user,
        &script,
        Duration::from_secs(20),
        "launch target verification failed",
    )
    .await?;
    interpret_launch_probe(output.status_code, &output.stdout).ok_or_else(|| {
        AppError::Command(format!(
            "Unrecognized launch target probe result (exit {}): {}",
            output.status_code,
            output.stderr.trim()
        ))
    })
}

fn interpret_launch_probe(status_code: i32, stdout: &str) -> Option<LaunchTargetState> {
    // Only the probe itself can assert absence. A generic nonzero exit could be
    // an SSH, sudo, interpreter, parser or filesystem error.
    match (status_code, stdout.trim()) {
        (0, "noland-target:verified") => Some(LaunchTargetState::Verified),
        (0, "noland-target:missing") => Some(LaunchTargetState::Missing),
        _ => None,
    }
}

const LAUNCH_TARGET_PROBE: &str = r#"
import json
import os
from pathlib import Path
import re
import shlex
import stat
import subprocess
import sys

route, target, known_executable, steam_dir = sys.argv[1:]

def path_stat(path):
    try:
        return path.stat()
    except FileNotFoundError:
        return None

def executable_present(program, portable=False):
    if not program or program.startswith(('-', '%')):
        raise ValueError('Unrecognized executable')
    if '/' in program:
        candidates = [Path(program).expanduser()]
    else:
        candidates = [Path(directory) / program for directory in os.get_exec_path()]
    unusable = False
    for path in candidates:
        info = path_stat(path)
        if info is not None:
            if stat.S_ISREG(info.st_mode) and (
                (portable and path.suffix.lower() in ('.jar', '.exe')) or os.access(path, os.X_OK)
            ):
                return True
            unusable = True
    if unusable:
        raise ValueError('Target exists but cannot be executed')
    return False

def desktop_present(desktop_id):
    data_home = Path(os.environ.get('XDG_DATA_HOME') or Path.home() / '.local/share')
    data_dirs = (os.environ.get('XDG_DATA_DIRS') or '/usr/local/share:/usr/share').split(':')
    filename = desktop_id if desktop_id.endswith('.desktop') else desktop_id + '.desktop'
    for root in [data_home, *(Path(path) for path in data_dirs if path)]:
        desktop = root / 'applications' / filename
        if path_stat(desktop) is None:
            continue
        exec_line = ''
        in_entry = False
        for line in desktop.read_text().splitlines():
            if line.startswith('['):
                in_entry = line == '[Desktop Entry]'
            elif in_entry and line.startswith('Exec='):
                exec_line = line[5:]
                break
        args = shlex.split(exec_line)
        modified_path = False
        if args and Path(args[0]).name == 'env':
            args.pop(0)
        while args and '=' in args[0] and not args[0].startswith('/'):
            modified_path |= args.pop(0).startswith('PATH=')
        if not args or (modified_path and not args[0].startswith('/')):
            raise ValueError('No unambiguous executable in desktop entry')
        return executable_present(args[0])
    return False

def raise_walk_error(error):
    raise error

def steam_present(app_id):
    home = Path.home()
    roots = [home / path for path in (
        '.steam/steam/steamapps', '.steam/debian-installation/steamapps',
        '.local/share/Steam/steamapps', '.var/app/com.valvesoftware.Steam/data/Steam/steamapps',
    )] + [Path('/usr/share/steam/steamapps')]
    known_roots = {root.resolve() for root in roots}
    uncertain = False
    for root in roots:
        # The normal Steam route checks standard libraries. Never infer
        # absence if the catalogue points outside those libraries.
        folders = root / 'libraryfolders.vdf'
        if path_stat(folders) is not None:
            locations = re.findall(r'^\s*"(?:path|\d+)"\s+"(/[^"\r\n]+)"', folders.read_text(), re.M | re.I)
            if not locations or any((Path(path) / 'steamapps').resolve() not in known_roots for path in locations):
                uncertain = True
        manifest = root / f'appmanifest_{app_id}.acf'
        if path_stat(manifest) is None:
            if path_stat(root / 'common' / steam_dir) is not None:
                uncertain = True
            continue
        match = re.search(r'"installdir"\s+"([^"]+)"', manifest.read_text(), re.I)
        if not match or Path(match[1]).name != match[1] or match[1] in ('.', '..'):
            raise ValueError('Unrecognized Steam install directory')
        install = root / 'common' / match[1]
        info = path_stat(install)
        if info is not None:
            if not stat.S_ISDIR(info.st_mode):
                raise ValueError('Steam installation path is not a directory')
            for directory, _, files in os.walk(install, onerror=raise_walk_error):
                for name in files:
                    info = path_stat(Path(directory) / name)
                    if info is not None and stat.S_ISREG(info.st_mode):
                        return True
    if uncertain:
        raise ValueError('Steam files may still exist without a verified manifest')
    return False

def runtime_present(app_id):
    binary = '/usr/local/bin/noland-runtime'
    result = subprocess.run([binary, 'status', '--json'], check=True, stdout=subprocess.PIPE)
    status = json.loads(result.stdout)
    if status['installed'] is not True or not isinstance(status['apps'], list):
        raise ValueError('Portable runtime status is unavailable')
    for app in status['apps']:
        if app['id'] == app_id:
            return executable_present(app['file'], portable=True)
    return False

if route == 'executable':
    present = executable_present(target, portable=True)
else:
    present = {'desktop': desktop_present, 'runtime': runtime_present, 'steam': steam_present}[route](target)
    if not present and known_executable and executable_present(known_executable, portable=True):
        raise ValueError('Launcher target was not found but its known executable still exists')
print('noland-target:verified' if present else 'noland-target:missing')
"#;

fn launch_plan(entry: &LaunchLibraryEntry) -> Option<LaunchPlan> {
    if entry.launcher.as_deref() == Some("noland-runtime") {
        let id = entry.item.app_id.strip_prefix("runtime:")?;
        return (!id.is_empty()
            && id
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || c == b'-' || c == b'_'))
        .then(|| LaunchPlan::Runtime(id.into()));
    }
    if let Some(steam_id) = entry
        .steam_app_id
        .or_else(|| parse_steam_app_id(&entry.item.app_id, entry.launcher.as_deref()))
    {
        return Some(LaunchPlan::Steam(steam_id));
    }
    if let Some(desktop_id) = entry
        .desktop_entry_id
        .as_deref()
        .filter(|value| valid_desktop_id(value))
        .filter(|value| should_use_desktop_entry(entry, value))
        .map(ToOwned::to_owned)
        .or_else(|| {
            parse_desktop_id(&entry.item.app_id)
                .filter(|value| should_use_desktop_entry(entry, value))
        })
    {
        return Some(LaunchPlan::Desktop(desktop_id));
    }
    entry
        .canonical_executable
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty() && !value.contains(['\n', '\r', '\0']))
        .map(|value| LaunchPlan::Executable(value.to_string()))
}

fn launch_method_for_entry(entry: &LaunchLibraryEntry) -> Option<String> {
    launch_plan(entry)
        .map(|plan| {
            match plan {
                LaunchPlan::Steam(_) => "steam",
                LaunchPlan::Runtime(_) => "runtime:ubuntu24-x86_64",
                LaunchPlan::Desktop(_) => "desktop",
                LaunchPlan::Executable(_) => "executable",
            }
            .to_string()
        })
        .or_else(|| needs_steam_title_lookup(entry).then(|| "steam_lookup".to_string()))
}

async fn run_launch_plan(
    remote: &RemoteExec,
    target_user: &str,
    plan: &LaunchPlan,
) -> AppResult<crate::services::remote_exec::ExecOutput> {
    let script = launch_script(plan)?;
    run_remote_user_script(
        remote,
        target_user,
        &script,
        Duration::from_secs(30),
        "software launch task failed",
    )
    .await
}

async fn run_remote_user_script(
    remote: &RemoteExec,
    target_user: &str,
    script: &str,
    timeout: Duration,
    task_label: &str,
) -> AppResult<crate::services::remote_exec::ExecOutput> {
    let encoded = base64::engine::general_purpose::STANDARD.encode(script.as_bytes());
    let remote_command = format!(
        "printf %s {payload} | base64 -d | sudo -i -u {user} sh",
        payload = shell_quote(&encoded),
        user = shell_quote(target_user),
    );
    let remote = remote.clone();
    tokio::task::spawn_blocking(move || remote.ssh(&remote_command, timeout))
        .await
        .map_err(|error| AppError::Command(format!("{task_label}: {error}")))?
}

async fn search_remote_executable(
    remote: &RemoteExec,
    target_user: &str,
    entry: &LaunchLibraryEntry,
) -> AppResult<Option<String>> {
    let candidates = executable_search_terms(entry);
    if candidates.is_empty() {
        return Ok(None);
    }

    let payload = serde_json::to_string(&candidates).map_err(|error| {
        AppError::Serialization(format!("search term serialization failed: {error}"))
    })?;
    let script = format!(
        r#"python3 - <<'PY'
import json
import os
from pathlib import Path

terms = json.loads({terms})
roots = [
    Path('/home/{user}'),
    Path('/home/{user}/Games'),
    Path('/home/{user}/.local/share'),
    Path('/home/{user}/.steam'),
    Path('/mnt'),
    Path('/media'),
    Path('/opt'),
    Path('/usr/local'),
    Path('/usr/games'),
    Path('/games'),
    Path('/srv'),
]
allowed_suffixes = {{'.appimage', '.AppImage', '.sh', '.run', '.exe', '.jar', '.bin', '.x86_64'}}
results = []
seen = set()
for root in roots:
    if not root.exists():
        continue
    for current, dirs, files in os.walk(root):
        dirs[:] = [d for d in dirs if d not in {{'.cache', '.local/share/Trash', 'node_modules', '.git', '__pycache__', 'tmp', 'Temp'}}]
        for name in files:
            path = Path(current) / name
            if path.is_symlink() and not path.exists():
                continue
            suffix = path.suffix
            executable_like = os.access(path, os.X_OK) or suffix in allowed_suffixes
            if not executable_like:
                continue
            lowered = name.lower()
            stem = Path(name).stem.lower()
            compact = ''.join(ch for ch in stem if ch.isalnum())
            score = None
            for idx, term in enumerate(terms):
                t = term.lower()
                t_compact = ''.join(ch for ch in t if ch.isalnum())
                if lowered == t:
                    score = (0, idx, len(name))
                    break
                if stem == t:
                    score = (1, idx, len(name))
                    break
                if lowered.startswith(t + '.') or lowered.startswith(t + '_') or lowered.startswith(t + '-'):
                    score = (2, idx, len(name))
                    break
                if t and t in lowered:
                    score = (3, idx, len(name))
                    break
                if t_compact and t_compact == compact:
                    score = (4, idx, len(name))
                    break
                if t_compact and t_compact in compact:
                    score = (5, idx, len(name))
                    break
            if score is None:
                continue
            normalized = str(path)
            if normalized in seen:
                continue
            seen.add(normalized)
            results.append((score, normalized))
results.sort(key=lambda item: item[0])
print(results[0][1] if results else '')
PY"#,
        terms = shell_quote(&payload),
        user = target_user.replace('"', ""),
    );
    let remote = remote.clone();
    let output = tokio::task::spawn_blocking(move || remote.ssh(&script, Duration::from_secs(90)))
        .await
        .map_err(|error| {
            AppError::Command(format!("remote executable search failed: {error}"))
        })??;
    if output.status_code != 0 {
        return Err(AppError::Command(format!(
            "remote executable search failed: {}",
            [output.stderr.trim(), output.stdout.trim()]
                .into_iter()
                .find(|value| !value.is_empty())
                .unwrap_or("unknown search failure")
        )));
    }
    let found = output.stdout.trim();
    if found.is_empty() {
        Ok(None)
    } else {
        Ok(Some(found.to_string()))
    }
}

fn executable_search_terms(entry: &LaunchLibraryEntry) -> Vec<String> {
    let mut terms = Vec::new();
    push_unique_term(&mut terms, &entry.item.display_name);
    for alias in &entry.item.aliases {
        push_unique_term(&mut terms, alias);
    }
    if let Some(path) = entry
        .canonical_executable
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        if let Some(name) = std::path::Path::new(path)
            .file_name()
            .and_then(|value| value.to_str())
        {
            push_unique_term(&mut terms, name);
        }
        if let Some(stem) = std::path::Path::new(path)
            .file_stem()
            .and_then(|value| value.to_str())
        {
            push_unique_term(&mut terms, stem);
        }
    }
    if let Some(app_tail) = entry.item.app_id.rsplit(':').next() {
        if !app_tail.chars().all(|ch| ch.is_ascii_digit()) {
            push_unique_term(&mut terms, app_tail);
        }
    }
    if let Some(desktop_id) = entry.desktop_entry_id.as_deref() {
        push_unique_term(&mut terms, desktop_id);
        if let Some(last) = desktop_id.rsplit('.').next() {
            push_unique_term(&mut terms, last);
        }
    }
    if let Some(launcher) = entry.launcher.as_deref() {
        push_unique_term(&mut terms, launcher);
    }
    terms
}

fn push_unique_term(terms: &mut Vec<String>, value: &str) {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return;
    }
    let candidates = [
        trimmed.to_string(),
        sanitize_executable_search_term(trimmed),
        punctuated_executable_search_term(trimmed),
        compact_executable_search_term(trimmed),
    ];
    for candidate in candidates {
        let normalized = candidate.trim();
        if normalized.len() < 2 || ignored_executable_search_term(normalized) {
            continue;
        }
        if !terms
            .iter()
            .any(|existing| existing.eq_ignore_ascii_case(normalized))
        {
            terms.push(normalized.to_string());
        }
    }
}

fn sanitize_executable_search_term(value: &str) -> String {
    value
        .chars()
        .map(|ch| if ch.is_ascii_alphanumeric() { ch } else { ' ' })
        .collect::<String>()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

fn punctuated_executable_search_term(value: &str) -> String {
    value
        .chars()
        .map(|ch| {
            if ch.is_ascii_alphanumeric() || matches!(ch, '.' | '_' | '-') {
                ch
            } else {
                ' '
            }
        })
        .collect::<String>()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

fn compact_executable_search_term(value: &str) -> String {
    value
        .chars()
        .filter(|ch| ch.is_ascii_alphanumeric())
        .collect()
}

fn ignored_executable_search_term(value: &str) -> bool {
    let compact = compact_executable_search_term(value);
    compact.len() < 2
        || compact.chars().all(|ch| ch.is_ascii_digit())
        || matches!(
            compact.to_ascii_lowercase().as_str(),
            "steam" | "heroic" | "lutris" | "wine" | "proton" | "native" | "desktop"
        )
        || looks_like_generic_launcher_descriptor(value)
}

fn should_use_desktop_entry(entry: &LaunchLibraryEntry, desktop_id: &str) -> bool {
    !looks_like_generic_launcher_descriptor(desktop_id)
        || entry_looks_like_same_launcher(entry, desktop_id)
}

fn entry_looks_like_same_launcher(entry: &LaunchLibraryEntry, desktop_id: &str) -> bool {
    let launcher_hints = launcher_descriptor_hints(desktop_id);
    if launcher_hints.is_empty() {
        return false;
    }
    [Some(entry.item.display_name.as_str())]
        .into_iter()
        .chain(entry.item.aliases.iter().map(|value| Some(value.as_str())))
        .flatten()
        .any(|value| {
            let normalized = sanitize_executable_search_term(value).to_ascii_lowercase();
            launcher_hints.iter().any(|hint| normalized.contains(hint))
        })
}

fn looks_like_generic_launcher_descriptor(value: &str) -> bool {
    let tokens = value
        .split(|ch: char| !ch.is_ascii_alphanumeric())
        .filter(|token| !token.is_empty())
        .map(|token| token.to_ascii_lowercase())
        .collect::<Vec<_>>();
    if tokens.is_empty() {
        return false;
    }
    let generic_tokens = [
        "net", "com", "org", "io", "app", "desktop", "launcher", "client", "games", "game",
        "steam", "lutris", "heroic", "wine", "proton", "bottles", "native", "flatpak", "snap",
        "appimage", "hgl",
    ];
    let has_launcher_name = tokens.iter().any(|token| {
        matches!(
            token.as_str(),
            "steam" | "lutris" | "heroic" | "wine" | "proton" | "bottles"
        )
    });
    has_launcher_name
        && tokens
            .iter()
            .all(|token| generic_tokens.contains(&token.as_str()))
}

fn launcher_descriptor_hints(value: &str) -> Vec<&'static str> {
    let normalized = sanitize_executable_search_term(value).to_ascii_lowercase();
    ["steam", "lutris", "heroic", "wine", "proton", "bottles"]
        .into_iter()
        .filter(|hint| normalized.contains(hint))
        .collect()
}

const GUI_SESSION_ENVIRONMENT_PRELUDE: &str = r#"export DISPLAY="${DISPLAY:-:0}"
if [ -z "${XAUTHORITY:-}" ]; then
  for candidate in /etc/X11/.Xauthority-noland "$HOME/.Xauthority"; do
    if [ -s "$candidate" ] && [ -r "$candidate" ]; then export XAUTHORITY="$candidate"; break; fi
  done
fi
export XDG_RUNTIME_DIR="${XDG_RUNTIME_DIR:-/run/user/$(id -u)}"
export DBUS_SESSION_BUS_ADDRESS="${DBUS_SESSION_BUS_ADDRESS:-unix:path=$XDG_RUNTIME_DIR/bus}"
"#;

const STEAM_LAUNCH_TEMPLATE: &str = r#"export PATH="$HOME/.local/bin:/usr/local/bin:/usr/bin:/bin:/usr/local/games:/usr/games:/snap/bin:${PATH:-}"
if command -v steam >/dev/null 2>&1; then
  steam -applaunch __STEAM_APP_ID__
elif command -v flatpak >/dev/null 2>&1 && flatpak info --user com.valvesoftware.Steam >/dev/null 2>&1; then
  flatpak run --user com.valvesoftware.Steam -applaunch __STEAM_APP_ID__
elif command -v flatpak >/dev/null 2>&1 && flatpak info --system com.valvesoftware.Steam >/dev/null 2>&1; then
  flatpak run --system com.valvesoftware.Steam -applaunch __STEAM_APP_ID__
else
  echo 'Steam is not installed on this instance.' >&2
  exit 127
fi
"#;

fn launch_script(plan: &LaunchPlan) -> AppResult<String> {
    let launch = match plan {
        LaunchPlan::Steam(app_id) => {
            STEAM_LAUNCH_TEMPLATE.replace("__STEAM_APP_ID__", &app_id.to_string())
        }
        LaunchPlan::Runtime(id) => format!("/usr/local/bin/noland-runtime launch --app-id {}", shell_quote(id)),
        LaunchPlan::Desktop(desktop_id) => {
            if !valid_desktop_id(desktop_id) {
                return Err(AppError::InvalidInput(
                    "The discovered desktop application ID is invalid.".to_string(),
                ));
            }
            format!(
                "if ! command -v gtk-launch >/dev/null 2>&1; then echo 'gtk-launch is not installed on this instance.' >&2; exit 127; fi\ngtk-launch {} >/tmp/noland-launch-desktop.log 2>&1",
                shell_quote(desktop_id)
            )
        }
        LaunchPlan::Executable(executable) => format!(
            "executable={exe}\ncase \"$executable\" in\n  */*)\n    if [ ! -f \"$executable\" ]; then printf '%s\\n' \"The discovered executable is missing: $executable\" >&2; exit 126; fi\n    ;;\n  *)\n    executable=$(command -v \"$executable\") || {{ printf '%s\\n' 'The discovered executable command is unavailable.' >&2; exit 127; }}\n    ;;\nesac\ncase \"$executable\" in\n  *.[jJ][aA][rR])\n    command -v java >/dev/null 2>&1 || {{ printf '%s\\n' 'Java is required to launch this application.' >&2; exit 127; }}\n    nohup java -jar \"$executable\" >/tmp/noland-launch-executable.log 2>&1 &\n    ;;\n  *.[eE][xX][eE])\n    command -v wine >/dev/null 2>&1 || {{ printf '%s\\n' 'Wine is required to launch this Windows application.' >&2; exit 127; }}\n    nohup wine \"$executable\" >/tmp/noland-launch-executable.log 2>&1 &\n    ;;\n  *)\n    if [ ! -x \"$executable\" ]; then printf '%s\\n' \"The discovered executable is not executable: $executable\" >&2; exit 126; fi\n    nohup \"$executable\" >/tmp/noland-launch-executable.log 2>&1 &\n    ;;\nesac",
            exe = shell_quote(executable),
        ),
    };
    if matches!(plan, LaunchPlan::Steam(_) | LaunchPlan::Runtime(_)) {
        return Ok(launch);
    }

    let mut script =
        String::with_capacity(GUI_SESSION_ENVIRONMENT_PRELUDE.len() + launch.len() + 1);
    script.push_str(GUI_SESSION_ENVIRONMENT_PRELUDE);
    script.push_str(&launch);
    script.push('\n');
    Ok(script)
}

async fn ensure_remote_steam_appmanifest(
    remote: &RemoteExec,
    target_user: &str,
    entry: &LaunchLibraryEntry,
    app_id: u32,
) -> AppResult<()> {
    let payload = serde_json::json!({
        "app_id": app_id,
        "name": non_empty_or(&entry.item.display_name, &format!("Steam {app_id}")),
        "installdir": steam_install_dir_hint(entry, app_id),
    });
    let payload = serde_json::to_string(&payload).map_err(|error| {
        AppError::Serialization(format!(
            "steam manifest payload serialization failed: {error}"
        ))
    })?;
    let script = format!(
        r#"python3 - <<'PY'
import json
import pathlib
import time

payload = json.loads({payload})
app_id = int(payload["app_id"])
name = payload["name"]
installdir = payload["installdir"]
steamapps_dirs = [
    pathlib.Path.home() / ".steam/steam/steamapps",
    pathlib.Path.home() / ".steam/debian-installation/steamapps",
    pathlib.Path.home() / ".local/share/Steam/steamapps",
    pathlib.Path.home() / ".var/app/com.valvesoftware.Steam/data/Steam/steamapps",
]
for steamapps in steamapps_dirs:
    manifest = steamapps / f"appmanifest_{{app_id}}.acf"
    if manifest.is_file() and manifest.stat().st_size > 0:
        raise SystemExit(0)

target = next((path for path in steamapps_dirs if path.is_dir()), steamapps_dirs[2])
target.mkdir(parents=True, exist_ok=True)
(target / "common").mkdir(parents=True, exist_ok=True)
manifest = target / f"appmanifest_{{app_id}}.acf"
manifest.write_text(
    '"AppState"\n' +
    '{{\n' +
    f'\t"appid"\t\t"{{app_id}}"\n' +
    f'\t"name"\t\t"{{name}}"\n' +
    '\t"StateFlags"\t\t"4"\n' +
    f'\t"installdir"\t\t"{{installdir}}"\n' +
    f'\t"LastUpdated"\t\t"{{int(time.time())}}"\n' +
    '}}\n',
    encoding='utf-8'
)
PY"#,
        payload = shell_quote(&payload),
    );
    let output = run_remote_user_script(
        remote,
        target_user,
        &script,
        Duration::from_secs(20),
        "steam manifest repair failed",
    )
    .await?;
    if output.status_code == 0 {
        return Ok(());
    }
    let details = [output.stderr.trim(), output.stdout.trim()]
        .into_iter()
        .find(|value| !value.is_empty())
        .unwrap_or("remote Steam manifest repair returned no details");
    Err(AppError::Command(format!(
        "Could not prepare Steam metadata for {}: {}",
        entry.item.display_name, details
    )))
}

fn steam_install_dir_hint(entry: &LaunchLibraryEntry, app_id: u32) -> String {
    let candidate = non_empty_or(&entry.item.display_name, &format!("Steam {app_id}"));
    let sanitized = candidate
        .chars()
        .map(|ch| {
            if ch.is_ascii_alphanumeric() || matches!(ch, ' ' | '.' | '_' | '-') {
                ch
            } else {
                '_'
            }
        })
        .collect::<String>()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    let trimmed = sanitized.trim_matches([' ', '.']);
    if trimmed.is_empty() {
        format!("Steam-{app_id}")
    } else {
        trimmed.to_string()
    }
}

fn normalized_non_empty(value: Option<String>) -> Option<String> {
    value.and_then(|value| {
        let trimmed = value.trim();
        (!trimmed.is_empty()).then(|| trimmed.to_string())
    })
}

fn normalized_launcher(value: Option<String>) -> Option<String> {
    normalized_non_empty(value).map(|value| value.to_ascii_lowercase())
}

fn steamish_entry(entry: &LaunchLibraryEntry) -> bool {
    entry.steam_app_id.is_some() || entry.item.app_id.trim().starts_with("steam:")
}

fn parse_steam_app_id(app_id: &str, launcher: Option<&str>) -> Option<u32> {
    let app_id = app_id.trim();
    if let Some(value) = app_id.strip_prefix("steam:") {
        return value.parse().ok();
    }

    launcher
        .filter(|value| value.trim().eq_ignore_ascii_case("steam"))
        .and_then(|_| app_id.parse().ok())
}

fn needs_steam_title_lookup(entry: &LaunchLibraryEntry) -> bool {
    entry.steam_app_id.is_none()
        && parse_steam_app_id(&entry.item.app_id, entry.launcher.as_deref()).is_none()
        && (entry.item.app_id.trim().starts_with("steam:")
            || entry
                .launcher
                .as_deref()
                .is_some_and(|value| value.trim().eq_ignore_ascii_case("steam")))
        && !entry.item.display_name.trim().is_empty()
}

#[derive(Debug, serde::Deserialize)]
struct SteamStoreSearchResponse {
    #[serde(default)]
    items: Vec<SteamStoreSearchItem>,
}

#[derive(Debug, serde::Deserialize)]
struct SteamStoreSearchItem {
    id: u32,
    name: String,
    #[serde(rename = "type")]
    item_type: String,
}

async fn resolve_steam_app_id_by_title(entry: &LaunchLibraryEntry) -> AppResult<Option<u32>> {
    let mut titles = Vec::new();
    push_unique_steam_title(&mut titles, &entry.item.display_name);
    for alias in &entry.item.aliases {
        push_unique_steam_title(&mut titles, alias);
    }
    if titles.is_empty() {
        return Ok(None);
    }

    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(10))
        .user_agent("Noland-Connect/0.1 Steam title resolver")
        .build()?;

    for title in &titles {
        let response = client
            .get("https://store.steampowered.com/api/storesearch/")
            .query(&[("term", title.as_str()), ("l", "english"), ("cc", "US")])
            .send()
            .await?
            .error_for_status()?
            .json::<SteamStoreSearchResponse>()
            .await?;
        if let Some(app_id) = select_steam_app_id(&response, &titles) {
            return Ok(Some(app_id));
        }
    }

    Ok(None)
}

fn select_steam_app_id(response: &SteamStoreSearchResponse, titles: &[String]) -> Option<u32> {
    response
        .items
        .iter()
        .filter(|item| item.item_type.eq_ignore_ascii_case("app"))
        .find(|item| {
            let candidate = normalize_steam_title(&item.name);
            !candidate.is_empty()
                && titles
                    .iter()
                    .any(|title| normalize_steam_title(title) == candidate)
        })
        .map(|item| item.id)
}

fn push_unique_steam_title(titles: &mut Vec<String>, value: &str) {
    let value = value.trim();
    if value.is_empty()
        || titles
            .iter()
            .any(|existing| existing.eq_ignore_ascii_case(value))
    {
        return;
    }
    titles.push(value.to_string());
}

fn normalize_steam_title(value: &str) -> String {
    value
        .chars()
        .filter(|ch| ch.is_alphanumeric())
        .flat_map(char::to_lowercase)
        .collect()
}

fn parse_desktop_id(app_id: &str) -> Option<String> {
    let value = app_id.strip_prefix("desktop:")?;
    valid_desktop_id(value).then(|| value.to_string())
}

fn valid_desktop_id(value: &str) -> bool {
    !value.is_empty()
        && value
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '.' | '_' | '-'))
}

fn unique_aliases(aliases: Vec<String>, display_name: &str) -> Vec<String> {
    let mut unique = Vec::new();
    for alias in aliases {
        let alias = alias.trim().to_string();
        if !alias.is_empty()
            && alias != display_name
            && !unique.iter().any(|existing| existing == &alias)
        {
            unique.push(alias);
        }
    }
    unique
}

fn non_empty_or(value: &str, fallback: &str) -> String {
    let value = value.trim();
    if value.is_empty() {
        fallback.to_string()
    } else {
        value.to_string()
    }
}

fn shell_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\"'\"'"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn restored_workspace_recognizes_only_a_runtime_entry_in_the_apps_archive() {
        let record: AgentCatalogAppRecord = serde_json::from_value(serde_json::json!({
            "app_id": "exe:fixture:0-0",
            "display_name": "Fixture",
            "canonical_executable": "/home/user/.local/share/noland-runtime/app-data/92a039e1-ec55-4d1d-b214-cc70418b11d5/Games/Fixture/fixture"
        })).unwrap();
        let workspace = DockerLegacyWorkspace::from_catalog(&record).unwrap();
        let file = format!(
            "/opt/noland/runtime/session/Games/Fixture/runtime-import/{}/noland-runtime/workspaces/3796b5f2-e05f-4509-b12b-3424c4d9c324/view/fixture",
            workspace.archive_id
        );
        let records = runtime_app_records(
            vec![runtime_manager::RuntimeApp {
                id: "178c934c-7783-4482-9903-03d3f5ac30e7".into(),
                name: "Fixture".into(),
                file,
                profile: noland_runtime_contracts::PROFILE.into(),
            }],
            "noland:runtime:",
        )
        .collect();
        let mut entries = merge_launch_library(records, Vec::new());
        assert!(workspace.find_runtime(&entries).is_some());

        entries[0].canonical_executable = Some("/tmp/Fixture/fixture".into());
        assert!(workspace.find_runtime(&entries).is_none());
    }

    #[test]
    fn profile_catalog_keeps_cloud_only_apps_without_enabling_docker_restore() {
        let local = AgentAppRecord {
            app_id: "steam:480".into(),
            display_name: "Spacewar".into(),
            canonical_executable: None,
            desktop_entry_id: None,
            steam_app_id: Some(480),
            launcher: Some("steam".into()),
            aliases: vec![],
            icon_path: None,
        };
        let mut entries = merge_launch_library(vec![local], vec![]);
        let mut backup = entries[0].item.clone();
        backup.installed = false;
        backup.in_shared_storage = true;
        backup.latest_bundle_id = Some("complete-bundle".into());
        backup.display_name = "Spacewar Cloud".into();
        let settings = LaunchLibraryItem {
            app_id: "desktop:settings-only".into(),
            display_name: "Settings Only".into(),
            latest_bundle_id: None,
            ..backup.clone()
        };
        let cloud_only = LaunchLibraryItem {
            app_id: "steam:481".into(),
            display_name: "Other Game".into(),
            ..backup.clone()
        };
        entries[0].set_target_state(LaunchTargetState::Verified);

        let items = merge_catalog_items(
            entries.into_iter().map(|entry| entry.item),
            vec![backup, settings, cloud_only],
        );
        assert_eq!(items.len(), 3);
        let installed = items
            .iter()
            .find(|item| item.app_id == "steam:480")
            .unwrap();
        assert!(installed.installed && installed.launchable && installed.in_shared_storage);
        assert_eq!(installed.display_name, "Spacewar");
        assert_eq!(installed.aliases, ["Spacewar Cloud"]);
        for item in items.iter().filter(|item| item.app_id != "steam:480") {
            assert!(item.in_shared_storage);
            assert!(!item.installed && !item.launchable && !item.restore_required);
        }
    }

    #[test]
    fn unavailable_and_empty_catalog_keep_local_entries_but_report_different_states() {
        let local = vec![AgentAppRecord {
            app_id: "steam:480".into(),
            display_name: "Spacewar".into(),
            canonical_executable: None,
            desktop_entry_id: None,
            steam_app_id: Some(480),
            launcher: Some("steam".into()),
            aliases: vec![],
            icon_path: None,
        }];
        let (empty, local_only) = merge_with_cloud_catalog(1, local.clone(), Ok(vec![]));
        let (failed, failed_local) = merge_with_cloud_catalog(
            1,
            local,
            Err(AppError::Timeout("catalogue timed out".into())),
        );
        assert_eq!(empty, LaunchCloudCatalogState::Empty);
        assert_eq!(failed, LaunchCloudCatalogState::Failed);
        assert_eq!(local_only[0].item, failed_local[0].item);
        assert!(failed_local[0].item.installed);
        assert!(!failed_local[0].item.in_shared_storage);
    }

    #[test]
    fn only_a_successful_explicit_probe_can_report_absence() {
        assert_eq!(
            interpret_launch_probe(0, "noland-target:verified\n"),
            Some(LaunchTargetState::Verified)
        );
        assert_eq!(
            interpret_launch_probe(0, "noland-target:missing\n"),
            Some(LaunchTargetState::Missing)
        );
        for (code, output) in [
            (1, ""),   // sudo or script failure
            (127, ""), // missing interpreter
            (255, ""), // SSH failure
            (1, "noland-target:missing"),
            (0, ""),
            (0, "noland-target:missing\nnoland-target:verified"),
        ] {
            assert_eq!(interpret_launch_probe(code, output), None);
        }
    }

    #[test]
    fn runtime_route_is_explicit_and_does_not_inherit_parent_environment() {
        let entries = merge_launch_library(
            vec![AgentAppRecord {
                app_id: "runtime:app-123".into(),
                display_name: "Modern app".into(),
                canonical_executable: Some("/home/user/Downloads/Modern App.AppImage".into()),
                desktop_entry_id: None,
                steam_app_id: None,
                launcher: Some("noland-runtime".into()),
                aliases: vec![],
                icon_path: None,
            }],
            vec![],
        );
        assert_eq!(
            launch_plan(&entries[0]),
            Some(LaunchPlan::Runtime("app-123".into()))
        );
        assert_eq!(entries[0].item.launch_method, "runtime:ubuntu24-x86_64");
        let script = launch_script(&LaunchPlan::Runtime("app-123".into())).unwrap();
        assert_eq!(
            script,
            "/usr/local/bin/noland-runtime launch --app-id 'app-123'"
        );
        assert!(!script.contains("DISPLAY"));
    }

    #[test]
    fn merges_installed_and_cloud_entries_by_app_id() {
        let (state, mut entries) = merge_with_cloud_catalog(
            1,
            vec![AgentAppRecord {
                app_id: "steam:480".to_string(),
                display_name: "Spacewar".to_string(),
                canonical_executable: None,
                desktop_entry_id: None,
                steam_app_id: Some(480),
                launcher: Some("steam".to_string()),
                aliases: vec!["Space War".to_string()],
                icon_path: None,
            }],
            Ok(vec![AgentCatalogAppRecord {
                app_id: "steam:480".to_string(),
                display_name: "Spacewar Cloud".to_string(),
                aliases: Vec::new(),
                canonical_executable: None,
                desktop_entry_id: None,
                steam_app_id: Some(480),
                launcher: Some("steam".to_string()),
                icon_path: None,
                latest_bundle_id: Some("bundle-1".to_string()),
                latest_complete_bundle_id: Some("bundle-1".to_string()),
                latest_personal_state_bundle_id: None,
                latest_complete_captured_at: Some("2026-09-21T00:00:00Z".to_string()),
                latest_personal_state_captured_at: None,
            }]),
        );

        assert_eq!(state, LaunchCloudCatalogState::Available);
        assert_eq!(entries.len(), 1);
        let item = &entries[0].item;
        assert!(item.installed);
        assert!(item.in_shared_storage);
        assert!(!item.restore_required);
        assert_eq!(item.launch_method, "steam");
        assert_eq!(item.latest_bundle_id.as_deref(), Some("bundle-1"));
        assert!(item.aliases.contains(&"Spacewar Cloud".to_string()));

        let entry = &mut entries[0];
        assert_eq!(entry.item.target_state, LaunchTargetState::Unknown);
        assert!(!entry.item.launchable);
        assert_eq!(entry.complete_bundle_for_restore(), None);

        entry.set_target_state(LaunchTargetState::Verified);
        assert!(entry.item.launchable);
        assert_eq!(entry.complete_bundle_for_restore(), None);

        entry.set_target_state(LaunchTargetState::Missing);
        assert!(entry.item.installed);
        assert!(entry.item.launchable && entry.item.restore_required);
        assert_eq!(entry.complete_bundle_for_restore(), Some("bundle-1"));

        entry.set_target_state(LaunchTargetState::Unknown);
        assert!(!entry.item.launchable && !entry.item.restore_required);
        assert_eq!(entry.complete_bundle_for_restore(), None);
    }

    #[test]
    fn personal_state_only_cloud_entry_is_not_claimed_as_restorable() {
        let mut entries = merge_launch_library(
            vec![],
            vec![AgentCatalogAppRecord {
                app_id: "desktop:pcsx2".to_string(),
                display_name: "PCSX2".to_string(),
                aliases: vec![],
                canonical_executable: Some("/home/user/Downloads/pcsx2.AppImage".to_string()),
                desktop_entry_id: None,
                steam_app_id: None,
                launcher: Some("app_image".to_string()),
                icon_path: None,
                latest_bundle_id: Some("state-only".to_string()),
                latest_complete_bundle_id: None,
                latest_personal_state_bundle_id: Some("state-only".to_string()),
                latest_complete_captured_at: None,
                latest_personal_state_captured_at: Some("2026-09-21T00:00:00Z".to_string()),
            }],
        );

        assert_eq!(entries.len(), 1);
        let entry = &mut entries[0];
        entry.set_target_state(LaunchTargetState::Missing);
        assert!(!entry.item.restore_required);
        assert!(!entry.item.launchable);
        assert_eq!(entry.complete_bundle_for_restore(), None);
        assert!(entry.item.latest_bundle_id.is_none());
    }

    #[test]
    fn newer_personal_state_is_selected_as_a_post_baseline_overlay() {
        let mut entries = merge_launch_library(
            vec![],
            vec![AgentCatalogAppRecord {
                app_id: "desktop:game".to_string(),
                display_name: "Game".to_string(),
                aliases: vec![],
                canonical_executable: Some("/opt/game/game".to_string()),
                desktop_entry_id: None,
                steam_app_id: None,
                launcher: Some("native".to_string()),
                icon_path: None,
                latest_bundle_id: Some("state".to_string()),
                latest_complete_bundle_id: Some("baseline".to_string()),
                latest_personal_state_bundle_id: Some("state".to_string()),
                latest_complete_captured_at: Some("2026-09-21T00:00:00Z".to_string()),
                latest_personal_state_captured_at: Some("2026-09-21T00:01:00Z".to_string()),
            }],
        );

        assert_eq!(
            entries[0].item.latest_bundle_id.as_deref(),
            Some("baseline")
        );
        assert_eq!(
            entries[0].personal_state_overlay_bundle_id.as_deref(),
            Some("state")
        );
        let entry = &mut entries[0];
        assert!(!entry.item.installed && !entry.item.launchable);
        entry.set_target_state(LaunchTargetState::Missing);
        assert_eq!(entry.complete_bundle_for_restore(), Some("baseline"));
        assert!(entry.item.restore_required);
        entry.set_target_state(LaunchTargetState::Verified);
        assert_eq!(entry.complete_bundle_for_restore(), None);
        assert!(!entry.item.installed && entry.item.launchable);
    }

    #[test]
    fn parses_supported_launch_plans_and_rejects_unsafe_desktop_ids() {
        let steam = merge_launch_library(
            vec![AgentAppRecord {
                app_id: "steam:570".to_string(),
                display_name: "Dota 2".to_string(),
                canonical_executable: None,
                desktop_entry_id: None,
                steam_app_id: None,
                launcher: None,
                aliases: Vec::new(),
                icon_path: None,
            }],
            Vec::new(),
        );
        assert_eq!(launch_plan(&steam[0]), Some(LaunchPlan::Steam(570)));

        let unsafe_desktop = merge_launch_library(
            vec![AgentAppRecord {
                app_id: "unknown".to_string(),
                display_name: "Unsafe".to_string(),
                canonical_executable: None,
                desktop_entry_id: Some("bad;command".to_string()),
                steam_app_id: None,
                launcher: None,
                aliases: Vec::new(),
                icon_path: None,
            }],
            Vec::new(),
        );
        assert_eq!(launch_plan(&unsafe_desktop[0]), None);
    }

    #[test]
    fn executable_search_terms_prefer_real_title_tokens_over_generic_launcher_tokens() {
        let entry = LaunchLibraryEntry {
            item: crate::models::launch_library::LaunchLibraryItem {
                app_id: "steam:3241660".to_string(),
                display_name: "R.E.P.O.".to_string(),
                aliases: vec!["REPO".to_string()],
                installed: true,
                target_state: LaunchTargetState::Verified,
                in_shared_storage: false,
                latest_bundle_id: None,
                source_labels: vec![],
                launchable: true,
                launch_method: "search".to_string(),
                restore_required: false,
                artwork_key: "R.E.P.O.".to_string(),
            },
            canonical_executable: None,
            desktop_entry_id: None,
            steam_app_id: Some(3241660),
            launcher: Some("steam".to_string()),
            personal_state_overlay_bundle_id: None,
        };

        let terms = executable_search_terms(&entry);
        assert!(!terms.iter().any(|value| value == "3241660"));
        assert!(!terms
            .iter()
            .any(|value| value.eq_ignore_ascii_case("steam")));
        assert!(terms
            .iter()
            .any(|value| value.eq_ignore_ascii_case("R.E.P.O.")));
        assert!(terms
            .iter()
            .any(|value| value.eq_ignore_ascii_case("R E P O")));
        assert!(terms.iter().any(|value| value.eq_ignore_ascii_case("REPO")));
    }

    #[test]
    fn executable_search_terms_prioritize_titles_over_generic_launcher_metadata() {
        let entry = LaunchLibraryEntry {
            item: crate::models::launch_library::LaunchLibraryItem {
                app_id: "lutris:native".to_string(),
                display_name: "Cyberpunk 2077".to_string(),
                aliases: vec!["Cyberpunk".to_string()],
                installed: true,
                target_state: LaunchTargetState::Verified,
                in_shared_storage: false,
                latest_bundle_id: None,
                source_labels: vec![],
                launchable: true,
                launch_method: "search".to_string(),
                restore_required: false,
                artwork_key: "Cyberpunk 2077".to_string(),
            },
            canonical_executable: None,
            desktop_entry_id: Some("net.lutris.Lutris".to_string()),
            steam_app_id: None,
            launcher: Some("native".to_string()),
            personal_state_overlay_bundle_id: None,
        };

        let terms = executable_search_terms(&entry);
        assert_eq!(terms.first().map(String::as_str), Some("Cyberpunk 2077"));
        assert!(terms
            .iter()
            .any(|value| value.eq_ignore_ascii_case("Cyberpunk")));
        assert!(!terms
            .iter()
            .any(|value| value.eq_ignore_ascii_case("native")));
        assert!(!terms
            .iter()
            .any(|value| value.eq_ignore_ascii_case("net.lutris.Lutris")));
    }

    #[test]
    fn recovers_numeric_steam_id_only_when_launcher_metadata_confirms_steam() {
        let records = |launcher: Option<&str>| {
            merge_launch_library(
                vec![AgentAppRecord {
                    app_id: "3241660".to_string(),
                    display_name: "R.E.P.O.".to_string(),
                    canonical_executable: None,
                    desktop_entry_id: None,
                    steam_app_id: None,
                    launcher: launcher.map(ToOwned::to_owned),
                    aliases: Vec::new(),
                    icon_path: None,
                }],
                Vec::new(),
            )
        };

        let steam = records(Some(" Steam "));
        assert_eq!(launch_plan(&steam[0]), Some(LaunchPlan::Steam(3241660)));
        assert!(!steam[0].item.launchable);
        assert_eq!(steam[0].item.launch_method, "steam");

        let unconfirmed = records(None);
        assert_eq!(launch_plan(&unconfirmed[0]), None);
        assert!(!unconfirmed[0].item.launchable);
    }

    #[test]
    fn launcher_only_metadata_does_not_mark_an_entry_launchable() {
        let entries = merge_launch_library(
            vec![AgentAppRecord {
                app_id: "heroic:unknown-game".to_string(),
                display_name: "Unknown Game".to_string(),
                canonical_executable: None,
                desktop_entry_id: None,
                steam_app_id: None,
                launcher: Some("heroic".to_string()),
                aliases: Vec::new(),
                icon_path: None,
            }],
            Vec::new(),
        );

        assert_eq!(launch_plan(&entries[0]), None);
        assert!(!entries[0].item.launchable);
        assert!(entries[0].item.launch_method.is_empty());
    }

    #[test]
    fn steam_launcher_without_an_id_requires_title_lookup_and_verification() {
        let entries = merge_launch_library(
            vec![AgentAppRecord {
                app_id: "steam:unknown".to_string(),
                display_name: "R.E.P.O.".to_string(),
                canonical_executable: None,
                desktop_entry_id: None,
                steam_app_id: None,
                launcher: Some("steam".to_string()),
                aliases: vec!["REPO".to_string()],
                icon_path: None,
            }],
            Vec::new(),
        );

        assert_eq!(launch_plan(&entries[0]), None);
        assert!(needs_steam_title_lookup(&entries[0]));
        assert_eq!(entries[0].item.target_state, LaunchTargetState::Unknown);
        assert!(!entries[0].item.launchable);
        assert_eq!(entries[0].item.launch_method, "steam_lookup");
    }

    #[test]
    fn steam_title_lookup_selects_only_exact_app_or_alias_matches() {
        let response = SteamStoreSearchResponse {
            items: vec![
                SteamStoreSearchItem {
                    id: 1,
                    name: "Repository Manager".to_string(),
                    item_type: "app".to_string(),
                },
                SteamStoreSearchItem {
                    id: 2,
                    name: "R.E.P.O. Soundtrack".to_string(),
                    item_type: "app".to_string(),
                },
                SteamStoreSearchItem {
                    id: 3,
                    name: "R.E.P.O.".to_string(),
                    item_type: "bundle".to_string(),
                },
                SteamStoreSearchItem {
                    id: 3_241_660,
                    name: "R.E.P.O.".to_string(),
                    item_type: "app".to_string(),
                },
            ],
        };

        assert_eq!(
            select_steam_app_id(&response, &["REPO".to_string()]),
            Some(3_241_660)
        );
        assert_eq!(
            select_steam_app_id(&response, &["Different Game".to_string()]),
            None
        );
    }

    #[test]
    fn steam_launch_script_sends_the_app_id_without_starting_a_display() {
        let script = launch_script(&LaunchPlan::Steam(3_241_660)).unwrap();

        assert!(script.contains("/usr/games:/snap/bin:${PATH:-}"));
        assert!(script.contains("steam -applaunch 3241660"));
        assert!(script.contains("flatpak run --user com.valvesoftware.Steam -applaunch 3241660"));
        assert!(!script.contains("DISPLAY"));
        assert!(!script.contains("DBUS_SESSION_BUS_ADDRESS"));
        assert!(!script.contains("xrandr"));
        assert!(!script.contains("python3"));
    }

    #[test]
    fn executable_launch_script_treats_the_executable_as_a_literal_value() {
        let executable = "/opt/Games/O'Brien; $(touch /tmp/unsafe)/game";
        let script = launch_script(&LaunchPlan::Executable(executable.to_string())).unwrap();

        assert!(script.contains("executable='/opt/Games/O'\"'\"'Brien; $(touch /tmp/unsafe)/game'"));
        assert!(script.contains("nohup \"$executable\""));
        assert!(!script.contains(&format!("nohup {executable}")));
    }

    #[test]
    fn executable_launch_script_uses_portable_app_runtimes() {
        let jar = launch_script(&LaunchPlan::Executable("/apps/example.jar".to_string())).unwrap();
        assert!(jar.contains("nohup java -jar \"$executable\""));
        assert!(jar.contains("Java is required to launch this application."));

        let exe = launch_script(&LaunchPlan::Executable("/apps/example.exe".to_string())).unwrap();
        assert!(exe.contains("nohup wine \"$executable\""));
        assert!(exe.contains("Wine is required to launch this Windows application."));
    }

    #[test]
    fn repair_entry_metadata_infers_missing_steam_fields() {
        let mut entry = LaunchLibraryEntry {
            item: crate::models::launch_library::LaunchLibraryItem {
                app_id: "steam:3241660".to_string(),
                display_name: "R.E.P.O.".to_string(),
                aliases: vec![],
                installed: true,
                target_state: LaunchTargetState::Unknown,
                in_shared_storage: false,
                latest_bundle_id: None,
                source_labels: vec![],
                launchable: false,
                launch_method: String::new(),
                restore_required: false,
                artwork_key: "R.E.P.O.".to_string(),
            },
            canonical_executable: None,
            desktop_entry_id: Some("  ".to_string()),
            steam_app_id: None,
            launcher: Some("  ".to_string()),
            personal_state_overlay_bundle_id: None,
        };

        repair_entry_launch_metadata(&mut entry);

        assert_eq!(entry.steam_app_id, Some(3_241_660));
        assert_eq!(entry.launcher.as_deref(), Some("steam"));
        assert_eq!(entry.desktop_entry_id, None);
        assert_eq!(launch_plan(&entry), Some(LaunchPlan::Steam(3_241_660)));
    }

    #[test]
    fn steam_install_dir_hint_sanitizes_hostile_titles() {
        let entry = LaunchLibraryEntry {
            item: crate::models::launch_library::LaunchLibraryItem {
                app_id: "steam:42".to_string(),
                display_name: "O'Brien: The / Test".to_string(),
                aliases: vec![],
                installed: true,
                target_state: LaunchTargetState::Verified,
                in_shared_storage: false,
                latest_bundle_id: None,
                source_labels: vec![],
                launchable: true,
                launch_method: "steam".to_string(),
                restore_required: false,
                artwork_key: "O'Brien: The / Test".to_string(),
            },
            canonical_executable: None,
            desktop_entry_id: None,
            steam_app_id: Some(42),
            launcher: Some("steam".to_string()),
            personal_state_overlay_bundle_id: None,
        };

        assert_eq!(steam_install_dir_hint(&entry, 42), "O_Brien_ The _ Test");
    }

    #[test]
    fn launch_plan_skips_generic_launcher_desktop_entries_for_non_launcher_titles() {
        let entry = LaunchLibraryEntry {
            item: crate::models::launch_library::LaunchLibraryItem {
                app_id: "lutris:native".to_string(),
                display_name: "Cyberpunk 2077".to_string(),
                aliases: vec!["Cyberpunk".to_string()],
                installed: true,
                target_state: LaunchTargetState::Verified,
                in_shared_storage: false,
                latest_bundle_id: None,
                source_labels: vec![],
                launchable: true,
                launch_method: "search".to_string(),
                restore_required: false,
                artwork_key: "Cyberpunk 2077".to_string(),
            },
            canonical_executable: None,
            desktop_entry_id: Some("net.lutris.Lutris".to_string()),
            steam_app_id: None,
            launcher: Some("lutris".to_string()),
            personal_state_overlay_bundle_id: None,
        };

        assert_eq!(launch_plan(&entry), None);
    }
}
