//! Runtime control documents contain absolute paths even though their bundle
//! destinations are logical. Localize only verified, transaction-owned leaves.
use super::*;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::io::Read;
use std::os::unix::fs::OpenOptionsExt;

const BASE: &str = ".local/share/noland-runtime";
const CONTROL: u64 = 64 * 1024;
const PROOF: u64 = 16 * 1024 * 1024;

fn invalid() -> StateError {
    StateError::Integrity("runtime restore controls do not match the selected executable".into())
}

pub(super) struct Relocation {
    pub original: String,
    pub local: String,
    old_home: PathBuf,
    id: String,
    source: usize,
    registration: usize,
    receipt: Option<usize>,
    proof: Option<usize>,
}

impl Relocation {
    pub fn plan(
        tx: &RestoreTransaction<'_>,
        entries: &mut [PlannedDestination],
    ) -> Result<Option<Self>> {
        let manifest = &tx.plan.manifest;
        let (Some(home), Some(old)) = (&tx.roots.home, &manifest.app.canonical_executable) else {
            return Ok(None);
        };
        if old.starts_with(home) || !old.is_absolute() {
            return Ok(None);
        }
        let base = home.join(BASE);
        let apps = base.join("apps");
        let mut records = entries.iter().filter(|e| {
            e.destination.parent() == Some(&apps)
                && e.destination.extension().is_some_and(|s| s == "json")
        });
        let Some(record) = records.next() else {
            return Ok(None);
        };
        if records.next().is_some() {
            return Err(invalid());
        }
        let registration = record.manifest_index;
        let id = record
            .destination
            .file_stem()
            .and_then(|s| s.to_str())
            .ok_or_else(invalid)?
            .to_owned();
        if id.is_empty()
            || id.len() > 128
            || !id
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'-' | b'_'))
        {
            return Err(invalid());
        }
        // Portable selected-path receipts pin original inode identities. Never
        // synthesize new authority for those from path strings.
        let portable = base.join("portable").join(&id).join("manifest.json");
        if entries.iter().any(|e| e.destination == portable) {
            return Ok(None);
        }
        let suffix = record
            .destination
            .strip_prefix(home)
            .map_err(|_| invalid())?;
        let old_home = if let Some(hint) = &manifest.files[registration].source_path_hint {
            let hint = Path::new(hint);
            let parent = hint
                .ancestors()
                .nth(suffix.components().count())
                .ok_or_else(invalid)?;
            if !parent.is_absolute() || parent.parent().is_none() || parent.join(suffix) != hint {
                return Err(invalid());
            }
            parent.to_path_buf()
        } else {
            let mut parts = old
                .strip_prefix("/home")
                .map_err(|_| invalid())?
                .components();
            let Some(Component::Normal(user)) = parts.next() else {
                return Err(invalid());
            };
            Path::new("/home").join(user)
        };
        let relative = old.strip_prefix(&old_home).map_err(|_| invalid())?;
        validate_relative_path(relative.to_str().ok_or_else(invalid)?)?;
        let local = home.join(relative);
        let index = |path: &Path| {
            entries
                .iter()
                .find(|e| e.destination == path)
                .map(|e| e.manifest_index)
        };
        let source = index(&local).ok_or_else(invalid)?;
        let workspace = base.join("workspaces").join(&id);
        let receipt = index(&workspace.join("manifest.json"));
        let proof = index(&workspace.join("legacy-import.json"));
        // Even a byte-identical control will change. Include it in the normal
        // rollback snapshot and journal before any publication takes place.
        for e in entries {
            let i = e.manifest_index;
            if i == registration || Some(i) == receipt || Some(i) == proof {
                let file = &manifest.files[i];
                if file.file_type != "file"
                    || file.size > if Some(i) == proof { PROOF } else { CONTROL }
                {
                    return Err(invalid());
                }
                e.identical = false;
                e.verified = None;
            }
        }
        Ok(Some(Self {
            original: old.to_str().ok_or_else(invalid)?.into(),
            local: local.to_str().ok_or_else(invalid)?.into(),
            old_home,
            id,
            source,
            registration,
            receipt,
            proof,
        }))
    }

    pub fn apply(&self, tx: &mut RestoreTransaction<'_>) -> Result<BTreeMap<usize, String>> {
        let home = tx.roots.home.as_deref().ok_or_else(invalid)?;
        let local = Path::new(&self.local);
        let original = Path::new(&self.original);
        if !tx
            .verified_files
            .get(&self.source)
            .is_some_and(|v| v.matches_path(local))
        {
            return Err(invalid());
        }
        let mut registration = read(tx, self.registration)?.0;
        if registration["id"] != self.id
            || registration["file"] != self.original
            || registration["writableApp"].as_bool().unwrap_or(false) != self.receipt.is_some()
            || self.proof.is_some() && self.receipt.is_none()
        {
            return Err(invalid());
        }
        registration["file"] = json!(local);
        let mut hashes = BTreeMap::new();
        if let Some(i) = self.receipt {
            let mut receipt = read(tx, i)?.0;
            if receipt["originalFile"] != self.original
                || receipt["appId"] != self.id
                || receipt["legacyImportSha256"].is_string() != self.proof.is_some()
            {
                return Err(invalid());
            }
            let source = Path::new(receipt["source"].as_str().ok_or_else(invalid)?);
            if registration["appimage"] != true && Some(source) != original.parent() {
                return Err(invalid());
            }
            let relative = source.strip_prefix(&self.old_home).map_err(|_| invalid())?;
            validate_relative_path(relative.to_str().ok_or_else(invalid)?)?;
            receipt["source"] = json!(home.join(relative));
            receipt["originalFile"] = json!(local);
            if let Some(j) = self.proof {
                let (mut proof, bytes) = read(tx, j)?;
                if receipt["legacyImportSha256"] != format!("{:x}", Sha256::digest(bytes))
                    || proof["originalFile"] != self.original
                    || proof["appId"] != self.id
                    || proof["importSnapshotSha256"] != receipt["importSnapshotSha256"]
                {
                    return Err(invalid());
                }
                proof["originalFile"] = json!(local);
                let bytes = serde_json::to_vec(&proof)?;
                receipt["legacyImportSha256"] = json!(format!("{:x}", Sha256::digest(&bytes)));
                hashes.insert(j, replace(tx, j, &bytes)?);
            }
            hashes.insert(i, replace(tx, i, &serde_json::to_vec(&receipt)?)?);
        }
        hashes.insert(
            self.registration,
            replace(tx, self.registration, &serde_json::to_vec(&registration)?)?,
        );
        let mut app = AppIdentity::new(tx.plan.manifest.app.app_id.clone(), "");
        app.canonical_executable = Some(local.into());
        let binding = noland_discovery::runtime_backup_binding(home, &app)?.ok_or_else(invalid)?;
        if binding.runtime_id != self.id || !tx.verified_files[&self.source].matches_path(local) {
            return Err(invalid());
        }
        Ok(hashes)
    }
}

