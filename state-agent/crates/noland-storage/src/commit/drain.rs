// SPDX-License-Identifier: GPL-3.0-only
//! Only the journal can authorize eviction. A transfer progress sample, a
//! provider-supplied path or a successful sibling is never a receipt.
use super::*;
use noland_snapshot::{SourceMetadata, SourcePath};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

pub(super) struct Staging {
    directory: PathBuf,
    released: AtomicU64,
}

impl Staging {
    pub(super) fn new(directory: PathBuf) -> Self {
        Self {
            directory,
            released: AtomicU64::new(0),
        }
    }

    pub(super) fn released(&self) -> u64 {
        self.released.load(Ordering::Relaxed)
    }
}

pub(super) struct Group<'a> {
    staging: &'a Staging,
    db: &'a noland_state_db::StateDb,
    operation: Uuid,
    files: Vec<(&'a str, &'a Path, Option<SourceMetadata>)>,
}

impl<'a> Group<'a> {
    pub(super) fn new(
        session: &'a PackUploadSession<'_>,
        files: &'a [(String, PathBuf)],
    ) -> Option<Self> {
        let staging = session.drain.as_ref()?;
        let files = files
            .iter()
            .filter_map(|(id, path)| {
                if Uuid::parse_str(id).is_err()
                    || path != &staging.directory.join(format!("{id}.pack"))
                {
                    return None;
                }
                let before = match SourcePath::new(path).and_then(|p| p.metadata()) {
                    Ok(meta) if meta.is_file() => Some(meta),
                    Err(StateError::Io(e)) if e.kind() == std::io::ErrorKind::NotFound => None,
                    _ => return None,
                };
                Some((id.as_str(), path.as_path(), before))
            })
            .collect();
        Some(Self {
            staging,
            db: session.db?,
            operation: session.operation_id?,
            files,
        })
    }

    fn release(&self, id: &str, path: &Path, before: Option<&SourceMetadata>) -> Result<()> {
        let key = pack_key(id);
        let Some(entry) = self.db.get_sync_journal_entry(self.operation, &key)? else {
            return Ok(());
        };
        if entry.state != SyncJournalState::Completed
            || entry.item_kind != ContentObjectKind::Pack
            || entry.direction != SyncDirection::Upload
            || entry.local_path.as_deref() != path.to_str()
            || entry.remote_path.as_deref() != Some(key.as_str())
        {
            return Ok(());
        }
        let Some(bytes) = entry.size else {
            return Ok(());
        };
        if let Some(before) = before {
            let leaf = SourcePath::new(path)?;
            let current = leaf.metadata()?;
            if !current.is_file()
                || before.len() != bytes
                || current.len() != bytes
                || before.mtime_ns() != current.mtime_ns()
            {
                return Ok(());
            }
            #[cfg(unix)]
            {
                // Rclone can stage a hard link, changing ctime but not identity.
                if (before.dev(), before.ino()) != (current.dev(), current.ino()) {
                    return Ok(());
                }
            }
            #[cfg(not(unix))]
            if before != &current {
                return Ok(());
            }
            leaf.delete_leaf(&current)?;
        }
        // A replay may find a completed receipt whose file was already drained.
        self.staging.released.fetch_add(bytes, Ordering::Relaxed);
        Ok(())
    }
}

impl Drop for Group<'_> {
    fn drop(&mut self) {
        for (id, path, before) in &self.files {
            if let Err(error) = self.release(id, path, before.as_ref()) {
                tracing::warn!(%error, "deferred staged pack cleanup to bundle commit");
            }
        }
    }
}
