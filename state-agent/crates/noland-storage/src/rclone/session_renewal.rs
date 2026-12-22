//! Renew only credentials of an existing guarded R2 session. Logical sessions
//! may have several live executions, each with its own private config lifetime.
use super::*;
use std::collections::BTreeSet;
use std::io::{Read, Write};
use std::sync::Mutex;

pub(super) static SESSION_FILES: Mutex<()> = Mutex::new(());

fn fixed_config(config: &str) -> Result<String> {
    let mut credentials = BTreeSet::new();
    let mut fixed = String::new();
    for line in config.lines() {
        if let Some((name, value)) = line.split_once('=') {
            let name = name.trim();
            if matches!(
                name,
                "access_key_id" | "secret_access_key" | "session_token"
            ) {
                if value.trim().is_empty() || !credentials.insert(name.to_owned()) {
                    return Err(StateError::Invalid("invalid renewed R2 credentials".into()));
                }
                continue;
            }
        }
        fixed.push_str(line);
        fixed.push('\n');
    }
    if credentials.len() != 3 {
        return Err(StateError::Invalid(
            "renewal requires temporary R2 credentials".into(),
        ));
    }
    Ok(fixed)
}

fn validate_renewal(current: &EphemeralRcloneSession, next: &EphemeralRcloneSession) -> Result<()> {
    if current.operation_id != next.operation_id
        || !matches!(current.provider.as_str(), "cloudflare_r2" | "faststore")
        || next.provider != current.provider
        || current.backend_type != "s3"
        || next.backend_type != current.backend_type
        || current.root != next.root
        || current.remote_name != next.remote_name
        || current.upload_concurrency != next.upload_concurrency
        || current.expires_at_unix <= 0
        || next.expires_at_unix <= current.expires_at_unix
        || fixed_config(&current.config_ini)? != fixed_config(&next.config_ini)?
    {
        return Err(StateError::Conflict(
            "storage renewal changed session identity or configuration".into(),
        ));
    }
    Ok(())
}

/// Called through the authenticated local agent RPC. Never creates a session or
/// changes its provider, bucket, prefix, endpoint, or transfer tuning.
pub fn renew_ephemeral_session(run_root: &Path, next: &EphemeralRcloneSession) -> Result<usize> {
    validate_session_component(&next.operation_id)?;
    let now = chrono::Utc::now().timestamp();
    if next.expires_at_unix <= now + 30 || next.expires_at_unix > now + 900 {
        return Err(StateError::Invalid(
            "renewed storage credentials are not fresh".into(),
        ));
    }
    fixed_config(&next.config_ini)?;
    let _lock = SESSION_FILES
        .lock()
        .unwrap_or_else(|error| error.into_inner());
    if !run_root.exists() {
        return Ok(0);
    }
    let root = std::fs::canonicalize(run_root)?.join("storage");
    if !root.exists() {
        return Ok(0);
    }
    require_real_directory(&root)?;
    let mut renewed = 0;
    for entry in std::fs::read_dir(&root)? {
        let entry = entry?;
        if !entry.file_type()?.is_dir() {
            continue;
        }
        let directory = entry.path();
        let record = directory.join("session.json");
        if !record.exists() {
            continue;
        }
        let source = noland_snapshot::SourcePath::new(&record)?;
        let mut bytes = Vec::new();
        // Bound even a malformed local record before deserializing secret data.
        source
            .open_regular()?
            .take(64 * 1024 + 1)
            .read_to_end(&mut bytes)?;
        if bytes.len() > 64 * 1024 {
            return Err(StateError::Invalid(
                "storage session record exceeds limit".into(),
            ));
        }
        let current: EphemeralRcloneSession = serde_json::from_slice(&bytes)?;
        bytes.fill(0);
        if current.operation_id != next.operation_id {
            continue;
        }
        validate_renewal(&current, next)?;
        // Each rclone process sees either complete config. The directory guard
        // shares SESSION_FILES, so renewal cannot resurrect a completed session.
        atomic_private_write(&directory, "rclone.conf", next.config_ini.as_bytes())?;
        atomic_private_write(&directory, "session.json", &serde_json::to_vec(next)?)?;
        renewed += 1;
    }
    Ok(renewed)
}

