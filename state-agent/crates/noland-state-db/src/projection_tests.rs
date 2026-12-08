use super::*;

#[test]
fn projections_are_small_atomic_and_legacy_rows_upgrade_without_changing_results() {
    let db = StateDb::open_in_memory().unwrap();
    let mut op = OperationRecord {
        operation_id: Uuid::new_v4(),
        kind: "backup".into(),
        app_id: Some(AppId("game".into())),
        state: "QUEUED".into(),
        created_at: Utc::now(),
        updated_at: Utc::now(),
        last_error: None,
        detail_json: json!({"mode":"complete_application", "result":"x".repeat(5*1024*1024),
            "retry":{"params":{"app_id":"game","session":{"config_ini":"never expose"}}}}),
    };
    db.upsert_operation(&op).unwrap();
    assert_eq!(db.unfinished_operation_count().unwrap(), 1);
    assert_eq!(
        db.projected_operation(op.operation_id, false)
            .unwrap()
            .unwrap()
            .detail_json,
        json!({})
    );
    let expected = db
        .projected_operation(op.operation_id, true)
        .unwrap()
        .unwrap();
    assert!(expected.detail_json.to_string().len() < 512);
    assert!(!expected.detail_json.to_string().contains("never expose"));
    db.lock()
        .unwrap()
        .execute("DELETE FROM operation_projections", [])
        .unwrap();
    let legacy = db
        .projected_operation(op.operation_id, true)
        .unwrap()
        .unwrap();
    assert_eq!(expected.detail_json, legacy.detail_json);
    assert_eq!(
        db.recent_matching_operations(op.app_id.as_ref(), 10)
            .unwrap()
            .len(),
        1
    );
    op.state = "FAILED".into();
    op.detail_json["mode"] = json!("personal_state");
    db.upsert_operation(&op).unwrap();
    let updated = db
        .projected_operation(op.operation_id, true)
        .unwrap()
        .unwrap();
    assert_eq!(updated.state, "FAILED");
    assert_eq!(db.unfinished_operation_count().unwrap(), 0);
    assert_eq!(updated.detail_json["mode"], "personal_state");
    // Progress must not even deserialize a legacy invalid detail document.
    db.lock()
        .unwrap()
        .execute("UPDATE operations SET detail_json='invalid json'", [])
        .unwrap();
    assert_eq!(
        db.projected_operation(op.operation_id, false)
            .unwrap()
            .unwrap()
            .state,
        "FAILED"
    );
    // Older writers must invalidate cached identity rather than serve stale data.
    db.lock()
        .unwrap()
        .execute(
            "UPDATE operations SET detail_json=?1",
            [json!({"mode":"legacy-updated"}).to_string()],
        )
        .unwrap();
    assert_eq!(
        db.projected_operation(op.operation_id, true)
            .unwrap()
            .unwrap()
            .detail_json["mode"],
        "legacy-updated"
    );
}

#[test]
fn recent_operations_use_ordered_indexes_and_keep_filtering_and_limits() {
    let db = StateDb::open_in_memory().unwrap();
    let game = AppId("game".into());
    let mut ids = Vec::new();
    for (app, created, updated) in [(Some(&game), 1, 20), (None, 2, 30), (Some(&game), 3, 20)] {
        let id = Uuid::new_v4();
        db.upsert_operation(&OperationRecord {
            operation_id: id,
            kind: "backup".into(),
            app_id: app.cloned(),
            state: "QUEUED".into(),
            created_at: Utc.timestamp_opt(created, 0).single().unwrap(),
            updated_at: Utc.timestamp_opt(updated, 0).single().unwrap(),
            last_error: None,
            detail_json: json!({"mode":"complete_application"}),
        })
        .unwrap();
        ids.push(id);
    }
    let recent_ids = |app, limit| {
        db.recent_matching_operations(app, limit)
            .unwrap()
            .into_iter()
            .map(|op| op.operation_id)
            .collect::<Vec<_>>()
    };
    assert_eq!(recent_ids(None, 2), [ids[1], ids[2]]);
    assert_eq!(recent_ids(Some(&game), 2), [ids[2], ids[0]]);
    assert!(recent_ids(Some(&game), 0).is_empty());

    let conn = db.lock().unwrap();
    let assert_index = |sql: &str, args: &[&dyn rusqlite::ToSql], index: &str| {
        let plan = conn
            .prepare(&format!("EXPLAIN QUERY PLAN {sql}"))
            .unwrap()
            .query_map(args, |row| row.get::<_, String>(3))
            .unwrap()
            .collect::<rusqlite::Result<Vec<_>>>()
            .unwrap();
        assert!(plan.iter().any(|line| line.contains(index)), "{plan:?}");
        assert!(
            !plan.iter().any(|line| line.contains("TEMP B-TREE")),
            "{plan:?}"
        );
    };
    assert_index(RECENT_OPERATIONS, &[&2_i64], "idx_operations_recent");
    assert_index(
        RECENT_APP_OPERATIONS,
        &[&game.as_str(), &2_i64],
        "idx_operations_app_recent",
    );
}
