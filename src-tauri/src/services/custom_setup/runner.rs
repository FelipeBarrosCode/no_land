use super::*;
use base64::{engine::general_purpose::STANDARD, Engine};
use noland_mcp::redaction::Redactor;
use std::{process::Stdio, time::Duration};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

async fn command(
    ctx: &AppContext,
    id: u64,
    backend: ExecutionBackend,
    user: &str,
    root: bool,
) -> Result<tokio::process::Command, String> {
    let mut remote = crate::commands::build_remote_exec_for_instance(ctx, id)
        .await
        .map_err(err)?;
    let docker = backend == ExecutionBackend::Docker;
    if docker {
        remote.ssh_user.clone_from(&ctx.config.ssh_user)
    }
    let prefix = if root {
        if remote.is_root() {
            String::new()
        } else {
            "sudo -n -H -- ".into()
        }
    } else if remote.ssh_user == user || remote.is_root() {
        String::new()
    } else {
        format!("sudo -n -H -u '{user}' -- ")
    };
    let encoded = STANDARD.encode(include_bytes!("../../../scripts/custom_setup.py"));
    let line = format!(
        "{prefix}/usr/bin/python3 -I -B -c \"import base64;exec(base64.b64decode('{encoded}'))\""
    );
    let hosts = ctx.state_store.path().with_file_name(if docker {
        format!("docker-preflight-{id}.known-hosts")
    } else {
        format!("custom-setup-{id}.known-hosts")
    });
    let mut cmd = if docker {
        remote.pinned_automation_command(&line, &hosts)
    } else {
        remote.automation_command(&line, &hosts)
    }
    .map_err(err)?;
    cmd.stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    Ok(cmd)
}
pub(super) async fn inspect(
    ctx: &AppContext,
    id: u64,
    backend: ExecutionBackend,
    user: &str,
) -> Result<Value, String> {
    let mut child = command(ctx, id, backend, user, false)
        .await?
        .spawn()
        .map_err(err)?;
    let input = json!({"inspect":true,"backend":backend,"instance":id,"user":user});
    child
        .stdin
        .take()
        .unwrap()
        .write_all(input.to_string().as_bytes())
        .await
        .map_err(err)?;
    let out = tokio::time::timeout(Duration::from_secs(25), child.wait_with_output())
        .await
        .map_err(|_| "Environment probe timed out")?
        .map_err(err)?;
    serde_json::from_slice(&out.stdout)
        .map_err(|_| "Could not inspect the remote desktop over SSH".into())
}
async fn stream(
    ctx: &AppContext,
    db: &Ledger,
    run: &mut Run,
    cancel: &AtomicBool,
    resume: bool,
    redactor: &Redactor,
) -> Result<(), String> {
    let a = run.attempts.last().unwrap();
    let s = &a.step;
    let mut child = command(
        ctx,
        run.instance,
        run.backend,
        &run.user,
        s.root && !run.validate,
    )
    .await?
    .spawn()
    .map_err(err)?;
    let input = json!({"backend":run.backend,"instance":run.instance,"user":run.user,"run":run.id,"step":s.id,
        "attempt":a.id,"interpreter":s.interpreter,"script":s.script,"timeout":s.timeout,"validate":run.validate,
        "resume":resume,"offset":a.offset,"root":s.root && !run.validate});
    let mut writer = child.stdin.take().unwrap();
    let mut lines = BufReader::new(child.stdout.take().unwrap()).lines();
    writer
        .write_all(format!("{input}\n").as_bytes())
        .await
        .map_err(err)?;
    let mut sent = false;
    let mut check = tokio::time::interval(Duration::from_millis(300));
    loop {
        tokio::select! {
            _=check.tick(),if !sent=>{
                if cancel.load(Ordering::SeqCst) || ctx.quit_rental_cleanup.load(Ordering::SeqCst)
                    || (run.automatic && ctx.cancel_requested.load(Ordering::SeqCst))
                    || InstanceLifecycleService::ensure_not_destroying(run.instance).is_err(){
                    writer.write_all(b"cancel\n").await.map_err(err)?;
                    sent=true;
                }
            }
            line=lines.next_line()=>{
                let raw=line.map_err(err)?.ok_or("SSH disconnected or receipt unavailable. Resume to reconcile before retrying.")?;
                let frame:Value=serde_json::from_str(&raw).map_err(|_|"Unexpected SSH response")?;
                let a=run.attempts.last_mut().unwrap();
                if let Some(status)=frame["status"].as_str(){
                    if !matches!(status,"succeeded"|"failed"|"cancelled"|"timedOut"){return Err("Invalid result".into())}
                    a.status=status.into();
                    if frame["unknown"]==true {a.status="unknown".into()}
                    a.exit_code=frame["exitCode"].as_i64().map(|v|v as i32);
                    a.line=frame["line"].as_u64();
                    if let Some(message)=frame["message"].as_str(){a.message=redactor.text(message)}
                    if status=="succeeded"{a.message.clear()}
                    return Ok(())
                }
                let channel=if frame["stderr"].is_string(){"stderr"}else{"stdout"};
                let text=redactor.text(frame[channel].as_str().ok_or("Invalid log data")?);
                a.offset=frame["offset"].as_u64().ok_or("Missing log cursor")?;
                if channel=="stderr"{a.message=text.lines().last().unwrap_or_default().chars().take(500).collect()}
                db.output(run,channel,&text)?;
            }
        }
    }
}

