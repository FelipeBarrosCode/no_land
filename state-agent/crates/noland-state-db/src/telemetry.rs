//! Optional process-local telemetry. Recovery state remains in SQLite.
use noland_state_core::*;
use serde_json::{Map, Value};
use uuid::Uuid;

use crate::StateDb;

#[derive(Default)]
pub(crate) struct Telemetry {
    last_log: Option<std::time::Instant>,
    pub progress: Option<OperationProgress>,
    pub metrics: Option<OperationMetrics>,
    pub details: Map<String, Value>,
}

impl Telemetry {
    pub(crate) fn log_progress(&mut self, id: Uuid, progress: &OperationProgress) {
        let phase_changed = self.progress.as_ref().map(|old| &old.phase) != Some(&progress.phase);
        if phase_changed || self.last_log.is_none_or(|at| at.elapsed().as_secs() >= 5) {
            tracing::info!(
                operation_id = %id,
                phase = %progress.phase,
                completed_units = progress.completed_units,
                total_units = ?progress.total_units,
                bytes_uploaded = self.metrics.as_ref().map_or(0, |metrics| metrics.bytes_uploaded),
                bytes_downloaded = self.metrics.as_ref().map_or(0, |metrics| metrics.bytes_downloaded),
                "storage operation progress"
            );
            self.last_log = Some(std::time::Instant::now());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn transfer_analytics_opt_in_controls_sqlite_without_losing_live_progress() {
        let root = std::env::temp_dir().join(format!("telemetry-{}", Uuid::new_v4()));
        let path = root.join("state.db");
        let db = StateDb::open(&path).unwrap();
        for persist in [false, true] {
            let id = Uuid::new_v4();
            let record = OperationRecord {
                operation_id: id,
                kind: "backup".into(),
                app_id: None,
                state: "RUNNING".into(),
                created_at: chrono::Utc::now(),
                updated_at: chrono::Utc::now(),
                last_error: None,
                detail_json: serde_json::json!({
                    "persist_analytics": persist,
                    "metrics": {"bytes_uploaded": 42},
                    "streaming_pipeline": {"elapsed_ms": 10},
                    "completion": {"durable": true}
                }),
            };
            db.upsert_operation(&record).unwrap();
            let progress = OperationProgress::new("uploading", 42);
            let metrics = OperationMetrics {
                bytes_uploaded: 42,
                ..Default::default()
            };
            // Holding the SQLite writer must not block memory-only telemetry.
            let writer = (!persist).then(|| db.lock().unwrap());
            db.set_operation_progress(id, Some(&progress)).unwrap();
            db.set_operation_metrics(id, &metrics).unwrap();
            assert_eq!(
                db.get_operation_progress(id)
                    .unwrap()
                    .unwrap()
                    .completed_units,
                42
            );
            drop(writer);
            assert_eq!(
                db.operation_monitoring_snapshot(id)
                    .unwrap()
                    .unwrap()
                    .progress
                    .unwrap()
                    .completed_units,
                42
            );
            let conn = db.lock().unwrap();
            let count: i64 = conn
                .query_row(
                    "SELECT COUNT(*) FROM operation_runtime WHERE operation_id=?1",
                    [id.to_string()],
                    |row| row.get(0),
                )
                .unwrap();
            assert_eq!(count, i64::from(persist));
            let raw: String = conn
                .query_row(
                    "SELECT detail_json FROM operations WHERE operation_id=?1",
                    [id.to_string()],
                    |row| row.get(0),
                )
                .unwrap();
            let stored: Value = serde_json::from_str(&raw).unwrap();
            assert_eq!(stored.get("metrics").is_some(), persist);
            assert_eq!(stored.get("streaming_pipeline").is_some(), persist);
            assert_eq!(stored["completion"]["durable"], true);
            drop(conn);
            let reopened = StateDb::open(&path).unwrap();
            assert_eq!(
                reopened.get_operation_metrics(id).unwrap().is_some(),
                persist
            );
            reopened
                .set_operation_progress(id, Some(&progress))
                .unwrap();
            let count: i64 = reopened
                .lock()
                .unwrap()
                .query_row(
                    "SELECT COUNT(*) FROM operation_runtime WHERE operation_id=?1",
                    [id.to_string()],
                    |row| row.get(0),
                )
                .unwrap();
            assert_eq!(
                count,
                i64::from(persist),
                "preference survives agent restart"
            );
        }
        drop(db);
        std::fs::remove_dir_all(root).unwrap();
    }
}

impl StateDb {
    pub(crate) fn load_telemetry_preferences(&self) -> Result<()> {
        let conn = self.lock()?;
        let mut statement = conn.prepare(
            "SELECT operation_id FROM operations WHERE json_extract(detail_json, '$.persist_analytics') = 0",
        ).map_err(|e| StateError::Database(e.to_string()))?;
        let ids = statement
            .query_map([], |row| row.get::<_, String>(0))
            .map_err(|e| StateError::Database(e.to_string()))?;
        let mut telemetry = self.telemetry.lock().unwrap_or_else(|e| e.into_inner());
        for id in ids {
            let id = id.map_err(|e| StateError::Database(e.to_string()))?;
            if let Ok(id) = Uuid::parse_str(&id) {
                telemetry.insert(id, Telemetry::default());
            }
        }
        Ok(())
    }

    pub(crate) fn telemetry_details(&self, op: &OperationRecord) -> Value {
        let mut telemetry = self.telemetry.lock().unwrap_or_else(|e| e.into_inner());
        if op.detail_json["persist_analytics"] == false || telemetry.contains_key(&op.operation_id)
        {
            let entry = telemetry.entry(op.operation_id).or_default();
            let mut detail = op.detail_json.clone();
            if let Some(fields) = detail.as_object_mut() {
                fields.insert("persist_analytics".into(), Value::Bool(false));
                for key in [
                    "metrics",
                    "pipeline",
                    "streaming_pipeline",
                    "finalization",
                    "transfer_plan",
                    "catalog",
                    "remote_metadata",
                    "restore_startup",
                    "remote_index_cache_us",
                    "post_commit_cache_us",
                    "previous_attempt_diagnostics",
                    "deletion",
                ] {
                    if let Some(value) = fields.remove(key) {
                        entry.details.insert(key.into(), value);
                    }
                }
            }
            detail
        } else {
            op.detail_json.clone()
        }
    }

    pub(crate) fn restore_telemetry_details(&self, op: &mut OperationRecord) {
        let telemetry = self.telemetry.lock().unwrap_or_else(|e| e.into_inner());
        if let (Some(entry), Some(fields)) = (
            telemetry.get(&op.operation_id),
            op.detail_json.as_object_mut(),
        ) {
            fields.extend(entry.details.clone());
        }
    }

    pub(crate) fn memory_progress(&self, id: Uuid) -> Option<Option<OperationProgress>> {
        self.telemetry
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&id)
            .map(|entry| entry.progress.clone())
    }
}
