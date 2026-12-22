use chrono::{DateTime, TimeZone, Utc};
use noland_state_core::*;
use rusqlite::{params, OptionalExtension};
use uuid::Uuid;

use crate::{RestoredPathAssociationInput, StateDb};

pub(crate) fn bump_capture_generation(conn: &rusqlite::Connection, app_id: &AppId) -> Result<()> {
    conn.execute("INSERT INTO capture_generations(app_id, generation) VALUES (?1, 1) ON CONFLICT(app_id) DO UPDATE SET generation=generation+1", [app_id.as_str()]).map_err(db_err)?;
    Ok(())
}

impl StateDb {
    /// Publish restore associations, destination metadata and verified hashes in
    /// one transaction. The caller must have made its filesystem commit decision
    /// durable first. `still_verified` runs under the DB write lock and must only
    /// inspect the filesystem (it must not call back into StateDb).
    ///
    /// Generation changes and newer dirty records fail closed. We never consume
    /// mutation events or clear dirty roots here: restore is not a backup of any
    /// other local changes. Changed destinations remain reconciliation candidates.
    pub fn commit_restored_paths(
        &self,
        app_id: &AppId,
        entries: &[RestoredPathAssociationInput],
        states: &[FileStateRecord],
        observed_generation: Option<i64>,
        still_verified: impl FnMut(&FileStateRecord) -> bool,
    ) -> Result<usize> {
        self.commit_restored_paths_with_runtime(
            app_id,
            entries,
            states,
            observed_generation,
            None,
            still_verified,
        )
    }

    /// Publish a validated cross-home runtime relocation with its file index.
    pub fn commit_restored_paths_with_runtime(
        &self,
        app_id: &AppId,
        entries: &[RestoredPathAssociationInput],
        states: &[FileStateRecord],
        observed_generation: Option<i64>,
        relocation: Option<(&str, &str)>,
        mut still_verified: impl FnMut(&FileStateRecord) -> bool,
    ) -> Result<usize> {
        crate::restore::commit_restored_paths(
            self,
            app_id,
            entries,
            states,
            observed_generation,
            relocation,
            &mut still_verified,
        )
    }

    pub fn capture_generation(&self, app_id: &AppId) -> Result<i64> {
        Ok(self
            .lock()?
            .query_row(
                "SELECT generation FROM capture_generations WHERE app_id=?1",
                [app_id.as_str()],
                |row| row.get(0),
            )
            .optional()
            .map_err(db_err)?
            .unwrap_or(0))
    }

    /// Appends a mutation unless an equivalent unprocessed observation already exists.
    ///
    /// The UUID remains the replay/idempotency key, while `(app_id, path, kind,
    /// previous_path)` is the pending-event coalescing key. Once processed, a
    /// later event may create a new row because it represents new work.
    pub fn append_app_mutation(&self, mutation: &AppMutationRecord) -> Result<bool> {
        let mut conn = self.lock()?;
        let tx = conn.transaction().map_err(db_err)?;
        let inserted = Self::append_mutation(&tx, mutation)?;
        tx.commit().map_err(db_err)?;
        Ok(inserted)
    }

    /// Record one Docker watcher flush atomically, including dirty paths.
    pub fn record_docker_mutations(
        &self,
        app_id: &AppId,
        mutations: &[AppMutationRecord],
    ) -> Result<()> {
        if mutations.is_empty() {
            return Ok(());
        }
        let mut conn = self.lock()?;
        let tx = conn.transaction().map_err(db_err)?;
        {
            let mut ensure_path = tx.prepare(
                "INSERT INTO paths (canonical_path) VALUES (?1) ON CONFLICT(canonical_path) DO NOTHING",
            ).map_err(db_err)?;
            let mut dirty_path = tx
                .prepare(
                    "INSERT OR IGNORE INTO dirty_paths (app_id, path_id)
                 SELECT ?1, path_id FROM paths WHERE canonical_path=?2",
                )
                .map_err(db_err)?;
            let mut new_paths = false;
            for mutation in mutations {
                if &mutation.app_id != app_id {
                    return Err(StateError::Invalid(
                        "Docker mutation belongs to another app".into(),
                    ));
                }
                if Self::append_mutation(&tx, mutation)? {
                    ensure_path.execute([&mutation.path]).map_err(db_err)?;
                    dirty_path
                        .execute(params![app_id.as_str(), mutation.path])
                        .map_err(db_err)?;
                    new_paths = true;
                }
            }
            if new_paths {
                tx.execute(
                    "INSERT INTO dirty_apps (app_id, first_dirty_at, last_dirty_at, requires_reconciliation)
                     VALUES (?1,?2,?2,0)
                     ON CONFLICT(app_id) DO UPDATE SET last_dirty_at=excluded.last_dirty_at",
                    params![app_id.as_str(), Utc::now().timestamp()],
                ).map_err(db_err)?;
            }
        }
        tx.commit().map_err(db_err)
    }

