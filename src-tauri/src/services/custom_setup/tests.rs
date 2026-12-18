use super::*;
use crate::services::{app_config::AppConfig, state_store::JsonStateStore};

fn step(name: &str, kvm: bool, docker: bool) -> Step {
    Step {
        id: Uuid::new_v4(),
        revision: 0,
        name: name.into(),
        description: String::new(),
        script: "echo test".into(),
        interpreter: "sh".into(),
        enabled: true,
        kvm,
        docker,
        root: false,
        timeout: 60,
        retries: 0,
        stop_on_error: false,
    }
}
#[test]
fn backend_selection_is_ordered_and_frozen() {
    let mut disabled = step("off", true, true);
    disabled.enabled = false;
    let mut q = Queue {
        enabled: true,
        steps: vec![
            step("first", true, true),
            step("docker", false, true),
            disabled,
            step("kvm", true, false),
        ],
        ..Default::default()
    };
    q.prepare(&Queue::default()).unwrap();
    let frozen = q.for_backend(ExecutionBackend::Kvm);
    let docker = q.for_backend(ExecutionBackend::Docker);
    q.steps.reverse();
    q.steps[0].name = "edited".into();
    q.enabled = false;
    assert!(q.for_backend(ExecutionBackend::Kvm).is_empty());
    assert_eq!(
        frozen.iter().map(|s| s.name.as_str()).collect::<Vec<_>>(),
        ["first", "kvm"]
    );
    assert_eq!(
        docker.iter().map(|s| s.name.as_str()).collect::<Vec<_>>(),
        ["first", "docker"]
    );
}

#[tokio::test]
async fn queue_updates_are_durable_and_reject_stale_edits() {
    let dir = tempfile::tempdir().unwrap();
    let store = Arc::new(JsonStateStore::new(
        dir.path().join("state.json"),
        crate::models::app_state::STATE_SCHEMA_VERSION,
    ));
    let ctx = AppContext::new(AppConfig::default(), store, Default::default());
    let args = json!({"revision":0,"step":step("original",true,false)});
    let saved = dispatch(&ctx, "create", args.clone(), None).await.unwrap();
    assert!(dispatch(&ctx, "create", args, None).await.is_err());
    assert!(
        dispatch(&ctx, "reorder", json!({"revision":1,"ids":[]}), None)
            .await
            .is_err()
    );
    assert_eq!(
        ctx.state_store
            .load_state()
            .await
            .unwrap()
            .custom_setup
            .steps
            .len(),
        1
    );
    assert_eq!(saved["steps"][0]["revision"], 1);
}

#[test]
fn ledger_guards_against_replay_and_cross_instance_log_reads() {
    let dir = tempfile::tempdir().unwrap();
    let store = Arc::new(JsonStateStore::new(dir.path().join("state.json"), 6));
    let ctx = AppContext::new(AppConfig::default(), store, Default::default());
    let db = Ledger::new(&ctx).unwrap();
    let mut run = Run {
        id: "first".into(),
        instance: 42,
        backend: ExecutionBackend::Kvm,
        user: "player".into(),
        origin: "provisioning".into(),
        created: now(),
        status: "running".into(),
        steps: vec![step("test", true, true)],
        attempts: vec![],
        validate: false,
        automatic: true,
    };
    assert!(db.insert(&run, 30).unwrap());
    let mut replay = run.clone();
    replay.id = "second".into();
    assert!(!db.insert(&replay, 30).unwrap());
    assert_eq!(db.unfinished(42).unwrap().as_deref(), Some("first"));
    run.attempts.push(Attempt {
        id: "a".into(),
        step: run.steps[0].clone(),
        position: 0,
        started: now(),
        finished: None,
        status: "running".into(),
        exit_code: None,
        message: String::new(),
        line: None,
        offset: 12,
    });
    db.output(&run, "stderr", "diagnostic").unwrap();
    assert_eq!(db.logs(42, "a", 0).unwrap()[0]["text"], "diagnostic");
    assert_eq!(db.logs(43, "a", 0).unwrap(), json!([]));
    assert_eq!(db.get("first", 42).unwrap().attempts[0].offset, 12);
    assert_eq!(
        db.history(None, i64::MAX).unwrap()[0]["status"],
        "interrupted"
    );
    run.attempts[0].status = "succeeded".into();
    run.status = "succeeded".into();
    db.save(&run).unwrap();
    assert!(!db.get("first", 42).unwrap().pending(0));
    assert!(!db.insert(&replay, 30).unwrap());
}
