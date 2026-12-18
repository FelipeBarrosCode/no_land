//! A single durable queue for both provisioning backends and interactive tests.
mod ledger;
mod runner;
#[cfg(test)]
mod tests;
use super::{
    app_context::AppContext,
    instance_lifecycle::{ActionAccess, InstanceLifecycleService},
};
use crate::models::app_state::ExecutionBackend;
use ledger::{Attempt, Ledger, Run};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::{
    collections::{HashMap, HashSet},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, LazyLock,
    },
};
use uuid::Uuid;

fn now() -> i64 {
    chrono::Utc::now().timestamp_millis()
}
fn err(e: impl std::fmt::Display) -> String {
    e.to_string()
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Step {
    id: Uuid,
    revision: u64,
    name: String,
    description: String,
    script: String,
    interpreter: String,
    kvm: bool,
    docker: bool,
    enabled: bool,
    root: bool,
    timeout: u32,
    retries: u8,
    stop_on_error: bool,
}
impl Step {
    fn matches(&self, backend: ExecutionBackend) -> bool {
        match backend {
            ExecutionBackend::Kvm => self.kvm,
            ExecutionBackend::Docker => self.docker,
        }
    }
    fn check(&self) -> Result<(), String> {
        if self.name.trim().is_empty()
            || self.name.len() > 160
            || self.description.len() > 4096
            || self.script.trim().is_empty()
            || self.script.len() > 524288
            || self.script.contains('\0')
            || !(1..=86400).contains(&self.timeout)
            || self.retries > 5
            || !(self.kvm || self.docker)
            || !matches!(self.interpreter.as_str(), "bash" | "sh" | "python")
        {
            return Err("Provide a name, script (≤512 KiB), interpreter, backend, timeout (1–86400s) and 0–5 retries.".into());
        }
        Ok(())
    }
}
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Queue {
    pub enabled: bool,
    pub revision: u64,
    pub steps: Vec<Step>,
    retention_days: u32,
}
impl Default for Queue {
    fn default() -> Self {
        Self {
            enabled: false,
            revision: 0,
            steps: vec![],
            retention_days: 30,
        }
    }
}
impl Queue {
    pub fn for_backend(&self, backend: ExecutionBackend) -> Vec<Step> {
        self.steps
            .iter()
            .filter(|s| self.enabled && s.enabled && s.matches(backend))
            .cloned()
            .collect()
    }
    fn prepare(&mut self, old: &Self) -> Result<(), String> {
        if self.revision != old.revision {
            return Err("Queue changed. Reload before saving.".into());
        }
        if !(1..=365).contains(&self.retention_days) {
            return Err("Retention must be 1–365 days.".into());
        }
        let mut ids = HashSet::new();
        for step in &mut self.steps {
            step.script = step.script.replace("\r\n", "\n");
            step.check()?;
            if !ids.insert(step.id) {
                return Err("Duplicate step ID".into());
            }
            step.revision = match old.steps.iter().find(|s| s.id == step.id) {
                Some(s) if s == step => s.revision,
                _ => old.revision + 1,
            };
        }
        self.revision += 1;
        Ok(())
    }
}

struct Active {
    id: String,
    cancel: Arc<AtomicBool>,
}
static ACTIVE: LazyLock<parking_lot::Mutex<HashMap<u64, Active>>> = LazyLock::new(Default::default);
fn active() -> parking_lot::MutexGuard<'static, HashMap<u64, Active>> {
    ACTIVE.lock()
}
pub(super) fn cancel_active(id: u64) {
    if let Some(run) = active().get(&id) {
        run.cancel.store(true, Ordering::SeqCst)
    }
}
static LAST: parking_lot::Mutex<Option<Value>> = parking_lot::Mutex::new(None);
struct Lease(u64);
impl Drop for Lease {
    fn drop(&mut self) {
        active().remove(&self.0);
    }
}

pub async fn automatic(ctx: &AppContext, id: u64) -> Result<(), String> {
    let has_steps = ctx
        .state
        .read()
        .await
        .provisioned_servers
        .iter()
        .any(|s| s.instance_id == id && !s.setup_steps.is_empty());
    if !has_steps {
        return Ok(());
    }
    let result = dispatch(ctx, "automatic", json!({"instance_id":id}), None).await?;
    match result["status"].as_str() {
        Some("succeeded") | None => Ok(()),
        Some(status) => Err(format!(
            "Desktop ready. Custom Setup: {status}. Open Setup history for details."
        )),
    }
}

#[tauri::command]
pub async fn custom_setup(
    window: tauri::WebviewWindow,
    context: tauri::State<'_, AppContext>,
    action: String,
    args: Value,
) -> Result<Value, String> {
    if window.label() != "main" || action == "automatic" {
        return Err("Unavailable outside the main window".into());
    }
    dispatch(&context, &action, args, None).await
}