    fn append_mutation(
        tx: &rusqlite::Transaction<'_>,
        mutation: &AppMutationRecord,
    ) -> Result<bool> {
        let provenance_json = mutation
            .provenance
            .as_ref()
            .map(serde_json::to_string)
            .transpose()?;
        let existing_id: Option<String> = tx
            .query_row(
                r#"SELECT mutation_id FROM app_mutation_journal
                   WHERE app_id=?1 AND path=?2 AND kind=?3
                     AND previous_path IS ?4 AND processed_at_ms IS NULL
                   ORDER BY observed_at_ms DESC, mutation_id ASC LIMIT 1"#,
                params![
                    mutation.app_id.as_str(),
                    mutation.path,
                    mutation.kind.as_str(),
                    mutation.previous_path,
                ],
                |row| row.get(0),
            )
            .optional()
            .map_err(db_err)?;

        if let Some(mutation_id) = existing_id {
            bump_capture_generation(tx, &mutation.app_id)?;
            tx.execute(
                r#"UPDATE app_mutation_journal
                   SET observed_at_ms=MAX(observed_at_ms + 1, ?2), session_id=?3, provenance_json=?4
                   WHERE mutation_id=?1 AND processed_at_ms IS NULL"#,
                params![
                    mutation_id,
                    mutation.observed_at.timestamp_millis(),
                    mutation.session_id.map(|id| id.to_string()),
                    provenance_json,
                ],
            )
            .map_err(db_err)?;
            return Ok(false);
        }

        tx.execute(
            r#"INSERT INTO app_mutation_journal (
                   mutation_id, app_id, path, previous_path, kind, observed_at_ms,
                   session_id, provenance_json, processed_at_ms
               ) VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9)
               ON CONFLICT(mutation_id) DO NOTHING"#,
            params![
                mutation.mutation_id.to_string(),
                mutation.app_id.as_str(),
                mutation.path,
                mutation.previous_path,
                mutation.kind.as_str(),
                mutation.observed_at.timestamp_millis(),
                mutation.session_id.map(|id| id.to_string()),
                provenance_json,
                mutation.processed_at.map(|at| at.timestamp_millis()),
            ],
        )
        .map_err(db_err)?;
        let inserted = tx.changes() != 0;
        if inserted {
            bump_capture_generation(tx, &mutation.app_id)?;
        }
        Ok(inserted)
    }

    /// Returns unprocessed mutations oldest-first. A zero limit returns no rows;
    /// larger limits are capped to 10,000 to bound memory use.
    pub fn pending_app_mutations(
        &self,
        app_id: &AppId,
        limit: usize,
    ) -> Result<Vec<AppMutationRecord>> {
        if limit == 0 {
            return Ok(Vec::new());
        }
        self.read_pending_app_mutations(app_id, bounded_limit(limit))
    }

    pub fn pending_app_mutation_batch(
        &self,
        app_id: &AppId,
        limit: usize,
    ) -> Result<(Vec<AppMutationRecord>, bool)> {
        let limit = bounded_limit(limit);
        let mut rows = self.read_pending_app_mutations(app_id, limit + 1)?;
        let overflow = rows.len() > limit as usize;
        if overflow {
            rows.pop();
        }
        Ok((rows, overflow))
    }

    fn read_pending_app_mutations(
        &self,
        app_id: &AppId,
        limit: i64,
    ) -> Result<Vec<AppMutationRecord>> {
        let conn = self.lock()?;
        let mut stmt = conn
            .prepare(
                r#"SELECT mutation_id, app_id, path, previous_path, kind, observed_at_ms,
                          session_id, provenance_json, processed_at_ms
                   FROM app_mutation_journal
                   WHERE app_id=?1 AND processed_at_ms IS NULL
                   ORDER BY observed_at_ms ASC, mutation_id ASC LIMIT ?2"#,
            )
            .map_err(db_err)?;
        let rows = stmt
            .query_map(params![app_id.as_str(), limit], row_to_app_mutation)
            .map_err(db_err)?
            .collect::<std::result::Result<Vec<_>, _>>()
            .map_err(db_err)?;
        Ok(rows)
    }

    /// Exact unprocessed mutation count. Prefer this over scanning with a cap.
    pub fn count_pending_app_mutations(&self, app_id: &AppId) -> Result<u64> {
        let count: i64 = self
            .lock()?
            .query_row(
                r#"SELECT COUNT(*) FROM app_mutation_journal
                   WHERE app_id=?1 AND processed_at_ms IS NULL"#,
                params![app_id.as_str()],
                |row| row.get(0),
            )
            .map_err(db_err)?;
        Ok(nonnegative(count))
    }

    /// Marks the supplied mutations processed in one transaction. Unknown IDs
    /// are ignored; the return value is the number of rows changed.
    pub fn mark_app_mutations_processed(
        &self,
        mutation_ids: &[Uuid],
        processed_at: DateTime<Utc>,
    ) -> Result<usize> {
        let mut conn = self.lock()?;
        let tx = conn.transaction().map_err(db_err)?;
        let mut changed = 0;
        for mutation_id in mutation_ids {
            changed += tx
                .execute(
                    r#"UPDATE app_mutation_journal SET processed_at_ms=?2
                       WHERE mutation_id=?1 AND processed_at_ms IS NULL"#,
                    params![mutation_id.to_string(), processed_at.timestamp_millis()],
                )
                .map_err(db_err)?;
        }
        tx.commit().map_err(db_err)?;
        Ok(changed)
    }

    pub fn prune_processed_app_mutations(&self, before: DateTime<Utc>) -> Result<usize> {
        self.lock()?
            .execute(
                "DELETE FROM app_mutation_journal WHERE processed_at_ms IS NOT NULL AND processed_at_ms < ?1",
                params![before.timestamp_millis()],
            )
            .map_err(db_err)
    }

    /// Acknowledge exactly the mutation versions included in a capture. A write
    /// coalesced into the same row during hashing/upload remains dirty.
    pub fn finish_backup_mutations(
        &self,
        app_id: &AppId,
        mutations: &[AppMutationRecord],
        captured_generation: i64,
    ) -> Result<()> {
        let mut conn = self.lock()?;
        let tx = conn.transaction().map_err(db_err)?;
        for mutation in mutations {
            tx.execute("UPDATE app_mutation_journal SET processed_at_ms=?3 WHERE mutation_id=?1 AND observed_at_ms=?2 AND processed_at_ms IS NULL",
                params![mutation.mutation_id.to_string(), mutation.observed_at.timestamp_millis(), Utc::now().timestamp_millis()]).map_err(db_err)?;
        }
        let pending: bool = tx.query_row("SELECT EXISTS(SELECT 1 FROM app_mutation_journal WHERE app_id=?1 AND processed_at_ms IS NULL)", [app_id.as_str()], |row| row.get(0)).map_err(db_err)?;
        let generation: i64 = tx
            .query_row(
                "SELECT generation FROM capture_generations WHERE app_id=?1",
                [app_id.as_str()],
                |row| row.get(0),
            )
            .optional()
            .map_err(db_err)?
            .unwrap_or(0);
        if generation != captured_generation {
            tx.execute(
                "UPDATE file_state_index SET trust_state='VERIFY_REQUIRED' WHERE app_id=?1",
                [app_id.as_str()],
            )
            .map_err(db_err)?;
        }
        if !pending && generation == captured_generation {
            tx.execute("DELETE FROM dirty_roots WHERE app_id=?1", [app_id.as_str()])
                .map_err(db_err)?;
            tx.execute("DELETE FROM dirty_paths WHERE app_id=?1", [app_id.as_str()])
                .map_err(db_err)?;
            tx.execute("DELETE FROM dirty_apps WHERE app_id=?1", [app_id.as_str()])
                .map_err(db_err)?;
        }
        tx.commit().map_err(db_err)?;
        Ok(())
    }

    /// Marks a root dirty, preserving its first timestamp and incrementing its
    /// mutation count. Reconciliation requirements are sticky until cleared.
    pub fn mark_dirty_root(
        &self,
        app_id: &AppId,
        canonical_root: &str,
        logical_root: Option<&str>,
        requires_reconciliation: bool,
    ) -> Result<()> {
        let now = Utc::now().timestamp_millis();
        let mut conn = self.lock()?;
        let tx = conn.transaction().map_err(db_err)?;
        tx.execute(
            r#"INSERT INTO dirty_roots (
                       app_id, canonical_root, logical_root, first_dirty_at_ms,
                       last_dirty_at_ms, mutation_count, requires_reconciliation
                   ) VALUES (?1,?2,?3,?4,?4,1,?5)
                   ON CONFLICT(app_id, canonical_root) DO UPDATE SET
                       logical_root=COALESCE(excluded.logical_root, dirty_roots.logical_root),
                       last_dirty_at_ms=excluded.last_dirty_at_ms,
                       mutation_count=dirty_roots.mutation_count+1,
                       requires_reconciliation=MAX(
                           dirty_roots.requires_reconciliation,
                           excluded.requires_reconciliation
                       )"#,
            params![
                app_id.as_str(),
                canonical_root,
                logical_root,
                now,
                requires_reconciliation as i64,
            ],
        )
        .map_err(db_err)?;
        bump_capture_generation(&tx, app_id)?;
        if requires_reconciliation {
            tx.execute(
                "UPDATE file_state_index SET trust_state='VERIFY_REQUIRED'
                 WHERE app_id=?1 AND trust_state<>'VERIFY_REQUIRED'",
                [app_id.as_str()],
            )
            .map_err(db_err)?;
        }
        tx.commit().map_err(db_err)?;
        Ok(())
    }

    pub fn list_dirty_roots(&self, app_id: Option<&AppId>) -> Result<Vec<DirtyRootRecord>> {
        let conn = self.lock()?;
        if let Some(app_id) = app_id {
            let mut stmt = conn
                .prepare(
                    r#"SELECT app_id, canonical_root, logical_root, first_dirty_at_ms,
                              last_dirty_at_ms, mutation_count, requires_reconciliation
                       FROM dirty_roots WHERE app_id=?1
                       ORDER BY last_dirty_at_ms ASC, canonical_root ASC"#,
                )
                .map_err(db_err)?;
            let rows = stmt
                .query_map(params![app_id.as_str()], row_to_dirty_root)
                .map_err(db_err)?
                .collect::<std::result::Result<Vec<_>, _>>()
                .map_err(db_err)?;
            return Ok(rows);
        }

        let mut stmt = conn
            .prepare(
                r#"SELECT app_id, canonical_root, logical_root, first_dirty_at_ms,
                          last_dirty_at_ms, mutation_count, requires_reconciliation
                   FROM dirty_roots ORDER BY last_dirty_at_ms ASC, app_id ASC, canonical_root ASC"#,
            )
            .map_err(db_err)?;
        let rows = stmt
            .query_map([], row_to_dirty_root)
            .map_err(db_err)?
            .collect::<std::result::Result<Vec<_>, _>>()
            .map_err(db_err)?;
        Ok(rows)
    }

    pub fn clear_dirty_root(&self, app_id: &AppId, canonical_root: &str) -> Result<bool> {
        let changed = self
            .lock()?
            .execute(
                "DELETE FROM dirty_roots WHERE app_id=?1 AND canonical_root=?2",
                params![app_id.as_str(), canonical_root],
            )
            .map_err(db_err)?;
        Ok(changed != 0)
    }

    pub fn clear_dirty_roots(&self, app_id: &AppId) -> Result<usize> {
        self.lock()?
            .execute(
                "DELETE FROM dirty_roots WHERE app_id=?1",
                params![app_id.as_str()],
            )
            .map_err(db_err)
    }

    pub fn upsert_file_states(&self, states: &[FileStateRecord]) -> Result<()> {
        self.reconcile_file_states(states, false)
    }

    /// Retain verified identity only when observation is continuous. Merge in
    /// the upsert so reconciliation doesn't need a separate lookup per file.
    pub fn reconcile_file_states(
        &self,
        states: &[FileStateRecord],
        preserve_trusted: bool,
    ) -> Result<()> {
        if states.is_empty() {
            return Ok(());
        }
        let mut conn = self.lock()?;
        let tx = conn.transaction().map_err(db_err)?;
        {
            let mut stmt = tx
                .prepare(
                    r#"INSERT INTO file_state_index (
                           app_id, logical_root, relative_path, canonical_path, file_type,
                           size, mtime_ns, inode, mount_id, mode, content_hash, trust_state,
                           last_seen_at_ms, last_hashed_at_ms
                       ) VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14)
                       ON CONFLICT(app_id, logical_root, relative_path) DO UPDATE SET
                           canonical_path=excluded.canonical_path,
                           file_type=excluded.file_type,
                           size=excluded.size,
                           mtime_ns=excluded.mtime_ns,
                           inode=excluded.inode,
                           mount_id=excluded.mount_id,
                           mode=excluded.mode,
                            last_seen_at_ms=excluded.last_seen_at_ms,
                            (content_hash, trust_state, last_hashed_at_ms) = (
                                SELECT
                                    CASE WHEN retain THEN file_state_index.content_hash ELSE excluded.content_hash END,
                                    CASE WHEN retain THEN file_state_index.trust_state ELSE excluded.trust_state END,
                                    CASE WHEN retain THEN file_state_index.last_hashed_at_ms ELSE excluded.last_hashed_at_ms END
                                FROM (SELECT ?15
                                    AND file_state_index.trust_state='TRUSTED'
                                    AND file_state_index.content_hash IS NOT NULL
                                    AND file_state_index.size=excluded.size
                                    AND file_state_index.mtime_ns=excluded.mtime_ns
                                    AND file_state_index.inode IS excluded.inode
                                    AND file_state_index.mount_id IS excluded.mount_id
                                    AND file_state_index.file_type=excluded.file_type
                                    AND file_state_index.mode IS excluded.mode AS retain)
                            )"#,
                )
                .map_err(db_err)?;
            for state in states {
                let size = to_i64(state.size, "file size")?;
                let inode = opt_u64_to_i64(state.inode, "inode")?;
                let mount_id = opt_u64_to_i64(state.mount_id, "mount id")?;
                stmt.execute(params![
                    state.app_id.as_str(),
                    state.logical_root,
                    state.relative_path,
                    state.canonical_path,
                    state.file_type.as_str(),
                    size,
                    state.mtime_ns,
                    inode,
                    mount_id,
                    state.mode.map(i64::from),
                    state.content_hash.as_deref(),
                    state.trust.as_str(),
                    state.last_seen_at.timestamp_millis(),
                    state.last_hashed_at.map(|at| at.timestamp_millis()),
                    preserve_trusted,
                ])
                .map_err(db_err)?;
            }
        }
        tx.commit().map_err(db_err)?;
        Ok(())
    }

    pub fn upsert_file_state(&self, state: &FileStateRecord) -> Result<()> {
        self.upsert_file_states(std::slice::from_ref(state))
    }

    pub fn get_file_state(
        &self,
        app_id: &AppId,
        logical_root: &str,
        relative_path: &str,
    ) -> Result<Option<FileStateRecord>> {
        self.lock()?
            .query_row(
                r#"SELECT app_id, logical_root, relative_path, canonical_path, file_type,
                          size, mtime_ns, inode, mount_id, mode, content_hash, trust_state,
                          last_seen_at_ms, last_hashed_at_ms
                   FROM file_state_index
                   WHERE app_id=?1 AND logical_root=?2 AND relative_path=?3"#,
                params![app_id.as_str(), logical_root, relative_path],
                row_to_file_state,
            )
            .optional()
            .map_err(db_err)
    }

    pub fn list_file_states(
        &self,
        app_id: &AppId,
        logical_root: Option<&str>,
    ) -> Result<Vec<FileStateRecord>> {
        let conn = self.lock()?;
        if let Some(logical_root) = logical_root {
            let mut stmt = conn
                .prepare(
                    r#"SELECT app_id, logical_root, relative_path, canonical_path, file_type,
                              size, mtime_ns, inode, mount_id, mode, content_hash, trust_state,
                              last_seen_at_ms, last_hashed_at_ms
                       FROM file_state_index WHERE app_id=?1 AND logical_root=?2
                       ORDER BY relative_path"#,
                )
                .map_err(db_err)?;
            let rows = stmt
                .query_map(params![app_id.as_str(), logical_root], row_to_file_state)
                .map_err(db_err)?
                .collect::<std::result::Result<Vec<_>, _>>()
                .map_err(db_err)?;
            return Ok(rows);
        }

        let mut stmt = conn
            .prepare(
                r#"SELECT app_id, logical_root, relative_path, canonical_path, file_type,
                          size, mtime_ns, inode, mount_id, mode, content_hash, trust_state,
                          last_seen_at_ms, last_hashed_at_ms
                   FROM file_state_index WHERE app_id=?1
                   ORDER BY logical_root, relative_path"#,
            )
            .map_err(db_err)?;
        let rows = stmt
            .query_map(params![app_id.as_str()], row_to_file_state)
            .map_err(db_err)?
            .collect::<std::result::Result<Vec<_>, _>>()
            .map_err(db_err)?;
        Ok(rows)
    }

    pub fn set_file_state_trust(
        &self,
        app_id: &AppId,
        logical_root: &str,
        relative_path: &str,
        trust: FileStateTrust,
    ) -> Result<bool> {
        let mut conn = self.lock()?;
        let tx = conn.transaction().map_err(db_err)?;
        let changed = tx
            .execute(
                r#"UPDATE file_state_index SET trust_state=?4
                    WHERE app_id=?1 AND logical_root=?2 AND relative_path=?3"#,
                params![app_id.as_str(), logical_root, relative_path, trust.as_str()],
            )
            .map_err(db_err)?;
        if changed != 0 && trust != FileStateTrust::Trusted {
            // Standalone invalidations must also defeat a restore/capture that
            // began before this observation, even without a mutation-journal row.
            bump_capture_generation(&tx, app_id)?;
        }
        tx.commit().map_err(db_err)?;
        Ok(changed != 0)
    }

    pub fn remove_file_state(
        &self,
        app_id: &AppId,
        logical_root: &str,
        relative_path: &str,
    ) -> Result<bool> {
        let changed = self
            .lock()?
            .execute(
                "DELETE FROM file_state_index WHERE app_id=?1 AND logical_root=?2 AND relative_path=?3",
                params![app_id.as_str(), logical_root, relative_path],
            )
            .map_err(db_err)?;
        Ok(changed != 0)
    }

    pub fn remove_file_states<'a>(
        &self,
        app_id: &AppId,
        paths: impl Iterator<Item = (&'a str, &'a str)>,
    ) -> Result<()> {
        let mut conn = self.lock()?;
        let tx = conn.transaction().map_err(db_err)?;
        {
            let mut stmt = tx.prepare_cached(
                "DELETE FROM file_state_index WHERE app_id=?1 AND logical_root=?2 AND relative_path=?3",
            ).map_err(db_err)?;
            for (root, path) in paths {
                stmt.execute(params![app_id.as_str(), root, path])
                    .map_err(db_err)?;
            }
        }
        tx.commit().map_err(db_err)
    }

    pub fn upsert_local_cas_entries(&self, entries: &[LocalCasEntry]) -> Result<()> {
        if entries.is_empty() {
            return Ok(());
        }
        let mut conn = self.lock()?;
        let tx = conn.transaction().map_err(db_err)?;
        {
            let mut stmt = tx
                .prepare(
                    r#"INSERT INTO local_cas_index (
                           object_kind, content_hash, local_path, size, created_at_ms,
                           verified_at_ms, last_accessed_at_ms
                       ) VALUES (?1,?2,?3,?4,?5,?6,?7)
                       ON CONFLICT(object_kind, content_hash) DO UPDATE SET
                           local_path=excluded.local_path,
                           size=excluded.size,
                           verified_at_ms=COALESCE(excluded.verified_at_ms, local_cas_index.verified_at_ms),
                           last_accessed_at_ms=excluded.last_accessed_at_ms"#,
                )
                .map_err(db_err)?;
            for entry in entries {
                stmt.execute(params![
                    entry.object_kind.as_str(),
                    entry.content_hash,
                    entry.local_path,
                    to_i64(entry.size, "CAS object size")?,
                    entry.created_at.timestamp_millis(),
                    entry.verified_at.map(|at| at.timestamp_millis()),
                    entry.last_accessed_at.timestamp_millis(),
                ])
                .map_err(db_err)?;
            }
        }
        tx.commit().map_err(db_err)?;
        Ok(())
    }

    pub fn upsert_local_cas_entry(&self, entry: &LocalCasEntry) -> Result<()> {
        self.upsert_local_cas_entries(std::slice::from_ref(entry))
    }

    pub fn get_local_cas_entry(
        &self,
        object_kind: ContentObjectKind,
        content_hash: &str,
    ) -> Result<Option<LocalCasEntry>> {
        self.lock()?
            .query_row(
                r#"SELECT object_kind, content_hash, local_path, size, created_at_ms,
                          verified_at_ms, last_accessed_at_ms
                   FROM local_cas_index WHERE object_kind=?1 AND content_hash=?2"#,
                params![object_kind.as_str(), content_hash],
                row_to_local_cas,
            )
            .optional()
            .map_err(db_err)
    }

    pub fn touch_local_cas_entry(
        &self,
        object_kind: ContentObjectKind,
        content_hash: &str,
        accessed_at: DateTime<Utc>,
    ) -> Result<bool> {
        let changed = self
            .lock()?
            .execute(
                r#"UPDATE local_cas_index SET last_accessed_at_ms=?3
                   WHERE object_kind=?1 AND content_hash=?2"#,
                params![
                    object_kind.as_str(),
                    content_hash,
                    accessed_at.timestamp_millis()
                ],
            )
            .map_err(db_err)?;
        Ok(changed != 0)
    }

    pub fn remove_local_cas_entry(
        &self,
        object_kind: ContentObjectKind,
        content_hash: &str,
    ) -> Result<bool> {
        let changed = self
            .lock()?
            .execute(
                "DELETE FROM local_cas_index WHERE object_kind=?1 AND content_hash=?2",
                params![object_kind.as_str(), content_hash],
            )
            .map_err(db_err)?;
        Ok(changed != 0)
    }

    pub fn upsert_remote_content_entries(&self, entries: &[RemoteContentEntry]) -> Result<()> {
        self.write_remote_content_entries(entries, false)
    }

    /// Ingest authenticated, immutable cache mappings without renewing their
    /// observation time when the exact PRESENT, non-expiring mapping is already
    /// present. This is NOT a remote freshness observation. A changed pack/path,
    /// payload, size, state or expiration still replaces the mapping normally.
    pub fn ingest_remote_content_entries(&self, entries: &[RemoteContentEntry]) -> Result<()> {
        self.write_remote_content_entries(entries, true)
    }

    fn write_remote_content_entries(
        &self,
        entries: &[RemoteContentEntry],
        cache_ingest: bool,
    ) -> Result<()> {
        if entries.is_empty() {
            return Ok(());
        }
        let mut conn = self.lock()?;
        let tx = conn.transaction().map_err(db_err)?;
        {
            let mut stmt = tx
                .prepare(
                    r#"INSERT INTO remote_content_index (
                           storage_id, object_kind, content_hash, remote_path, size, etag,
                           state, observed_at_ms, expires_at_ms
                       ) VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9)
                       ON CONFLICT(storage_id, object_kind, content_hash) DO UPDATE SET
                           remote_path=excluded.remote_path,
                           size=excluded.size,
                           etag=excluded.etag,
                           state=excluded.state,
                           observed_at_ms=excluded.observed_at_ms,
                            expires_at_ms=excluded.expires_at_ms
                        WHERE remote_content_index.remote_path IS NOT excluded.remote_path
                           OR remote_content_index.size IS NOT excluded.size
                           OR remote_content_index.etag IS NOT excluded.etag
                           OR remote_content_index.state IS NOT excluded.state
                           OR remote_content_index.expires_at_ms IS NOT excluded.expires_at_ms
                           OR (remote_content_index.observed_at_ms IS NOT excluded.observed_at_ms
                               AND NOT (?10 AND excluded.state='PRESENT' AND excluded.expires_at_ms IS NULL))"#,
                )
                .map_err(db_err)?;
            for entry in entries {
                stmt.execute(params![
                    entry.storage_id,
                    entry.object_kind.as_str(),
                    entry.content_hash,
                    entry.remote_path,
                    opt_u64_to_i64(entry.size, "remote object size")?,
                    entry.etag,
                    entry.state.as_str(),
                    entry.observed_at.timestamp_millis(),
                    entry.expires_at.map(|at| at.timestamp_millis()),
                    cache_ingest,
                ])
                .map_err(db_err)?;
            }
        }
        tx.commit().map_err(db_err)?;
        Ok(())
    }

    pub fn upsert_remote_content_entry(&self, entry: &RemoteContentEntry) -> Result<()> {
        self.upsert_remote_content_entries(std::slice::from_ref(entry))
    }

    pub fn list_remote_content_entries(
        &self,
        storage_id: &str,
        object_kind: ContentObjectKind,
    ) -> Result<Vec<RemoteContentEntry>> {
        let conn = self.lock()?;
        let mut stmt = conn
            .prepare(
                r#"SELECT storage_id, object_kind, content_hash, remote_path, size, etag,
                          state, observed_at_ms, expires_at_ms
                   FROM remote_content_index
                   WHERE storage_id=?1 AND object_kind=?2"#,
            )
            .map_err(db_err)?;
        let rows = stmt
            .query_map(
                params![storage_id, object_kind.as_str()],
                crate::persistence::row_to_remote_content,
            )
            .map_err(db_err)?
            .collect::<std::result::Result<Vec<_>, _>>()
            .map_err(db_err)?;
        Ok(rows)
    }

    pub fn get_remote_content_by_hash(
        &self,
        storage_id: &str,
        object_kind: ContentObjectKind,
        content_hash: &str,
    ) -> Result<Option<RemoteContentEntry>> {
        self.lock()?
            .query_row(
                r#"SELECT storage_id, object_kind, content_hash, remote_path, size, etag,
                          state, observed_at_ms, expires_at_ms
                   FROM remote_content_index
                   WHERE storage_id=?1 AND object_kind=?2 AND content_hash=?3"#,
                params![storage_id, object_kind.as_str(), content_hash],
                row_to_remote_content,
            )
            .optional()
            .map_err(db_err)
    }

    /// Indexed, bounded lookups; unrelated repository history is never loaded.
    pub fn remote_content_for_hashes(
        &self,
        storage_id: &str,
        object_kind: ContentObjectKind,
        hashes: &[&str],
    ) -> Result<Vec<RemoteContentEntry>> {
        let conn = self.lock()?;
        let mut output = Vec::new();
        for batch in hashes.chunks(256) {
            let placeholders = (0..batch.len()).map(|_| "?").collect::<Vec<_>>().join(",");
            let sql = format!(
                "SELECT storage_id, object_kind, content_hash, remote_path, size, etag,
                state, observed_at_ms, expires_at_ms FROM remote_content_index
                WHERE storage_id=? AND object_kind=? AND content_hash IN ({placeholders})"
            );
            let mut values = vec![storage_id, object_kind.as_str()];
            values.extend_from_slice(batch);
            let mut stmt = conn.prepare_cached(&sql).map_err(db_err)?;
            output.extend(
                stmt.query_map(rusqlite::params_from_iter(values), row_to_remote_content)
                    .map_err(db_err)?
                    .collect::<std::result::Result<Vec<_>, _>>()
                    .map_err(db_err)?,
            );
        }
        Ok(output)
    }

    pub fn has_remote_content(&self, storage_id: &str, kind: ContentObjectKind) -> Result<bool> {
        self.lock()?.query_row("SELECT EXISTS(SELECT 1 FROM remote_content_index WHERE storage_id=?1 AND object_kind=?2)",
            params![storage_id, kind.as_str()], |row| row.get(0)).map_err(db_err)
    }

    pub fn get_remote_content_by_path(
        &self,
        storage_id: &str,
        remote_path: &str,
    ) -> Result<Option<RemoteContentEntry>> {
        self.lock()?
            .query_row(
                r#"SELECT storage_id, object_kind, content_hash, remote_path, size, etag,
                          state, observed_at_ms, expires_at_ms
                   FROM remote_content_index
                   WHERE storage_id=?1 AND remote_path=?2
                   ORDER BY observed_at_ms DESC LIMIT 1"#,
                params![storage_id, remote_path],
                row_to_remote_content,
            )
            .optional()
            .map_err(db_err)
    }

    pub fn remove_remote_content_entry(
        &self,
        storage_id: &str,
        object_kind: ContentObjectKind,
        content_hash: &str,
    ) -> Result<bool> {
        let changed = self
            .lock()?
            .execute(
                r#"DELETE FROM remote_content_index
                   WHERE storage_id=?1 AND object_kind=?2 AND content_hash=?3"#,
                params![storage_id, object_kind.as_str(), content_hash],
            )
            .map_err(db_err)?;
        Ok(changed != 0)
    }

    /// A repository deletion receipt invalidates every cached chunk in its pack,
    /// including hashes learned by another PC or an older backup generation.
    pub fn invalidate_remote_pack_paths(
        &self,
        storage_id: &str,
        paths: &[String],
    ) -> Result<usize> {
        let mut conn = self.lock()?;
        let tx = conn.transaction().map_err(db_err)?;
        let mut changed = 0;
        {
            let mut statement = tx
                .prepare_cached(
                    "DELETE FROM remote_content_index WHERE storage_id=?1 AND remote_path=?2",
                )
                .map_err(db_err)?;
            for path in paths {
                changed += statement
                    .execute(params![storage_id, path])
                    .map_err(db_err)?;
            }
        }
        tx.commit().map_err(db_err)?;
        Ok(changed)
    }

    /// Upserts the complete journal entry without implicit state transitions.
    pub fn upsert_sync_journal_entry(&self, entry: &SyncJournalEntry) -> Result<()> {
        Self::write_journal_entries(&*self.lock()?, std::slice::from_ref(entry))
    }

    /// Plan a bounded group in one transaction before admitting any transfers.
    pub fn upsert_sync_journal_batch(&self, entries: &[SyncJournalEntry]) -> Result<()> {
        if entries.is_empty() {
            return Ok(());
        }
        let mut conn = self.lock()?;
        let tx = conn.transaction().map_err(db_err)?;
        Self::write_journal_entries(&tx, entries)?;
        tx.commit().map_err(db_err)
    }

    fn write_journal_entries(
        conn: &rusqlite::Connection,
        entries: &[SyncJournalEntry],
    ) -> Result<()> {
        let mut statement = conn
            .prepare_cached(
                r#"INSERT INTO sync_journal_items (
                       operation_id, item_key, item_kind, direction, state, local_path,
                       remote_path, content_hash, size, attempts, bytes_transferred,
                       last_error, created_at_ms, updated_at_ms, started_at_ms,
                       completed_at_ms, next_retry_at_ms, detail_json
                   ) VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,?16,?17,?18)
                   ON CONFLICT(operation_id, item_key) DO UPDATE SET
                       item_kind=excluded.item_kind,
                       direction=excluded.direction,
                       state=excluded.state,
                       local_path=excluded.local_path,
                       remote_path=excluded.remote_path,
                       content_hash=excluded.content_hash,
                       size=excluded.size,
                       attempts=excluded.attempts,
                       bytes_transferred=excluded.bytes_transferred,
                       last_error=excluded.last_error,
                       updated_at_ms=excluded.updated_at_ms,
                       started_at_ms=excluded.started_at_ms,
                       completed_at_ms=excluded.completed_at_ms,
                       next_retry_at_ms=excluded.next_retry_at_ms,
                       detail_json=excluded.detail_json"#,
            )
            .map_err(db_err)?;
        for entry in entries {
            statement
                .execute(params![
                    entry.operation_id.to_string(),
                    entry.item_key,
                    entry.item_kind.as_str(),
                    entry.direction.as_str(),
                    entry.state.as_str(),
                    entry.local_path,
                    entry.remote_path,
                    entry.content_hash,
                    opt_u64_to_i64(entry.size, "sync item size")?,
                    i64::from(entry.attempts),
                    to_i64(entry.bytes_transferred, "transferred byte count")?,
                    entry.last_error,
                    entry.created_at.timestamp_millis(),
                    entry.updated_at.timestamp_millis(),
                    entry.started_at.map(|at| at.timestamp_millis()),
                    entry.completed_at.map(|at| at.timestamp_millis()),
                    entry.next_retry_at.map(|at| at.timestamp_millis()),
                    entry.detail_json.to_string(),
                ])
                .map_err(db_err)?;
        }
        Ok(())
    }

    pub fn get_sync_journal_entry(
        &self,
        operation_id: Uuid,
        item_key: &str,
    ) -> Result<Option<SyncJournalEntry>> {
        self.lock()?
            .query_row(
                &sync_journal_select("WHERE operation_id=?1 AND item_key=?2"),
                params![operation_id.to_string(), item_key],
                row_to_sync_journal_entry,
            )
            .optional()
            .map_err(db_err)
    }

    pub fn list_sync_journal_entries(
        &self,
        operation_id: Uuid,
        state: Option<SyncJournalState>,
    ) -> Result<Vec<SyncJournalEntry>> {
        let conn = self.lock()?;
        if let Some(state) = state {
            let mut stmt = conn
                .prepare(&sync_journal_select(
                    "WHERE operation_id=?1 AND state=?2 ORDER BY created_at_ms, item_key",
                ))
                .map_err(db_err)?;
            let rows = stmt
                .query_map(
                    params![operation_id.to_string(), state.as_str()],
                    row_to_sync_journal_entry,
                )
                .map_err(db_err)?
                .collect::<std::result::Result<Vec<_>, _>>()
                .map_err(db_err)?;
            return Ok(rows);
        }

        let mut stmt = conn
            .prepare(&sync_journal_select(
                "WHERE operation_id=?1 ORDER BY created_at_ms, item_key",
            ))
            .map_err(db_err)?;
        let rows = stmt
            .query_map(params![operation_id.to_string()], row_to_sync_journal_entry)
            .map_err(db_err)?
            .collect::<std::result::Result<Vec<_>, _>>()
            .map_err(db_err)?;
        Ok(rows)
    }

    /// Applies a journal state transition. Attempts increment once when entering
    /// `IN_PROGRESS`; terminal states stamp `completed_at`.
    pub fn set_sync_journal_state(
        &self,
        operation_id: Uuid,
        item_key: &str,
        state: SyncJournalState,
        last_error: Option<&str>,
        next_retry_at: Option<DateTime<Utc>>,
    ) -> Result<bool> {
        let now = Utc::now().timestamp_millis();
        let changed = self
            .lock()?
            .execute(
                r#"UPDATE sync_journal_items SET
                       state=?3,
                       attempts=attempts + CASE
                           WHEN ?3='IN_PROGRESS' AND state<>'IN_PROGRESS' THEN 1 ELSE 0 END,
                       last_error=?4,
                       updated_at_ms=?5,
                       started_at_ms=CASE
                           WHEN ?3='IN_PROGRESS' THEN COALESCE(started_at_ms, ?5)
                           ELSE started_at_ms END,
                       completed_at_ms=CASE
                           WHEN ?6=1 THEN ?5 ELSE NULL END,
                       next_retry_at_ms=?7
                   WHERE operation_id=?1 AND item_key=?2"#,
                params![
                    operation_id.to_string(),
                    item_key,
                    state.as_str(),
                    last_error,
                    now,
                    state.is_terminal() as i64,
                    next_retry_at.map(|at| at.timestamp_millis()),
                ],
            )
            .map_err(db_err)?;
        Ok(changed != 0)
    }

    /// Stores monotonic byte progress for an existing journal item.
    pub fn update_sync_journal_progress(
        &self,
        operation_id: Uuid,
        item_key: &str,
        bytes_transferred: u64,
    ) -> Result<bool> {
        let changed = self
            .lock()?
            .execute(
                r#"UPDATE sync_journal_items
                   SET bytes_transferred=MAX(bytes_transferred, ?3), updated_at_ms=?4
                   WHERE operation_id=?1 AND item_key=?2"#,
                params![
                    operation_id.to_string(),
                    item_key,
                    to_i64(bytes_transferred, "transferred byte count")?,
                    Utc::now().timestamp_millis(),
                ],
            )
            .map_err(db_err)?;
        Ok(changed != 0)
    }

    pub fn sync_journal_completed(&self, operation_id: Uuid, item_key: &str) -> Result<bool> {
        Ok(self
            .get_sync_journal_entry(operation_id, item_key)?
            .is_some_and(|entry| entry.state == SyncJournalState::Completed))
    }

    /// Store progress and bounded credential-free timings together, preserving
    /// other detail fields and monotonic logical byte progress across retries.
    pub fn update_sync_journal_stream_progress(
        &self,
        operation_id: Uuid,
        item_key: &str,
        bytes_transferred: u64,
        diagnostics: &serde_json::Value,
    ) -> Result<bool> {
        let changed = self
            .lock()?
            .execute(
                r#"UPDATE sync_journal_items
               SET bytes_transferred=MAX(bytes_transferred, ?3), updated_at_ms=?4,
                   detail_json=json_set(detail_json, '$.stream', json(?5))
               WHERE operation_id=?1 AND item_key=?2"#,
                params![
                    operation_id.to_string(),
                    item_key,
                    to_i64(bytes_transferred, "transferred byte count")?,
                    Utc::now().timestamp_millis(),
                    serde_json::to_string(diagnostics)?
                ],
            )
            .map_err(db_err)?;
        Ok(changed != 0)
    }

    pub fn start_sync_journal_item(
        &self,
        operation_id: Uuid,
        item_key: &str,
        item_kind: ContentObjectKind,
        direction: SyncDirection,
        local_path: Option<&str>,
        remote_path: Option<&str>,
        size: Option<u64>,
    ) -> Result<()> {
        let db = self.lock()?;
        Self::start_item(
            &db,
            operation_id,
            item_key,
            item_kind,
            direction,
            local_path,
            remote_path,
            size,
        )
    }

    /// Batch a bounded wave of upload intents. Completed receipts can outlive
    /// local ciphertext, so check them before accessing the staging file.
    pub fn start_pack_uploads(
        &self,
        operation_id: Uuid,
        items: &[(&str, &std::path::Path)],
    ) -> Result<Vec<bool>> {
        let mut db = self.lock()?;
        let tx = db.transaction().map_err(db_err)?;
        let mut started = Vec::with_capacity(items.len());
        {
            let mut query = tx
                .prepare_cached(
                    "SELECT state FROM sync_journal_items WHERE operation_id=?1 AND item_key=?2",
                )
                .map_err(db_err)?;
            let id = operation_id.to_string();
            for &(key, path) in items {
                let state: Option<String> = query
                    .query_row(params![id, key], |row| row.get(0))
                    .optional()
                    .map_err(db_err)?;
                if state.as_deref() == Some("COMPLETED") {
                    started.push(false);
                    continue;
                }
                Self::start_item(
                    &tx,
                    operation_id,
                    key,
                    ContentObjectKind::Pack,
                    SyncDirection::Upload,
                    Some(&path.to_string_lossy()),
                    Some(key),
                    Some(std::fs::metadata(path)?.len()),
                )?;
                started.push(true);
            }
        }
        tx.commit().map_err(db_err)?;
        Ok(started)
    }

    #[allow(clippy::too_many_arguments)]
    fn start_item(
        db: &rusqlite::Connection,
        operation_id: Uuid,
        item_key: &str,
        item_kind: ContentObjectKind,
        direction: SyncDirection,
        local_path: Option<&str>,
        remote_path: Option<&str>,
        size: Option<u64>,
    ) -> Result<()> {
        // Never round-trip a stale snapshot over concurrent byte/diagnostic updates.
        let now = Utc::now().timestamp_millis();
        db.prepare_cached(
            r#"INSERT INTO sync_journal_items
                (operation_id,item_key,item_kind,direction,state,local_path,remote_path,size,
                 attempts,bytes_transferred,created_at_ms,updated_at_ms,started_at_ms,detail_json)
               VALUES (?1,?2,?3,?4,'IN_PROGRESS',?5,?6,?7,1,0,?8,?8,?8,'{}')
               ON CONFLICT(operation_id,item_key) DO UPDATE SET
                 item_kind=excluded.item_kind,direction=excluded.direction,
                 local_path=excluded.local_path,remote_path=excluded.remote_path,
                 size=COALESCE(excluded.size,size),state='IN_PROGRESS',
                 attempts=attempts + CASE WHEN state='IN_PROGRESS' THEN 0 ELSE 1 END,
                 started_at_ms=COALESCE(started_at_ms,?8),updated_at_ms=?8,
                 last_error=NULL,next_retry_at_ms=NULL,completed_at_ms=NULL"#,
        )
        .map_err(db_err)?
        .execute(params![
            operation_id.to_string(),
            item_key,
            item_kind.as_str(),
            direction.as_str(),
            local_path,
            remote_path,
            opt_u64_to_i64(size, "sync item size")?,
            now
        ])
        .map_err(db_err)?;
        Ok(())
    }

    /// An indexed subset can end before the pack's true EOF. Publish the
    /// observed size and terminal state atomically after decoder.finish().
    pub fn complete_streamed_pack(&self, operation_id: Uuid, key: &str, bytes: u64) -> Result<()> {
        let changed = self
            .lock()?
            .prepare_cached(
                "UPDATE sync_journal_items SET size=?3,bytes_transferred=MAX(bytes_transferred,?3),
             state='COMPLETED',last_error=NULL,next_retry_at_ms=NULL,updated_at_ms=?4,
             completed_at_ms=COALESCE(completed_at_ms,?4)
             WHERE operation_id=?1 AND item_key=?2 AND item_kind=?5 AND direction=?6",
            )
            .map_err(db_err)?
            .execute(params![
                operation_id.to_string(),
                key,
                to_i64(bytes, "pack bytes")?,
                Utc::now().timestamp_millis(),
                ContentObjectKind::Pack.as_str(),
                SyncDirection::Download.as_str()
            ])
            .map_err(db_err)?;
        if changed != 1 {
            return Err(StateError::Integrity(
                "missing download pack journal entry".into(),
            ));
        }
        Ok(())
    }

    pub fn complete_sync_journal_item(
        &self,
        operation_id: Uuid,
        item_key: &str,
        bytes_transferred: u64,
    ) -> Result<()> {
        self.complete_sync_journal_item_with_transfer(
            operation_id,
            item_key,
            bytes_transferred,
            bytes_transferred,
        )
    }

    pub fn complete_sync_journal_item_reused(
        &self,
        operation_id: Uuid,
        item_key: &str,
        size: u64,
    ) -> Result<()> {
        self.complete_sync_journal_item_with_transfer(operation_id, item_key, size, 0)
    }

    fn complete_sync_journal_item_with_transfer(
        &self,
        operation_id: Uuid,
        item_key: &str,
        size: u64,
        bytes_transferred: u64,
    ) -> Result<()> {
        self.complete_sync_journal_items(
            operation_id,
            &[(item_key.to_owned(), size, bytes_transferred)],
        )?;
        Ok(())
    }

    /// Completion and byte accounting are one durable transaction, including
    /// grouped upload receipts. Repeated callbacks cannot regress prior traffic.
    pub fn complete_sync_journal_items(
        &self,
        operation_id: Uuid,
        entries: &[(String, u64, u64)],
    ) -> Result<()> {
        let mut connection = self.lock()?;
        let transaction = connection.transaction().map_err(db_err)?;
        {
            let mut statement = transaction.prepare_cached("UPDATE sync_journal_items SET size=COALESCE(size, ?3), bytes_transferred=MAX(bytes_transferred, ?4), state='COMPLETED', last_error=NULL, next_retry_at_ms=NULL, updated_at_ms=?5, completed_at_ms=COALESCE(completed_at_ms, ?5) WHERE operation_id=?1 AND item_key=?2").map_err(db_err)?;
            let operation = operation_id.to_string();
            let now = Utc::now().timestamp_millis();
            for (key, size, bytes) in entries {
                statement
                    .execute(params![
                        operation,
                        key,
                        to_i64(*size, "sync size")?,
                        to_i64(*bytes, "sync bytes")?,
                        now
                    ])
                    .map_err(db_err)?;
            }
        }
        transaction.commit().map_err(db_err)
    }

    pub fn update_upload_diagnostics(
        &self,
        operation_id: Uuid,
        keys: &[String],
        attempt: u32,
        diagnostics: &serde_json::Value,
    ) -> Result<()> {
        self.update_upload_diagnostics_batch(operation_id, &[(keys, attempt, diagnostics)])
    }

    /// Coalesced, non-authoritative telemetry for concurrent upload groups.
    /// Completion receipts use their own immediate transaction and are never
    /// delayed by the diagnostic sampling interval.
    pub fn update_upload_diagnostics_batch(
        &self,
        operation_id: Uuid,
        updates: &[(&[String], u32, &serde_json::Value)],
    ) -> Result<()> {
        if updates.is_empty() {
            return Ok(());
        }
        let mut connection = self.lock()?;
        let transaction = connection.transaction().map_err(db_err)?;
        {
            let mut statement = transaction.prepare_cached("UPDATE sync_journal_items SET attempts=CASE WHEN state='COMPLETED' THEN attempts ELSE MAX(attempts, ?3) END, detail_json=json_set(detail_json, '$.upload', json(?4)), updated_at_ms=?5 WHERE operation_id=?1 AND item_key=?2").map_err(db_err)?;
            let operation = operation_id.to_string();
            let now = Utc::now().timestamp_millis();
            for (keys, attempt, diagnostics) in updates {
                let json = serde_json::to_string(diagnostics)?;
                for key in *keys {
                    statement
                        .execute(params![operation, key, attempt, json, now])
                        .map_err(db_err)?;
                }
            }
        }
        transaction.commit().map_err(db_err)
    }

    pub fn delete_sync_journal_entries_for_kind_direction(
        &self,
        operation_id: Uuid,
        kind: ContentObjectKind,
        direction: SyncDirection,
    ) -> Result<usize> {
        self.lock()?
            .execute(
                r#"DELETE FROM sync_journal_items
                   WHERE operation_id=?1 AND item_kind=?2 AND direction=?3"#,
                params![operation_id.to_string(), kind.as_str(), direction.as_str()],
            )
            .map_err(db_err)
    }

    pub fn fail_sync_journal_item(
        &self,
        operation_id: Uuid,
        item_key: &str,
        error: &str,
    ) -> Result<()> {
        self.set_sync_journal_state(
            operation_id,
            item_key,
            SyncJournalState::Failed,
            Some(error),
            None,
        )?;
        Ok(())
    }

    pub fn sync_journal_summary(&self, operation_id: Uuid) -> Result<SyncJournalSummary> {
        self.sync_journal_summary_where(operation_id, None)
    }

    pub fn sync_journal_summary_for_kind(
        &self,
        operation_id: Uuid,
        kind: ContentObjectKind,
    ) -> Result<SyncJournalSummary> {
        self.sync_journal_summary_where(operation_id, Some(kind))
    }

    fn sync_journal_summary_where(
        &self,
        operation_id: Uuid,
        kind: Option<ContentObjectKind>,
    ) -> Result<SyncJournalSummary> {
        let conn = self.lock()?;
        let sql = r#"SELECT
                         COUNT(*),
                         COALESCE(SUM(state='PENDING'), 0),
                         COALESCE(SUM(state='IN_PROGRESS'), 0),
                         COALESCE(SUM(state='RETRY_SCHEDULED'), 0),
                         COALESCE(SUM(state='COMPLETED'), 0),
                         COALESCE(SUM(state='FAILED'), 0),
                         COALESCE(SUM(state='SKIPPED'), 0),
                         COALESCE(SUM(size), 0),
                         COALESCE(SUM(CASE WHEN state='COMPLETED' THEN size ELSE 0 END), 0),
                         COALESCE(SUM(bytes_transferred), 0)
                     FROM sync_journal_items
                     WHERE operation_id=?1 AND (?2 IS NULL OR item_kind=?2)"#;
        conn.query_row(
            sql,
            params![
                operation_id.to_string(),
                kind.map(ContentObjectKind::as_str)
            ],
            |row| {
                Ok(SyncJournalSummary {
                    total_items: nonnegative(row.get(0)?),
                    pending_items: nonnegative(row.get(1)?),
                    in_progress_items: nonnegative(row.get(2)?),
                    retry_scheduled_items: nonnegative(row.get(3)?),
                    completed_items: nonnegative(row.get(4)?),
                    failed_items: nonnegative(row.get(5)?),
                    skipped_items: nonnegative(row.get(6)?),
                    total_bytes: nonnegative(row.get(7)?),
                    completed_bytes: nonnegative(row.get(8)?),
                    bytes_transferred: nonnegative(row.get(9)?),
                })
            },
        )
        .map_err(db_err)
    }

    /// Lists operations newest-updated first. Limits are capped to 10,000.
    pub fn recent_operations(&self, limit: usize) -> Result<Vec<OperationRecord>> {
        if limit == 0 {
            return Ok(Vec::new());
        }
        let conn = self.lock()?;
        let mut stmt = conn
            .prepare(
                r#"SELECT operation_id, kind, app_id, state, created_at, updated_at,
                          last_error, detail_json
                   FROM operations ORDER BY updated_at DESC, created_at DESC LIMIT ?1"#,
            )
            .map_err(db_err)?;
        let mut rows = stmt
            .query_map(params![bounded_limit(limit)], row_to_operation_record)
            .map_err(db_err)?
            .collect::<std::result::Result<Vec<_>, _>>()
            .map_err(db_err)?;
        for operation in &mut rows {
            self.restore_telemetry_details(operation);
        }
        Ok(rows)
    }

    pub fn recent_operations_for_app(
        &self,
        app_id: &AppId,
        limit: usize,
    ) -> Result<Vec<OperationRecord>> {
        if limit == 0 {
            return Ok(Vec::new());
        }
        let conn = self.lock()?;
        let mut stmt = conn
            .prepare(
                r#"SELECT operation_id, kind, app_id, state, created_at, updated_at,
                          last_error, detail_json
                   FROM operations WHERE app_id=?1
                   ORDER BY updated_at DESC, created_at DESC LIMIT ?2"#,
            )
            .map_err(db_err)?;
        let mut rows = stmt
            .query_map(
                params![app_id.as_str(), bounded_limit(limit)],
                row_to_operation_record,
            )
            .map_err(db_err)?
            .collect::<std::result::Result<Vec<_>, _>>()
            .map_err(db_err)?;
        for operation in &mut rows {
            self.restore_telemetry_details(operation);
        }
        Ok(rows)
    }

    /// One consistent telemetry snapshot per tick. Completion receipts
    /// and publication barriers are separate durable transactions.
    pub fn set_transfer_snapshot(
        &self,
        operation_id: Uuid,
        progress: &OperationProgress,
        metrics: &OperationMetrics,
    ) -> Result<()> {
        {
            let mut telemetry = self.telemetry.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(entry) = telemetry.get_mut(&operation_id) {
                entry.log_progress(operation_id, progress);
                entry.progress = Some(progress.clone());
                entry.metrics = Some(metrics.clone());
                return Ok(());
            }
        }
        let progress = serde_json::to_string(progress)?;
        let metrics = serde_json::to_string(metrics)?;
        self.lock()?.execute(
            "INSERT INTO operation_runtime (operation_id,progress_json,metrics_json,updated_at_ms)
             VALUES (?1,?2,?3,?4) ON CONFLICT(operation_id) DO UPDATE SET
             progress_json=excluded.progress_json, metrics_json=excluded.metrics_json,
             updated_at_ms=excluded.updated_at_ms",
            params![operation_id.to_string(),progress,metrics,Utc::now().timestamp_millis()],
        ).map_err(db_err)?;
        Ok(())
    }

    /// Sets or clears generic progress for an existing operation.
    pub fn set_operation_progress(
        &self,
        operation_id: Uuid,
        progress: Option<&OperationProgress>,
    ) -> Result<()> {
        {
            let mut telemetry = self.telemetry.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(entry) = telemetry.get_mut(&operation_id) {
                if let Some(progress) = progress {
                    entry.log_progress(operation_id, progress);
                }
                entry.progress = progress.cloned();
                return Ok(());
            }
        }
        let progress_json = progress.map(serde_json::to_string).transpose()?;
        self.lock()?
            .execute(
                r#"INSERT INTO operation_runtime (operation_id, progress_json, metrics_json, updated_at_ms)
                   VALUES (?1,?2,NULL,?3)
                   ON CONFLICT(operation_id) DO UPDATE SET
                       progress_json=excluded.progress_json,
                       updated_at_ms=excluded.updated_at_ms"#,
                params![
                    operation_id.to_string(),
                    progress_json,
                    Utc::now().timestamp_millis()
                ],
            )
            .map_err(db_err)?;
        Ok(())
    }

    pub fn get_operation_progress(&self, operation_id: Uuid) -> Result<Option<OperationProgress>> {
        if let Some(progress) = self.memory_progress(operation_id) {
            return Ok(progress);
        }
        let json: Option<String> = self
            .lock()?
            .query_row(
                "SELECT progress_json FROM operation_runtime WHERE operation_id=?1",
                params![operation_id.to_string()],
                |row| row.get(0),
            )
            .optional()
            .map_err(db_err)?
            .flatten();
        json.map(|value| serde_json::from_str(&value))
            .transpose()
            .map_err(Into::into)
    }

    /// Replaces the operation's metrics snapshot while preserving progress.
    pub fn set_operation_metrics(
        &self,
        operation_id: Uuid,
        metrics: &OperationMetrics,
    ) -> Result<()> {
        {
            let mut telemetry = self.telemetry.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(entry) = telemetry.get_mut(&operation_id) {
                entry.metrics = Some(metrics.clone());
                return Ok(());
            }
        }
        self.lock()?
            .execute(
                r#"INSERT INTO operation_runtime (operation_id, progress_json, metrics_json, updated_at_ms)
                   VALUES (?1,NULL,?2,?3)
                   ON CONFLICT(operation_id) DO UPDATE SET
                       metrics_json=excluded.metrics_json,
                       updated_at_ms=excluded.updated_at_ms"#,
                params![
                    operation_id.to_string(),
                    serde_json::to_string(metrics)?,
                    Utc::now().timestamp_millis()
                ],
            )
            .map_err(db_err)?;
        Ok(())
    }

    pub fn get_operation_metrics(&self, operation_id: Uuid) -> Result<Option<OperationMetrics>> {
        {
            let telemetry = self.telemetry.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(entry) = telemetry.get(&operation_id) {
                return Ok(entry.metrics.clone());
            }
        }
        let json: Option<String> = self
            .lock()?
            .query_row(
                "SELECT metrics_json FROM operation_runtime WHERE operation_id=?1",
                params![operation_id.to_string()],
                |row| row.get(0),
            )
            .optional()
            .map_err(db_err)?
            .flatten();
        json.map(|value| serde_json::from_str(&value))
            .transpose()
            .map_err(Into::into)
    }
}

