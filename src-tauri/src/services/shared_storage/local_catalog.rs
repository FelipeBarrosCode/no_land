//! Desktop-only metadata reads. No rental connection, setup, token refresh, or restore.
//!
//! The catalog authenticates under the saved key; schema v1 does not bind an account
//! or repository ID. Scope checks below prevent publishing into a different local
//! account/profile, not substitution between repositories sharing that key.

use std::{
    collections::{BTreeMap, HashMap, HashSet},
    io::Read,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, OnceLock,
    },
    time::{Duration, Instant},
};

use noland_crypto::{derive_keys, unwrap_envelope, MasterKey};
use noland_rclone_adapter::{session_from_input, EphemeralRcloneSession, TokenMode};
use noland_state_core::{BackupMode, CatalogDocument};
use sha2::{Digest, Sha256};
use uuid::Uuid;

use crate::{
    errors::{AppError, AppResult},
    models::{
        app_state::PersistedAppState,
        application_bundle::{
            SharedStorageProfile, SharedStorageStatus, StorageCredential, StorageProvider,
        },
        launch_library::{
            software_artwork_key, LaunchCloudCatalogState, LaunchLibraryItem,
            LaunchLibraryResponse, LaunchTargetState,
        },
    },
    services::app_context::AppContext,
};

use super::{provider_profiles::shared_profile_manager, rclone_adapter};

const MAX_ENCRYPTED: usize = 4 * 1024 * 1024;
const MAX_PLAIN: usize = 16 * 1024 * 1024;
const MAX_APPS: usize = 2_000;
const MAX_BUNDLES: usize = 20_000;
const TOTAL_TIMEOUT: Duration = Duration::from_secs(45);
const COMMAND_TIMEOUT: Duration = Duration::from_secs(12);
static READ_SLOTS: OnceLock<Arc<tokio::sync::Semaphore>> = OnceLock::new();
const SCOPE_CHANGED: &str = "The account or storage connection changed, or the catalog request was cancelled. The result was discarded.";
type ReadResult<T> = Result<T, &'static str>;

const MAX_REGISTERED_READS: usize = 128;
const REGISTRATION_TIMEOUT: Duration = Duration::from_secs(60);
static REQUESTS: OnceLock<parking_lot::Mutex<HashMap<Uuid, RegisteredRead>>> = OnceLock::new();

enum RegisteredRead {
    Pending { expires: Instant },
    Active(Arc<AtomicBool>),
}

fn requests() -> &'static parking_lot::Mutex<HashMap<Uuid, RegisteredRead>> {
    REQUESTS.get_or_init(Default::default)
}

fn request_uuid(request_id: &str) -> AppResult<Uuid> {
    Uuid::parse_str(request_id)
        .ok()
        .filter(|id| id.get_version_num() == 4 && id.to_string() == request_id)
        .ok_or_else(|| {
            AppError::InvalidInput(
                "A canonical random UUID is required for a catalog request.".into(),
            )
        })
}

/// Registration performs no I/O. The frontend awaits this acknowledgement before
/// either reading or cancelling, so an early cancel needs no retained tombstone.
pub(crate) fn register_read(request_id: &str) -> AppResult<()> {
    let id = request_uuid(request_id)?;
    let mut requests = requests().lock();
    let now = Instant::now();
    requests.retain(
        |_, entry| !matches!(entry, RegisteredRead::Pending { expires } if *expires <= now),
    );
    if requests.contains_key(&id) {
        return Err(AppError::InvalidInput(
            "The catalog request is already registered.".into(),
        ));
    }
    if requests.len() >= MAX_REGISTERED_READS {
        return Err(AppError::State(
            "Too many catalog requests are registered. Try again after they finish.".into(),
        ));
    }
    requests.insert(
        id,
        RegisteredRead::Pending {
            expires: now + REGISTRATION_TIMEOUT,
        },
    );
    Ok(())
}

pub(crate) fn cancel_read(request_id: &str) -> AppResult<()> {
    let id = request_uuid(request_id)?;
    let mut requests = requests().lock();
    match requests.get(&id) {
        Some(RegisteredRead::Active(cancel)) => cancel.store(true, Ordering::SeqCst),
        Some(RegisteredRead::Pending { .. }) => {
            requests.remove(&id);
        }
        None => {}
    }
    Ok(())
}

/// Owned by the command until the blocking worker has reaped its child and
/// removed its credentials. Dropping the command also signals the worker.
pub(crate) struct CatalogReadRequest {
    id: Option<Uuid>,
    cancel: Arc<AtomicBool>,
}

impl CatalogReadRequest {
    pub(crate) fn untracked() -> Self {
        Self {
            id: None,
            cancel: Arc::new(AtomicBool::new(false)),
        }
    }

    pub(crate) fn claim(request_id: &str) -> AppResult<Self> {
        let id = request_uuid(request_id)?;
        let mut requests = requests().lock();
        match requests.get(&id) {
            Some(RegisteredRead::Pending { expires }) if *expires > Instant::now() => {}
            Some(RegisteredRead::Pending { .. }) => {
                requests.remove(&id);
                return Err(AppError::Cancelled);
            }
            _ => return Err(AppError::Cancelled),
        }
        let cancel = Arc::new(AtomicBool::new(false));
        requests.insert(id, RegisteredRead::Active(cancel.clone()));
        Ok(Self {
            id: Some(id),
            cancel,
        })
    }

    pub(crate) fn cancellation_flag(&self) -> Arc<AtomicBool> {
        self.cancel.clone()
    }

    pub(crate) fn check(&self) -> AppResult<()> {
        if self.cancel.load(Ordering::SeqCst) {
            Err(AppError::Cancelled)
        } else {
            Ok(())
        }
    }

