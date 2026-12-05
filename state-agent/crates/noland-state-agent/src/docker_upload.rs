//! Docker's explicit Upload path. Each upload starts from a fresh, app-scoped
//! copy; event evidence and the incremental "clean" fast path are never used.
//! KVM continues to use backup.rs and its existing observer/classifier policy.
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Component, Path, PathBuf};

use chrono::Utc;
use noland_cas::{chunk_file_streaming, LocalCas};
use noland_crypto::MasterKey;
use noland_state_core::*;
use noland_storage::{load_catalog, read_committed_manifest, SharedStorageProvider};
use uuid::Uuid;

use crate::StateAgent;

mod restore;
pub(crate) use restore::restore_roots;

#[cfg(target_os = "linux")]
mod filesystem;
#[cfg(not(target_os = "linux"))]
mod filesystem {
    use super::*;
    pub(super) fn capture(_: &StateAgent, _: &AppId, _: &Scope, _: Uuid) -> Result<Snapshot> {
        Err(StateError::Invalid("Docker upload requires Linux".into()))
    }
}

pub(crate) fn validate_session(session: &LogicalSessionPaths, home: &Path) -> Result<()> {
    session.validate()?;
    if session.home != home
        || [&session.config, &session.data, &session.cache]
            .iter()
            .any(|path| !path.starts_with(home))
    {
        return Err(StateError::UnsafePath(
            "Docker XDG roots must belong to the managed HOME".into(),
        ));
    }
    Ok(())
}

#[derive(Clone)]
struct UploadRoot {
    path: PathBuf,
    install: bool,
}

struct Scope {
    roots: Vec<UploadRoot>,
    logical: LogicalRootMap,
}

pub(crate) fn preparation(
    agent: &StateAgent,
    app_id: &AppId,
    mode: BackupMode,
) -> Result<serde_json::Value> {
    let scope = Scope::load(agent, app_id, mode)?;
    Ok(serde_json::json!({
        "storage_mode": "docker-on-demand",
        "pre_upload_sync_required": true,
        "roots": scope.roots.iter().map(|root| serde_json::json!({
            "path": root.path, "kind": if root.install { "install" } else { "state" },
        })).collect::<Vec<_>>(),
    }))
}

impl Scope {
    fn load(agent: &StateAgent, app_id: &AppId, mode: BackupMode) -> Result<Self> {
        if app_id.as_str().starts_with("noland:runtime:") {
            return Err(StateError::Invalid(
                "Runtime app discovered; portable installation and dependency mapping is still required before upload".into(),
            ));
        }
        let scope = Self::known(agent, app_id, mode)?;
        if scope.roots.is_empty() {
            return Err(StateError::Invalid(
                "APP_SCOPE_REQUIRED: select this app's install/save directories before uploading"
                    .into(),
            ));
        }
        if mode == BackupMode::CompleteApplication && !scope.roots.iter().any(|root| root.install) {
            return Err(StateError::Invalid(
                "APP_INSTALL_ROOT_REQUIRED: complete uploads require a known installation directory".into()));
        }
        Ok(scope)
    }

    // Downloads can target an app that has never been installed on this machine.
    fn known(agent: &StateAgent, app_id: &AppId, mode: BackupMode) -> Result<Self> {
        let session =
            agent.config.docker_session.as_ref().ok_or_else(|| {
                StateError::Invalid("Docker upload mode is not configured".into())
            })?;
        let mut roots = Vec::new();
        let known = agent.db.known_roots(Some(app_id))?;
        for (_, kind, path) in known {
            // Event-derived associations and broad heuristic HOME scans are not
            // authority to select files for a Docker upload.
            if !matches!(
                kind.as_str(),
                "manual" | "install" | "proton" | "wine" | "bottles"
            ) {
                continue;
            }
            let install = kind == "install";
            if install && mode == BackupMode::PersonalState {
                continue;
            }
            let path = PathBuf::from(path);
            validate_root(agent, session, &path)?;
            roots.push(UploadRoot { path, install });
        }
        roots.sort_by(|a, b| a.path.cmp(&b.path));
        roots.dedup_by(|a, b| a.path == b.path && a.install == b.install);
        Ok(Self {
            roots,
            logical: agent.roots.lock().clone(),
        })
    }