fn row_to_app_mutation(row: &rusqlite::Row<'_>) -> rusqlite::Result<AppMutationRecord> {
    let provenance_json: Option<String> = row.get(7)?;
    Ok(AppMutationRecord {
        mutation_id: parse_uuid(row.get(0)?),
        app_id: AppId(row.get(1)?),
        path: row.get(2)?,
        previous_path: row.get(3)?,
        kind: AppMutationKind::parse(&row.get::<_, String>(4)?),
        observed_at: millis_to_dt(row.get(5)?),
        session_id: row.get::<_, Option<String>>(6)?.map(parse_uuid),
        provenance: provenance_json.and_then(|json| serde_json::from_str(&json).ok()),
        processed_at: row.get::<_, Option<i64>>(8)?.map(millis_to_dt),
    })
}

fn row_to_dirty_root(row: &rusqlite::Row<'_>) -> rusqlite::Result<DirtyRootRecord> {
    Ok(DirtyRootRecord {
        app_id: AppId(row.get(0)?),
        canonical_root: row.get(1)?,
        logical_root: row.get(2)?,
        first_dirty_at: millis_to_dt(row.get(3)?),
        last_dirty_at: millis_to_dt(row.get(4)?),
        mutation_count: nonnegative(row.get(5)?),
        requires_reconciliation: row.get::<_, i64>(6)? != 0,
    })
}

