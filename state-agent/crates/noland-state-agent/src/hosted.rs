//! Managed hosted applications. The first adapter uses Dolphin's isolated
//! per-title user directory and a content-addressed Linux AppImage.
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};

use noland_crypto::MasterKey;
use noland_pack::PackIndexEntry;
use noland_state_core::*;
use noland_storage::{RemoteKey, SharedStorageProvider};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

use crate::docker_upload::filesystem;
use crate::StateAgent;

const DOLPHIN_WII: &str = "dolphin-wii:";
const DOLPHIN_BUILD: &str = "dolphin-appimage-v1:";
const DIRECTORY: &str = "noland-hosted/dolphin";
const REGISTRATION: &str = "title.json";
pub(crate) const DISC: &str = "disc.iso";
pub(crate) const RUNNER: &str = "Dolphin.AppImage";
const MAX_RUNNER_BYTES: u64 = 2 * 1024 * 1024 * 1024;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Registration {
    pub name: String,
    pub build: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Title {
    id: String,
    registration: Registration,
    base: PathBuf,
}

pub(crate) fn is_hosted(id: &AppId) -> bool {
    id.as_str().starts_with(DOLPHIN_WII)
}

pub(crate) fn is_managed_path(agent: &StateAgent, path: &Path) -> bool {
    base(agent).is_ok_and(|base| path.starts_with(base))
}

fn title_id(id: &AppId) -> Result<&str> {
    id.as_str()
        .strip_prefix(DOLPHIN_WII)
        .filter(|id| {
            id.len() == 6
                && id
                    .bytes()
                    .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit())
        })
        .ok_or_else(|| StateError::Invalid("Invalid hosted Dolphin Wii title ID".into()))
}

fn valid_build(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|c| c.is_ascii_digit() || (b'a'..=b'f').contains(&c))
}

fn base(agent: &StateAgent) -> Result<PathBuf> {
    let roots = agent.roots.lock();
    let data = roots.xdg_data_home.as_ref().filter(|data| {
        data.starts_with(&agent.config.home)
            && **data != agent.config.home
            && data.is_absolute()
            && data
                .to_str()
                .is_some_and(|path| !path.contains('\\') && !path.chars().any(char::is_control))
            && !data
                .components()
                .any(|part| part == std::path::Component::ParentDir)
    });
    let base = data
        .ok_or_else(|| StateError::UnsafePath("Hosted storage must be inside managed HOME".into()))?
        .join(DIRECTORY);
    if [&agent.config.paths.state_root, &agent.config.paths.run_root]
        .iter()
        .any(|root| base.starts_with(root) || root.starts_with(&base))
    {
        return Err(StateError::UnsafePath(
            "Hosted storage overlaps state-agent files".into(),
        ));
    }
    Ok(base)
}

fn save_path(title: &str) -> String {
    let wii_id: String = title
        .bytes()
        .take(4)
        .map(|byte| format!("{byte:02x}"))
        .collect();
    format!("user/Wii/title/00010000/{wii_id}/data")
}

fn settings_path(title: &str) -> String {
    format!("user/GameSettings/{title}.ini")
}

fn title_key(title: &str) -> String {
    format!("{DOLPHIN_WII}{title}")
}

fn build_key(build: &str) -> String {
    format!("{DOLPHIN_BUILD}{build}")
}

fn logical(base: &Path, title: &str, build: &str) -> LogicalRootMap {
    LogicalRootMap {
        custom_roots: [
            (title_key(title), base.join("titles").join(title)),
            (build_key(build), base.join("builds").join(build)),
        ]
        .into(),
        ..LogicalRootMap::default()
    }
}

fn read_registration(path: &Path) -> Result<Registration> {
    let file = filesystem::open_absolute(path)?;
    let info = file.metadata()?;
    if !info.is_file() || info.len() > 4096 {
        return Err(StateError::Invalid(
            "Invalid hosted title registration".into(),
        ));
    }
    let mut bytes = Vec::new();
    file.take(4097).read_to_end(&mut bytes)?;
    parse_registration(&bytes)
}

