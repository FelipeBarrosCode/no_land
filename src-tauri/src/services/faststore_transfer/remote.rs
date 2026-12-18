use std::{path::PathBuf, process::Stdio, time::Duration};

use serde::Deserialize;
use serde_json::{json, Value};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

use crate::services::{
    app_context::AppContext,
    instance_lifecycle::{ActionAccess, InstanceLifecycleService},
    remote_exec::RemoteExec,
};

use super::{
    authorize, lower_hex, signed_target, RemoteTransferDirection, Result, TransferError,
    TransferStats, TransferTestRequest, MAX_BYTES,
};

const HELPER: &str = include_str!("../../../scripts/faststore-remote-transfer.py");
const REPLY_LIMIT: usize = 8192;

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum Reply<T> {
    Ok(T),
    Error(TransferError),
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Source {
    size_bytes: u64,
    sha256: String,
}

fn valid_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 255
        && !name.starts_with('.')
        && !name
            .chars()
            .any(|c| c.is_control() || matches!(c, '/' | '\\'))
}

pub(super) async fn transfer(
    context: &AppContext,
    instance_id: u64,
    account_id: &str,
    device_id: &str,
    direction: RemoteTransferDirection,
    file_name: &str,
) -> Result<TransferStats> {
    if !valid_name(file_name) {
        return Err(TransferError::BadFile);
    }
    let _action = InstanceLifecycleService::begin_compatible_action(
        context,
        instance_id,
        "FastStore file test",
        ActionAccess::StorageTransfer,
    )
    .await
    .map_err(|_| TransferError::Busy)?;
    let target = Target::connect(context, instance_id).await?;
    match direction {
        RemoteTransferDirection::Upload => {
            let source: Source = target
                .call(json!({"action": "inspect", "name": file_name}))
                .await?;
            if !(1..=MAX_BYTES).contains(&source.size_bytes) || !lower_hex(&source.sha256, 64) {
                return Err(TransferError::BadFile);
            }
            let response = authorize(
                account_id,
                device_id,
                TransferTestRequest::Upload {
                    size_bytes: source.size_bytes,
                    sha256: source.sha256.clone(),
                },
            )
            .await?;
            let url = signed_target(response, account_id, true).await?;
            let report: TransferStats = target
                .call(json!({
                    "action": "upload",
                    "name": file_name,
                    "url": url.as_str(),
                    "sizeBytes": source.size_bytes,
                    "sha256": source.sha256,
                }))
                .await
                .map_err(|error| match error {
                    TransferError::RemoteUnavailable => TransferError::UploadUnconfirmed,
                    other => other,
                })?;
            if report.size_bytes != source.size_bytes
                || report.sha256 != source.sha256
                || report.elapsed_ms == 0
            {
                return Err(TransferError::UploadUnconfirmed);
            }
            Ok(report)
        }
        RemoteTransferDirection::Download => {
            let response = authorize(account_id, device_id, TransferTestRequest::Download).await?;
            let url = signed_target(response, account_id, false).await?;
            let report: TransferStats = target
                .call(json!({"action": "download", "name": file_name, "url": url.as_str()}))
                .await?;
            if !(1..=MAX_BYTES).contains(&report.size_bytes)
                || !lower_hex(&report.sha256, 64)
                || report.elapsed_ms == 0
            {
                return Err(TransferError::Integrity);
            }
            Ok(report)
        }
    }
}

struct Target {
    remote: RemoteExec,
    known_hosts: PathBuf,
    desktop_user: String,
    docker: bool,
}

impl Target {
    async fn connect(context: &AppContext, instance_id: u64) -> Result<Self> {
        let docker = crate::services::docker_play::is_docker(context, instance_id)
            .await
            .map_err(|_| TransferError::RemoteUnavailable)?;
        let app_data = context
            .state_store
            .path()
            .parent()
            .ok_or(TransferError::RemoteUnavailable)?;
        let saved_desktop_user = context
            .load_state()
            .await
            .provisioned_servers
            .into_iter()
            .find(|server| server.instance_id == instance_id)
            .and_then(|server| server.desktop_username);
        let (remote, known_hosts, desktop_user) = if docker {
            let remote =
                crate::services::shared_storage::docker_upload::remote(context, instance_id)
                    .await
                    .map_err(|_| TransferError::RemoteUnavailable)?;
            let known_hosts = app_data.join(format!("docker-preflight-{instance_id}.known-hosts"));
            (
                remote,
                known_hosts,
                saved_desktop_user.unwrap_or_else(|| "noland-stream".to_owned()),
            )
        } else {
            let remote = crate::commands::build_remote_exec_for_instance(context, instance_id)
                .await
                .map_err(|_| TransferError::RemoteUnavailable)?;
            let directory = app_data.join("faststore-known-hosts");
            noland_mcp::core::private_directory(&directory)
                .map_err(|_| TransferError::RemoteUnavailable)?;
            (
                remote,
                directory.join(instance_id.to_string()),
                saved_desktop_user.unwrap_or_else(|| context.config.audio_target_user.clone()),
            )
        };
        Ok(Self {
            remote,
            known_hosts,
            desktop_user,
            docker,
        })
    }

    async fn call<T: serde::de::DeserializeOwned>(&self, request: Value) -> Result<T> {
        let quote = |value: &str| format!("'{}'", value.replace('\'', "'\"'\"'"));
        let prefix = if self.remote.ssh_user == self.desktop_user {
            String::new()
        } else {
            format!("sudo -n -H -u {} -- ", quote(&self.desktop_user))
        };
        let line = format!("{prefix}/usr/bin/python3 -I -c {}", quote(HELPER));
        let mut command = if self.docker {
            self.remote
                .pinned_automation_command(&line, &self.known_hosts)
        } else {
            self.remote.automation_command(&line, &self.known_hosts)
        }
        .map_err(|_| TransferError::RemoteUnavailable)?;
        command
            .kill_on_drop(true)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        // Only the scoped, short-lived URL crosses SSH, on stdin. Never forward
        // the account token, or surface SSH/HTTP output containing the URL.
        let mut input = serde_json::to_vec(&request).map_err(|_| TransferError::Unavailable)?;
        drop(request);
        let output = tokio::time::timeout(Duration::from_secs(255), async {
            let mut child = command.spawn()?;
            let mut stdin = child.stdin.take().expect("piped SSH stdin");
            let written = stdin.write_all(&input).await;
            input.fill(0);
            written?;
            drop(stdin);

            let mut output = Vec::new();
            child
                .stdout
                .take()
                .expect("piped SSH stdout")
                .take((REPLY_LIMIT + 1) as u64)
                .read_to_end(&mut output)
                .await?;
            if output.len() <= REPLY_LIMIT && child.wait().await?.success() {
                Ok(Some(output))
            } else {
                Ok::<_, std::io::Error>(None)
            }
        })
        .await
        .ok()
        .and_then(std::result::Result::ok)
        .flatten()
        .ok_or(TransferError::RemoteUnavailable)?;
        match serde_json::from_slice(&output).map_err(|_| TransferError::RemoteUnavailable)? {
            Reply::Ok(result) => Ok(result),
            Reply::Error(error) => Err(error),
        }
    }
}