fn atomic_private_write(directory: &Path, name: &str, contents: &[u8]) -> Result<()> {
    let temporary = directory.join(format!(".renew-{}", uuid::Uuid::new_v4()));
    let result = (|| {
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut file = options.open(&temporary)?;
        file.write_all(contents)?;
        file.sync_all()?;
        std::fs::rename(&temporary, directory.join(name))?;
        Ok(())
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&temporary);
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    fn session() -> EphemeralRcloneSession {
        EphemeralRcloneSession {
            operation_id: uuid::Uuid::new_v4().to_string(),
            provider: "cloudflare_r2".into(),
            backend_type: "s3".into(),
            remote_name: "managed".into(),
            root: "bucket/repository".into(),
            config_ini: "[managed]\ntype = s3\nprovider = Cloudflare\nendpoint = https://fixture.invalid\naccess_key_id = access\nsecret_access_key = secret\nsession_token = old\n".into(),
            expires_at_unix: chrono::Utc::now().timestamp() + 90,
            upload_concurrency: None,
        }
    }

    #[test]
    #[cfg(unix)]
    fn persistent_faststore_checks_expiry_and_accepts_renewed_config() {
        let root = std::env::temp_dir().join(format!("session-{}", uuid::Uuid::new_v4()));
        let mut current = session();
        current.provider = "faststore".into();
        current.expires_at_unix = chrono::Utc::now().timestamp() - 1;
        let (config, guard) = write_guarded_ephemeral_session(&root, &current).unwrap();
        let storage = RcloneStorage::try_from_session(&current, &config)
            .unwrap()
            .with_upload_session();
        assert!(storage.check_daemon_grant().is_err());
        let mut next = current.clone();
        next.expires_at_unix += 180;
        next.config_ini = next.config_ini.replace("= old", "= new");
        assert_eq!(renew_ephemeral_session(&root, &next).unwrap(), 1);
        storage.check_daemon_grant().unwrap();
        drop(guard);
        assert!(storage.check_daemon_grant().is_err());
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn faststore_renewal_keeps_provider_identity() {
        let mut current = session();
        current.provider = "faststore".into();
        let mut next = current.clone();
        next.expires_at_unix += 120;
        next.config_ini = next.config_ini.replace("= old", "= new");
        validate_renewal(&current, &next).unwrap();
        next.provider = "cloudflare_r2".into();
        assert!(validate_renewal(&current, &next).is_err());
    }

    #[test]
    fn renewal_updates_live_executions_without_recreating_released_sessions() {
        let root = std::env::temp_dir().join(format!("renewal-{}", uuid::Uuid::new_v4()));
        let original = session();
        let (first, first_guard) = write_guarded_ephemeral_session(&root, &original).unwrap();
        let (second, second_guard) = write_guarded_ephemeral_session(&root, &original).unwrap();
        let mut next = original.clone();
        next.expires_at_unix += 120;
        next.config_ini = next
            .config_ini
            .replace("session_token = old", "session_token = new");
        assert_eq!(renew_ephemeral_session(&root, &next).unwrap(), 2);
        assert_eq!(std::fs::read_to_string(first).unwrap(), next.config_ini);
        assert_eq!(std::fs::read_to_string(second).unwrap(), next.config_ini);
        drop(first_guard);
        drop(second_guard);
        next.expires_at_unix += 120;
        assert_eq!(renew_ephemeral_session(&root, &next).unwrap(), 0);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn renewal_rejects_destination_changes_and_duplicate_credentials() {
        let current = session();
        let mut next = current.clone();
        next.expires_at_unix += 120;
        next.config_ini = next.config_ini.replace("fixture.invalid", "other.invalid");
        assert!(validate_renewal(&current, &next).is_err());
        next.config_ini = current.config_ini.clone();
        next.root = "other-bucket/repository".into();
        assert!(validate_renewal(&current, &next).is_err());
        next.root = current.root.clone();
        next.config_ini.push_str("session_token = another\n");
        assert!(validate_renewal(&current, &next).is_err());
    }
}