    pub(crate) async fn cancelled(&self) {
        while !self.cancel.load(Ordering::SeqCst) {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }
}

impl Drop for CatalogReadRequest {
    fn drop(&mut self) {
        self.cancel.store(true, Ordering::SeqCst);
        if let Some(id) = self.id {
            let mut requests = requests().lock();
            if matches!(requests.get(&id), Some(RegisteredRead::Active(cancel)) if Arc::ptr_eq(cancel, &self.cancel))
            {
                requests.remove(&id);
            }
        }
    }
}

struct Prepared {
    session: EphemeralRcloneSession,
    master: MasterKey,
    scope: [u8; 32],
    epoch: u64,
}

enum Outcome {
    NotChecked(&'static str),
    Read(ReadResult<CatalogDocument>),
}

/// Reads only the explicitly active connection; does not discover anything on the rental.
pub(crate) async fn read_launch_catalog(
    context: &AppContext,
    instance_id: u64,
    request: &CatalogReadRequest,
) -> AppResult<LaunchLibraryResponse> {
    request.check()?;
    let permit = match READ_SLOTS
        .get_or_init(|| Arc::new(tokio::sync::Semaphore::new(2)))
        .clone()
        .try_acquire_owned()
    {
        Ok(permit) => permit,
        Err(_) => {
            return Ok(unavailable(
                instance_id,
                LaunchCloudCatalogState::NotChecked,
                "Local catalog reads are already in progress. Try again after they finish.",
            ))
        }
    };
    let prepared = match tokio::select! {
        prepared = prepare(context) => prepared,
        _ = request.cancelled() => return Err(AppError::Cancelled),
    } {
        Ok(prepared) => prepared,
        Err(reason) => {
            return Ok(unavailable(
                instance_id,
                LaunchCloudCatalogState::NotChecked,
                reason,
            ))
        }
    };
    let expected = prepared.scope;
    let epoch = prepared.epoch;
    if !scope_current(context, expected, epoch).await {
        return Err(AppError::State(SCOPE_CHANGED.into()));
    }
    request.check()?;
    let worker_cancel = request.cancel.clone();
    // A blocking worker owns both the child and its config. Dropping this async
    // request signals cancellation, but never drops credentials under a live child.
    let mut worker = tokio::task::spawn_blocking(move || {
        let _permit = permit;
        read_catalog(prepared, worker_cancel)
    });
    let mut tick = tokio::time::interval(Duration::from_millis(100));
    let mut invalidated = false;
    let outcome = loop {
        tokio::select! {
            result = &mut worker => break result,
            _ = tick.tick() => {
                if !scope_current(context, expected, epoch).await {
                    invalidated = true;
                    request.cancel.store(true, Ordering::SeqCst);
                }
            }
        }
    };
    let response = match outcome {
        Ok(Outcome::NotChecked(reason)) => {
            unavailable(instance_id, LaunchCloudCatalogState::NotChecked, reason)
        }
        Ok(Outcome::Read(Err(reason))) => {
            unavailable(instance_id, LaunchCloudCatalogState::Failed, reason)
        }
        Ok(Outcome::Read(Ok(document))) => catalog_response(instance_id, document),
        Err(_) => unavailable(
            instance_id,
            LaunchCloudCatalogState::Failed,
            "The local catalog worker could not finish safely.",
        ),
    };
    // Keep the final snapshot/epoch check under the read lock through return.
    let state = context.state.read().await;
    request.check()?;
    if invalidated || !scope_matches(context, &state, expected, epoch) {
        return Err(AppError::State(SCOPE_CHANGED.into()));
    }
    Ok(response)
}

async fn scope_current(context: &AppContext, expected: [u8; 32], epoch: u64) -> bool {
    let state = context.state.read().await;
    scope_matches(context, &state, expected, epoch)
}

// The caller must hold the state read lock while checking the associated epoch.
fn scope_matches(
    context: &AppContext,
    state: &PersistedAppState,
    expected: [u8; 32],
    epoch: u64,
) -> bool {
    !context.quit_rental_cleanup.load(Ordering::SeqCst)
        && context.storage_catalog_epoch.load(Ordering::SeqCst) == epoch
        && scope(state) == Some(expected)
}

/// Only exposes whether catalog-related state changed, never credential values
/// or fingerprints. Include inactive profiles and missing/ambiguous connections
/// so disconnect/reconnect and account A -> B -> A always advance the epoch.
pub(crate) fn catalog_state_changed(current: &PersistedAppState, next: &PersistedAppState) -> bool {
    let relevant = |state: &PersistedAppState| {
        serde_json::to_value((
            &state.credentials.vast_api_key,
            &state.shared_storage_profiles,
            &state.shared_storage_credentials,
        ))
    };
    match (relevant(current), relevant(next)) {
        (Ok(current), Ok(next)) => current != next,
        _ => true,
    }
}

// Never log this digest. Include secrets/config as well as the Vast credential:
// remote names alone do not identify an endpoint, account, or encryption key.

fn scope(state: &PersistedAppState) -> Option<[u8; 32]> {
    let mut active = state.shared_storage_profiles.iter().filter(|p| p.active);
    let profile = active.next()?;
    if active.next().is_some() {
        return None;
    }
    let secret = state.shared_storage_credentials.profiles.get(&profile.id)?;
    let fields: BTreeMap<_, _> = secret.provider_fields.iter().collect();
    let mut bytes = serde_json::to_vec(&(
        &state.credentials.vast_api_key,
        profile,
        &secret.credentials,
        fields,
        &state.shared_storage_credentials.repository_key_hex,
        &secret.repository_key_hex,
    ))
    .ok()?;
    let digest = Sha256::digest(&bytes).into();
    bytes.fill(0);
    Some(digest)
}

async fn prepare(context: &AppContext) -> ReadResult<Prepared> {
    let (state, epoch) = {
        let state = context.state.read().await;
        (
            state.clone(),
            context.storage_catalog_epoch.load(Ordering::SeqCst),
        )
    };
    let mut active = state.shared_storage_profiles.iter().filter(|p| p.active);
    let reference = active.next().ok_or(
        "Choose an explicitly active Cloud Storage connection before reading the catalog.",
    )?;
    if active.next().is_some() {
        return Err(
            "More than one Cloud Storage connection is active. Select one connection first.",
        );
    }
    let provider = reference.provider.clone().ok_or(
        "The active connection has no supported provider metadata. Reconnect it in Settings.",
    )?;
    if provider == StorageProvider::Sftp {
        return Err("The local read-only catalog does not support SSH/SFTP storage connections.");
    }
    let profile = SharedStorageProfile {
        id: reference.id.clone(),
        display_name: reference.display_name.clone(),
        provider,
        provider_label: reference.provider_label.clone(),
        bucket: reference.bucket.clone(),
        prefix: reference.prefix.clone(),
        credential_vault_reference: String::new(),
        repository_id: String::new(),
        status: SharedStorageStatus::Connected,
        last_verified_at: None,
        protected_bundles_count: 0,
        total_stored_bytes: 0,
    };
    let expected = scope(&state).ok_or(
        "The active storage credentials are unavailable. Reconnect the provider in Settings.",
    )?;
    // Existing readers operate on a coherent, detached snapshot. In particular,
    // do not call resolve_profile(), which may refresh and persist OAuth tokens.
    let mut snapshot = context.clone();
    snapshot.state = Arc::new(tokio::sync::RwLock::new(state));
    let manager = shared_profile_manager();
    let credentials = manager
        .retrieve_credentials(&snapshot, &profile)
        .await
        .map_err(|_| "The saved storage credentials are unavailable.")?;
    let fields = manager
        .retrieve_provider_fields(&snapshot, &profile)
        .await
        .map_err(|_| "The saved provider settings are unavailable.")?;
    let mut key = manager
        .retrieve_repository_key(&snapshot, &profile)
        .await
        .map_err(|_| "The saved repository key is missing or invalid. No key was generated.")?;
    let master = MasterKey::from_bytes(key);
    key.fill(0);
    if let StorageCredential::OAuth2 {
        access_token,
        expires_at,
        ..
    } = &credentials
    {
        if access_token.trim().is_empty() || *expires_at <= chrono::Utc::now().timestamp() + 60 {
            return Err("The saved access token is expired or near expiry. Reauthorize in Settings; catalog reads do not refresh credentials.");
        }
    }
    let input = rclone_adapter::to_input(
        &profile.provider,
        &credentials,
        &fields,
        profile.bucket.as_deref(),
        profile.prefix.as_deref(),
        "noland_catalog",
    )
    .map_err(|_| "This storage credential type is not supported by the local catalog.")?;
    if input.provider.uses_bucket_root()
        && profile
            .bucket
            .as_deref()
            .is_none_or(|b| b.trim().is_empty())
    {
        return Err("Save an explicit bucket or container in the active connection before reading the catalog.");
    }
    let config = noland_rclone_adapter::adapter_for(input.provider)
        .create_config(&input)
        .map_err(|_| "The saved storage configuration is unsupported or incomplete.")?;
    // The shared INI adapter does not escape scalar newlines. Never allow saved
    // fields to introduce additional remotes or backend directives.
    if config
        .config_entries
        .iter()
        .any(|(k, v)| k.contains(['\r', '\n', '\0']) || v.contains(['\r', '\n', '\0']))
    {
        return Err("The saved storage configuration contains unsupported multiline values.");
    }
    let mut session = session_from_input(&input, Uuid::new_v4().to_string(), TokenMode::Ephemeral)
        .map_err(|_| "The saved storage configuration is unsupported or incomplete.")?;
    session.root = normalize_catalog_root(&session.root)?;
    match session.backend_type.as_str() {
        "s3" | "google cloud storage" => session.config_ini.push_str("no_check_bucket = true\n"),
        "azureblob" => session.config_ini.push_str("no_check_container = true\n"),
        _ => {}
    }
    if session.config_ini.len() > 128 * 1024 {
        return Err("The saved storage configuration exceeds the local catalog limit.");
    }
    Ok(Prepared {
        session,
        master,
        scope: expected,
        epoch,
    })
}

fn normalize_catalog_root(root: &str) -> ReadResult<String> {
    // Bucket prefixes consisting only of '/' leave a trailing separator in the
    // shared adapter. Match its boundary-slash normalization without collapsing
    // interior separators or whitespace, which can identify different objects.
    let normalized = root.trim_end_matches('/');
    if root.len() > 2048
        || normalized.is_empty()
        || normalized
            .chars()
            .any(|c| c.is_control() || matches!(c, '\\' | ':'))
        || normalized
            .split('/')
            .any(|part| matches!(part, "" | "." | ".."))
    {
        return Err("The saved storage root is not a supported explicit catalog location.");
    }
    Ok(normalized.to_string())
}

fn unavailable(
    instance_id: u64,
    state: LaunchCloudCatalogState,
    reason: &str,
) -> LaunchLibraryResponse {
    LaunchLibraryResponse {
        instance_id,
        launch_pc_available: cfg!(debug_assertions),
        cloud_catalog_state: state,
        catalog_read_only: true,
        catalog_unavailable_reason: Some(reason.into()),
        inventory_unavailable_reason: None,
        items: Vec::new(),
    }
}

fn catalog_response(instance_id: u64, mut document: CatalogDocument) -> LaunchLibraryResponse {
    let mut response = unavailable(
        instance_id,
        if document.apps.is_empty() {
            LaunchCloudCatalogState::Empty
        } else {
            LaunchCloudCatalogState::Available
        },
        "",
    );
    response.catalog_unavailable_reason = None;
    document.refresh_bundle_heads();
    response.items = document
        .apps
        .into_iter()
        .map(|app| LaunchLibraryItem {
            artwork_key: software_artwork_key(&app.display_name),
            app_id: app.app_id.0,
            display_name: app.display_name,
            aliases: app.aliases,
            installed: false,
            target_state: LaunchTargetState::Unknown,
            in_shared_storage: true,
            latest_bundle_id: app.latest_complete_bundle_id.map(|id| id.to_string()),
            source_labels: vec!["Shared Storage (catalog metadata only)".into()],
            launchable: false,
            launch_method: "unavailable".into(),
            restore_required: false,
        })
        .collect();
    response
}

fn pointer(bytes: &[u8]) -> ReadResult<Uuid> {
    let text = std::str::from_utf8(bytes)
        .map_err(|_| "The catalog LATEST pointer is not valid UTF-8.")?
        .trim();
    let id = Uuid::parse_str(text).map_err(|_| "The catalog LATEST pointer is not a UUID.")?;
    if id.is_nil() || text != id.hyphenated().to_string() {
        return Err("The catalog LATEST pointer is not a canonical nonempty UUID.");
    }
    Ok(id)
}

fn validate_marker(bytes: &[u8]) -> ReadResult<()> {
    if bytes == b"COMMITTED" {
        Ok(())
    } else {
        Err("The catalog publication marker is invalid or incomplete.")
    }
}

fn decode_catalog(bytes: &[u8], master: &MasterKey, expected: Uuid) -> ReadResult<CatalogDocument> {
    if bytes.len() > MAX_ENCRYPTED {
        return Err("The encrypted catalog exceeds the local read limit.");
    }
    let mut keys = derive_keys(master);
    let plain = unwrap_envelope(&keys.catalog, b"catalog", bytes);
    keys.catalog.fill(0);
    keys.manifest.fill(0);
    let plain = plain.map_err(|_| "The catalog could not be authenticated with the saved repository key. It may be corrupt or belong to another key.")?;
    let decoded = if let Some(compressed) = plain.strip_prefix(b"NLZ1") {
        let mut decoder = zstd::stream::read::Decoder::new(compressed)
            .map_err(|_| "The catalog compression header is invalid.")?;
        decoder
            .window_log_max(24)
            .map_err(|_| "The catalog compression window is unsupported.")?;
        let mut decoded = Vec::new();
        decoder
            .take((MAX_PLAIN + 1) as u64)
            .read_to_end(&mut decoded)
            .map_err(|_| "The compressed catalog is corrupt or exceeds the supported window.")?;
        decoded
    } else {
        plain
    };
    if decoded.len() > MAX_PLAIN {
        return Err("The decoded catalog exceeds the local read limit.");
    }
    let document: CatalogDocument = serde_json::from_slice(&decoded).map_err(|_| {
        "The authenticated catalog has an invalid or unsupported metadata structure."
    })?;
    validate_catalog(&document, expected)?;
    Ok(document)
}

fn bounded_text(value: &str, max: usize) -> bool {
    !value.trim().is_empty() && value.len() <= max && !value.chars().any(char::is_control)
}

fn validate_catalog(document: &CatalogDocument, expected: Uuid) -> ReadResult<()> {
    const INVALID: &str = "The authenticated catalog contains inconsistent or unsupported application/bundle identities.";
    if document.schema_version != 1 {
        return Err("This catalog schema is not supported by the local reader.");
    }
    if document.catalog_commit_id != expected || expected.is_nil() {
        return Err("The authenticated catalog identity does not match its published commit.");
    }
    if document.apps.len() > MAX_APPS
        || document.heads.len() > MAX_APPS
        || document.instances.len() > MAX_APPS
    {
        return Err("The catalog contains too many applications or instances for this reader.");
    }
    let mut apps = HashSet::new();

    let mut bundles = HashSet::new();
    let mut commits = HashSet::new();
    for app in &document.apps {
        let id = app.app_id.as_str();
        // App IDs are canonical metadata, not object paths. Discovery preserves
        // spaces and Unicode; storage_safe() is lossy and is not an identity key.
        if !bounded_text(id, 256)
            || !apps.insert(id)
            || !bounded_text(&app.display_name, 1024)
            || app.aliases.len() > 64
            || app.aliases.iter().any(|s| !bounded_text(s, 1024))
            || app.bundles.is_empty()
            || app.bundles.len() > MAX_BUNDLES
        {
            return Err(INVALID);
        }
        for bundle in &app.bundles {
            if bundle.bundle_id.is_nil()
                || bundle.commit_id.is_nil()
                || bundle.source_instance_id.is_nil()
                || !bundles.insert(bundle.bundle_id)
                || !commits.insert(bundle.commit_id)
                || bundle
                    .parent_bundle_id
                    .is_some_and(|parent| parent.is_nil() || parent == bundle.bundle_id)
                || bundles.len() > MAX_BUNDLES
            {
                return Err(INVALID);
            }
        }
        if !app
            .bundles
            .iter()
            .any(|b| b.bundle_id == app.latest_bundle_id)
        {
            return Err(INVALID);
        }
        for (head, timestamp, mode) in [
            (
                app.latest_complete_bundle_id,
                app.latest_complete_captured_at,
                BackupMode::CompleteApplication,
            ),
            (
                app.latest_personal_state_bundle_id,
                app.latest_personal_state_captured_at,
                BackupMode::PersonalState,
            ),
        ] {
            match head {
                Some(head) => {
                    let bundle = app
                        .bundles
                        .iter()
                        .find(|b| b.bundle_id == head)
                        .ok_or(INVALID)?;
                    if bundle.mode != mode
                        || (mode == BackupMode::CompleteApplication && bundle.logical_size == 0)
                        || timestamp.is_some_and(|time| time != bundle.captured_at)
                    {
                        return Err(INVALID);
                    }
                }
                None if timestamp.is_some() => return Err(INVALID),
                None => {}
            }
        }
    }
    let mut heads = HashSet::new();
    if document
        .heads
        .iter()
        .any(|id| !apps.contains(id.as_str()) || !heads.insert(id.as_str()))
    {
        return Err(INVALID);
    }
    let mut instances = HashSet::new();
    if document.instances.iter().any(|i| {
        i.instance_id.is_nil()
            || !instances.insert(i.instance_id)
            || !bounded_text(&i.image_id, 1024)
    }) {
        return Err(INVALID);
    }
    Ok(())
}

#[cfg(not(unix))]
fn read_catalog(_prepared: Prepared, _cancel: Arc<AtomicBool>) -> Outcome {
    Outcome::NotChecked("The local catalog currently requires a Unix host with an existing supported rclone executable.")
}

#[cfg(unix)]
fn read_catalog(prepared: Prepared, cancel: Arc<AtomicBool>) -> Outcome {
    unix::read(prepared, cancel)
}

#[cfg(unix)]
mod unix {
    use super::*;
    use std::{
        ffi::OsString,
        fs::{self, DirBuilder, OpenOptions},
        io::{self, Write},
        os::unix::{
            fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt},
            io::AsRawFd,
        },
        path::{Path, PathBuf},
        process::{Child, Command, Stdio},
    };