pub(super) async fn execute(
    ctx: &AppContext,
    db: &Ledger,
    run: &mut Run,
    cancel: &AtomicBool,
    selection: Option<usize>,
    mut resume: bool,
) -> Result<Value, String> {
    let state = ctx.load_state().await;
    let redactor = Redactor::new([
        state.credentials.app_password.clone(),
        state.credentials.vast_api_key.clone(),
        state.credentials.twitch_client_secret.clone(),
        state.ssh.ssh_password.clone(),
        state
            .shared_storage
            .settings
            .backblaze_application_key
            .clone(),
    ]);
    let first = if resume {
        run.attempts.last().unwrap().position
    } else {
        0
    };
    'steps: for position in first..run.steps.len() {
        if !run.pending(position) || selection.is_some_and(|p| p != position) {
            continue;
        }
        let step = run.steps[position].clone();
        for retry in 0..=if run.validate { 0 } else { step.retries } {
            if !resume
                && (cancel.load(Ordering::SeqCst)
                    || ctx.state.read().await.credentials.vast_api_key
                        != state.credentials.vast_api_key
                    || ctx.quit_rental_cleanup.load(Ordering::SeqCst)
                    || (run.automatic && ctx.cancel_requested.load(Ordering::SeqCst)))
            {
                run.status = "cancelled".into();
                break 'steps;
            }
            if !resume {
                run.attempts.push(Attempt {
                    id: Uuid::new_v4().to_string(),
                    step: step.clone(),
                    position,
                    started: now(),
                    finished: None,
                    status: "running".into(),
                    exit_code: None,
                    message: String::new(),
                    line: None,
                    offset: 0,
                });
            }
            db.save(run)?;
            let deadline = Duration::from_secs(u64::from(step.timeout) + 60);
            let result =
                tokio::time::timeout(deadline, stream(ctx, db, run, cancel, resume, &redactor))
                    .await
                    .unwrap_or_else(|_| {
                        Err("No final receipt before deadline. Resume to reconcile.".into())
                    });
            resume = false;
            let a = run.attempts.last_mut().unwrap();
            if let Err(error) = result {
                a.status = "interrupted".into();
                a.message = redactor.text(&error);
                run.status = "interrupted".into();
                break 'steps;
            }
            a.finished = Some(now());
            let status = a.status.clone();
            db.save(run)?;
            if status == "succeeded" {
                continue 'steps;
            }
            if status == "unknown" {
                run.status = "paused".into();
                break 'steps;
            }
            if status == "cancelled" {
                run.status = status;
                break 'steps;
            }
            if retry == step.retries && step.stop_on_error {
                run.status = "paused".into();
                break 'steps;
            }
        }
    }
    if run.status == "running" {
        run.status = if (0..run.steps.len()).any(|i| run.pending(i)) {
            "warnings"
        } else {
            "succeeded"
        }
        .into();
    }
    db.save(run)?;
    Ok(run.summary())
}