fn row_to_file_state(row: &rusqlite::Row<'_>) -> rusqlite::Result<FileStateRecord> {
    Ok(FileStateRecord {
        app_id: AppId(row.get(0)?),
        logical_root: row.get(1)?,
        relative_path: row.get(2)?,
        canonical_path: row.get(3)?,
        file_type: FileType::parse(&row.get::<_, String>(4)?),
        size: nonnegative(row.get(5)?),
        mtime_ns: row.get(6)?,
        inode: row.get::<_, Option<i64>>(7)?.map(nonnegative),
        mount_id: row.get::<_, Option<i64>>(8)?.map(nonnegative),
        mode: row
            .get::<_, Option<i64>>(9)?
            .map(|value| value.max(0) as u32),
        content_hash: row.get(10)?,
        trust: FileStateTrust::parse(&row.get::<_, String>(11)?),
        last_seen_at: millis_to_dt(row.get(12)?),
        last_hashed_at: row.get::<_, Option<i64>>(13)?.map(millis_to_dt),
    })
}

fn row_to_local_cas(row: &rusqlite::Row<'_>) -> rusqlite::Result<LocalCasEntry> {
    Ok(LocalCasEntry {
        object_kind: ContentObjectKind::parse(&row.get::<_, String>(0)?),
        content_hash: row.get(1)?,
        local_path: row.get(2)?,
        size: nonnegative(row.get(3)?),
        created_at: millis_to_dt(row.get(4)?),
        verified_at: row.get::<_, Option<i64>>(5)?.map(millis_to_dt),
        last_accessed_at: millis_to_dt(row.get(6)?),
    })
}