    fn include(&self, agent: &StateAgent, app_id: &AppId, path: &Path) -> Result<bool> {
        let session = agent.config.docker_session.as_ref().expect("Docker scope");
        if excluded(agent, session, path) {
            return Ok(false);
        }
        // Honor exclusions on both a file and any containing directory.
        for ancestor in path
            .ancestors()
            .take_while(|p| p.starts_with(&session.home))
        {
            if matches!(
                agent
                    .db
                    .path_policy(&ancestor.to_string_lossy(), Some(app_id))?
                    .as_deref(),
                Some("exclude" | "cache")
            ) {
                return Ok(false);
            }
        }
        Ok(true)
    }
}

fn validate_root(agent: &StateAgent, session: &LogicalSessionPaths, path: &Path) -> Result<()> {
    let relative = path.strip_prefix(&session.home).map_err(|_| {
        StateError::UnsafePath("Docker upload roots must be inside the managed HOME".into())
    })?;
    if relative.as_os_str().is_empty()
        || !path.is_absolute()
        || path.to_str().is_none()
        || path
            .components()
            .any(|c| matches!(c, Component::ParentDir | Component::CurDir))
        || path.to_string_lossy().chars().any(char::is_control)
        || [
            session.config.as_path(),
            session.data.as_path(),
            session.cache.as_path(),
        ]
        .contains(&path)
        || [
            "Games",
            "Documents",
            "Downloads",
            "Desktop",
            ".config",
            ".local",
            ".local/share",
            ".local/state",
            ".var",
            ".var/app",
        ]
        .iter()
        .any(|p| relative == Path::new(p))
        || excluded(agent, session, path)
    {
        return Err(StateError::UnsafePath(format!(
            "Select an app-specific upload root: {}",
            path.display()
        )));
    }
    let runtime = session.data.join("noland-runtime");
    if path.starts_with(&runtime) {
        // Runtime app data/installations are separate from companion metadata,
        // image receipts and the stores for all other registered applications.
        let within_app = ["app-data", "installations"].iter().any(|kind| {
            path.strip_prefix(runtime.join(kind))
                .is_ok_and(|rel| rel.components().count() >= 1)
        });
        if !within_app {
            return Err(StateError::UnsafePath(
                "Runtime control stores are not application files".into(),
            ));
        }
    }
    Ok(())
}

fn excluded(agent: &StateAgent, session: &LogicalSessionPaths, path: &Path) -> bool {
    if path.starts_with(&agent.config.paths.state_root)
        || path.starts_with(&agent.config.paths.run_root)
        || path.starts_with(&session.cache)
        || path.starts_with(session.home.join("run"))
        || path.starts_with(session.home.join("state"))
        || ["sunshine", "pipewire", "wireplumber"]
            .iter()
            .any(|name| path.starts_with(session.config.join(name)))
    {
        return true;
    }
    let Ok(relative) = path.strip_prefix(&session.home) else {
        return true;
    };
    // Apply filename/cache policy to the relative path, not the /opt/noland
    // deployment prefix. This does not relax the global KVM exclusion.
    relative.components().any(|c| {
        matches!(
            c.as_os_str().to_str(),
            Some(".ssh" | ".noland" | ".cache" | "cache" | "shadercache" | "tmp")
        )
    }) || looks_like_cache(&Path::new("/").join(relative))
        || looks_like_lock_or_socket(path)
}

struct CapturedFile {
    source: PathBuf,
    staged: PathBuf,
    logical: LogicalPath,
    metadata: std::fs::Metadata,
    install: bool,
}

struct Snapshot {
    root: PathBuf,
    files: Vec<CapturedFile>,
}

