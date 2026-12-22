// SPDX-License-Identifier: GPL-3.0-only
//! Both command fixtures and persistent jobs feed the same upload supervisor.
use super::*;
use serde_json::Value;

pub(super) enum Event {
    Stats(Value),
    Copied(String),
    Diagnostic(String),
    Draining,
    Finished(Option<RcloneFailure>),
}

pub(super) enum Attempt {
    Command {
        child: ReapedChild,
        lines: tokio::io::Lines<BufReader<tokio::process::ChildStderr>>,
        status: Option<std::process::ExitStatus>,
        eof: bool,
    },
    #[cfg(unix)]
    Job(persistent::Job),
    Failed(Option<RcloneFailure>),
}

impl Attempt {
    pub(super) async fn start(
        storage: &RcloneStorage,
        args: &[String],
        _sizes: &HashMap<String, u64>,
        _completed: &std::collections::HashSet<String>,
    ) -> Result<Self> {
        #[cfg(unix)]
        if let Some(pool) = storage.upload_pool() {
            let expected = _sizes
                .iter()
                .filter(|(k, _)| !_completed.contains(*k))
                .map(|(k, v)| (k.clone(), *v))
                .collect();
            return Ok(
                match persistent::Job::start(pool, storage, args, expected).await {
                    Ok(job) => Self::Job(job),
                    Err(e) => Self::Failed(Some(e)),
                },
            );
        }
        let mut child = storage.spawn_upload_command(args)?;
        storage
            .metrics
            .rclone_invocations
            .fetch_add(1, Ordering::Relaxed);
        let lines = BufReader::new(child.stderr.take().expect("piped stderr")).lines();
        Ok(Self::Command {
            child,
            lines,
            eof: false,
            status: None,
        })
    }

    pub(super) async fn stop(&mut self) -> Result<()> {
        match self {
            Self::Command { child, .. } => kill_and_reap_for_retry(child).await?,
            #[cfg(unix)]
            Self::Job(job) => job.stop().await,
            Self::Failed(_) => {}
        }
        Ok(())
    }

    pub(super) async fn next(&mut self, errors: &str) -> Result<Event> {
        match self {
            Self::Failed(err) => Ok(Event::Finished(err.take())),
            #[cfg(unix)]
            Self::Job(job) => Ok(job
                .next()
                .await
                .unwrap_or_else(|err| Event::Finished(Some(err)))),
            Self::Command {
                child,
                lines,
                status,
                eof,
            } => {
                if *eof {
                    if let Some(exit) = status {
                        return Ok(Event::Finished((!exit.success()).then(|| RcloneFailure {
                            class: classify_remote_error(exit.code(), errors),
                            message: errors.trim().into(),
                        })));
                    }
                }
                tokio::select! {
                    line=lines.next_line(),if !*eof=>{
                        let Some(line)=line? else {*eof=true;return Ok(Event::Draining)};
                        if line.len()>256*1024 {return Err(StateError::Storage("oversized rclone progress record".into()));}
                        if let Ok(mut record)=serde_json::from_str::<Value>(&line) {
                            if record["stats"]["bytes"].is_u64(){return Ok(Event::Stats(record["stats"].take()));}
                            if let Some(key)=upload::copied_object(&record){return Ok(Event::Copied(key.to_owned()));}
                        }
                        Ok(Event::Diagnostic(line))
                    }
                    exit=child.wait(),if status.is_none()=>{
                        *status=Some(exit?);
                        Ok(Event::Draining)
                    }
                }
            }
        }
    }
}