pub(crate) fn row_to_remote_content(
    row: &rusqlite::Row<'_>,
) -> rusqlite::Result<RemoteContentEntry> {
    Ok(RemoteContentEntry {
        storage_id: row.get(0)?,
        object_kind: ContentObjectKind::parse(&row.get::<_, String>(1)?),
        content_hash: row.get(2)?,
        remote_path: row.get(3)?,
        size: row.get::<_, Option<i64>>(4)?.map(nonnegative),
        etag: row.get(5)?,
        state: RemoteContentState::parse(&row.get::<_, String>(6)?),
        observed_at: millis_to_dt(row.get(7)?),
        expires_at: row.get::<_, Option<i64>>(8)?.map(millis_to_dt),
    })
}

fn row_to_sync_journal_entry(row: &rusqlite::Row<'_>) -> rusqlite::Result<SyncJournalEntry> {
    let detail_json: String = row.get(17)?;
    Ok(SyncJournalEntry {
        operation_id: parse_uuid(row.get(0)?),
        item_key: row.get(1)?,
        item_kind: ContentObjectKind::parse(&row.get::<_, String>(2)?),
        direction: SyncDirection::parse(&row.get::<_, String>(3)?),
        state: SyncJournalState::parse(&row.get::<_, String>(4)?),
        local_path: row.get(5)?,
        remote_path: row.get(6)?,
        content_hash: row.get(7)?,
        size: row.get::<_, Option<i64>>(8)?.map(nonnegative),
        attempts: row.get::<_, i64>(9)?.max(0) as u32,
        bytes_transferred: nonnegative(row.get(10)?),
        last_error: row.get(11)?,
        created_at: millis_to_dt(row.get(12)?),
        updated_at: millis_to_dt(row.get(13)?),
        started_at: row.get::<_, Option<i64>>(14)?.map(millis_to_dt),
        completed_at: row.get::<_, Option<i64>>(15)?.map(millis_to_dt),
        next_retry_at: row.get::<_, Option<i64>>(16)?.map(millis_to_dt),
        detail_json: serde_json::from_str(&detail_json).unwrap_or_else(|_| serde_json::json!({})),
    })
}