    struct SecretDir(PathBuf);
    impl Drop for SecretDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }
    impl SecretDir {
        fn create(config: &str) -> ReadResult<Self> {
            let cache = dirs::cache_dir()
                .filter(|p| p.is_absolute())
                .ok_or("A local user cache directory is unavailable.")?;
            Self::create_in(&cache, config)
        }

        fn create_in(cache: &Path, config: &str) -> ReadResult<Self> {
            // Do not recursively create or chmod shared parents. The operation
            // directory and config are private from their very first creation.
            if !cache.is_dir() {
                return Err("The local user cache directory does not exist.");
            }
            let path = cache.join(format!("noland-catalog-{}", Uuid::new_v4()));
            DirBuilder::new()
                .mode(0o700)
                .create(&path)
                .map_err(|_| "Could not create a private local catalog directory.")?;
            let guard = Self(path);
            let mut file = OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(guard.0.join("rclone.conf"))
                .map_err(|_| "Could not create a private local catalog configuration.")?;
            file.write_all(config.as_bytes())
                .map_err(|_| "Could not write the temporary local catalog configuration.")?;
            Ok(guard)
        }
    }

    // std::process has no kill-on-drop. This guard intentionally reaps before
    // the enclosing worker can drop SecretDir, including on unwind/cancellation.
    struct ReapedChild(Child);
    impl Drop for ReapedChild {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    struct Runner {
        executable: PathBuf,
        cancel: Arc<AtomicBool>,
        deadline: Instant,
    }