fn parse_registration(bytes: &[u8]) -> Result<Registration> {
    if bytes.len() > 4096 {
        return Err(StateError::Invalid(
            "Hosted title registration is too large".into(),
        ));
    }
    let registration: Registration = serde_json::from_slice(bytes)?;
    if !valid_build(&registration.build)
        || registration.name.trim().is_empty()
        || registration.name.len() > 256
        || registration.name.chars().any(char::is_control)
    {
        return Err(StateError::Invalid(
            "Invalid hosted title name or build hash".into(),
        ));
    }
    Ok(registration)
}

impl Title {
    pub(crate) fn load(agent: &StateAgent, app_id: &AppId) -> Result<Self> {
        let id = title_id(app_id)?.to_owned();
        let base = base(agent)?;
        let registration = read_registration(&base.join("titles").join(&id).join(REGISTRATION))?;
        Ok(Self {
            id,
            registration,
            base,
        })
    }

    pub(crate) fn identity(&self) -> AppIdentity {
        let mut app = AppIdentity::new(AppId(title_key(&self.id)), self.registration.name.clone());
        app.launcher = Some(LauncherKind::Custom);
        app.identity_confidence = CONF_EXPLICIT;
        app
    }

    pub(crate) fn logical(&self) -> LogicalRootMap {
        logical(&self.base, &self.id, self.build())
    }

    pub(crate) fn runner(&self) -> PathBuf {
        self.base.join("builds").join(self.build()).join(RUNNER)
    }

    fn root(&self) -> PathBuf {
        self.base.join("titles").join(&self.id)
    }

    pub(crate) fn registration_path(&self) -> PathBuf {
        self.root().join(REGISTRATION)
    }

    pub(crate) fn disc(&self) -> PathBuf {
        self.root().join(DISC)
    }

    pub(crate) fn save(&self) -> PathBuf {
        self.root().join(save_path(&self.id))
    }

    pub(crate) fn settings(&self) -> PathBuf {
        self.root().join(settings_path(&self.id))
    }

    pub(crate) fn build(&self) -> &str {
        &self.registration.build
    }

    pub(crate) fn build_token(&self) -> String {
        LogicalRoot::NolandCustomRoot {
            id: build_key(self.build()),
        }
        .as_token()
    }

    pub(crate) fn validate_runner(&self, path: &Path) -> Result<()> {
        let mut file = filesystem::open_absolute(path)?;
        let metadata = file.metadata()?;
        let mut header = [0; 20];
        if !metadata.is_file() || file.read_exact(&mut header).is_err() {
            return self.validate_runner_header(metadata.len(), &[]);
        }
        self.validate_runner_header(metadata.len(), &header)
    }

    pub(crate) fn validate_runner_header(&self, size: u64, header: &[u8]) -> Result<()> {
        if size > MAX_RUNNER_BYTES
            || header.len() < 20
            || header[..6] != *b"\x7fELF\x02\x01"
            || header[8..11] != *b"AI\x02"
            || elf_machine() != Some(u16::from_le_bytes([header[18], header[19]]))
        {
            return Err(StateError::Invalid(
                "Dolphin runner is not a compatible Linux type-2 AppImage".into(),
            ));
        }
        Ok(())
    }

    pub(crate) fn validate_disc(&self, path: &Path) -> Result<()> {
        let mut file = filesystem::open_absolute(path)?;
        let mut header = [0; 28];
        if !file.metadata()?.is_file() || file.read_exact(&mut header).is_err() {
            return self.validate_disc_header(&[]);
        }
        self.validate_disc_header(&header)
    }

    pub(crate) fn validate_disc_header(&self, header: &[u8]) -> Result<()> {
        if header.len() < 28
            || &header[..6] != self.id.as_bytes()
            || header[24..28] != [0x5d, 0x1c, 0x9e, 0xa3]
        {
            return Err(StateError::Invalid(
                "Hosted disc is not a Wii ISO matching its title ID".into(),
            ));
        }
        Ok(())
    }