pub(crate) async fn dispatch(
    ctx: &AppContext,
    action: &str,
    args: Value,
    mcp: Option<&noland_mcp::core::Execution>,
) -> Result<Value, String> {
    let instance = args["instance_id"].as_u64();
    let id = instance.unwrap_or_default();
    if action == "active" && mcp.is_none() {
        return Ok(
            json!({"active":active().iter().map(|(id,a)|json!({"instance":id,"id":a.id})).collect::<Vec<_>>(),"last":LAST.lock().clone()}),
        );
    }
    let queue = ctx.state.read().await.custom_setup.clone();
    let global = instance.is_none();
    if mcp.is_some_and(|e| global && !e.config.all_instances && action != "docs") {
        return Err("Global setup requires access to all instances".into());
    }
    let elevated = mcp.is_none_or(|e| e.config.elevated && args["as_root"] == true);
    match action {
        "docs" => return Ok(json!(include_str!("../../../../docs/machine-reference.md"))),
        "list" => return Ok(json!(queue)),
        "get" => {
            return Ok(json!(queue
                .steps
                .iter()
                .find(|s| args["step_id"] == s.id.to_string())
                .ok_or("Unknown step")?))
        }
        "preview" => {
            return Ok(json!(queue.for_backend(
                serde_json::from_value(args["backend"].clone()).map_err(err)?
            )))
        }
        "save" | "create" | "update" | "delete" | "reorder" | "configure" => {
            let mut next = queue.clone();
            if action != "save" && args["revision"].as_u64() != Some(queue.revision) {
                return Err("List the current queue before editing".into());
            }
            match action {
                "save" => next = serde_json::from_value(args["queue"].clone()).map_err(err)?,
                "configure" => {
                    next.enabled = args["enabled"].as_bool().ok_or("Expected enabled")?
                }
                "create" => {
                    let mut step = args["step"].clone();
                    if !step.is_object() {
                        return Err("Supply a script step".into());
                    }
                    step["id"] = json!(Uuid::new_v4());
                    step["revision"] = json!(0);
                    next.steps.push(serde_json::from_value(step).map_err(err)?);
                    if queue.steps.is_empty() {
                        next.enabled = true;
                    }
                }
                "update" | "delete" => {
                    let key: Uuid = serde_json::from_value(args["step_id"].clone()).map_err(err)?;
                    let pos = next
                        .steps
                        .iter()
                        .position(|s| s.id == key)
                        .ok_or("Step not found")?;
                    if action == "delete" {
                        next.steps.remove(pos);
                    } else {
                        let mut step = args["step"].clone();
                        if !step.is_object() {
                            return Err("Supply a script step".into());
                        }
                        step["id"] = json!(key);
                        step["revision"] = json!(0);
                        next.steps[pos] = serde_json::from_value(step).map_err(err)?;
                    }
                }
                _ => {
                    let ids: Vec<Uuid> =
                        serde_json::from_value(args["ids"].clone()).map_err(err)?;
                    if ids.len() != queue.steps.len() {
                        return Err("Supply every step ID in order".into());
                    }
                    next.steps = ids
                        .iter()
                        .map(|id| {
                            queue
                                .steps
                                .iter()
                                .find(|s| s.id == *id)
                                .cloned()
                                .ok_or("Unknown step")
                        })
                        .collect::<Result<_, _>>()?;
                }
            }
            next.prepare(&queue)?;
            if !elevated && next.steps.iter().chain(&queue.steps).any(|s| s.root) {
                return Err("This queue requires elevated access and as_root=true".into());
            }
            let mut saved = false;
            ctx.update_state(|s| {
                if s.custom_setup == queue {
                    s.custom_setup = next.clone();
                    saved = true
                }
            })
            .await
            .map_err(err)?;
            if !saved {
                return Err("Queue changed. Reload before saving.".into());
            }
            return Ok(json!(next));
        }
        "cancel" => {
            let guard = active();
            let a = guard
                .get(&id)
                .filter(|a| args["run_id"] == a.id)
                .ok_or("No matching active run")?;
            a.cancel.store(true, Ordering::SeqCst);
            return Ok(json!({"cancelling":true}));
        }
        _ => {}
    }
    let db = Ledger::new(ctx)?;
    if action == "history" {
        return db.history(instance, args["before"].as_i64().unwrap_or(i64::MAX));
    }
    if id == 0 {
        return Err("Select a machine".into());
    }
    if action == "logs" {
        return db.logs(
            id,
            args["attempt_id"].as_str().ok_or("Expected attempt_id")?,
            args["after"].as_i64().unwrap_or(0),
        );
    }
    let server = ctx
        .state
        .read()
        .await
        .provisioned_servers
        .iter()
        .find(|s| s.instance_id == id)
        .cloned()
        .ok_or("Machine is no longer registered")?;
    let backend = server.execution_backend.ok_or("Unknown machine backend")?;
    let user = server.desktop_username.unwrap_or_else(|| {
        if backend == ExecutionBackend::Docker {
            "noland-stream".into()
        } else {
            ctx.config.audio_target_user.clone()
        }
    });
    if !(backend == ExecutionBackend::Docker && user == "noland-stream") {
        super::platform_credentials::validate_desktop_username(&user)?;
    }
    if action == "environment" {
        return runner::inspect(ctx, id, backend, &user).await;
    }
    let automatic = action == "automatic";
    if action == "run"
        && (mcp.is_some() || args["step"].is_null())
        && args["revision"].as_u64() != Some(queue.revision)
    {
        return Err("Queue changed. List the queue before running".into());
    }
    let validation = action == "validate";
    let manual_guard = if automatic {
        None
    } else {
        Some(
            InstanceLifecycleService::begin_compatible_action(
                ctx,
                id,
                "custom setup",
                ActionAccess::Exclusive,
            )
            .await
            .map_err(err)?,
        )
    };
    let mut selection = None;
    let mut resume = false;
    let mut run = match action {
        "retry" | "resume" | "skip" => {
            let mut old = db.get(args["run_id"].as_str().ok_or("Expected run_id")?, id)?;
            if old.user != user || old.backend != backend {
                return Err("Desktop identity changed".into());
            }
            if old.status == "running" || old.status == "interrupted" {
                if action != "resume" {
                    return Err("Reconnect to the interrupted attempt first".into());
                }
                resume = old
                    .attempts
                    .last()
                    .is_some_and(|a| matches!(a.status.as_str(), "running" | "interrupted"));
            }
            if let Some(pos) = args["position"].as_u64() {
                let pos = pos as usize;
                if pos >= old.steps.len() || !old.pending(pos) || resume {
                    return Err("Invalid retry position".into());
                }
                if action == "skip" {
                    let a = old
                        .attempts
                        .iter_mut()
                        .rev()
                        .find(|a| a.position == pos)
                        .ok_or("Step not attempted")?;
                    a.status = "skipped".into();
                } else {
                    selection = Some(pos);
                    if args["latest"] == true {
                        old.steps[pos] = queue
                            .steps
                            .iter()
                            .find(|s| s.id == old.steps[pos].id && s.matches(backend))
                            .cloned()
                            .ok_or("No compatible saved revision")?;
                    }
                }
            } else if action == "skip" {
                return Err("Select the step to skip".into());
            }
            old
        }
        "automatic" | "run" | "validate" => {
            let steps = if automatic {
                server.setup_steps
            } else if !args["step"].is_null() {
                let mut v = args["step"].clone();
                if !v.is_object() {
                    return Err("Supply a script step".into());
                }
                if mcp.is_some() || v["id"].is_null() {
                    v["id"] = json!(Uuid::new_v4());
                }
                v["revision"] = json!(0);
                vec![serde_json::from_value(v).map_err(err)?]
            } else if let Some(key) = args["step_id"].as_str() {
                vec![queue
                    .steps
                    .iter()
                    .find(|s| s.id.to_string() == key)
                    .cloned()
                    .ok_or("Unknown step")?]
            } else {
                queue.for_backend(backend)
            };
            Run {
                id: Uuid::new_v4().to_string(),
                instance: id,
                backend,
                user,
                origin: if automatic {
                    "provisioning"
                } else if mcp.is_some() {
                    "mcp"
                } else {
                    "manual"
                }
                .into(),
                created: now(),
                status: "running".into(),
                steps,
                attempts: vec![],
                validate: validation,
                automatic,
            }
        }
        _ => return Err("Unknown Custom Setup action".into()),
    };
    if run.steps.is_empty() {
        return Err("No enabled steps for this backend".into());
    }
    for s in &run.steps {
        s.check()?;
        if !s.matches(backend) {
            return Err("Step targets a different backend".into());
        }
        if s.root && !elevated {
            return Err("Elevated grant and as_root=true required".into());
        }
    }
    let cancel = Arc::new(AtomicBool::new(false));
    {
        let mut guard = active();
        if guard.contains_key(&id) {
            return Err("Another setup is running".into());
        }
        guard.insert(
            id,
            Active {
                id: run.id.clone(),
                cancel: cancel.clone(),
            },
        );
    }
    let lease = Lease(id);
    if let Some(other) = db.unfinished(id)? {
        if other != run.id {
            return Err("An interrupted run needs Resume in Execution history".into());
        }
    }
    run.status = "running".into();
    if matches!(action, "automatic" | "run" | "validate") {
        if !db.insert(&run, queue.retention_days)? {
            return Ok(json!({"alreadyRun":true}));
        }
    } else {
        db.save(&run)?
    }
    let reply = run.summary();
    let context = ctx.clone();
    let token = mcp.map(|e| e.cancelled.clone());
    let work = async move {
        let (_lease, _guard) = (lease, manual_guard);
        let task = runner::execute(&context, &db, &mut run, &cancel, selection, resume);
        tokio::pin!(task);
        let outcome = if let Some(t) = token {
            tokio::select! {result=&mut task=>result,_=t.cancelled()=>{cancel.store(true,Ordering::SeqCst);task.await}}
        } else {
            task.await
        };
        *LAST.lock() = Some(
            json!({"instance":id,"key":Uuid::new_v4(),"status":outcome.as_ref().ok().and_then(|v|v["status"].as_str()).unwrap_or("interrupted"),"error":outcome.as_ref().err()}),
        );
        outcome
    };
    if automatic || mcp.is_some() {
        work.await
    } else {
        tauri::async_runtime::spawn(work);
        Ok(reply)
    }
}