fn destination(tx: &RestoreTransaction<'_>, i: usize) -> Result<PathBuf> {
    let file = &tx.plan.manifest.files[i];
    let root = &tx.resolved_roots[&file.logical_root];
    let relative = tx
        .roots
        .restore_rules
        .apply(&file.logical_root, &file.relative_path)?;
    let path = join_validated(root, &relative)?;
    validate_parent_chain(root, &path)?;
    Ok(path)
}

fn read(tx: &RestoreTransaction<'_>, i: usize) -> Result<(Value, Vec<u8>)> {
    let file = &tx.plan.manifest.files[i];
    let path = destination(tx, i)?;
    let identity = tx.verified_files.get(&i).ok_or_else(invalid)?;
    let input = fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(&path)?;
    if VerifiedIdentity::from_metadata(&input.metadata()?) != *identity {
        return Err(invalid());
    }
    let mut bytes = Vec::new();
    input.take(file.size + 1).read_to_end(&mut bytes)?;
    if !identity.matches_path(&path) || noland_cas::blake3_hex(&bytes) != file.file_hash {
        return Err(invalid());
    }
    Ok((serde_json::from_slice(&bytes)?, bytes))
}

fn replace(tx: &mut RestoreTransaction<'_>, i: usize, bytes: &[u8]) -> Result<String> {
    let path = destination(tx, i)?;
    let partial = destination_partial_path(&path, tx.plan.restore_id)?;
    tx.track_partial(&partial)?;
    let mut output = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&partial)?;
    output.write_all(bytes)?;
    output.sync_all()?;
    let identity = VerifiedIdentity::from_metadata(&output.metadata()?);
    validate_parent_chain(
        &tx.resolved_roots[&tx.plan.manifest.files[i].logical_root],
        &path,
    )?;
    if !identity.matches_path(&partial) || !tx.verified_files[&i].matches_path(&path) {
        return Err(invalid());
    }
    fs::rename(&partial, &path)?;
    sync_parent_directory(&path)?;
    let published = VerifiedIdentity::from_metadata(&output.metadata()?);
    if !identity.matches_after_rename(published) || !published.matches_path(&path) {
        return Err(invalid());
    }
    tx.verified_files.insert(i, published);
    tx.clear_partial(&partial)?;
    Ok(noland_cas::blake3_hex(bytes))
}