    pub(crate) fn validate_captured_registration(&self, bytes: &[u8]) -> Result<()> {
        if parse_registration(bytes)? != self.registration {
            return Err(StateError::Conflict(
                "Hosted registration changed during capture".into(),
            ));
        }
        Ok(())
    }

    pub(crate) fn launch(&self) -> serde_json::Value {
        let disc = self.disc();
        let user = self.root().join("user");
        serde_json::json!({
            "parent": "Dolphin",
            "build": self.build(),
            "executable": self.runner(),
            "arguments": ["--user", &user.to_string_lossy(), "--exec", &disc.to_string_lossy()],
        })
    }

    pub(crate) fn launch_ready(&self) -> bool {
        let runner = self.runner();
        self.validate_runner(&runner).is_ok()
            && self.validate_disc(&self.disc()).is_ok()
            && runner_matches(&runner, self.build()).unwrap_or(false)
    }
}

fn elf_machine() -> Option<u16> {
    match std::env::consts::ARCH {
        "x86_64" => Some(62),
        "aarch64" => Some(183),
        _ => None,
    }
}

pub(crate) fn inventory(agent: &StateAgent) -> Vec<Title> {
    let Ok(base) = base(agent) else {
        return Vec::new();
    };
    filesystem::directory_names(&base.join("titles"), 4096)
        .unwrap_or_default()
        .into_iter()
        .filter_map(|name| {
            let id = AppId(title_key(name.to_str()?));
            Title::load(agent, &id).ok()
        })
        .collect()
}

pub(crate) fn index(agent: &StateAgent) -> Result<()> {
    for title in inventory(agent) {
        let identity = title.identity();
        let new = agent.db.get_app(&identity.app_id)?.is_none();
        agent.db.upsert_app(&identity)?;
        for path in [title.save(), title.settings(), title.registration_path()] {
            agent
                .db
                .add_known_root(&identity.app_id, "hosted-state", &path.to_string_lossy())?;
        }
        if new && agent.config.docker_session.is_none() {
            agent.db.mark_dirty(&identity.app_id, None, true)?;
        }
    }
    Ok(())
}

/// Parent files are packed separately, so their authenticated chunk locations
/// can be reused without adding another title's chunks to this backup.
pub(crate) async fn reuse_parent_packs(
    provider: &dyn SharedStorageProvider,
    master: &MasterKey,
    catalog: &CatalogDocument,
    runner: &ManifestFile,
) -> Result<Option<Vec<PackIndexEntry>>> {
    let wanted = runner
        .chunks
        .iter()
        .map(|chunk| (chunk.hash.as_str(), chunk.size))
        .collect::<BTreeMap<_, _>>();
    for app in catalog
        .apps
        .iter()
        .filter(|app| is_hosted(&app.app_id))
        .take(32)
    {
        let existing = noland_storage::read_committed_manifest(
            provider,
            master,
            &app.app_id,
            app.latest_bundle_id,
        )
        .await?;
        if !existing.files.iter().any(|file| {
            existing.is_hosted_parent_file(file)
                && file.file_hash == runner.file_hash
                && file.chunks == runner.chunks
        }) {
            continue;
        }
        let index =
            noland_storage::read_pack_index(provider, master, &app.app_id, existing.bundle_id)
                .await?;
        let packs = index
            .iter()
            .filter(|entry| wanted.contains_key(entry.chunk_hash.as_str()))
            .map(|entry| entry.pack_id.as_str())
            .collect::<BTreeSet<_>>();
        let mut matched = BTreeSet::new();
        let dedicated = index
            .iter()
            .filter(|entry| packs.contains(entry.pack_id.as_str()))
            .all(|entry| {
                wanted.get(entry.chunk_hash.as_str()) == Some(&u64::from(entry.plaintext_len))
                    && matched.insert(entry.chunk_hash.as_str())
            });
        if !dedicated || matched.len() != wanted.len() {
            continue;
        }
        if packs_present(provider, &packs).await? {
            return Ok(Some(
                index
                    .iter()
                    .filter(|entry| packs.contains(entry.pack_id.as_str()))
                    .cloned()
                    .collect(),
            ));
        }
    }
    Ok(None)
}

