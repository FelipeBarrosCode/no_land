//! Docker's explicit Upload path. Capture stays within the selected app and
//! reuses committed content only after local and repository verification.
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::{Component, Path, PathBuf};

use chrono::Utc;
use noland_cas::{CasLease, ChunkSource, ChunkStreamResult};
#[cfg(target_os = "linux")]
use noland_cas::{ChunkFileReader, LocalCas};
use noland_crypto::MasterKey;
use noland_pack::PackIndexEntry;
use noland_state_core::*;
use noland_storage::{
    load_catalog, read_committed_manifest, BackupRetention, SharedStorageProvider,
};
use uuid::Uuid;

use crate::hosted::{self, Title};
use crate::StateAgent;

mod legacy_runtime;
mod restore;
#[cfg(target_os = "linux")]
pub(crate) mod tracking;
pub(crate) use restore::{restore_roots, runtime_archive_path};

#[cfg(target_os = "linux")]
pub(crate) mod filesystem;
#[cfg(not(target_os = "linux"))]
pub(crate) mod filesystem {
    use super::*;
    use std::ffi::OsString;
    use std::fs::File;

    pub(crate) fn open_absolute(_: &Path) -> Result<File> {
        Err(StateError::Invalid(
            "Hosted application capture requires Linux".into(),
        ))
    }

    pub(crate) fn directory_names(_: &Path, _: usize) -> Result<Vec<OsString>> {
        Ok(Vec::new())
    }

    pub(super) fn directory_has_entries(_: &File) -> Result<bool> {
        Ok(false)
    }

    pub(super) fn capture(
        _: &StateAgent,
        _: &Scope,
        _: Uuid,
        _: CaptureOptions<'_>,
    ) -> Result<Snapshot> {
        Err(StateError::Invalid("Docker upload requires Linux".into()))
    }

    pub(super) fn hosted_anchors_unchanged(_: &Snapshot, _: &Title) -> Result<bool> {
        Ok(false)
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

#[derive(Clone, PartialEq, Eq)]
struct UploadRoot {
    path: PathBuf,
    install: bool,
}

struct Scope {
    roots: Vec<UploadRoot>,
    logical: LogicalRootMap,
    hosted: Option<Title>,
    legacy_runtime: Option<legacy_runtime::LegacyRuntime>,
    path_exclusions: BTreeSet<String>,
}

pub(crate) fn restored_runtime_uploads(agent: &StateAgent) -> Result<Vec<(AppIdentity, AppId)>> {
    let session = agent.config.docker_session.as_ref().expect("Docker mode");
    Ok(agent
        .db
        .list_apps()?
        .into_iter()
        .filter_map(|app| {
            let scope =
                legacy_runtime::scope(session, &app, BackupMode::CompleteApplication).ok()??;
            let runtime = scope.legacy_runtime.expect("legacy runtime scope");
            Some((
                app,
                AppId(format!("noland:runtime:{}", runtime.registration_id)),
            ))
        })
        .collect())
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
        let mut scope = Self::select(agent, app_id, mode)?;
        scope.path_exclusions = agent.db.effective_path_exclusions(app_id)?;
        Ok(scope)
    }

    fn select(agent: &StateAgent, app_id: &AppId, mode: BackupMode) -> Result<Self> {
        if hosted::is_hosted(app_id) {
            return Self::hosted(agent, app_id, mode);
        }
        if let (Some(session), Some(identity)) =
            (&agent.config.docker_session, agent.db.get_app(app_id)?)
        {
            if let Some(scope) = legacy_runtime::scope(session, &identity, mode)? {
                return Ok(scope);
            }
        }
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

    fn hosted(agent: &StateAgent, app_id: &AppId, mode: BackupMode) -> Result<Self> {
        let title = Title::load(agent, app_id)?;
        let runner = title.runner();
        title.validate_runner(&runner)?;
        let mut roots = vec![
            UploadRoot {
                path: runner,
                install: false,
            },
            UploadRoot {
                path: title.registration_path(),
                install: false,
            },
        ];
        if mode == BackupMode::CompleteApplication {
            let disc = title.disc();
            title.validate_disc(&disc)?;
            roots.push(UploadRoot {
                path: disc,
                install: true,
            });
        }
        for (path, directory) in [(title.save(), true), (title.settings(), false)] {
            if hosted::verify_path(&path, &agent.config.home, directory)? {
                roots.push(UploadRoot {
                    path,
                    install: false,
                });
            }
        }
        Ok(Self {
            roots,
            logical: title.logical(),
            hosted: Some(title),
            legacy_runtime: None,
            path_exclusions: BTreeSet::new(),
        })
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
            hosted: None,
            legacy_runtime: None,
            path_exclusions: BTreeSet::new(),
        })
    }

    fn previous_path(&self, root: &LogicalRoot, relative: &str) -> Option<PathBuf> {
        self.legacy_runtime
            .as_ref()
            .and_then(|runtime| runtime.private_path(root, relative))
            .or_else(|| self.logical.resolve(root).map(|base| base.join(relative)))
    }