fn row_to_operation_record(row: &rusqlite::Row<'_>) -> rusqlite::Result<OperationRecord> {
    let detail_json: String = row.get(7)?;
    Ok(OperationRecord {
        operation_id: parse_uuid(row.get(0)?),
        kind: row.get(1)?,
        app_id: row.get::<_, Option<String>>(2)?.map(AppId),
        state: row.get(3)?,
        created_at: seconds_to_dt(row.get(4)?),
        updated_at: seconds_to_dt(row.get(5)?),
        last_error: row.get(6)?,
        detail_json: serde_json::from_str(&detail_json).unwrap_or_else(|_| serde_json::json!({})),
    })
}

fn sync_journal_select(suffix: &str) -> String {
    format!(
        r#"SELECT operation_id, item_key, item_kind, direction, state, local_path,
                  remote_path, content_hash, size, attempts, bytes_transferred,
                  last_error, created_at_ms, updated_at_ms, started_at_ms,
                  completed_at_ms, next_retry_at_ms, detail_json
           FROM sync_journal_items {suffix}"#
    )
}

fn bounded_limit(limit: usize) -> i64 {
    limit.min(10_000) as i64
}

fn to_i64(value: u64, field: &str) -> Result<i64> {
    i64::try_from(value).map_err(|_| StateError::Invalid(format!("{field} exceeds SQLite range")))
}

fn opt_u64_to_i64(value: Option<u64>, field: &str) -> Result<Option<i64>> {
    value.map(|value| to_i64(value, field)).transpose()
}

fn nonnegative(value: i64) -> u64 {
    value.max(0) as u64
}

fn parse_uuid(value: String) -> Uuid {
    Uuid::parse_str(&value).unwrap_or_else(|_| Uuid::nil())
}

fn millis_to_dt(millis: i64) -> DateTime<Utc> {
    Utc.timestamp_millis_opt(millis)
        .single()
        .unwrap_or_else(Utc::now)
}

fn seconds_to_dt(seconds: i64) -> DateTime<Utc> {
    Utc.timestamp_opt(seconds, 0)
        .single()
        .unwrap_or_else(Utc::now)
}

fn db_err(error: rusqlite::Error) -> StateError {
    StateError::Database(error.to_string())
}

#[cfg(test)]
mod tests {
    use chrono::Duration;

    use super::*;

    #[test]
    fn upload_workload_member_lookup_uses_a_covering_session_index() {
        let db = StateDb::open_in_memory().unwrap();
        let plan: String = db
            .lock()
            .unwrap()
            .query_row(
                "EXPLAIN QUERY PLAN SELECT pid FROM session_pids WHERE session_id=?1 ORDER BY pid",
                [Uuid::new_v4().to_string()],
                |row| row.get(3),
            )
            .unwrap();
        assert!(plan.contains("idx_session_pids_session_id"), "{plan}");
        assert!(!plan.contains("USE TEMP B-TREE"), "{plan}");
    }

    #[test]
    fn coalesced_upload_diagnostics_are_atomic_and_do_not_change_completion_receipts() {
        let db = StateDb::open_in_memory().unwrap();
        let operation = Uuid::new_v4();
        let other = Uuid::new_v4();
        for (id, key) in [
            (operation, "packs/a"),
            (operation, "packs/b"),
            (other, "packs/a"),
        ] {
            let mut entry =
                SyncJournalEntry::pending(id, key, ContentObjectKind::Pack, SyncDirection::Upload);
            entry.detail_json = serde_json::json!({"retained": true});
            db.upsert_sync_journal_entry(&entry).unwrap();
        }
        let a = vec!["packs/a".into()];
        let b = vec!["packs/b".into()];
        db.update_upload_diagnostics(operation, &a, 1, &serde_json::json!({"sent_bytes": 10}))
            .unwrap();
        db.complete_sync_journal_items(operation, &[("packs/a".into(), 10, 10)])
            .unwrap();
        let first = serde_json::json!({"group_id": "first", "sent_bytes": 10});
        let second = serde_json::json!({"group_id": "second", "sent_bytes": 7});
        let updates = [(a.as_slice(), 3, &first), (b.as_slice(), 2, &second)];
        db.lock().unwrap().execute_batch("CREATE TRIGGER fail_second_diagnostic BEFORE UPDATE ON sync_journal_items WHEN NEW.item_key='packs/b' BEGIN SELECT RAISE(ABORT, 'fixture interruption'); END;").unwrap();
        assert!(db
            .update_upload_diagnostics_batch(operation, &updates)
            .is_err());
        assert!(db
            .get_sync_journal_entry(operation, "packs/a")
            .unwrap()
            .unwrap()
            .detail_json["upload"]
            .get("group_id")
            .is_none());
        db.lock()
            .unwrap()
            .execute_batch("DROP TRIGGER fail_second_diagnostic;")
            .unwrap();
        db.update_upload_diagnostics_batch(operation, &updates)
            .unwrap();
        let first = db
            .get_sync_journal_entry(operation, "packs/a")
            .unwrap()
            .unwrap();
        assert_eq!(first.state, SyncJournalState::Completed);
        assert_eq!(first.attempts, 1);
        assert_eq!(first.bytes_transferred, 10);
        assert_eq!(first.detail_json["retained"], true);
        assert_eq!(first.detail_json["upload"]["group_id"], "first");
        let second = db
            .get_sync_journal_entry(operation, "packs/b")
            .unwrap()
            .unwrap();
        assert_eq!(second.state, SyncJournalState::Pending);
        assert_eq!(second.attempts, 2);
        assert_eq!(second.bytes_transferred, 0);
        assert_eq!(second.detail_json["upload"]["sent_bytes"], 7);
        assert!(db
            .get_sync_journal_entry(other, "packs/a")
            .unwrap()
            .unwrap()
            .detail_json
            .get("upload")
            .is_none());
    }

    #[test]
    fn grouped_upload_completion_rolls_back_atomically_and_preserves_diagnostics() {
        let db = StateDb::open_in_memory().unwrap();
        let operation = Uuid::new_v4();
        for key in ["packs/a", "packs/b"] {
            let mut entry = SyncJournalEntry::pending(
                operation,
                key,
                ContentObjectKind::Pack,
                SyncDirection::Upload,
            );
            entry.detail_json = serde_json::json!({"retained": true});
            db.upsert_sync_journal_entry(&entry).unwrap();
        }
        db.lock().unwrap().execute_batch("CREATE TRIGGER fail_second_receipt BEFORE UPDATE ON sync_journal_items WHEN NEW.item_key='packs/b' AND NEW.state='COMPLETED' BEGIN SELECT RAISE(ABORT, 'fixture interruption'); END;").unwrap();
        let receipts = vec![("packs/a".into(), 10, 10), ("packs/b".into(), 20, 0)];
        assert!(db
            .complete_sync_journal_items(operation, &receipts)
            .is_err());
        assert!(!db.sync_journal_completed(operation, "packs/a").unwrap());
        assert_eq!(
            db.get_sync_journal_entry(operation, "packs/a")
                .unwrap()
                .unwrap()
                .bytes_transferred,
            0
        );
        db.lock()
            .unwrap()
            .execute_batch("DROP TRIGGER fail_second_receipt;")
            .unwrap();
        db.update_upload_diagnostics(
            operation,
            &["packs/a".into(), "packs/b".into()],
            2,
            &serde_json::json!({"group_id": "fixture", "sent_bytes": 17}),
        )
        .unwrap();
        db.complete_sync_journal_items(operation, &receipts)
            .unwrap();
        db.complete_sync_journal_items(operation, &[("packs/a".into(), 10, 0)])
            .unwrap();
        let a = db
            .get_sync_journal_entry(operation, "packs/a")
            .unwrap()
            .unwrap();
        assert_eq!(a.bytes_transferred, 10);
        assert_eq!(a.attempts, 2);
        assert_eq!(a.detail_json["retained"], true);
        assert_eq!(a.detail_json["upload"]["sent_bytes"], 17);
        assert_eq!(
            db.sync_journal_summary_for_kind(operation, ContentObjectKind::Pack)
                .unwrap()
                .completed_bytes,
            30
        );
    }

    #[test]
    fn captured_mutations_do_not_acknowledge_later_writes_or_observer_gaps() {
        let (db, app_id) = test_db_with_app();
        let mutation =
            AppMutationRecord::new(app_id.clone(), "/home/user/save", AppMutationKind::Modify);
        db.append_app_mutation(&mutation).unwrap();
        db.mark_dirty(&app_id, None, false).unwrap();
        let generation = db.capture_generation(&app_id).unwrap();
        let captured = db.pending_app_mutations(&app_id, 10).unwrap();
        // Even a coalesced observation in the same millisecond must have a new version.
        db.append_app_mutation(&mutation).unwrap();
        db.finish_backup_mutations(&app_id, &captured, generation)
            .unwrap();
        assert_eq!(db.count_pending_app_mutations(&app_id).unwrap(), 1);
        assert_eq!(db.list_dirty_apps().unwrap().len(), 1);
        let captured = db.pending_app_mutations(&app_id, 10).unwrap();
        let generation = db.capture_generation(&app_id).unwrap();
        db.mark_dirty(&app_id, None, true).unwrap();
        db.finish_backup_mutations(&app_id, &captured, generation)
            .unwrap();
        assert_eq!(db.count_pending_app_mutations(&app_id).unwrap(), 0);
        assert!(db.list_dirty_apps().unwrap()[0].requires_reconciliation);
        db.finish_backup_mutations(&app_id, &[], db.capture_generation(&app_id).unwrap())
            .unwrap();
        assert!(db.list_dirty_apps().unwrap().is_empty());
    }
    use crate::schema::MIGRATION_V1;

    fn test_db_with_app() -> (StateDb, AppId) {
        let db = StateDb::open_in_memory().unwrap();
        let app = AppIdentity::new(AppId::steam(42), "Test Game");
        db.upsert_app(&app).unwrap();
        (db, app.app_id)
    }