    pub(super) fn read(prepared: Prepared, cancel: Arc<AtomicBool>) -> Outcome {
        let Some(executable) = find_rclone() else {
            return Outcome::NotChecked("No existing local rclone executable was found on an absolute PATH. Nothing was installed or sent to the rental.");
        };
        let runner = Runner {
            executable,
            cancel,
            deadline: Instant::now() + TOTAL_TIMEOUT,
        };
        let version = runner.run(
            &["version".into(), "--config".into(), "/dev/null".into()],
            4096,
        );
        if !version.as_ref().is_ok_and(|bytes| supported_version(bytes)) {
            return Outcome::NotChecked("Local rclone could not be verified. A working rclone 1.60 or newer in the 1.x series is required.");
        }
        let config = match SecretDir::create(&prepared.session.config_ini) {
            Ok(config) => config,
            Err(reason) => return Outcome::NotChecked(reason),
        };
        let result = (|| {
            let latest = runner.object(&prepared.session, &config, "catalog/LATEST", 128)?;
            let id = pointer(&latest)?;
            let marker = runner.object(
                &prepared.session,
                &config,
                &format!("catalog/commits/{id}.COMMITTED"),
                32,
            )?;
            validate_marker(&marker)?;
            let bytes = runner.object(
                &prepared.session,
                &config,
                &format!("catalog/commits/{id}.enc"),
                MAX_ENCRYPTED,
            )?;
            runner.check()?;
            let document = decode_catalog(&bytes, &prepared.master, id)?;
            runner.check()?;
            Ok(document)
        })();
        Outcome::Read(result)
    }