impl Drop for Snapshot {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

fn cancelled(agent: &StateAgent, id: Uuid) -> Result<()> {
    if agent.operations.cancel_requested(id) {
        return Err(StateError::msg("Docker upload cancelled"));
    }
    Ok(())
}

fn metadata_mtime_ns(metadata: &std::fs::Metadata) -> Option<i64> {
    metadata
        .modified()
        .ok()?
        .duration_since(std::time::UNIX_EPOCH)
        .ok()?
        .as_nanos()
        .try_into()
        .ok()
}

fn phase(
    agent: &StateAgent,
    op: &mut OperationRecord,
    state: BackupState,
    label: &str,
    message: &str,
    completed: u64,
    metrics: &OperationMetrics,
) -> Result<()> {
    cancelled(agent, op.operation_id)?;
    op.state = state.as_str().into();
    op.updated_at = Utc::now();
    op.detail_json["storage_mode"] = "docker-on-demand".into();
    op.detail_json["metrics"] = serde_json::to_value(metrics)?;
    agent.db.upsert_operation(op)?;
    agent.db.set_operation_metrics(op.operation_id, metrics)?;
    let mut progress = OperationProgress::new(label, completed);
    progress.message = Some(message.into());
    progress.unit = Some("files".into());
    agent
        .db
        .set_operation_progress(op.operation_id, Some(&progress))
}

pub(crate) struct PreparedUpload {
    snapshot: Snapshot,
    scope: Scope,
    operation: OperationRecord,
    metrics: OperationMetrics,
}

/// Finish the local, no-follow snapshot before acquiring any remote repository
/// claim. Invalid/missing app paths must not create cloud metadata.
pub(crate) fn prepare_upload(
    agent: &StateAgent,
    app_id: &AppId,
    mode: BackupMode,
    id: Uuid,
) -> Result<PreparedUpload> {
    let now = Utc::now();
    let mut op = agent.db.get_operation(id)?.unwrap_or(OperationRecord {
        operation_id: id,
        kind: "backup".into(),
        app_id: Some(app_id.clone()),
        state: BackupState::Queued.as_str().into(),
        created_at: now,
        updated_at: now,
        last_error: None,
        detail_json: serde_json::json!({}),
    });
    if !op.detail_json.is_object() {
        op.detail_json = serde_json::json!({});
    }
    let result = (|| {
        let started = std::time::Instant::now();
        let mut metrics = OperationMetrics::default();
        phase(
            agent,
            &mut op,
            BackupState::Reconciling,
            "syncing",
            "Syncing selected app files before upload",
            0,
            &metrics,
        )?;
        agent
            .db
            .get_app(app_id)?
            .ok_or_else(|| StateError::NotFound(app_id.to_string()))?;
        let scope = Scope::load(agent, app_id, mode)?;
        let snapshot = filesystem::capture(agent, app_id, &scope, id)?;
        metrics.num_files_scanned = snapshot.files.len() as u64;
        metrics.num_candidate_paths = metrics.num_files_scanned;
        metrics.bytes_scanned = snapshot.files.iter().map(|file| file.metadata.len()).sum();
        metrics.reconciliation_duration_ms = started.elapsed().as_millis() as u64;
        metrics.snapshot_duration_ms = metrics.reconciliation_duration_ms;
        Ok((snapshot, metrics, scope))
    })();
    if let Err(error) = &result {
        fail_upload(agent, &mut op, error)?;
    }
    let (snapshot, metrics, scope) = result?;
    Ok(PreparedUpload {
        snapshot,
        scope,
        operation: op,
        metrics,
    })
}

fn fail_upload(agent: &StateAgent, op: &mut OperationRecord, error: &StateError) -> Result<()> {
    op.state = if agent.operations.cancel_requested(op.operation_id) {
        "CANCELLED"
    } else {
        "FAILED"
    }
    .into();
    op.updated_at = Utc::now();
    op.last_error = Some(error.to_string());
    agent.db.upsert_operation(op)?;
    agent.db.set_operation_progress(op.operation_id, None)
}

pub(crate) async fn run_backup(
    agent: &StateAgent,
    app_id: &AppId,
    mode: BackupMode,
    provider: &dyn SharedStorageProvider,
    master: &MasterKey,
    mut prepared: PreparedUpload,
) -> Result<BundleManifest> {
    // Repository admission records its ownership diagnostics after preparation.
    // Retain those fields when publishing subsequent snapshot/upload progress.
    if let Some(operation) = agent.db.get_operation(prepared.operation.operation_id)? {
        prepared.operation = operation;
    }
    let result = upload(agent, app_id, mode, provider, master, &mut prepared).await;
    if let Err(error) = &result {
        fail_upload(agent, &mut prepared.operation, error)?;
    }
    result
}

async fn upload(
    agent: &StateAgent,
    app_id: &AppId,
    mode: BackupMode,
    provider: &dyn SharedStorageProvider,
    master: &MasterKey,
    prepared: &mut PreparedUpload,
) -> Result<BundleManifest> {
    let PreparedUpload {
        snapshot,
        scope,
        operation: op,
        metrics,
    } = prepared;
    let started = std::time::Instant::now();
    cancelled(agent, op.operation_id)?;
    let identity = agent
        .db
        .get_app(app_id)?
        .ok_or_else(|| StateError::NotFound(app_id.to_string()))?;
    let catalog = load_catalog(provider, master).await?;
    let parent = if let Some(bundle_id) = catalog
        .apps
        .iter()
        .find(|app| &app.app_id == app_id)
        .map(|app| app.latest_bundle_id)
    {
        // Select history from this repository; a previous upload to a different
        // profile must neither supply deletions nor prevent a first upload here.
        Some(read_committed_manifest(provider, master, app_id, bundle_id).await?)
    } else {
        None
    };
    let mut manifest = BundleManifest::new(
        ManifestApp::from(&identity),
        ManifestSource {
            instance_id: agent.config.instance_id,
            image_id: agent.config.image_id.clone(),
            captured_at: Utc::now(),
        },
        mode,
    );
    // Individually stable files are not an application-wide atomic snapshot.
    manifest.consistency = ConsistencyKind::BestEffort;
    manifest.environment = serde_json::json!({
        "storage_mode": "docker-on-demand", "pre_upload_sync": true,
    });
    manifest.parent_bundle_id = parent.as_ref().map(|p| p.bundle_id);
    let cas = LocalCas::new(agent.config.paths.cache.join("cas/chunks"))?;
    let mut chunks = BTreeMap::new();
    phase(
        agent,
        op,
        BackupState::Hashing,
        "hashing",
        "Hashing synchronized app snapshot",
        0,
        &metrics,
    )?;
    let hashing_started = std::time::Instant::now();
    for file in &snapshot.files {
        cancelled(agent, op.operation_id)?;
        let summary = chunk_file_streaming(&file.staged, |chunk, payload| {
            cancelled(agent, op.operation_id)?;
            let stored = cas.put_prehashed(&chunk.hash, payload)?;
            chunks.insert(chunk.hash.clone(), stored.path);
            Ok(())
        })?;
        metrics.bytes_hashed += summary.size;
        metrics.num_files_rehashed += 1;
        #[cfg(unix)]
        let (file_mode, uid, gid) = {
            use std::os::unix::fs::MetadataExt;
            (
                Some(file.metadata.mode()),
                Some(file.metadata.uid()),
                Some(file.metadata.gid()),
            )
        };
        #[cfg(not(unix))]
        let (file_mode, uid, gid) = (None, None, None);
        manifest.files.push(ManifestFile {
            logical_root: file.logical.logical_root.as_token(),
            relative_path: file.logical.relative_path.clone(),
            source_path_hint: None,
            file_type: "file".into(),
            size: summary.size,
            file_hash: summary.file_hash,
            chunks: summary.chunks,
            mode: file_mode,
            mtime_ns: metadata_mtime_ns(&file.metadata),
            uid,
            gid,
            symlink_target: None,
            persistence_class: if file.install {
                PersistenceClass::ReconstructableApp
            } else {
                PersistenceClass::PersistentState
            },
            semantic_role: if file.install {
                SemanticRole::AppContent
            } else {
                SemanticRole::UserState
            },
            association_confidence: CONF_EXPLICIT,
            shared_app_ids: Vec::new(),
        });
    }
    metrics.hashing_duration_ms = hashing_started.elapsed().as_millis() as u64;
    metrics.bytes_chunked = metrics.bytes_hashed;
    metrics.num_chunks_created = chunks.len() as u64;
    manifest.files.sort_by(|a, b| {
        (&a.logical_root, &a.relative_path).cmp(&(&b.logical_root, &b.relative_path))
    });
    let selected = manifest
        .files
        .iter()
        .map(|f| (&f.logical_root, &f.relative_path))
        .collect::<BTreeSet<_>>();
    if let Some(previous) = &parent {
        // A fresh enumeration is authoritative for this upload; never inherit
        // deleted files just because no observer produced a Delete event.
        for file in &previous.files {
            let previous_path = file
                .logical_root_parsed()
                .and_then(|root| scope.logical.resolve(&root))
                .map(|root| root.join(&file.relative_path));
            let still_selected = if let Some(path) = previous_path.as_ref() {
                scope.roots.iter().any(|root| path.starts_with(&root.path))
                    && scope.include(agent, app_id, path)?
            } else {
                false
            };
            if still_selected && !selected.contains(&(&file.logical_root, &file.relative_path)) {
                manifest.tombstones.push(ManifestTombstone {
                    logical_root: file.logical_root.clone(),
                    relative_path: file.relative_path.clone(),
                    reason: "absent from selected app's pre-upload sync".into(),
                });
            }
        }
    }
    if mode == BackupMode::CompleteApplication && !snapshot.files.iter().any(|file| file.install) {
        return Err(StateError::Invalid(
            "Complete app upload contains no installation files".into(),
        ));
    }
    phase(
        agent,
        op,
        BackupState::Packing,
        "packing",
        "Packing synchronized app files",
        manifest.files.len() as u64,
        &metrics,
    )?;
    let packing_started = std::time::Instant::now();
    let packs =
        noland_pack::pack_chunk_files(&snapshot.root.join("packs"), master, chunks, |_| false)?;
    let index = packs
        .iter()
        .flat_map(|p| p.entries.clone())
        .collect::<Vec<_>>();
    let pack_files = packs
        .iter()
        .map(|p| (p.pack_id.clone(), p.path.clone()))
        .collect::<Vec<_>>();
    let bytes = packs.iter().map(|p| p.bytes).sum::<u64>();
    metrics.bytes_packed = bytes;
    metrics.packing_duration_ms = packing_started.elapsed().as_millis() as u64;
    noland_restore::embed_restore_plan(
        &mut manifest,
        match mode {
            BackupMode::CompleteApplication => RestoreMode::CompleteApplication,
            BackupMode::Custom => RestoreMode::Custom,
            _ => RestoreMode::PersonalState,
        },
    );
    phase(
        agent,
        op,
        BackupState::Uploading,
        "uploading",
        "Uploading synchronized encrypted bundle",
        manifest.files.len() as u64,
        &metrics,
    )?;
    agent.db.record_commit(
        manifest.commit_id,
        app_id,
        manifest.bundle_id,
        "pending",
        None,
        CommitVisibility::Uploading,
    )?;
    // Retries produce a new immutable bundle; old pack journal rows do not
    // represent the newly synchronized bytes.
    agent.db.delete_sync_journal_entries_for_kind_direction(
        op.operation_id,
        ContentObjectKind::Pack,
        SyncDirection::Upload,
    )?;
    let upload_started = std::time::Instant::now();
    noland_storage::commit_bundle_with_index_for_operation(
        provider,
        master,
        &manifest,
        &pack_files,
        Some(&serde_json::to_vec(&index)?),
        Some(&agent.db),
        Some(op.operation_id),
    )
    .await?;
    metrics.bytes_uploaded = bytes;
    metrics.num_files_uploaded = manifest.files.len() as u64;
    metrics.upload_duration_ms = upload_started.elapsed().as_millis() as u64;
    metrics.num_manifest_writes = 1;
    phase(
        agent,
        op,
        BackupState::Committing,
        "committing",
        "Publishing synchronized bundle",
        manifest.files.len() as u64,
        &metrics,
    )?;
    let commit_started = std::time::Instant::now();
    noland_storage::update_catalog_with_bundle(provider, master, &manifest, bytes).await?;
    metrics.commit_duration_ms = commit_started.elapsed().as_millis() as u64;
    // UI/index evidence is refreshed only after the immutable bundle is visible.
    let captured_by_key = snapshot
        .files
        .iter()
        .map(|c| {
            (
                (
                    c.logical.logical_root.as_token(),
                    c.logical.relative_path.clone(),
                ),
                c,
            )
        })
        .collect::<BTreeMap<_, _>>();
    for file in &manifest.files {
        let captured = captured_by_key
            .get(&(file.logical_root.clone(), file.relative_path.clone()))
            .expect("manifest came from snapshot");
        let path_id = agent.db.upsert_path(&captured.source.to_string_lossy())?;
        agent.db.upsert_association(&PathAssociation {
            app_id: app_id.clone(),
            path_id,
            confidence: CONF_EXPLICIT,
            evidence: vec![Evidence::new(EvidenceKind::ExplicitUserBinding)],
            persistence_class: file.persistence_class,
            semantic_role: file.semantic_role,
            first_seen_at: Utc::now(),
            last_seen_at: Utc::now(),
        })?;
        agent.db.upsert_file_state(&FileStateRecord {
            app_id: app_id.clone(),
            logical_root: file.logical_root.clone(),
            relative_path: file.relative_path.clone(),
            canonical_path: Some(captured.source.to_string_lossy().into_owned()),
            file_type: FileType::File,
            size: file.size,
            mtime_ns: file.mtime_ns.unwrap_or(0),
            inode: None,
            mount_id: None,
            mode: file.mode,
            content_hash: Some(file.file_hash.clone()),
            trust: FileStateTrust::VerifyRequired,
            last_seen_at: Utc::now(),
            last_hashed_at: Some(Utc::now()),
        })?;
    }
    for tombstone in &manifest.tombstones {
        agent
            .db
            .remove_file_state(app_id, &tombstone.logical_root, &tombstone.relative_path)?;
    }
    agent.db.clear_dirty(app_id)?;
    metrics.total_duration_ms =
        (started.elapsed().as_millis() as u64).saturating_add(metrics.snapshot_duration_ms);
    op.detail_json["bundle_id"] = manifest.bundle_id.to_string().into();
    op.detail_json["commit_id"] = manifest.commit_id.to_string().into();
    phase(
        agent,
        op,
        BackupState::Committing,
        "releasing_repository",
        "App uploaded; finalizing repository admission",
        manifest.files.len() as u64,
        &metrics,
    )?;
    crate::operation_diagnostics::prepare_completion(
        agent,
        op.operation_id,
        BackupState::Committing.as_str(),
        BackupState::Completed.as_str(),
    )?;
    Ok(manifest)
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;
    use crate::AgentConfig;
    use noland_storage::{read_pack_index, LocalStorage};

    struct Fixture {
        root: PathBuf,
        agent: StateAgent,
        app: AppId,
        data: PathBuf,
        install: PathBuf,
    }
    impl Fixture {
        fn new() -> Self {
            let root = std::env::current_dir()
                .unwrap()
                .join("target/docker-upload-tests")
                .join(Uuid::new_v4().to_string());
            let mut config = AgentConfig::isolated(root.clone());
            config.docker_session = Some(LogicalSessionPaths {
                home: config.home.clone(),
                config: config.home.join("config"),
                data: config.home.join("data"),
                cache: config.home.join("cache"),
            });
            let data = config.home.join("data/fixture");
            let install = config.home.join("Games/fixture");
            std::fs::create_dir_all(&data).unwrap();
            std::fs::create_dir_all(install.join("bin")).unwrap();
            std::fs::write(install.join("bin/game"), b"application-v1").unwrap();
            let agent = StateAgent::boot(config).unwrap();
            let app = AppId::desktop("docker-upload-fixture");
            agent
                .db
                .upsert_app(&AppIdentity::new(app.clone(), "Docker Upload Fixture"))
                .unwrap();
            agent
                .db
                .add_known_root(&app, "manual", data.to_str().unwrap())
                .unwrap();
            agent
                .db
                .add_known_root(&app, "install", install.to_str().unwrap())
                .unwrap();
            Self {
                root,
                agent,
                app,
                data,
                install,
            }
        }
        async fn backup(&self, master: &MasterKey, mode: BackupMode) -> Result<BundleManifest> {
            // Exercise the public dispatcher rather than just the Docker helper.
            crate::backup::run_backup(
                &self.agent,
                &self.app,
                mode,
                BackupPerformanceMode::Fast,
                &LocalStorage::new(self.root.join("repository")),
                master,
                None,
            )
            .await
        }
    }
    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.root);
        }
    }

    #[tokio::test]
    async fn docker_restore_rejects_cross_app_control_and_symlink_destinations() {
        let f = Fixture::new();
        std::fs::write(f.data.join("save.dat"), b"saved").unwrap();
        let master = MasterKey::generate();
        let manifest = f
            .backup(&master, BackupMode::CompleteApplication)
            .await
            .unwrap();
        assert!(restore_roots(&f.agent, &manifest).is_ok());
        for (root, path) in [
            ("$XDG_DATA_HOME", "other-app/save.dat"),
            ("$HOME", ".ssh/authorized_keys"),
            ("$XDG_CONFIG_HOME", "sunshine/sunshine.conf"),
            ("$XDG_DATA_HOME", "fixture/../../secret"),
        ] {
            let mut bad = manifest.clone();
            bad.files[0].logical_root = root.into();
            bad.files[0].relative_path = path.into();
            assert!(restore_roots(&f.agent, &bad).is_err(), "{root}/{path}");
            bad.files = manifest.files.clone();
            bad.tombstones.push(ManifestTombstone {
                logical_root: root.into(),
                relative_path: path.into(),
                reason: "deleted".into(),
            });
            assert!(restore_roots(&f.agent, &bad).is_err());
        }
        std::fs::rename(&f.data, f.data.with_extension("original")).unwrap();
        std::os::unix::fs::symlink(f.data.with_extension("original"), &f.data).unwrap();
        assert!(restore_roots(&f.agent, &manifest).is_err());
    }

    #[tokio::test]
    async fn docker_upload_rescans_without_events_and_restores_latest_snapshot() {
        let f = Fixture::new();
        let master = MasterKey::generate();
        let save = f.data.join("save.dat");
        std::fs::write(&save, b"counter-17").unwrap();
        std::fs::write(f.data.join("deleted.dat"), b"delete me").unwrap();
        std::fs::create_dir_all(f.agent.config.home.join("data/another-app")).unwrap();
        std::fs::write(
            f.agent.config.home.join("data/another-app/private.dat"),
            b"not selected",
        )
        .unwrap();
        let first = f
            .backup(&master, BackupMode::CompleteApplication)
            .await
            .unwrap();
        assert_eq!(first.files.len(), 3);
        assert!(f.agent.db.list_dirty_apps().unwrap().is_empty());

        // Same size and mtime, no write events or dirty flags: a metadata-only
        // shortcut would miss this change. Docker must read the new bytes.
        let mtime = std::fs::metadata(&save).unwrap().modified().unwrap();
        std::fs::write(&save, b"counter-18").unwrap();
        std::fs::File::options()
            .write(true)
            .open(&save)
            .unwrap()
            .set_times(std::fs::FileTimes::new().set_modified(mtime))
            .unwrap();
        std::fs::remove_file(f.data.join("deleted.dat")).unwrap();
        let deep = f.data.join("saves/a/b/c/d/e/f/g/h/new.dat");
        std::fs::create_dir_all(deep.parent().unwrap()).unwrap();
        std::fs::write(&deep, b"new nested save").unwrap();
        std::fs::rename(
            f.install.join("bin/game"),
            f.install.join("bin/game-renamed"),
        )
        .unwrap();
        let second = f
            .backup(&master, BackupMode::CompleteApplication)
            .await
            .unwrap();
        assert_eq!(second.files.len(), 3);
        assert_eq!(second.parent_bundle_id, Some(first.bundle_id));
        assert_eq!(second.tombstones.len(), 2);
        assert!(second
            .files
            .iter()
            .all(|file| !file.relative_path.contains("another-app")));

        let storage = LocalStorage::new(f.root.join("repository"));
        let verified = read_committed_manifest(&storage, &master, &f.app, second.bundle_id)
            .await
            .unwrap();
        assert_eq!(verified.environment["pre_upload_sync"], true);
        let plan = noland_restore::prepare_restore(
            &storage,
            &master,
            &f.agent.config.paths,
            &f.app,
            second.bundle_id,
            RestoreMode::CompleteApplication,
        )
        .await
        .unwrap();
        let index = read_pack_index(&storage, &master, &f.app, second.bundle_id)
            .await
            .unwrap();
        noland_restore::download_and_verify(&storage, &master, &plan, &index)
            .await
            .unwrap();
        let fresh_home = f.root.join("restored-home");
        let roots = LogicalRootMap::from_session_paths(&LogicalSessionPaths {
            home: fresh_home.clone(),
            config: fresh_home.join("settings"),
            data: fresh_home.join("personal-data"),
            cache: fresh_home.join("cache"),
        })
        .unwrap();
        let mut restore = noland_restore::RestoreTransaction::new(&plan, &roots, None);
        restore
            .publish_to(noland_restore::RestoreTarget::Complete)
            .unwrap();
        restore.commit().unwrap();
        assert_eq!(
            std::fs::read(fresh_home.join("personal-data/fixture/save.dat")).unwrap(),
            b"counter-18"
        );
        assert_eq!(
            std::fs::read(fresh_home.join("personal-data/fixture/saves/a/b/c/d/e/f/g/h/new.dat"))
                .unwrap(),
            b"new nested save"
        );
        assert_eq!(
            std::fs::read(fresh_home.join("Games/fixture/bin/game-renamed")).unwrap(),
            b"application-v1"
        );
        assert!(!fresh_home
            .join("personal-data/fixture/deleted.dat")
            .exists());
        assert_eq!(
            std::fs::read_dir(&f.agent.config.paths.snapshots)
                .unwrap()
                .count(),
            0
        );
        let unchanged = f
            .backup(&master, BackupMode::CompleteApplication)
            .await
            .unwrap();
        assert_eq!(
            serde_json::to_value(&unchanged.files).unwrap(),
            serde_json::to_value(&second.files).unwrap()
        );
        assert!(unchanged.tombstones.is_empty());
        // Even an unchanged upload is based on a new scan, never a clean-event shortcut.
        assert_ne!(unchanged.bundle_id, second.bundle_id);
    }

    #[tokio::test]
    async fn docker_upload_personal_state_never_inherits_installation_files() {
        let f = Fixture::new();
        let master = MasterKey::generate();
        std::fs::write(f.data.join("save"), b"data").unwrap();
        let complete = f
            .backup(&master, BackupMode::CompleteApplication)
            .await
            .unwrap();
        assert_eq!(complete.files.len(), 2);
        let personal = f.backup(&master, BackupMode::PersonalState).await.unwrap();
        assert_eq!(personal.files.len(), 1);
        assert_eq!(personal.files[0].relative_path, "fixture/save");
        assert!(
            personal.tombstones.is_empty(),
            "Personal-state upload must not delete installation content"
        );
    }

    #[tokio::test]
    async fn docker_upload_uses_only_current_repository_history() {
        let f = Fixture::new();
        std::fs::write(f.data.join("save"), b"data").unwrap();
        let first = f
            .backup(&MasterKey::generate(), BackupMode::CompleteApplication)
            .await
            .unwrap();
        let other_key = MasterKey::generate();
        let other = LocalStorage::new(f.root.join("another-repository"));
        let second = crate::backup::run_backup(
            &f.agent,
            &f.app,
            BackupMode::CompleteApplication,
            BackupPerformanceMode::Fast,
            &other,
            &other_key,
            None,
        )
        .await
        .unwrap();
        assert!(second.parent_bundle_id.is_none());
        assert!(second.tombstones.is_empty());
        assert_ne!(first.bundle_id, second.bundle_id);
        assert_eq!(second.files.len(), first.files.len());
    }

    #[tokio::test]
    async fn docker_upload_fails_closed_on_missing_roots_and_symlink_escape() {
        let f = Fixture::new();
        let master = MasterKey::generate();
        let outside = f.root.join("outside-secret");
        std::fs::write(&outside, b"outside").unwrap();
        std::os::unix::fs::symlink(&outside, f.data.join("escape")).unwrap();
        assert!(f
            .backup(&master, BackupMode::PersonalState)
            .await
            .unwrap_err()
            .to_string()
            .contains("without following links"));
        assert!(!f.root.join("repository").exists());
        assert_eq!(
            std::fs::read_dir(&f.agent.config.paths.snapshots)
                .unwrap()
                .count(),
            0
        );
        std::fs::remove_file(f.data.join("escape")).unwrap();
        std::fs::remove_dir(&f.data).unwrap();
        assert!(f.backup(&master, BackupMode::PersonalState).await.is_err());
        assert!(!f.root.join("repository").exists());
    }

    #[tokio::test]
    async fn docker_upload_rejects_broad_roots_and_keeps_control_and_cache_excluded() {
        let f = Fixture::new();
        let session = f.agent.config.docker_session.as_ref().unwrap();
        for path in [
            &session.home,
            &session.data,
            &session.config,
            &session.cache,
            &session.home.join("run"),
            &session.config.join("sunshine"),
            &session.data.join("noland-runtime"),
        ] {
            assert!(
                validate_root(&f.agent, session, path).is_err(),
                "{}",
                path.display()
            );
        }
        std::fs::create_dir_all(f.data.join(".cache")).unwrap();
        std::fs::write(f.data.join(".cache/data"), b"cache").unwrap();
        std::fs::write(f.data.join("session.lock"), b"lock").unwrap();
        std::fs::write(f.data.join("save"), b"save").unwrap();
        let manifest = f
            .backup(&MasterKey::generate(), BackupMode::PersonalState)
            .await
            .unwrap();
        assert_eq!(manifest.files.len(), 1);
        assert_eq!(manifest.files[0].relative_path, "fixture/save");
        // The existing KVM exclusion is intentionally still intact.
        assert!(is_noland_internal(Path::new(
            "/opt/noland/runtime/session/data/game/save"
        )));
        assert!(crate::AgentConfig::isolated(f.root.join("kvm"))
            .docker_session
            .is_none());
    }

    #[test]
    fn docker_upload_observer_is_deliberately_on_demand() {
        let f = Fixture::new();
        f.agent.start_observer();
        let status = f.agent.observer.status(0);
        assert_eq!(
            status.state,
            crate::observer::ObserverCapabilityState::OnDemand
        );
        assert_eq!(status.backend, "pre-upload-scan");
        assert!(status.required_capabilities.is_empty());
    }
}