    #[test]
    fn restoration_does_not_overwrite_a_later_dirty_identity_or_acknowledge_events() {
        let (db, app) = test_db_with_app();
        let canonical = "/home/user/save";
        let association = RestoredPathAssociationInput {
            canonical_path: canonical.into(),
            persistence_class: PersistenceClass::PersistentState,
            semantic_role: SemanticRole::UserState,
        };
        let mut restored = FileStateRecord {
            app_id: app.clone(),
            logical_root: "$HOME".into(),
            relative_path: "save".into(),
            canonical_path: Some(canonical.into()),
            file_type: FileType::File,
            size: 4,
            mtime_ns: 1,
            inode: Some(2),
            mount_id: Some(3),
            mode: Some(0o100600),
            content_hash: Some("verified-restored-hash".into()),
            trust: FileStateTrust::Trusted,
            last_seen_at: Utc::now(),
            last_hashed_at: Some(Utc::now()),
        };
        let generation = db.capture_generation(&app).unwrap();
        let mut newer = restored.clone();
        newer.inode = Some(99);
        newer.content_hash = Some("newer-local-content".into());
        newer.trust = FileStateTrust::Dirty;
        db.upsert_file_state(&newer).unwrap();
        db.append_app_mutation(&AppMutationRecord::new(
            app.clone(),
            canonical,
            AppMutationKind::Modify,
        ))
        .unwrap();
        assert_eq!(
            db.commit_restored_paths(
                &app,
                std::slice::from_ref(&association),
                std::slice::from_ref(&restored),
                Some(generation),
                |_| true
            )
            .unwrap(),
            0
        );
        let stored = db.get_file_state(&app, "$HOME", "save").unwrap().unwrap();
        assert_eq!(stored.trust, FileStateTrust::Dirty);
        assert_eq!(stored.inode, Some(99));
        assert_eq!(stored.content_hash, newer.content_hash);
        assert_eq!(db.count_pending_app_mutations(&app).unwrap(), 1);

        db.upsert_file_state(&restored).unwrap();
        let generation = db.capture_generation(&app).unwrap();
        db.set_file_state_trust(&app, "$HOME", "save", FileStateTrust::VerifyRequired)
            .unwrap();
        assert_eq!(
            db.commit_restored_paths(
                &app,
                std::slice::from_ref(&association),
                std::slice::from_ref(&restored),
                Some(generation),
                |_| true
            )
            .unwrap(),
            0
        );
        assert_eq!(
            db.get_file_state(&app, "$HOME", "save")
                .unwrap()
                .unwrap()
                .trust,
            FileStateTrust::VerifyRequired
        );

        // All paths, associations and states roll back on a malformed later row.
        let before = db.associations_for_app(&app).unwrap().len();
        let other_association = RestoredPathAssociationInput {
            canonical_path: "/home/user/other".into(),
            ..association
        };
        restored.canonical_path = Some(other_association.canonical_path.clone());
        restored.relative_path = "other".into();
        restored.size = u64::MAX;
        let generation = db.capture_generation(&app).unwrap();
        assert!(db
            .commit_restored_paths(
                &app,
                &[other_association],
                &[restored],
                Some(generation),
                |_| true
            )
            .is_err());
        assert_eq!(db.associations_for_app(&app).unwrap().len(), before);
        assert!(db
            .get_path_by_canonical("/home/user/other")
            .unwrap()
            .is_none());
        assert!(db.get_file_state(&app, "$HOME", "other").unwrap().is_none());
    }

    #[test]
    fn mutation_journal_is_idempotent_and_dirty_roots_are_sticky() {
        let (db, app_id) = test_db_with_app();
        let session_id = Uuid::new_v4();
        let mut provenance = Evidence::new(EvidenceKind::DirectCgroupWrite);
        provenance.session_id = Some(session_id);
        let mut mutation = AppMutationRecord::new(
            app_id.clone(),
            "/home/user/.config/game/save.dat",
            AppMutationKind::Modify,
        );
        mutation.session_id = Some(session_id);
        mutation.provenance = Some(provenance);

        assert!(db.append_app_mutation(&mutation).unwrap());
        assert!(!db.append_app_mutation(&mutation).unwrap());
        let pending = db.pending_app_mutations(&app_id, 10).unwrap();
        assert_eq!(pending.len(), 1);
        assert_eq!(db.count_pending_app_mutations(&app_id).unwrap(), 1);
        assert_eq!(pending[0].session_id, Some(session_id));
        assert_eq!(
            pending[0].provenance.as_ref().map(|item| item.kind),
            Some(EvidenceKind::DirectCgroupWrite)
        );

        db.mark_dirty_root(
            &app_id,
            "/home/user/.config/game",
            Some("$XDG_CONFIG_HOME"),
            false,
        )
        .unwrap();
        db.mark_dirty_root(&app_id, "/home/user/.config/game", None, true)
            .unwrap();
        let roots = db.list_dirty_roots(Some(&app_id)).unwrap();
        assert_eq!(roots.len(), 1);
        assert_eq!(roots[0].mutation_count, 2);
        assert_eq!(roots[0].logical_root.as_deref(), Some("$XDG_CONFIG_HOME"));
        assert!(roots[0].requires_reconciliation);

        assert_eq!(
            db.mark_app_mutations_processed(&[mutation.mutation_id], Utc::now())
                .unwrap(),
            1
        );
        assert!(db.pending_app_mutations(&app_id, 10).unwrap().is_empty());
        assert_eq!(db.count_pending_app_mutations(&app_id).unwrap(), 0);
        assert_eq!(
            db.mark_app_mutations_processed(&[mutation.mutation_id], Utc::now())
                .unwrap(),
            0
        );
        assert_eq!(
            db.prune_processed_app_mutations(Utc::now() + Duration::seconds(1))
                .unwrap(),
            1
        );
        assert!(db
            .clear_dirty_root(&app_id, "/home/user/.config/game")
            .unwrap());
    }