async fn packs_present(provider: &dyn SharedStorageProvider, ids: &BTreeSet<&str>) -> Result<bool> {
    for id in ids {
        if uuid::Uuid::parse_str(id).is_err()
            || provider
                .stat(&RemoteKey::new(pack_key(id)))
                .await?
                .is_none()
        {
            return Ok(false);
        }
    }
    Ok(true)
}

pub(crate) async fn verify_committed_parent(
    provider: &dyn SharedStorageProvider,
    master: &MasterKey,
    manifest: &BundleManifest,
) -> Result<()> {
    let required = manifest
        .files
        .iter()
        .filter(|file| manifest.is_hosted_parent_file(file))
        .flat_map(|file| &file.chunks)
        .map(|chunk| (chunk.hash.as_str(), chunk.size))
        .collect::<BTreeMap<_, _>>();
    let index =
        noland_storage::read_pack_index(provider, master, &manifest.app.app_id, manifest.bundle_id)
            .await?;
    let mut seen = BTreeSet::new();
    let packs = index
        .iter()
        .filter(|entry| {
            required.get(entry.chunk_hash.as_str()) == Some(&u64::from(entry.plaintext_len))
        })
        .map(|entry| {
            seen.insert(entry.chunk_hash.as_str());
            entry.pack_id.as_str()
        })
        .collect::<BTreeSet<_>>();
    if required.is_empty()
        || seen.len() != required.len()
        || !packs_present(provider, &packs).await?
    {
        return Err(StateError::Integrity(
            "Hosted backup is missing committed parent data".into(),
        ));
    }
    Ok(())
}

pub(crate) fn restore_roots(
    agent: &StateAgent,
    manifest: &BundleManifest,
) -> Result<LogicalRootMap> {
    let title = title_id(&manifest.app.app_id)?;
    let invalid =
        || StateError::Integrity("Invalid hosted title or pinned Dolphin payload in backup".into());
    let mut links = manifest
        .relationships
        .iter()
        .filter(|link| link.relation == ManifestRelationship::REQUIRES_HOSTED_PARENT);
    let link = links.next().ok_or_else(invalid)?;
    let build = link
        .to
        .strip_prefix("$NOLAND_CUSTOM_ROOT:")
        .and_then(|token| token.strip_prefix(DOLPHIN_BUILD))
        .filter(|hash| valid_build(hash))
        .ok_or_else(invalid)?;
    if links.next().is_some() || link.from != manifest.app.app_id.as_str() {
        return Err(invalid());
    }
    if manifest.environment["hosted_platform"].as_str() != Some("linux")
        || manifest.environment["hosted_architecture"].as_str() != Some(std::env::consts::ARCH)
        || !cfg!(target_os = "linux")
    {
        return Err(StateError::Invalid(
            "This hosted backup requires a compatible Linux instance".into(),
        ));
    }
    verify_restore_owner(&agent.config.home)?;
    let base = base(agent)?;
    let roots = logical(&base, title, build);
    let title_token = LogicalRoot::NolandCustomRoot {
        id: title_key(title),
    }
    .as_token();
    let save = save_path(title);
    let settings = settings_path(title);
    let title_state = |relative: &str| {
        relative == settings
            || relative
                .strip_prefix(&save)
                .is_some_and(|tail| tail.starts_with('/'))
    };
    let mut paths = std::collections::BTreeSet::new();
    for file in &manifest.files {
        let relative = file.relative_path.as_str();
        if file.file_type != "file"
            || file.symlink_target.is_some()
            || !paths.insert((file.logical_root.as_str(), relative))
            || !safe_relative(relative)
        {
            return Err(invalid());
        }
        if file.logical_root == link.to {
            if relative != RUNNER
                || file.file_hash.strip_prefix("blake3:") != Some(build)
                || file.size == 0
                || file.size > MAX_RUNNER_BYTES
                || !manifest.is_hosted_parent_file(file)
                || file.persistence_class != PersistenceClass::SharedState
                || file.mode != Some(0o700)
            {
                return Err(invalid());
            }
        } else if file.logical_root != title_token
            || !(matches!(relative, REGISTRATION | DISC) || title_state(relative))
            || file.mode != Some(0o600)
        {
            return Err(invalid());
        }
        let root = roots
            .resolve(&file.logical_root_parsed().ok_or_else(invalid)?)
            .ok_or_else(invalid)?;
        let path = root.join(relative);
        let exists = verify_path(&path, &agent.config.home, false)?;
        if file.logical_root == link.to && exists && !runner_matches(&path, build)? {
            return Err(StateError::Conflict(
                "The pinned Dolphin build directory contains a different executable".into(),
            ));
        }
    }
    if !paths.contains(&(link.to.as_str(), RUNNER))
        || !paths.contains(&(title_token.as_str(), REGISTRATION))
        || (manifest.mode == BackupMode::CompleteApplication
            && !paths.contains(&(title_token.as_str(), DISC)))
    {
        return Err(invalid());
    }
    for deletion in &manifest.tombstones {
        if deletion.logical_root != title_token
            || !safe_relative(&deletion.relative_path)
            || !title_state(&deletion.relative_path)
        {
            return Err(invalid());
        }
        verify_path(
            &base
                .join("titles")
                .join(title)
                .join(&deletion.relative_path),
            &agent.config.home,
            false,
        )?;
    }
    Ok(roots)
}