    fn find_rclone() -> Option<PathBuf> {
        std::env::split_paths(&std::env::var_os("PATH")?)
            .filter(|p| p.is_absolute())
            .find_map(|dir| {
                let path = dir.join("rclone").canonicalize().ok()?;
                let meta = path.metadata().ok()?;
                (meta.is_file() && meta.permissions().mode() & 0o111 != 0).then_some(path)
            })
    }

    fn supported_version(bytes: &[u8]) -> bool {
        let Some(version) = std::str::from_utf8(bytes)
            .ok()
            .and_then(|s| s.lines().next())
            .and_then(|s| s.strip_prefix("rclone v"))
        else {
            return false;
        };
        let mut parts = version.split('.');
        parts.next() == Some("1")
            && parts
                .next()
                .and_then(|s| s.parse::<u32>().ok())
                .is_some_and(|minor| minor >= 60)
    }

    #[derive(serde::Deserialize)]
    struct Stat {
        #[serde(rename = "Size")]
        size: u64,
        #[serde(rename = "IsDir")]
        is_dir: bool,
    }

    impl Runner {
        fn check(&self) -> ReadResult<()> {
            if self.cancel.load(Ordering::SeqCst) {
                return Err(SCOPE_CHANGED);
            }
            if Instant::now() >= self.deadline {
                return Err("The local catalog read exceeded its time limit.");
            }
            Ok(())
        }

        fn object(
            &self,
            session: &EphemeralRcloneSession,
            config: &SecretDir,
            key: &str,
            max: usize,
        ) -> ReadResult<Vec<u8>> {
            let remote = format!("{}:{}/{}", session.remote_name, session.root, key);
            let base: Vec<OsString> = vec![
                "--config".into(),
                config.0.join("rclone.conf").into_os_string(),
                "--ask-password=false".into(),
                "--retries=1".into(),
                "--low-level-retries=1".into(),
                "--contimeout=5s".into(),
                "--timeout=10s".into(),
                "--log-level=ERROR".into(),
            ];
            let mut args = base.clone();
            args.extend(["lsjson".into(), "--stat".into(), remote.clone().into()]);
            let bytes = self.run(&args, 16 * 1024)?;
            let stat: Stat = serde_json::from_slice(&bytes)
                .map_err(|_| "The provider returned invalid catalog object metadata.")?;
            if stat.is_dir || stat.size == 0 || stat.size > max as u64 {
                return Err("Catalog metadata is empty, oversized, or not an ordinary object.");
            }
            let mut args = base;
            args.extend([
                "cat".into(),
                "--head".into(),
                (max + 1).to_string().into(),
                "--max-transfer".into(),
                (max + 1).to_string().into(),
                "--cutoff-mode=hard".into(),
                remote.into(),
            ]);
            let bytes = self.run(&args, max)?;
            if bytes.len() as u64 != stat.size {
                return Err(
                    "Catalog metadata changed or was truncated during the read. Try again.",
                );
            }
            Ok(bytes)
        }