    #[test]
    fn distinct_repeated_pending_mutations_are_coalesced_but_processed_work_is_not() {
        let (db, app_id) = test_db_with_app();
        let path = "/home/user/.config/game/save.dat";
        let first = AppMutationRecord::new(app_id.clone(), path, AppMutationKind::Modify);
        let mut second = AppMutationRecord::new(app_id.clone(), path, AppMutationKind::Modify);
        second.observed_at += Duration::milliseconds(1);

        assert!(db.append_app_mutation(&first).unwrap());
        assert!(!db.append_app_mutation(&second).unwrap());
        let pending = db.pending_app_mutations(&app_id, 10).unwrap();
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].mutation_id, first.mutation_id);
        assert_eq!(
            pending[0].observed_at.timestamp_millis(),
            second.observed_at.timestamp_millis()
        );

        assert_eq!(
            db.mark_app_mutations_processed(&[first.mutation_id], Utc::now())
                .unwrap(),
            1
        );
        let third = AppMutationRecord::new(app_id.clone(), path, AppMutationKind::Modify);
        assert!(db.append_app_mutation(&third).unwrap());
        assert_eq!(db.count_pending_app_mutations(&app_id).unwrap(), 1);
    }

    #[test]
    fn file_state_and_content_indexes_roundtrip() {
        let (db, app_id) = test_db_with_app();
        let now = Utc::now();
        let file_state = FileStateRecord {
            app_id: app_id.clone(),
            logical_root: "$XDG_CONFIG_HOME".into(),
            relative_path: "game/save.dat".into(),
            canonical_path: Some("/home/user/.config/game/save.dat".into()),
            file_type: FileType::File,
            size: 128,
            mtime_ns: 99,
            inode: Some(7),
            mount_id: Some(8),
            mode: Some(0o600),
            content_hash: Some("file-hash".into()),
            trust: FileStateTrust::Trusted,
            last_seen_at: now,
            last_hashed_at: Some(now),
        };
        db.upsert_file_state(&file_state).unwrap();
        let stored = db
            .get_file_state(&app_id, "$XDG_CONFIG_HOME", "game/save.dat")
            .unwrap()
            .unwrap();
        assert!(stored.fast_identity_matches(128, 99, Some(7), Some(8)));
        let mut scanned = file_state.clone();
        scanned.trust = FileStateTrust::VerifyRequired;
        scanned.content_hash = None;
        scanned.last_hashed_at = None;
        db.reconcile_file_states(std::slice::from_ref(&scanned), true)
            .unwrap();
        assert!(db
            .get_file_state(&app_id, "$XDG_CONFIG_HOME", "game/save.dat")
            .unwrap()
            .unwrap()
            .fast_identity_matches(128, 99, Some(7), Some(8)));
        assert!(db
            .set_file_state_trust(
                &app_id,
                "$XDG_CONFIG_HOME",
                "game/save.dat",
                FileStateTrust::Dirty,
            )
            .unwrap());
        assert_eq!(
            db.list_file_states(&app_id, Some("$XDG_CONFIG_HOME"))
                .unwrap()[0]
                .trust,
            FileStateTrust::Dirty
        );
        db.reconcile_file_states(std::slice::from_ref(&scanned), true)
            .unwrap();
        assert_eq!(
            db.get_file_state(&app_id, "$XDG_CONFIG_HOME", "game/save.dat")
                .unwrap()
                .unwrap()
                .trust,
            FileStateTrust::VerifyRequired
        );
        db.upsert_file_state(&file_state).unwrap();
        db.reconcile_file_states(&[scanned], false).unwrap();
        assert_eq!(
            db.get_file_state(&app_id, "$XDG_CONFIG_HOME", "game/save.dat")
                .unwrap()
                .unwrap()
                .trust,
            FileStateTrust::VerifyRequired
        );

        let local = LocalCasEntry {
            object_kind: ContentObjectKind::Chunk,
            content_hash: "chunk-hash".into(),
            local_path: "/var/lib/noland/cas/chunk-hash".into(),
            size: 64,
            created_at: now,
            verified_at: Some(now),
            last_accessed_at: now,
        };
        db.upsert_local_cas_entry(&local).unwrap();
        assert_eq!(
            db.get_local_cas_entry(ContentObjectKind::Chunk, "chunk-hash")
                .unwrap()
                .unwrap()
                .size,
            64
        );

        let remote = RemoteContentEntry {
            storage_id: "shared-storage".into(),
            object_kind: ContentObjectKind::Chunk,
            content_hash: "chunk-hash".into(),
            remote_path: "cas/chunks/chunk-hash".into(),
            size: Some(64),
            etag: Some("etag".into()),
            state: RemoteContentState::Present,
            observed_at: now,
            expires_at: Some(now + Duration::minutes(5)),
        };
        db.upsert_remote_content_entry(&remote).unwrap();
        let stored_remote = db
            .get_remote_content_by_hash("shared-storage", ContentObjectKind::Chunk, "chunk-hash")
            .unwrap()
            .unwrap();
        assert_eq!(stored_remote.state, RemoteContentState::Present);
        assert!(stored_remote.is_fresh_at(now));
        assert_eq!(
            db.get_remote_content_by_path("shared-storage", "cas/chunks/chunk-hash")
                .unwrap()
                .unwrap()
                .content_hash,
            "chunk-hash"
        );
    }

    #[test]
    fn stream_diagnostics_preserve_other_detail_and_monotonic_progress() {
        let db = StateDb::open_in_memory().unwrap();
        let operation = Uuid::new_v4();
        let mut entry = SyncJournalEntry::pending(
            operation,
            "packs/test",
            ContentObjectKind::Pack,
            SyncDirection::Download,
        );
        entry.detail_json = serde_json::json!({"retained": 42});
        db.upsert_sync_journal_entry(&entry).unwrap();
        db.update_sync_journal_stream_progress(
            operation,
            "packs/test",
            7,
            &serde_json::json!({"network_wait_us": 10, "consumer_us": 90}),
        )
        .unwrap();
        db.update_sync_journal_stream_progress(
            operation,
            "packs/test",
            3,
            &serde_json::json!({"attempt": 2}),
        )
        .unwrap();
        let stored = db
            .get_sync_journal_entry(operation, "packs/test")
            .unwrap()
            .unwrap();
        assert_eq!(stored.bytes_transferred, 7);
        assert_eq!(stored.detail_json["retained"], 42);
        assert_eq!(stored.detail_json["stream"]["attempt"], 2);
    }

    #[test]
    fn streamed_pack_journal_is_atomic_across_plan_retry_and_real_eof() {
        let db = StateDb::open_in_memory().unwrap();
        let op = Uuid::new_v4();
        let mut entry =
            SyncJournalEntry::pending(op, "pack", ContentObjectKind::Pack, SyncDirection::Download);
        entry.size = Some(5);
        entry.detail_json = serde_json::json!({"stream_plan":{"requested_records":1}});
        let mut invalid = entry.clone();
        invalid.size = Some(u64::MAX);
        assert!(db
            .upsert_sync_journal_batch(&[entry.clone(), invalid])
            .is_err());
        assert!(db.get_sync_journal_entry(op, "pack").unwrap().is_none());
        db.upsert_sync_journal_batch(std::slice::from_ref(&entry))
            .unwrap();
        let start = || {
            db.start_sync_journal_item(
                op,
                "pack",
                ContentObjectKind::Pack,
                SyncDirection::Download,
                None,
                Some("pack"),
                None,
            )
            .unwrap()
        };
        start();
        db.update_sync_journal_progress(op, "pack", 4).unwrap();
        start();
        db.set_sync_journal_state(
            op,
            "pack",
            SyncJournalState::RetryScheduled,
            Some("retry"),
            None,
        )
        .unwrap();
        start();
        let row = db.get_sync_journal_entry(op, "pack").unwrap().unwrap();
        assert_eq!(
            (row.attempts, row.bytes_transferred, row.size),
            (2, 4, Some(5))
        );
        assert_eq!(row.detail_json, entry.detail_json);
        assert!(row.last_error.is_none());
        assert!(db.complete_streamed_pack(op, "missing", 7).is_err());
        db.complete_streamed_pack(op, "pack", 7).unwrap();
        let row = db.get_sync_journal_entry(op, "pack").unwrap().unwrap();
        assert_eq!((row.size, row.bytes_transferred), (Some(7), 7));
        assert!(row.completed_at.is_some());
    }

    #[test]
    fn pack_intents_roll_back_together_and_completed_files_may_be_absent() {
        let db = StateDb::open_in_memory().unwrap();
        let operation = Uuid::new_v4();
        let present = std::env::current_exe().unwrap();
        let missing = present.with_extension(operation.to_string());
        let batch = [("a", present.as_path()), ("b", missing.as_path())];
        assert!(db.start_pack_uploads(operation, &batch).is_err());
        assert!(db.get_sync_journal_entry(operation, "a").unwrap().is_none());
        db.start_pack_uploads(operation, &[("b", &present)])
            .unwrap();
        db.complete_sync_journal_item_reused(operation, "b", present.metadata().unwrap().len())
            .unwrap();
        assert_eq!(
            db.start_pack_uploads(operation, &batch).unwrap(),
            [true, false]
        );
        assert!(db.sync_journal_completed(operation, "b").unwrap());
    }

    #[test]
    fn sync_journal_transitions_track_attempts_and_monotonic_progress() {
        let db = StateDb::open_in_memory().unwrap();
        let operation_id = Uuid::new_v4();
        let mut entry = SyncJournalEntry::pending(
            operation_id,
            "chunk:one",
            ContentObjectKind::Chunk,
            SyncDirection::Upload,
        );
        entry.size = Some(10);
        db.upsert_sync_journal_entry(&entry).unwrap();

        assert!(db
            .set_sync_journal_state(
                operation_id,
                "chunk:one",
                SyncJournalState::InProgress,
                None,
                None,
            )
            .unwrap());
        db.set_sync_journal_state(
            operation_id,
            "chunk:one",
            SyncJournalState::InProgress,
            None,
            None,
        )
        .unwrap();
        db.update_sync_journal_progress(operation_id, "chunk:one", 7)
            .unwrap();
        db.update_sync_journal_progress(operation_id, "chunk:one", 3)
            .unwrap();
        db.set_sync_journal_state(
            operation_id,
            "chunk:one",
            SyncJournalState::Completed,
            None,
            None,
        )
        .unwrap();

        let stored = db
            .get_sync_journal_entry(operation_id, "chunk:one")
            .unwrap()
            .unwrap();
        assert_eq!(stored.attempts, 1);
        assert_eq!(stored.bytes_transferred, 7);
        assert!(stored.started_at.is_some());
        assert!(stored.completed_at.is_some());
        let summary = db.sync_journal_summary(operation_id).unwrap();
        assert_eq!(summary.total_items, 1);
        assert_eq!(summary.completed_items, 1);
        assert_eq!(summary.total_bytes, 10);
        assert_eq!(summary.completed_bytes, 10);
        assert_eq!(summary.bytes_transferred, 7);
    }

    #[test]
    fn remote_cache_ingest_skips_identical_mappings_but_observations_and_new_packs_update() {
        let db = StateDb::open_in_memory().unwrap();
        let mut entry = RemoteContentEntry {
            storage_id: "repository".into(),
            object_kind: ContentObjectKind::Chunk,
            content_hash: "chunk".into(),
            remote_path: "packs/one".into(),
            size: Some(8),
            etag: Some("authenticated-location-one".into()),
            state: RemoteContentState::Present,
            observed_at: Utc::now(),
            expires_at: None,
        };
        // Instrument writes with a DB trigger rather than inferring from time.
        db.lock().unwrap().execute_batch("CREATE TABLE remote_writes (n INTEGER); INSERT INTO remote_writes VALUES (0);
            CREATE TRIGGER count_remote_writes AFTER UPDATE ON remote_content_index BEGIN UPDATE remote_writes SET n=n+1; END;").unwrap();
        let writes = || {
            db.lock()
                .unwrap()
                .query_row("SELECT n FROM remote_writes", [], |row| {
                    row.get::<_, i64>(0)
                })
                .unwrap()
        };
        db.ingest_remote_content_entries(std::slice::from_ref(&entry))
            .unwrap();
        let first_seen = entry.observed_at.timestamp_millis();
        entry.observed_at += Duration::seconds(1);
        db.ingest_remote_content_entries(std::slice::from_ref(&entry))
            .unwrap();
        assert_eq!(writes(), 0);
        assert_eq!(
            db.get_remote_content_by_hash("repository", ContentObjectKind::Chunk, "chunk")
                .unwrap()
                .unwrap()
                .observed_at
                .timestamp_millis(),
            first_seen
        );
        db.upsert_remote_content_entry(&entry).unwrap();
        assert_eq!(writes(), 1);
        db.upsert_remote_content_entry(&entry).unwrap();
        assert_eq!(writes(), 1);
        entry.remote_path = "packs/two".into();
        entry.etag = Some("authenticated-location-two".into());
        db.ingest_remote_content_entries(std::slice::from_ref(&entry))
            .unwrap();
        assert_eq!(writes(), 2);
        assert_eq!(
            db.get_remote_content_by_hash("repository", ContentObjectKind::Chunk, "chunk")
                .unwrap()
                .unwrap()
                .remote_path,
            "packs/two"
        );
        entry.expires_at = Some(entry.observed_at + Duration::minutes(1));
        db.ingest_remote_content_entries(std::slice::from_ref(&entry))
            .unwrap();
        entry.observed_at += Duration::seconds(1);
        db.ingest_remote_content_entries(std::slice::from_ref(&entry))
            .unwrap();
        assert_eq!(writes(), 4); // Expiring observations must renew their timestamp.
        let mut invalid = entry.clone();
        invalid.content_hash = "invalid".into();
        invalid.size = Some(u64::MAX);
        entry.remote_path = "packs/rolled-back".into();
        assert!(db.ingest_remote_content_entries(&[entry, invalid]).is_err());
        assert_eq!(writes(), 4);
        assert_eq!(
            db.get_remote_content_by_hash("repository", ContentObjectKind::Chunk, "chunk")
                .unwrap()
                .unwrap()
                .remote_path,
            "packs/two"
        );
    }

    #[test]
    fn sync_journal_summary_can_filter_packs_and_fill_completed_size() {
        let db = StateDb::open_in_memory().unwrap();
        let operation_id = Uuid::new_v4();
        for (key, kind, bytes) in [
            ("packs/one.pack", ContentObjectKind::Pack, 11),
            ("bundles/index.enc", ContentObjectKind::Other, 7),
        ] {
            let entry = SyncJournalEntry::pending(operation_id, key, kind, SyncDirection::Download);
            db.upsert_sync_journal_entry(&entry).unwrap();
            db.complete_sync_journal_item(operation_id, key, bytes)
                .unwrap();
        }

        let all = db.sync_journal_summary(operation_id).unwrap();
        assert_eq!(all.completed_items, 2);
        assert_eq!(all.total_bytes, 18);
        assert_eq!(all.completed_bytes, 18);
        assert_eq!(all.bytes_transferred, 18);

        let packs = db
            .sync_journal_summary_for_kind(operation_id, ContentObjectKind::Pack)
            .unwrap();
        assert_eq!(packs.total_items, 1);
        assert_eq!(packs.completed_items, 1);
        assert_eq!(packs.total_bytes, 11);
        assert_eq!(packs.completed_bytes, 11);
        assert_eq!(packs.bytes_transferred, 11);
    }

    #[test]
    fn reused_journal_items_complete_without_claiming_network_bytes() {
        let db = StateDb::open_in_memory().unwrap();
        let operation_id = Uuid::new_v4();
        let entry = SyncJournalEntry::pending(
            operation_id,
            "packs/reused.pack",
            ContentObjectKind::Pack,
            SyncDirection::Upload,
        );
        db.upsert_sync_journal_entry(&entry).unwrap();
        db.complete_sync_journal_item_reused(operation_id, "packs/reused.pack", 23)
            .unwrap();

        let summary = db
            .sync_journal_summary_for_kind(operation_id, ContentObjectKind::Pack)
            .unwrap();
        assert_eq!(summary.completed_items, 1);
        assert_eq!(summary.total_bytes, 23);
        assert_eq!(summary.completed_bytes, 23);
        assert_eq!(summary.bytes_transferred, 0);
    }

    #[test]
    fn regenerated_backup_can_clear_only_its_old_pack_upload_journal() {
        let db = StateDb::open_in_memory().unwrap();
        let operation_id = Uuid::new_v4();
        for (key, kind, direction) in [
            (
                "packs/old.pack",
                ContentObjectKind::Pack,
                SyncDirection::Upload,
            ),
            (
                "packs/download.pack",
                ContentObjectKind::Pack,
                SyncDirection::Download,
            ),
            (
                "bundles/index.enc",
                ContentObjectKind::Other,
                SyncDirection::Upload,
            ),
        ] {
            db.upsert_sync_journal_entry(&SyncJournalEntry::pending(
                operation_id,
                key,
                kind,
                direction,
            ))
            .unwrap();
        }

        let removed = db
            .delete_sync_journal_entries_for_kind_direction(
                operation_id,
                ContentObjectKind::Pack,
                SyncDirection::Upload,
            )
            .unwrap();
        assert_eq!(removed, 1);
        let remaining = db.list_sync_journal_entries(operation_id, None).unwrap();
        assert_eq!(remaining.len(), 2);
        assert!(remaining
            .iter()
            .all(|entry| entry.item_key != "packs/old.pack"));
    }

    #[test]
    fn recent_operations_and_runtime_snapshots_roundtrip() {
        let (db, app_id) = test_db_with_app();
        let now = Utc::now();
        let older = OperationRecord {
            operation_id: Uuid::new_v4(),
            kind: "backup".into(),
            app_id: Some(app_id.clone()),
            state: "COMPLETED".into(),
            created_at: now - Duration::seconds(10),
            updated_at: now - Duration::seconds(5),
            last_error: None,
            detail_json: serde_json::json!({}),
        };
        let newer = OperationRecord {
            operation_id: Uuid::new_v4(),
            kind: "restore".into(),
            app_id: Some(app_id.clone()),
            state: "DOWNLOADING".into(),
            created_at: now - Duration::seconds(4),
            updated_at: now,
            last_error: None,
            detail_json: serde_json::json!({}),
        };
        db.upsert_operation(&older).unwrap();
        db.upsert_operation(&newer).unwrap();

        let recent = db.recent_operations(1).unwrap();
        assert_eq!(recent[0].operation_id, newer.operation_id);
        assert_eq!(db.recent_operations_for_app(&app_id, 10).unwrap().len(), 2);

        let mut progress = OperationProgress::new("upload", 4);
        progress.total_units = Some(10);
        progress.unit = Some("chunks".into());
        db.set_operation_progress(newer.operation_id, Some(&progress))
            .unwrap();
        let metrics = OperationMetrics {
            bytes_uploaded: 1024,
            ..OperationMetrics::default()
        };
        db.set_operation_metrics(newer.operation_id, &metrics)
            .unwrap();
        assert_eq!(
            db.get_operation_progress(newer.operation_id)
                .unwrap()
                .unwrap()
                .fraction(),
            Some(0.4)
        );
        assert_eq!(
            db.get_operation_metrics(newer.operation_id)
                .unwrap()
                .unwrap()
                .bytes_uploaded,
            1024
        );

        db.set_operation_progress(newer.operation_id, None).unwrap();
        assert!(db
            .get_operation_progress(newer.operation_id)
            .unwrap()
            .is_none());
        assert!(db
            .get_operation_metrics(newer.operation_id)
            .unwrap()
            .is_some());
    }

    #[test]
    fn version_one_database_upgrades_without_altering_existing_tables() {
        let path = std::env::temp_dir().join(format!("noland-state-db-{}.sqlite", Uuid::new_v4()));
        {
            let conn = rusqlite::Connection::open(&path).unwrap();
            conn.execute_batch(MIGRATION_V1).unwrap();
            conn.execute(
                "INSERT INTO schema_migrations(version, applied_at) VALUES (1, 0)",
                [],
            )
            .unwrap();
        }

        let db = StateDb::open(&path).unwrap();
        let app = AppIdentity::new(AppId::steam(7), "Upgrade Test");
        db.upsert_app(&app).unwrap();
        db.mark_dirty_root(&app.app_id, "/tmp/root", None, false)
            .unwrap();
        assert_eq!(db.list_dirty_roots(Some(&app.app_id)).unwrap().len(), 1);
        drop(db);
        std::fs::remove_file(&path).unwrap();
        let wal_path = path.with_extension("sqlite-wal");
        let shm_path = path.with_extension("sqlite-shm");
        let _ = std::fs::remove_file(wal_path);
        let _ = std::fs::remove_file(shm_path);
    }
}