    fn include(&self, agent: &StateAgent, path: &Path, check_ancestors: bool) -> bool {
        if agent
            .config
            .docker_session
            .as_ref()
            .is_some_and(|session| excluded(agent, session, path))
            || (self.hosted.is_some()
                && path.strip_prefix(&agent.config.home).is_ok_and(|relative| {
                    looks_like_cache(relative) || looks_like_lock_or_socket(relative)
                }))
        {
            return false;
        }
        // When descending an already selected directory, its policy and all
        // ancestors have been checked; only the child's exact rule can exclude it.
        !path
            .ancestors()
            .take(if check_ancestors { usize::MAX } else { 1 })
            .take_while(|p| p.starts_with(&agent.config.home))
            .any(|p| self.path_exclusions.contains(p.to_string_lossy().as_ref()))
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

#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
enum CapturedContent {
    Chunked {
        summary: ChunkStreamResult,
        header: Option<[u8; 20]>,
    },
    Reused(String),
}

struct CapturedFile {
    source: PathBuf,
    content: CapturedContent,
    logical: LogicalPath,
    metadata: std::fs::Metadata,
    install: bool,
}

struct Snapshot {
    root: PathBuf,
    files: Vec<CapturedFile>,
    chunks: BTreeMap<String, ChunkSource>,
    lease: Option<CasLease>,
    retained_bytes: u64,
    enumeration_ms: u64,
    capture_ms: u64,
}

impl Drop for Snapshot {
    fn drop(&mut self) {
        drop(self.lease.take());
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

fn cancelled(agent: &StateAgent, id: Uuid) -> Result<()> {
    if agent.operations.cancel_requested(id) {
        return Err(StateError::msg("Scoped upload cancelled"));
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
    let storage_mode = if op.app_id.as_ref().is_some_and(hosted::is_hosted) {
        "hosted"
    } else {
        "docker-on-demand"
    };
    op.detail_json["storage_mode"] = storage_mode.into();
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
    remote_hint: Option<CaptureParent>,
    workers: usize,
    hosted_generation: Option<(i64, Vec<AppMutationRecord>)>,
    #[cfg(target_os = "linux")]
    tracked: Option<tracking::Capture>,
}

type RemoteChunks = HashMap<String, PackIndexEntry>;

#[derive(Clone, Copy)]
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
struct CaptureOptions<'a> {
    workers: usize,
    remote_chunks: &'a RemoteChunks,
}

struct CaptureParent {
    selection: Option<(Uuid, Option<Uuid>)>,
    manifest: Option<BundleManifest>,
    chunks: RemoteChunks,
}

fn parent_selection(catalog: &CatalogDocument, app: &AppId) -> Option<(Uuid, Option<Uuid>)> {
    let entry = catalog.apps.iter().find(|entry| &entry.app_id == app)?;
    let latest = entry.latest_bundle_id;
    Some((
        latest,
        entry.latest_complete_bundle_id.filter(|id| *id != latest),
    ))
}

async fn read_capture_parent(
    agent: &StateAgent,
    provider: &dyn SharedStorageProvider,
    master: &MasterKey,
    app: &AppId,
    operation: Uuid,
    selection: Option<(Uuid, Option<Uuid>)>,
) -> Result<CaptureParent> {
    let mut chunks = RemoteChunks::new();
    let mut manifest = None;
    if let Some((latest, complete)) = selection {
        let (head, index, _) =
            crate::backup::read_restore_metadata(agent, provider, master, app, latest, operation)
                .await?;
        chunks.extend(
            index
                .into_iter()
                .map(|entry| (entry.chunk_hash.clone(), entry)),
        );
        if let Some(complete) = complete {
            // A newer personal-state backup does not contain the installation.
            let (_, index, _) = crate::backup::read_restore_metadata(
                agent, provider, master, app, complete, operation,
            )
            .await?;
            for entry in index {
                chunks.entry(entry.chunk_hash.clone()).or_insert(entry);
            }
        }
        manifest = Some(head);
    }
    Ok(CaptureParent {
        selection,
        manifest,
        chunks,
    })
}

fn check_path_policies(agent: &StateAgent, app_id: &AppId, scope: &Scope) -> Result<()> {
    if agent.db.effective_path_exclusions(app_id)? != scope.path_exclusions {
        return Err(StateError::Conflict(
            "App path policies changed during backup; retry the upload".into(),
        ));
    }
    Ok(())
}

fn capture_metrics(
    snapshot: &Snapshot,
    metrics: &mut OperationMetrics,
    op: &mut OperationRecord,
    workers: usize,
) {
    metrics.num_files_scanned = snapshot.files.len() as u64;
    metrics.num_candidate_paths = metrics.num_files_scanned;
    metrics.bytes_scanned = snapshot
        .files
        .iter()
        .filter(|file| !matches!(file.content, CapturedContent::Reused(_)))
        .map(|file| file.metadata.len())
        .sum();
    metrics.reconciliation_duration_ms = snapshot.enumeration_ms;
    op.detail_json["local_capture"] = serde_json::json!({
        "workers": workers,
        "enumeration_ms": snapshot.enumeration_ms,
        "capture_ms": snapshot.capture_ms,
        "files_checked": metrics.num_files_scanned,
        "bytes_read": metrics.bytes_scanned,
        "bytes_retained": snapshot.retained_bytes,
    });
}

fn validate_runtime_capture(
    agent: &StateAgent,
    app_id: &AppId,
    mode: BackupMode,
    scope: &Scope,
    snapshot: &Snapshot,
) -> Result<()> {
    if let Some(runtime) = &scope.legacy_runtime {
        let current = Scope::load(agent, app_id, mode)?;
        if current.roots != scope.roots || current.legacy_runtime.as_ref() != Some(runtime) {
            return Err(StateError::Conflict(
                "Restored runtime upload scope changed during capture; retry the upload".into(),
            ));
        }
        runtime.validate_capture(snapshot)?;
    }
    Ok(())
}

/// Finish the local, no-follow snapshot before acquiring any remote repository
/// claim. Invalid/missing app paths must not create cloud metadata.
pub(crate) async fn prepare_upload(
    agent: &StateAgent,
    app_id: &AppId,
    mode: BackupMode,
    performance: BackupPerformanceMode,
    provider: &dyn SharedStorageProvider,
    master: &MasterKey,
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
    let result = async {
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
        let scope = Scope::load(agent, app_id, mode)?;
        let hosted_generation = if let Some(title) = &scope.hosted {
            let selection = serde_json::json!({
                "build": title.build(),
                "mode": mode.as_str(),
                "roots": scope.roots.iter().map(|root| &root.path).collect::<Vec<_>>(),
            });
            if op
                .detail_json
                .get("hosted_selection")
                .is_some_and(|old| old != &selection)
            {
                return Err(StateError::Conflict(
                    "Hosted backup scope changed since this operation started; start a new backup"
                        .into(),
                ));
            }
            op.detail_json["hosted_selection"] = selection;
            agent.db.upsert_operation(&op)?;
            agent.db.upsert_app(&title.identity())?;
            Some((
                agent.db.capture_generation(app_id)?,
                agent.db.pending_app_mutations(app_id, 10_000)?,
            ))
        } else {
            agent
                .db
                .get_app(app_id)?
                .ok_or_else(|| StateError::NotFound(app_id.to_string()))?;
            None
        };
        let remote_hint = if scope.hosted.is_none() {
            let catalog = load_catalog(provider, master).await?;
            let selection = parent_selection(&catalog, app_id);
            Some(read_capture_parent(agent, provider, master, app_id, id, selection).await?)
        } else {
            None
        };
        let workers = crate::backup::docker_capture_workers(agent, performance)?;
        #[cfg(target_os = "linux")]
        let mut tracked = tracking::prepare(agent, app_id, &scope)?;
        #[cfg(target_os = "linux")]
        let workers = if scope.legacy_runtime.is_some() && tracked.is_none() {
            workers.min(2)
        } else {
            workers
        };
        let no_chunks = RemoteChunks::new();
        let options = CaptureOptions {
            workers,
            remote_chunks: remote_hint.as_ref().map_or(&no_chunks, |hint| &hint.chunks),
        };
        #[cfg(target_os = "linux")]
        if let (Some(tracked), Some(hint)) = (tracked.as_mut(), &remote_hint) {
            if tracked.reused()
                && tracked.baseline_bundle() != hint.selection.map(|(latest, _)| latest)
            {
                tracked.disable_reuse();
            }
        }
        #[allow(unused_mut)]
        let mut snapshot = filesystem::capture(
            agent,
            &scope,
            id,
            #[cfg(target_os = "linux")]
            tracked.as_ref(),
            options,
        )?;
        #[cfg(target_os = "linux")]
        if let Some(tracked) = tracked.as_mut() {
            if !tracking::verify_capture(agent, tracked, &snapshot)? {
                op.detail_json["tracking_fallback"] =
                    "Filesystem inventory differed from tracked changes".into();
                tracked.disable_reuse();
                drop(snapshot);
                snapshot = filesystem::capture(agent, &scope, id, None, options)?;
            }
        }
        validate_runtime_capture(agent, app_id, mode, &scope, &snapshot)?;
        if let Some(title) = &scope.hosted {
            // Validate the same sealed capture that the pack workers read.
            // Only the small registration needs its entire contents.
            let required = |path: PathBuf| -> Result<(u64, Vec<u8>)> {
                let summary = snapshot
                    .files
                    .iter()
                    .find(|file| file.source == path)
                    .and_then(|file| match &file.content {
                        CapturedContent::Chunked { summary, .. } => Some(summary),
                        _ => None,
                    })
                    .ok_or_else(|| {
                        StateError::Invalid("Required hosted file was excluded from capture".into())
                    })?;
                let chunk = summary
                    .chunks
                    .first()
                    .ok_or_else(|| StateError::Invalid("Empty hosted anchor".into()))?;
                let source = snapshot
                    .chunks
                    .get(&chunk.hash)
                    .ok_or_else(|| StateError::Integrity("Missing hosted anchor".into()))?;
                let mut bytes = Vec::new();
                noland_cas::ChunkSourceReader::default().read_verified(
                    source,
                    &chunk.hash,
                    &mut bytes,
                )?;
                Ok((summary.size, bytes))
            };
            let (size, header) = required(title.runner())?;
            title.validate_runner_header(size, &header)?;
            drop(header);
            let (size, registration) = required(title.registration_path())?;
            if size != registration.len() as u64 {
                return Err(StateError::Invalid("Oversized hosted registration".into()));
            }
            title.validate_captured_registration(&registration)?;
            if mode == BackupMode::CompleteApplication {
                title.validate_disc_header(&required(title.disc())?.1)?;
            }
        }
        check_path_policies(agent, app_id, &scope)?;
        capture_metrics(&snapshot, &mut metrics, &mut op, workers);
        metrics.snapshot_duration_ms = started.elapsed().as_millis() as u64;
        agent.db.upsert_operation(&op)?;
        Ok(PreparedUpload {
            snapshot,
            scope,
            operation: op.clone(),
            metrics,
            remote_hint,
            workers,
            hosted_generation,
            #[cfg(target_os = "linux")]
            tracked,
        })
    }
    .await;
    if let Err(error) = &result {
        fail_upload(agent, &mut op, error)?;
    }
    result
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

/// Match only committed pack locations in the selected repository. Missing or
/// truncated objects invalidate the incremental upload before it sends packs.
async fn verify_reused_packs(
    session: &noland_storage::PackUploadSession<'_>,
    index: &[PackIndexEntry],
) -> Result<()> {
    if index.is_empty() {
        return Ok(());
    }
    let mut required = BTreeMap::<&str, u64>::new();
    for entry in index {
        let end = entry.record_end()?;
        required
            .entry(&entry.pack_id)
            .and_modify(|size| *size = (*size).max(end))
            .or_insert(end);
    }
    session.verify_extents(&required).await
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
        remote_hint,
        workers,
        hosted_generation,
        #[cfg(target_os = "linux")]
        tracked,
    } = prepared;
    let started = std::time::Instant::now();
    cancelled(agent, op.operation_id)?;
    let identity = agent
        .db
        .get_app(app_id)?
        .ok_or_else(|| StateError::NotFound(app_id.to_string()))?;
    let catalog = load_catalog(provider, master).await?;
    let selection = parent_selection(&catalog, app_id);
    let (parent, mut remote_chunks) = if scope.hosted.is_some() {
        let parent = if let Some((bundle, _)) = selection {
            if agent
                .db
                .latest_commit(app_id)?
                .is_none_or(|(_, local, _)| local != bundle)
            {
                return Err(StateError::Conflict(
                    "This hosted app has a newer cloud backup; restore it before replacing it"
                        .into(),
                ));
            }
            Some(read_committed_manifest(provider, master, app_id, bundle).await?)
        } else {
            None
        };
        (parent, RemoteChunks::new())
    } else {
        let hint = remote_hint
            .take()
            .expect("Docker capture has a repository hint");
        let current = if hint.selection == selection {
            if let Some((latest, complete)) = selection {
                for bundle in std::iter::once(latest).chain(complete) {
                    if noland_storage::bundle_is_deleted(provider, master, bundle).await? {
                        return Err(StateError::Conflict(
                            "Backup parent was deleted during capture".into(),
                        ));
                    }
                }
            }
            hint
        } else {
            read_capture_parent(agent, provider, master, app_id, op.operation_id, selection).await?
        };
        (current.manifest, current.chunks)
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
    if let Some(title) = &scope.hosted {
        manifest.environment = serde_json::json!({
            "storage_mode": "hosted",
            "hosted_platform": "linux",
            "hosted_architecture": std::env::consts::ARCH,
            "regenerable_caches": "include",
        });
        manifest.relationships.push(ManifestRelationship {
            relation: ManifestRelationship::REQUIRES_HOSTED_PARENT.into(),
            from: app_id.to_string(),
            to: title.build_token(),
        });
    }
    manifest.parent_bundle_id = parent.as_ref().map(|p| p.bundle_id);
    #[cfg(target_os = "linux")]
    {
        let incompatible_baseline = tracked.as_ref().is_some_and(|capture| {
            capture.reused() && capture.baseline_bundle() != manifest.parent_bundle_id
        });
        let missing_chunks = snapshot.files.iter().any(|file| match &file.content {
            CapturedContent::Chunked { summary, .. } => summary.chunks.iter().any(|chunk| {
                !snapshot.chunks.contains_key(&chunk.hash)
                    && !remote_chunks.contains_key(&chunk.hash)
            }),
            _ => false,
        });
        if incompatible_baseline || missing_chunks {
            // Only a concurrent cloud-head change can invalidate the preflight
            // hint here. Capture a complete new snapshot before using any of it.
            let options = CaptureOptions {
                workers: *workers,
                remote_chunks: &remote_chunks,
            };
            phase(
                agent,
                op,
                BackupState::Reconciling,
                "syncing",
                "Repository changed; capturing app files again",
                0,
                metrics,
            )?;
            let recapture_started = std::time::Instant::now();
            drop(snapshot.lease.take());
            *snapshot = filesystem::capture(agent, scope, op.operation_id, None, options)?;
            validate_runtime_capture(agent, app_id, mode, scope, snapshot)?;
            capture_metrics(snapshot, metrics, op, *workers);
            metrics.snapshot_duration_ms += recapture_started.elapsed().as_millis() as u64;
            if let Some(tracked) = tracked.as_mut() {
                tracked.disable_reuse();
            }
        }
        if let Some(tracked) = tracked {
            tracked.release_launch_lock();
        }
    }
    let previous_files = parent.as_ref().map(|parent| {
        parent
            .files
            .iter()
            .map(|file| {
                (
                    (file.logical_root.as_str(), file.relative_path.as_str()),
                    file,
                )
            })
            .collect::<BTreeMap<_, _>>()
    });
    let mut chunks = std::mem::take(&mut snapshot.chunks);
    let mut reused_chunks = BTreeSet::new();
    phase(
        agent,
        op,
        BackupState::Hashing,
        "hashing",
        "Preparing verified app file and chunk inventory",
        0,
        &metrics,
    )?;
    let hashing_started = std::time::Instant::now();
    let parent_path = scope.hosted.as_ref().map(Title::runner);
    for file in &snapshot.files {
        cancelled(agent, op.operation_id)?;
        let root_token = file.logical.logical_root.as_token();
        if let CapturedContent::Reused(hash) = &file.content {
            let inherited = previous_files
                .as_ref()
                .and_then(|files| {
                    files.get(&(root_token.as_str(), file.logical.relative_path.as_str()))
                })
                .filter(|old| {
                    old.file_type == "file"
                        && old.size == file.metadata.len()
                        && &old.file_hash == hash
                })
                .ok_or_else(|| {
                    StateError::Integrity("Tracked file is absent from the committed backup".into())
                })?;
            for chunk in &inherited.chunks {
                if remote_chunks
                    .get(&chunk.hash)
                    .is_none_or(|entry| u64::from(entry.plaintext_len) != chunk.size)
                {
                    return Err(StateError::Integrity(
                        "Tracked file is missing an authenticated chunk location".into(),
                    ));
                }
                reused_chunks.insert(chunk.hash.clone());
            }
            manifest.files.push((*inherited).clone());
            metrics.num_files_skipped_fast_identity += 1;
            continue;
        }
        let summary = match &file.content {
            CapturedContent::Chunked { summary, .. } => {
                for chunk in &summary.chunks {
                    if let Some(remote) = remote_chunks.get(&chunk.hash) {
                        if u64::from(remote.plaintext_len) != chunk.size {
                            return Err(StateError::Integrity(
                                "Reused chunk length differs from its backup index".into(),
                            ));
                        }
                        reused_chunks.insert(chunk.hash.clone());
                        chunks.remove(&chunk.hash);
                    } else if !chunks.contains_key(&chunk.hash) {
                        return Err(StateError::Integrity(
                            "Captured app chunk is missing".into(),
                        ));
                    }
                }
                summary
            }
            CapturedContent::Reused(_) => unreachable!("inherited file handled above"),
        };
        metrics.bytes_hashed += summary.size;
        metrics.num_files_rehashed += 1;
        let parent_payload = scope
            .hosted
            .as_ref()
            .filter(|_| parent_path.as_ref() == Some(&file.source));
        if parent_payload
            .is_some_and(|title| summary.file_hash.strip_prefix("blake3:") != Some(title.build()))
        {
            return Err(StateError::Integrity(
                "Dolphin AppImage does not match its registered BLAKE3 build hash".into(),
            ));
        }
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
        let hosted = scope.hosted.is_some();
        manifest.files.push(ManifestFile {
            logical_root: root_token,
            relative_path: file.logical.relative_path.clone(),
            source_path_hint: None,
            file_type: "file".into(),
            size: summary.size,
            file_hash: summary.file_hash.clone(),
            chunks: summary.chunks.clone(),
            mode: if hosted {
                Some(if parent_payload.is_some() {
                    0o700
                } else {
                    0o600
                })
            } else {
                file_mode
            },
            mtime_ns: metadata_mtime_ns(&file.metadata),
            uid: if hosted { None } else { uid },
            gid: if hosted { None } else { gid },
            symlink_target: None,
            persistence_class: if parent_payload.is_some() {
                PersistenceClass::SharedState
            } else if file.install {
                PersistenceClass::ReconstructableApp
            } else {
                PersistenceClass::PersistentState
            },
            semantic_role: if parent_payload.is_some() {
                SemanticRole::SharedRuntime
            } else if file.install {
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
    metrics.num_chunks_reused = reused_chunks.len() as u64;
    metrics.num_remote_index_hits = metrics.num_chunks_reused;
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
                .and_then(|root| scope.previous_path(&root, &file.relative_path));
            let still_selected = if let Some(path) = previous_path.as_ref() {
                scope.roots.iter().any(|root| path.starts_with(&root.path))
                    && scope.include(agent, path, true)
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
    if scope.legacy_runtime.is_some() {
        let session = agent.config.docker_session.as_ref().expect("Docker mode");
        if restore::legacy_runtime_import_root(session, &manifest)? != scope.logical.xdg_data_home {
            return Err(StateError::Invalid(
                "Captured runtime workspace is missing its restore metadata".into(),
            ));
        }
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
    let pack_dir = snapshot.root.join("packs");
    let mut index = reused_chunks
        .into_iter()
        .map(|hash| {
            remote_chunks
                .remove(&hash)
                .expect("matched committed chunk")
        })
        .collect::<Vec<_>>();
    drop(remote_chunks);
    let session =
        noland_storage::PackUploadSession::new(provider, Some(&agent.db), Some(op.operation_id));
    let inventory_started = std::time::Instant::now();
    verify_reused_packs(&session, &index).await?;
    op.detail_json["reuse_check_us"] =
        serde_json::json!(inventory_started.elapsed().as_micros() as u64);
    let mut sources = Vec::new();
    if scope.hosted.is_some() {
        let runner = manifest
            .files
            .iter()
            .find(|file| manifest.is_hosted_parent_file(file))
            .ok_or_else(|| {
                StateError::Integrity("Hosted bundle is missing its parent payload".into())
            })?;
        let runner_chunks = runner
            .chunks
            .iter()
            .filter_map(|chunk| {
                let path = chunks.remove(&chunk.hash)?;
                Some((chunk.hash.clone(), path))
            })
            .collect::<Vec<_>>();
        if let Some(existing) =
            hosted::reuse_parent_packs(provider, master, &catalog, runner).await?
        {
            index = existing;
        } else {
            sources.push(runner_chunks);
        }
    }
    // The BTreeMap is a dedup lookup, not a physical pack order. Keep hosted
    // parents separate and take each new hash only at its first file offset.
    let mut files = manifest.files.iter().collect::<Vec<_>>();
    files.sort_unstable_by(|a, b| crate::backup::file_order(a, b));
    let mut ordered = Vec::with_capacity(chunks.len());
    for file in files {
        for chunk in &file.chunks {
            if let Some(source) = chunks.remove(&chunk.hash) {
                ordered.push((chunk.hash.clone(), source));
            }
        }
    }
    ordered.extend(chunks);
    sources.push(ordered);
    check_path_policies(agent, app_id, scope)?;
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
        "Uploading new encrypted packs and backup metadata",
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
    let (packs, last_seal_ms) = crate::backup::upload_scoped_packs(
        agent,
        provider,
        &session,
        master,
        op.operation_id,
        &pack_dir,
        *workers,
        sources,
    )
    .await?;
    cancelled(agent, op.operation_id)?;
    let bytes = packs.iter().map(|p| p.bytes).sum::<u64>();
    metrics.bytes_packed = bytes;
    metrics.packing_duration_ms = metrics.packing_duration_ms.saturating_add(last_seal_ms);
    index.extend(packs.into_iter().flat_map(|p| p.entries));
    if let Some(title) = &scope.hosted {
        let live = Scope::load(agent, app_id, mode)?;
        if live.hosted.as_ref() != Some(title)
            || live.roots != scope.roots
            || !filesystem::hosted_anchors_unchanged(snapshot, title)?
        {
            return Err(StateError::Conflict(
                "Hosted files changed during capture; retry the backup".into(),
            ));
        }
    }
    check_path_policies(agent, app_id, scope)?;
    let metadata_started = std::time::Instant::now();
    noland_storage::commit_bundle_with_pack_index_for_operation(
        provider,
        master,
        &manifest,
        &[],
        Some(&index),
        Some(&agent.db),
        Some(op.operation_id),
    )
    .await?;
    metrics.bytes_uploaded = bytes;
    op.detail_json["bundle_metadata_us"] =
        serde_json::json!(metadata_started.elapsed().as_micros() as u64);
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
    let publication =
        noland_storage::update_catalog_with_bundle(provider, master, &manifest, bytes).await;
    crate::cloud_catalog::invalidate(agent, provider.storage_identity(), master);
    publication?;
    if mode == BackupMode::CompleteApplication {
        phase(
            agent,
            op,
            BackupState::Committing,
            "replacing_previous_backups",
            "Replacing previous cloud backups for this app",
            manifest.files.len() as u64,
            &metrics,
        )?;
        // Each complete Docker bundle has its own file list and pack index.
        // An old branch may be reclaimed too; packs used by survivors are kept.
        let retention = if scope.hosted.is_some() {
            BackupRetention::ReplaceAncestors
        } else {
            BackupRetention::ReplaceAll
        };
        let report = crate::backup::finalization::Step::begin(
            agent,
            provider,
            op.operation_id,
            crate::backup::finalization::Stage::History,
        );
        let cleanup = noland_storage::converge_application_observed(
            provider,
            master,
            &manifest,
            op.operation_id,
            &crate::repository::owner(agent, master)?,
            retention,
            Some(&report),
        )
        .await;
        crate::cloud_catalog::invalidate(agent, provider.storage_identity(), master);
        cleanup?;
        report.finish();
    }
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
    let mut file_states = Vec::new();
    let mut associations = Vec::new();
    let now = Utc::now();
    let evidence_kind = if scope.hosted.is_some() {
        EvidenceKind::KnownAppRoot
    } else {
        EvidenceKind::ExplicitUserBinding
    };
    for file in &manifest.files {
        if manifest.is_hosted_parent_file(file) {
            continue;
        }
        let captured = captured_by_key
            .get(&(file.logical_root.clone(), file.relative_path.clone()))
            .expect("manifest came from snapshot");
        // Fast-identity reuse required a trusted index entry. Don't rewrite its
        // association or pretend that its contents were hashed again.
        if matches!(captured.content, CapturedContent::Reused(_)) {
            continue;
        }
        let canonical_path = captured.source.to_string_lossy().into_owned();
        associations.push(noland_state_db::RestoredPathAssociationInput {
            canonical_path: canonical_path.clone(),
            persistence_class: file.persistence_class,
            semantic_role: file.semantic_role,
        });
        #[cfg(target_os = "linux")]
        let identity = tracked
            .as_ref()
            .and_then(|capture| capture.identity(&captured.metadata));
        #[cfg(not(target_os = "linux"))]
        let identity: Option<(u64, u64)> = None;
        file_states.push(FileStateRecord {
            app_id: app_id.clone(),
            logical_root: file.logical_root.clone(),
            relative_path: file.relative_path.clone(),
            canonical_path: Some(canonical_path),
            file_type: FileType::File,
            size: file.size,
            mtime_ns: file.mtime_ns.unwrap_or(0),
            inode: identity.map(|value| value.0),
            mount_id: identity.map(|value| value.1),
            mode: file.mode,
            content_hash: Some(file.file_hash.clone()),
            trust: if identity.is_some() {
                FileStateTrust::Trusted
            } else {
                FileStateTrust::VerifyRequired
            },
            last_seen_at: now,
            last_hashed_at: Some(now),
        });
    }
    for batch in associations.chunks(4096) {
        agent
            .db
            .upsert_explicit_path_associations(app_id, batch, evidence_kind)?;
    }
    agent.db.upsert_file_states(&file_states)?;
    for batch in manifest.tombstones.chunks(2048) {
        agent.db.remove_file_states(
            app_id,
            batch
                .iter()
                .map(|t| (t.logical_root.as_str(), t.relative_path.as_str())),
        )?;
    }
    let generation = hosted_generation
        .as_ref()
        .map(|(generation, mutations)| (*generation, mutations.as_slice()));
    #[cfg(target_os = "linux")]
    let generation = generation.or_else(|| tracked.as_ref().map(tracking::Capture::mutations));
    if let Some((generation, mutations)) = generation {
        agent
            .db
            .finish_backup_mutations(app_id, mutations, generation)?;
    } else {
        agent.db.clear_dirty(app_id)?;
    }
    #[cfg(target_os = "linux")]
    if let Some(tracked) = tracked {
        tracking::remember(agent, tracked, snapshot, manifest.bundle_id);
    }
    metrics.total_duration_ms =
        (started.elapsed().as_millis() as u64).saturating_add(metrics.snapshot_duration_ms);
    op.detail_json["bundle_id"] = manifest.bundle_id.to_string().into();
    op.detail_json["commit_id"] = manifest.commit_id.to_string().into();
    op.detail_json["capture_retained_bytes"] = snapshot.retained_bytes.into();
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
    use noland_storage::{read_pack_index, LocalStorage, RemoteKey};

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
    async fn reuploads_an_adopted_runtime_workspace_under_the_original_identity() {
        use std::fs;
        use std::io::Write;
        use std::os::fd::AsRawFd;
        use std::os::unix::fs::PermissionsExt;

        let f = Fixture::new();
        let master = MasterKey::generate();
        let session = f.agent.config.docker_session.as_ref().unwrap();
        let source_id = Uuid::new_v4();
        let workspace_id = Uuid::new_v4();
        let registration_id = Uuid::new_v4();
        let alias = AppId(format!("noland:runtime:{registration_id}"));
        let lock = session
            .home
            .join(".local/state/noland-runtime")
            .join(format!("app-{registration_id}.lock"));
        fs::create_dir_all(lock.parent().unwrap()).unwrap();
        fs::File::create(&lock).unwrap();
        let prefix = format!("noland-runtime/app-data/{workspace_id}");
        let source_key = format!("noland-runtime/app-data/{source_id}/Games/fixture/game");
        let original = Path::new("/home/previous/.local/share").join(&source_key);
        let mut app = f.agent.db.get_app(&f.app).unwrap().unwrap();
        app.canonical_executable = Some(original.clone());
        f.agent.db.upsert_app(&app).unwrap();
        let archive = restore::runtime_archive_path(session, &f.app, &app.display_name);
        let workspace_key = format!("noland-runtime/workspaces/{workspace_id}");
        let view = archive.join(&workspace_key).join("view");
        let entry = view.join("bin/game");
        let store = session.data.join("noland-runtime");
        let live = store.join("app-data").join(registration_id.to_string());
        let binding = store
            .join("bindings")
            .join(format!("{registration_id}.json"));
        let json_file = |path: PathBuf, value: serde_json::Value| {
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, serde_json::to_vec(&value).unwrap()).unwrap();
        };
        for path in [entry.clone(), archive.join(&source_key)] {
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(&path, b"\x7fELF\x02\x01\0\0\0\0\0\0\0\0\0\0\0\0\x3e\0").unwrap();
            fs::set_permissions(path, fs::Permissions::from_mode(0o700)).unwrap();
        }
        fs::write(view.join("old-content.bin"), b"before").unwrap();
        fs::write(view.join("stable-content.bin"), b"unchanged game asset").unwrap();
        let registration = |id: Uuid, file: &Path| {
            serde_json::json!({
                "id": id, "file": file, "profile": "ubuntu24-x86_64",
                "appimage": false, "writableApp": true,
            })
        };
        json_file(
            archive.join(format!("noland-runtime/apps/{workspace_id}.json")),
            registration(workspace_id, &original),
        );
        json_file(
            archive.join(&workspace_key).join("manifest.json"),
            serde_json::json!({
                "schema": 1, "appId": workspace_id, "originalFile": original,
                "appimage": false, "executable": "bin/game",
            }),
        );
        json_file(
            store.join(format!("apps/{registration_id}.json")),
            registration(registration_id, &entry),
        );
        let mut metadata = serde_json::json!({
            "version": 1, "appId": alias, "localRegistrationId": registration_id,
            "installRoot": view, "dataRoot": store.join("app-data"),
            "portable": {
                "version": 1, "appId": alias, "entryRelative": "bin/game",
                "artifactKind": "native_tree",
                "runtime": {"os":"linux", "architecture":"x86_64", "profile":"ubuntu24-x86_64"},
            },
        });
        json_file(binding.clone(), metadata.clone());
        assert!(preparation(&f.agent, &f.app, BackupMode::CompleteApplication).is_err());
        metadata["dataRoot"] = serde_json::to_value(&live).unwrap();
        json_file(binding, metadata);

        fs::create_dir_all(archive.join(&prefix)).unwrap();
        fs::write(archive.join(&prefix).join("old-save"), b"archived").unwrap();
        fs::create_dir_all(&live).unwrap();
        fs::write(f.install.join("unrelated"), b"not part of the workspace").unwrap();
        let rows = restored_runtime_uploads(&f.agent).unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!((&rows[0].0.app_id, &rows[0].1), (&f.app, &alias));
        let first = f
            .backup(&master, BackupMode::CompleteApplication)
            .await
            .unwrap();
        assert!(first
            .files
            .iter()
            .any(|file| file.relative_path == format!("{prefix}/old-save")));
        let storage = LocalStorage::new(f.root.join("repository"));
        let original_index = read_pack_index(&storage, &master, &f.app, first.bundle_id)
            .await
            .unwrap();

        fs::write(live.join("new-save"), b"updated locally").unwrap();
        let second = f
            .backup(&master, BackupMode::CompleteApplication)
            .await
            .unwrap();
        assert_eq!(second.app.app_id, f.app);
        assert_eq!(second.parent_bundle_id, Some(first.bundle_id));
        assert_eq!(second.files.len(), 7);
        assert_eq!(
            second.tombstones[0].relative_path,
            format!("{prefix}/old-save")
        );
        let destination = Fixture::new();
        let roots = restore_roots(&destination.agent, &second).unwrap();
        let plan = noland_restore::prepare_restore(
            &storage,
            &master,
            &destination.agent.config.paths,
            &f.app,
            second.bundle_id,
            RestoreMode::CompleteApplication,
        )
        .await
        .unwrap();
        let index = read_pack_index(&storage, &master, &f.app, second.bundle_id)
            .await
            .unwrap();
        let original_packs = original_index
            .iter()
            .map(|entry| &entry.pack_id)
            .collect::<BTreeSet<_>>();
        assert_eq!(
            index
                .iter()
                .filter(|entry| !original_packs.contains(&entry.pack_id))
                .count(),
            1,
            "only the new save should be packed"
        );
        noland_restore::download_and_verify(&storage, &master, &plan, &index)
            .await
            .unwrap();
        let mut transaction = noland_restore::RestoreTransaction::new(&plan, &roots, None);
        transaction
            .publish_to(noland_restore::RestoreTarget::Complete)
            .unwrap();
        transaction.commit().unwrap();
        let restored = roots.xdg_data_home.unwrap();
        assert_eq!(
            fs::read(restored.join(&prefix).join("new-save")).unwrap(),
            b"updated locally"
        );
        assert!(restored.join(workspace_key).join("view/bin/game").is_file());

        // Simulate the supervisor journal with a real shared mapping, which
        // changes bytes without producing the usual inotify write event.
        let runtime_lock = fs::File::options().write(true).open(&lock).unwrap();
        let edited = view.join("old-content.bin");
        let mut journal = fs::File::options()
            .create(true)
            .append(true)
            .open(lock.with_extension("writes"))
            .unwrap();
        write!(journal, "S\0W{}\0", edited.display()).unwrap();
        let file = fs::File::options()
            .read(true)
            .write(true)
            .open(&edited)
            .unwrap();
        let page = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                6,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_SHARED,
                file.as_raw_fd(),
                0,
            )
        };
        assert_ne!(page, libc::MAP_FAILED);
        unsafe {
            std::ptr::copy_nonoverlapping(b"AFTER!".as_ptr(), page.cast(), 6);
            assert_eq!(libc::msync(page, 6, libc::MS_SYNC), 0);
            assert_eq!(libc::munmap(page, 6), 0);
        }
        drop(file);
        journal.write_all(b"E\0").unwrap();
        journal.sync_all().unwrap();
        drop(journal);
        drop(runtime_lock);
        let tracked_operation = Uuid::new_v4();
        let third = crate::backup::run_backup(
            &f.agent,
            &f.app,
            BackupMode::CompleteApplication,
            BackupPerformanceMode::Fast,
            &storage,
            &master,
            Some(tracked_operation),
        )
        .await
        .unwrap();
        assert_eq!(third.parent_bundle_id, Some(second.bundle_id));
        let uploaded = third
            .files
            .iter()
            .find(|file| file.relative_path.ends_with("old-content.bin"))
            .unwrap();
        assert_eq!(uploaded.file_hash, noland_cas::blake3_hex(b"AFTER!"));
        let metrics = f
            .agent
            .db
            .get_operation_metrics(tracked_operation)
            .unwrap()
            .unwrap();
        assert_eq!(metrics.num_files_skipped_fast_identity, 1);

        // A launch through an older companion still opens the same lock, but
        // cannot provide a corresponding complete journal. Use a full scan.
        drop(fs::File::options().write(true).open(&lock).unwrap());
        let untracked_operation = Uuid::new_v4();
        crate::backup::run_backup(
            &f.agent,
            &f.app,
            BackupMode::CompleteApplication,
            BackupPerformanceMode::Fast,
            &storage,
            &master,
            Some(untracked_operation),
        )
        .await
        .unwrap();
        let metrics = f
            .agent
            .db
            .get_operation_metrics(untracked_operation)
            .unwrap()
            .unwrap();
        assert_eq!(metrics.num_files_skipped_fast_identity, 0);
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
    async fn docker_pack_offsets_follow_logical_files_after_deduplication() {
        let f = Fixture::new();
        let master = MasterKey::generate();
        for i in 0..12 {
            std::fs::write(f.data.join(format!("save-{i:02}")), [i % 8; 512]).unwrap();
        }
        let manifest = f
            .backup(&master, BackupMode::CompleteApplication)
            .await
            .unwrap();
        let storage = LocalStorage::new(f.root.join("repository"));
        let mut index = read_pack_index(&storage, &master, &f.app, manifest.bundle_id)
            .await
            .unwrap();
        let mut files = manifest.files.iter().collect::<Vec<_>>();
        files.sort_by(|a, b| crate::backup::file_order(a, b));
        let mut seen = BTreeSet::new();
        let expected = files
            .iter()
            .flat_map(|file| &file.chunks)
            .filter(|chunk| seen.insert(&chunk.hash))
            .map(|chunk| &chunk.hash)
            .collect::<Vec<_>>();
        assert_eq!(expected.len(), 9); // eight saves plus the fixture executable
        assert!(index.iter().all(|entry| entry.pack_id == index[0].pack_id));
        index.sort_by_key(|entry| entry.offset);
        assert_eq!(
            index
                .iter()
                .map(|entry| &entry.chunk_hash)
                .collect::<Vec<_>>(),
            expected
        );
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
        let storage = LocalStorage::new(f.root.join("repository"));
        let original_index = read_pack_index(&storage, &master, &f.app, first.bundle_id)
            .await
            .unwrap();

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

        assert!(
            noland_storage::bundle_is_deleted(&storage, &master, first.bundle_id)
                .await
                .unwrap()
        );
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
        let renamed = second
            .files
            .iter()
            .find(|file| file.relative_path.ends_with("bin/game-renamed"))
            .unwrap();
        let renamed_chunk = &renamed.chunks[0].hash;
        let previous_pack = original_index
            .iter()
            .find(|entry| &entry.chunk_hash == renamed_chunk)
            .unwrap();
        assert!(index.iter().any(|entry| {
            &entry.chunk_hash == renamed_chunk && entry.pack_id == previous_pack.pack_id
        }));
        assert_eq!(
            index
                .iter()
                .filter(|entry| entry.pack_id != previous_pack.pack_id)
                .count(),
            2,
            "only the changed save and the new file should be packed"
        );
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
        let catalog = load_catalog(&storage, &master).await.unwrap();
        let [latest] = catalog.apps[0].bundles.as_slice() else {
            panic!("a complete Docker upload must leave exactly one cloud bundle");
        };
        assert_eq!(latest.bundle_id, unchanged.bundle_id);
        assert_eq!(latest.stored_incremental_size, 0);
        assert!(latest.logical_size > 0);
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
        let next_complete = f
            .backup(&master, BackupMode::CompleteApplication)
            .await
            .unwrap();
        assert_eq!(next_complete.parent_bundle_id, Some(personal.bundle_id));
        let storage = LocalStorage::new(f.root.join("repository"));
        let catalog = load_catalog(&storage, &master).await.unwrap();
        assert_eq!(catalog.apps[0].bundles.len(), 1);
        let bundle = catalog.apps[0]
            .bundles
            .iter()
            .find(|bundle| bundle.bundle_id == next_complete.bundle_id)
            .unwrap();
        assert_eq!(
            bundle.stored_incremental_size, 0,
            "reuse the complete installation behind a personal-state head"
        );
    }

    #[tokio::test]
    async fn docker_incremental_upload_does_not_publish_if_a_reused_pack_is_missing() {
        let f = Fixture::new();
        let master = MasterKey::generate();
        let first = f
            .backup(&master, BackupMode::CompleteApplication)
            .await
            .unwrap();
        let repository = f.root.join("repository");
        let storage = LocalStorage::new(repository.clone());
        let index = read_pack_index(&storage, &master, &f.app, first.bundle_id)
            .await
            .unwrap();
        let original_pack = repository.join(pack_key(&index[0].pack_id));
        let retained_pack = f.root.join("retained.pack");
        std::fs::rename(&original_pack, &retained_pack).unwrap();
        std::fs::write(f.data.join("new-save"), b"includes new data").unwrap();
        let error = f
            .backup(&master, BackupMode::CompleteApplication)
            .await
            .unwrap_err();
        assert!(error.to_string().contains("missing or truncated packs"));
        let catalog = load_catalog(&storage, &master).await.unwrap();
        assert_eq!(catalog.apps[0].latest_bundle_id, first.bundle_id);
        assert_eq!(
            storage
                .list_prefix(&RemoteKey::new("packs"))
                .await
                .unwrap()
                .iter()
                .filter(|entry| !entry.is_prefix)
                .count(),
            0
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