        fn run(&self, args: &[OsString], max_stdout: usize) -> ReadResult<Vec<u8>> {
            self.check()?;
            let mut command = Command::new(&self.executable);
            // Do not inherit RCLONE_CONFIG_*, proxy credentials, or unrelated
            // cloud credentials. Every remote is defined by the saved profile.
            command
                .env_clear()
                .args(args)
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped());
            let mut child = ReapedChild(
                command
                    .spawn()
                    .map_err(|_| "The local rclone executable could not start.")?,
            );
            let mut stdout = child
                .0
                .stdout
                .take()
                .ok_or("Local rclone output is unavailable.")?;
            let mut stderr = child
                .0
                .stderr
                .take()
                .ok_or("Local rclone error output is unavailable.")?;
            nonblocking(&stdout).map_err(|_| "Could not bound local rclone output.")?;
            nonblocking(&stderr).map_err(|_| "Could not bound local rclone error output.")?;
            let until = (Instant::now() + COMMAND_TIMEOUT).min(self.deadline);
            let mut out = Vec::new();
            let mut err = Vec::new();
            let mut out_done = false;
            let mut err_done = false;
            loop {
                self.check()?;
                if Instant::now() >= until {
                    return Err(
                        "The storage metadata request timed out. No empty catalog was assumed.",
                    );
                }
                out_done |= drain(&mut stdout, &mut out, max_stdout)?;
                err_done |= drain(&mut stderr, &mut err, 16 * 1024)?;
                if let Some(status) = child
                    .0
                    .try_wait()
                    .map_err(|_| "Could not inspect the local catalog process.")?
                {
                    if !status.success() {
                        // Never expose raw stderr: providers may include URLs,
                        // request headers, config values, or account identifiers.
                        return Err(if matches!(status.code(), Some(3 | 4)) {
                            "Catalog metadata was not found or publication is incomplete. History recovery is not implemented; this is not an empty library."
                        } else {
                            "The provider metadata read failed. Check the saved authorization, read/list permission, connection, and local rclone support. This is not an empty library."
                        });
                    }
                    if out_done && err_done {
                        return Ok(out);
                    }
                }
                std::thread::sleep(Duration::from_millis(20));
            }
        }
    }