fn runner_matches(path: &Path, build: &str) -> Result<bool> {
    let installed = filesystem::open_absolute(path)?;
    let metadata = installed.metadata()?;
    if !metadata.is_file() || metadata.len() > MAX_RUNNER_BYTES {
        return Ok(false);
    }
    let mut hash = blake3::Hasher::new();
    let bytes = std::io::copy(&mut installed.take(MAX_RUNNER_BYTES + 1), &mut hash)?;
    Ok(bytes == metadata.len() && hash.finalize().to_hex().as_str() == build)
}

#[cfg(target_os = "linux")]
fn verify_restore_owner(home: &Path) -> Result<()> {
    use std::os::unix::fs::MetadataExt;

    let owner = filesystem::open_absolute(home)?.metadata()?.uid();
    // A restore running as another account cannot publish private saves or an
    // executable that the desktop user can use. Keep the existing agent caps.
    if owner != unsafe { libc::geteuid() } {
        return Err(StateError::Invalid(
            "Hosted restore must run as the managed desktop user so it owns the restored files"
                .into(),
        ));
    }
    Ok(())
}

#[cfg(not(target_os = "linux"))]
fn verify_restore_owner(_: &Path) -> Result<()> {
    Err(StateError::Invalid("Hosted restore requires Linux".into()))
}

fn safe_relative(value: &str) -> bool {
    !value.contains('\\')
        && !value.chars().any(char::is_control)
        && value
            .split('/')
            .all(|part| !matches!(part, "" | "." | ".."))
}

/// Check the trusted home and every existing directory without accepting
/// symlink aliases. Return false for a missing, otherwise valid leaf.
pub(crate) fn verify_path(path: &Path, home: &Path, directory: bool) -> Result<bool> {
    if !path.starts_with(home) {
        return Err(StateError::UnsafePath(
            "Hosted path is outside managed HOME".into(),
        ));
    }
    let mut exists = true;
    for parent in path.ancestors() {
        match fs::symlink_metadata(parent) {
            Ok(info)
                if if parent == path && !directory {
                    info.is_file()
                } else {
                    info.is_dir()
                } => {}
            Err(error)
                if error.kind() == std::io::ErrorKind::NotFound
                    && parent.starts_with(home)
                    && parent != home =>
            {
                exists = false;
            }
            _ => {
                return Err(StateError::UnsafePath(
                    "Hosted path contains a link or an invalid parent".into(),
                ))
            }
        }
    }
    Ok(exists)
}

#[cfg(all(test, target_os = "linux"))]
mod tests;