    fn nonblocking(pipe: &impl AsRawFd) -> io::Result<()> {
        // SAFETY: both calls operate on a live pipe descriptor owned by this worker.
        let flags = unsafe { libc::fcntl(pipe.as_raw_fd(), libc::F_GETFL) };
        if flags < 0
            || unsafe { libc::fcntl(pipe.as_raw_fd(), libc::F_SETFL, flags | libc::O_NONBLOCK) } < 0
        {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }

    fn drain(pipe: &mut impl Read, output: &mut Vec<u8>, max: usize) -> ReadResult<bool> {
        let mut buffer = [0u8; 8192];
        // Limit each turn too, so a continuously producing child cannot starve
        // the cancellation/deadline check even before reaching its byte limit.
        for _ in 0..8 {
            match pipe.read(&mut buffer) {
                Ok(0) => return Ok(true),
                Ok(n) => {
                    if output.len().saturating_add(n) > max {
                        return Err(
                            "The provider metadata response exceeded the local output limit.",
                        );
                    }
                    output.extend_from_slice(&buffer[..n]);
                }
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => return Ok(false),
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(_) => return Err("Could not read bounded local rclone output."),
            }
        }
        Ok(false)
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        #[test]
        fn version_gate_and_output_limit() {
            assert!(supported_version(b"rclone v1.60.1\nos/version: linux"));
            assert!(!supported_version(b"rclone v1.59.0"));
            assert!(!supported_version(b"rclone v2.0.0"));
            assert!(!supported_version(b"other v1.60.0"));
            assert!(drain(&mut &b"12345"[..], &mut Vec::new(), 4).is_err());
        }

        #[test]
        fn temporary_credentials_are_private_and_removed_on_drop() {
            let dir = SecretDir::create_in(&std::env::temp_dir(), "fixture only").unwrap();
            let path = dir.0.clone();
            assert_eq!(
                fs::metadata(&path).unwrap().permissions().mode() & 0o777,
                0o700
            );
            assert_eq!(
                fs::metadata(path.join("rclone.conf"))
                    .unwrap()
                    .permissions()
                    .mode()
                    & 0o777,
                0o600
            );
            drop(dir);
            assert!(!path.exists());
        }

        #[test]
        fn dropping_child_reaps_before_credentials_are_removed() {
            let dir = SecretDir::create_in(&std::env::temp_dir(), "fixture only").unwrap();
            let child = ReapedChild(Command::new("/bin/sleep").arg("30").spawn().unwrap());
            let pid = child.0.id() as libc::pid_t;
            drop(child);
            let mut status = 0;
            // SAFETY: waitpid only queries the child PID created by this test.
            assert_eq!(
                unsafe { libc::waitpid(pid, &mut status, libc::WNOHANG) },
                -1
            );
            assert_eq!(
                io::Error::last_os_error().raw_os_error(),
                Some(libc::ECHILD)
            );
            assert!(dir.0.join("rclone.conf").exists());
            let path = dir.0.clone();
            drop(dir);
            assert!(!path.exists());
        }

        #[test]
        fn cancellation_stops_a_running_local_child() {
            let cancel = Arc::new(AtomicBool::new(false));
            let runner = Runner {
                executable: PathBuf::from("/bin/sleep"),
                cancel: cancel.clone(),
                deadline: Instant::now() + Duration::from_secs(5),
            };
            let signal = std::thread::spawn(move || {
                std::thread::sleep(Duration::from_millis(100));
                cancel.store(true, Ordering::SeqCst);
            });
            let started = Instant::now();
            assert_eq!(runner.run(&["30".into()], 1024), Err(SCOPE_CHANGED));
            assert!(started.elapsed() < Duration::from_secs(5));
            signal.join().unwrap();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use noland_crypto::wrap_envelope;
    use noland_state_core::{AppId, CatalogBundle};

    fn fixture() -> CatalogDocument {
        let mut doc = CatalogDocument::empty();
        doc.upsert_bundle(
            AppId::desktop("game"),
            "Game".into(),
            CatalogBundle {
                bundle_id: Uuid::new_v4(),
                commit_id: Uuid::new_v4(),
                parent_bundle_id: None,
                captured_at: chrono::Utc::now(),
                source_instance_id: Uuid::new_v4(),
                mode: BackupMode::CompleteApplication,
                logical_size: 10,
                stored_incremental_size: 5,
            },
        );
        doc
    }

    fn encoded(doc: &CatalogDocument, master: &MasterKey, compressed: bool) -> Vec<u8> {
        let json = serde_json::to_vec(doc).unwrap();
        let bytes = if compressed {
            let mut bytes = b"NLZ1".to_vec();
            bytes.extend(zstd::bulk::compress(&json, 3).unwrap());
            bytes
        } else {
            json
        };
        wrap_envelope(&derive_keys(master).catalog, b"catalog", &bytes).unwrap()
    }

    #[test]
    fn canonical_app_ids_are_metadata_not_storage_paths() {
        let master = MasterKey::from_bytes([7; 32]);
        let mut doc = fixture();
        doc.apps.clear();
        doc.heads.clear();
        for id in [
            "bottles:My Game",
            "bottles:My_Game",
            "wine:遊戲 café:edition",
        ] {
            let mut app = fixture().apps.remove(0);
            app.app_id = AppId(id.into());
            doc.heads.push(app.app_id.clone());
            doc.apps.push(app);
        }
        // These distinct canonical IDs collide under storage_safe(). Neither is
        // used to address an object by the metadata-only reader.
        assert_eq!(
            doc.apps[0].app_id.storage_safe(),
            doc.apps[1].app_id.storage_safe()
        );
        let decoded = decode_catalog(
            &encoded(&doc, &master, false),
            &master,
            doc.catalog_commit_id,
        )
        .unwrap();
        assert_eq!(decoded.apps[2].app_id.as_str(), "wine:遊戲 café:edition");
        for invalid in [
            " ".to_string(),
            "wine:bad\nname".to_string(),
            "x".repeat(257),
        ] {
            doc.apps[0].app_id = AppId(invalid);
            assert!(validate_catalog(&doc, doc.catalog_commit_id).is_err());
        }
    }

    #[test]
    fn cancel_before_claim_removes_registration_without_a_tombstone() {
        let id = Uuid::new_v4().to_string();
        register_read(&id).unwrap();
        cancel_read(&id).unwrap();
        assert!(matches!(
            CatalogReadRequest::claim(&id),
            Err(AppError::Cancelled)
        ));
        assert!(!requests()
            .lock()
            .contains_key(&Uuid::parse_str(&id).unwrap()));
        cancel_read(&id).unwrap();
    }

    #[test]
    fn cancellation_and_drop_affect_only_the_matching_read() {
        let first_id = Uuid::new_v4().to_string();
        let second_id = Uuid::new_v4().to_string();
        register_read(&first_id).unwrap();
        register_read(&second_id).unwrap();
        let first = CatalogReadRequest::claim(&first_id).unwrap();
        let second = CatalogReadRequest::claim(&second_id).unwrap();
        assert!(CatalogReadRequest::claim(&first_id).is_err());
        assert!(register_read(&first_id).is_err());
        cancel_read(&first_id).unwrap();
        assert!(matches!(first.check(), Err(AppError::Cancelled)));
        assert!(second.check().is_ok());
        let worker_cancel = second.cancellation_flag();
        drop(second);
        assert!(worker_cancel.load(Ordering::SeqCst));
        assert!(!requests()
            .lock()
            .contains_key(&Uuid::parse_str(&second_id).unwrap()));
    }

    #[test]
    fn real_envelope_supports_plain_and_compressed_catalogs_but_not_wrong_keys() {
        let doc = fixture();
        let master = MasterKey::from_bytes([7; 32]);
        for compressed in [false, true] {
            let bytes = encoded(&doc, &master, compressed);
            assert_eq!(
                decode_catalog(&bytes, &master, doc.catalog_commit_id)
                    .unwrap()
                    .apps
                    .len(),
                1
            );
            assert!(decode_catalog(
                &bytes,
                &MasterKey::from_bytes([8; 32]),
                doc.catalog_commit_id
            )
            .is_err());
            assert!(decode_catalog(&bytes, &master, Uuid::new_v4()).is_err());
            let mut tampered = bytes;
            let last = tampered.len() - 1;
            tampered[last] ^= 1;
            assert!(decode_catalog(&tampered, &master, doc.catalog_commit_id).is_err());
        }
        assert!(validate_marker(b"COMMITTED").is_ok());
        assert!(validate_marker(b"").is_err());
        assert!(validate_marker(b"COMMITTED later").is_err());
    }

    #[test]
    fn corrupt_schema_duplicate_identity_and_dangling_head_fail_closed() {
        let mut doc = fixture();
        doc.schema_version = 2;
        assert!(validate_catalog(&doc, doc.catalog_commit_id).is_err());
        doc.schema_version = 1;
        doc.apps.push(doc.apps[0].clone());
        assert!(validate_catalog(&doc, doc.catalog_commit_id).is_err());
        doc.apps.pop();
        doc.apps[0].latest_bundle_id = Uuid::new_v4();
        assert!(validate_catalog(&doc, doc.catalog_commit_id).is_err());
        assert!(pointer(b"../../another-object").is_err());
        assert!(pointer(Uuid::nil().to_string().as_bytes()).is_err());
        assert!(pointer(doc.catalog_commit_id.to_string().as_bytes()).is_ok());
    }

    #[test]
    fn decompression_is_bounded() {
        let master = MasterKey::from_bytes([9; 32]);
        let mut plain = b"NLZ1".to_vec();
        plain.extend(zstd::bulk::compress(&vec![b' '; MAX_PLAIN + 1], 1).unwrap());
        let bytes = wrap_envelope(&derive_keys(&master).catalog, b"catalog", &plain).unwrap();
        assert!(decode_catalog(&bytes, &master, Uuid::new_v4()).is_err());
    }

    #[test]
    fn metadata_never_claims_installation_launch_or_restore_readiness() {
        let response = catalog_response(42, fixture());
        assert_eq!(
            response.cloud_catalog_state,
            LaunchCloudCatalogState::Available
        );
        let item = &response.items[0];
        assert_eq!(item.target_state, LaunchTargetState::Unknown);
        assert!(!item.installed && !item.launchable && !item.restore_required);
        assert!(item.in_shared_storage);
        assert_eq!(
            catalog_response(42, CatalogDocument::empty()).cloud_catalog_state,
            LaunchCloudCatalogState::Empty
        );
    }

    #[test]
    fn settings_only_catalog_entry_has_no_complete_bundle() {
        let mut document = fixture();
        let bundle = &mut document.apps[0].bundles[0];
        bundle.mode = BackupMode::PersonalState;
        document.refresh_bundle_heads();
        let response = catalog_response(42, document);
        assert_eq!(response.items.len(), 1);
        assert!(response.items[0].in_shared_storage);
        assert!(response.items[0].latest_bundle_id.is_none());
    }

    #[test]
    fn scope_tracks_account_profile_credentials_key_and_destination() {
        use crate::models::{
            app_state::SharedStorageProfileSecret, application_bundle::ProfileReference,
        };
        let mut state = PersistedAppState::default();
        state.credentials.vast_api_key = "account-a".into();
        state.shared_storage_profiles.push(ProfileReference {
            id: "profile".into(),
            display_name: "Storage".into(),
            provider_label: "S3".into(),
            provider: Some(StorageProvider::AmazonS3),
            bucket: Some("bucket".into()),
            prefix: Some("prefix".into()),
            active: true,
            destination_ready: false,
        });
        state.shared_storage_credentials.profiles.insert(
            "profile".into(),
            SharedStorageProfileSecret {
                credentials: StorageCredential::S3 {
                    access_key_id: "key".into(),
                    secret_access_key: "secret".into(),
                    session_token: None,
                },
                provider_fields: Default::default(),
                repository_key_hex: "01".repeat(32),
            },
        );
        let original = scope(&state).unwrap();
        let mut changed = state.clone();
        changed.credentials.vast_api_key = "account-b".into();
        assert_ne!(scope(&changed), Some(original));
        changed = state.clone();
        changed.shared_storage_profiles[0].prefix = Some("other".into());
        assert_ne!(scope(&changed), Some(original));
        changed = state.clone();
        changed.shared_storage_credentials.repository_key_hex = "02".repeat(32);
        assert_ne!(scope(&changed), Some(original));
        changed = state.clone();
        changed
            .shared_storage_credentials
            .profiles
            .get_mut("profile")
            .unwrap()
            .provider_fields
            .insert("endpoint".into(), "https://other.invalid".into());
        assert_ne!(scope(&changed), Some(original));
        state.shared_storage_profiles[0].active = false;
        assert!(scope(&state).is_none());
        state.shared_storage_profiles[0].active = true;
        state
            .shared_storage_profiles
            .push(state.shared_storage_profiles[0].clone());
        assert!(scope(&state).is_none());
    }

    #[test]
    fn catalog_epoch_comparison_detects_both_legs_of_account_aba() {
        let mut original = PersistedAppState::default();
        original.credentials.vast_api_key = "account-a".into();
        let mut other = original.clone();
        other.credentials.vast_api_key = "account-b".into();
        assert!(catalog_state_changed(&original, &other));
        assert!(catalog_state_changed(&other, &original));
        assert!(!catalog_state_changed(&original, &original.clone()));

        // A key change matters even when no profile is currently active.
        other = original.clone();
        other.shared_storage_credentials.repository_key_hex = "03".repeat(32);
        assert!(catalog_state_changed(&original, &other));
        other = original.clone();
        other.onboarding_completed = !other.onboarding_completed;
        assert!(!catalog_state_changed(&original, &other));
    }

    #[test]
    fn catalog_roots_normalize_boundary_slashes_without_rewriting_object_keys() {
        assert_eq!(normalize_catalog_root("bucket/").unwrap(), "bucket");
        assert_eq!(
            normalize_catalog_root("bucket/prefix///").unwrap(),
            "bucket/prefix"
        );
        assert_eq!(
            normalize_catalog_root("Noland Shared Storage/").unwrap(),
            "Noland Shared Storage"
        );
        assert_eq!(normalize_catalog_root("bucket/a b/").unwrap(), "bucket/a b");
        for invalid in [
            "",
            "/",
            "/bucket",
            "bucket/../other",
            "bucket/./other",
            "bucket//other",
            "bucket\\other",
            "bucket\nother",
        ] {
            assert!(normalize_catalog_root(invalid).is_err());
        }
    }

    #[test]
    fn only_an_authenticated_empty_document_is_empty() {
        let doc = CatalogDocument::empty();
        let master = MasterKey::from_bytes([3; 32]);
        let decoded = decode_catalog(
            &encoded(&doc, &master, false),
            &master,
            doc.catalog_commit_id,
        )
        .unwrap();
        assert_eq!(
            catalog_response(1, decoded).cloud_catalog_state,
            LaunchCloudCatalogState::Empty
        );
        assert!(decode_catalog(b"", &master, doc.catalog_commit_id).is_err());
        let response = unavailable(1, LaunchCloudCatalogState::Failed, "incomplete publication");
        assert_eq!(
            response.cloud_catalog_state,
            LaunchCloudCatalogState::Failed
        );
        assert!(response.items.is_empty());
    }
}
