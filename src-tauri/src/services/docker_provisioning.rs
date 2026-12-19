//! Package and streaming artifact installation for an owned Docker rental.
use std::{path::Path, process::Stdio, time::Duration};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

#[path = "docker_provisioning_artifacts.rs"]
pub(super) mod artifacts;
#[path = "docker_provisioning_jobs.rs"]
pub(crate) mod jobs;
use artifacts::{Artifact, RentalArch};
use base64::{engine::general_purpose::STANDARD, Engine};

use tokio::io::{AsyncReadExt, AsyncWriteExt};

use super::{provisioning::measure, remote_exec::RemoteExec, vast_api::VastApiClient};
use crate::{
    errors::{AppError, AppResult},
    models::{app_state::ExecutionBackend, vast::VastInstance},
    moonlight::composition::MoonlightManager,
};

const PROVIDER_TIMEOUT: Duration = Duration::from_secs(10);
// The remote Apt update and install have independent deadlines totaling at most 175 seconds.
const SSH_TIMEOUT: Duration = Duration::from_secs(220);
const MAX_OUTPUT: u64 = 4096;
const PREPARE_TOOLS: &str =
    include_str!("../../../streaming-images/vast-docker/prepare-native-tools.sh");
const INSTALL_COMPATIBILITY_RUNTIME: &str =
    include_str!("../../../streaming-images/vast-docker/install-proot-next.py");
const COMPATIBILITY_RUNTIME_TIMEOUT: Duration = Duration::from_secs(150);
const INSTALL_ARTIFACT: &str =
    include_str!("../../../streaming-images/vast-docker/install-streaming-artifact.sh");
const SUNSHINE_STARTUP: &str =
    include_str!("../../../streaming-images/vast-docker/startup-sunshine-x11.py");
const INSTALL_DEFAULT_APPS: &str =
    include_str!("../../../streaming-images/vast-docker/install-default-apps.py");
const INSTALL_SHARED_STORAGE: &str =
    include_str!("../../../scripts/runtime/install-container-storage.py");
const DEFAULT_APPS_TIMEOUT: Duration = Duration::from_secs(1530);

const ARTIFACT_UPLOAD_TIMEOUT: Duration = Duration::from_secs(330);
const ARTIFACT_INSTALL_TIMEOUT: Duration = Duration::from_secs(300);
const ARTIFACT_UPLOAD_ATTEMPTS: usize = 3;
const DESKTOP_CONFIGURATION_ATTEMPTS: usize = 3;
const SCRIPT: &str = r#"
set -f
export LC_ALL=C
if [ ! -f /.dockerenv ] && [ ! -f /run/.containerenv ]; then
    printf 'NOLAND_DOCKER_SETUP_V1 %s not_container\n' "$1"
    exit 0
fi
printf 'NOLAND_DOCKER_SETUP_V1 %s %s\n' "$1" "$(prepare_native_tools)"
"#;

#[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) enum ProvisionStage {
    VerifyRental,
    WaitForSsh,
    PrepareContainer,
    InstallCompatibilityRuntime,
    PrepareNvidia,
    UploadSunshine,
    InstallSunshine,
    UploadRelay,
    InstallRelay,
    ConfigureDesktop,
    StartSunshine,
    StartRelay,
    PairMoonlight,
    CustomSetup,
    Complete,
    InstallDefaultApps,
    InstallSharedStorage,
    InstallAppRuntime,
    SelectRentalArtifacts,
}

async fn run(job: &jobs::Run, moonlight: &MoonlightManager) -> AppResult<()> {
    let context = &job.context;
    let snapshot = &job.initial;
    let instance_id = job.instance_id;
    let desktop_username = snapshot
        .provisioned_servers
        .iter()
        .find(|server| server.instance_id == instance_id)
        .and_then(|server| server.desktop_username.as_deref())
        .unwrap_or("noland-stream");
    super::platform_credentials::validate_desktop_username(desktop_username)
        .map_err(AppError::InvalidInput)?;
    let instance = job
        .stage(ProvisionStage::VerifyRental, async {
            // Validate the local client before spending time changing the rental.
            artifacts::read_desktop_relay().await?;
            wait_for_rental(job).await
        })
        .await?;
    let key = &snapshot.ssh.private_key_path;
    let data_dir = context
        .state_store
        .path()
        .parent()
        .ok_or_else(|| AppError::State("App data is unavailable".into()))?;
    let known_hosts = data_dir.join(format!("docker-preflight-{instance_id}.known-hosts"));
    let remote = RemoteExec {
        ssh_user: context.config.ssh_user.clone(),
        ssh_host: instance.ssh_host.clone(),
        ssh_port: instance.ssh_port,
        private_key_path: key.clone(),
        ssh_password: String::new(),
    };
    let architecture = job
        .stage(
            ProvisionStage::WaitForSsh,
            wait_for_ssh(job, &remote, &known_hosts),
        )
        .await?;
    job.update(|snapshot| snapshot.rental_architecture = Some(architecture))
        .await?;
    let (sunshine, relay, storage, proot, runtime) = job
        .stage(ProvisionStage::SelectRentalArtifacts, async {
            let sunshine = artifacts::read(artifacts::Kind::Sunshine, architecture).await?;
            let relay = artifacts::read(artifacts::Kind::Relay, architecture).await?;
            let storage = artifacts::read_state_agent(architecture).await?;
            let proot = artifacts::read_built_artifact(architecture, "proot").await?;
            let runtime = if architecture == RentalArch::X86_64 {
                let companion =
                    artifacts::read_built_artifact(architecture, "noland-runtime").await?;
                let audit = artifacts::read_built_artifact(architecture, "proot-audit").await?;
                let binaries = companion
                    .as_ref()
                    .zip(audit.as_ref())
                    .map(|(companion, audit)| (companion.bytes.as_slice(), audit.bytes.as_slice()));
                if !cfg!(debug_assertions) && binaries.is_none() {
                    return Err(AppError::Provisioning(
                        "The desktop installer is missing the bundled Docker runtime companion or PRoot audit binary.".into(),
                    ));
                }
                let bytes = super::runtime_manager::docker_source_bundle(binaries)?;
                Some(Artifact {
                    digest: hex::encode(Sha256::digest(&bytes)),
                    bytes,
                })
            } else {
                // The private Ubuntu image and portable app profile are currently x86-64.
                None
            };
            Ok((sunshine, relay, storage, proot, runtime))
        })
        .await?;
    job.stage(ProvisionStage::PrepareContainer, async {
        let nonce = uuid::Uuid::new_v4().simple().to_string();
        let script = format!("{PREPARE_TOOLS}\n{SCRIPT}");
        let command_line = format!(
            "sh -c '{}' noland-setup {nonce}",
            script.replace('\'', "'\\''")
        );
        let mut command = remote.automation_command(&command_line, &known_hosts)?;
        command
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        tokio::time::timeout(SSH_TIMEOUT, async {
            let mut child = command
                .spawn()
                .map_err(|_| AppError::Command("Could not start managed SSH".into()))?;
            let stdout = child.stdout.take().ok_or_else(invalid_report)?;
            let stderr = child.stderr.take().ok_or_else(invalid_report)?;
            let (buffer, diagnostics) =
                tokio::try_join!(read_ssh_output(stdout), read_ssh_output(stderr))?;
            let status = child.wait().await.map_err(|_| invalid_report())?;
            if !status.success() {
                return Err(AppError::Provisioning(
                    ssh_failure_hint(&diagnostics).into(),
                ));
            }
            parse_setup_result(&buffer, &nonce)
        })
        .await
        .map_err(|_| AppError::Timeout("Docker package setup timed out".into()))??;
        Ok(())
    })
    .await?;
    job.stage(ProvisionStage::InstallCompatibilityRuntime, async {
        job.check_boundary().await?;
        install_compatibility_runtime(&remote, &known_hosts, instance_id, proot).await
    })
    .await?;
    job.stage(ProvisionStage::PrepareNvidia, async {
    // Vast, not the container, owns the driver. Do not run the VM repair/reboot path.
    run_scoped_step(&remote, &known_hosts, instance_id, "NOLAND_NVIDIA_RUNTIME_V1", r#"
        if timeout 7s nvidia-smi --query-gpu=driver_version --format=csv,noheader >/dev/null 2>&1; then
            printf 'NOLAND_NVIDIA_RUNTIME_V1 %s started\n' "$1"
        else
            printf 'NOLAND_NVIDIA_RUNTIME_V1 %s unavailable\n' "$1"
        fi
    "#, Duration::from_secs(22)).await
    }).await?;
    // Provision authorization permits uploading verified local artifacts. The
    // package step above establishes the per-rental SSH host pin.
    let sunshine = job
        .stage(ProvisionStage::UploadSunshine, async {
            job.check_authorization().await?;
            upload_artifact(
                &remote,
                &known_hosts,
                instance_id,
                "sunshine",
                sunshine,
                job,
            )
            .await
        })
        .await?;
    job.stage(ProvisionStage::InstallSunshine, async {
        job.check_authorization().await?;
        measure(
            "docker_install_sunshine",
            install_artifact(&remote, &known_hosts, instance_id, sunshine),
        )
        .await
    })
    .await?;
    let relay = job
        .stage(ProvisionStage::UploadRelay, async {
            job.check_authorization().await?;
            upload_artifact(&remote, &known_hosts, instance_id, "relay", relay, job).await
        })
        .await?;
    job.stage(ProvisionStage::InstallRelay, async {
        job.check_authorization().await?;
        measure(
            "docker_install_relay",
            install_artifact(&remote, &known_hosts, instance_id, relay),
        )
        .await
    })
    .await?;
    let (configuration, edid) = job
        .stage(ProvisionStage::ConfigureDesktop, async {
            // Reuse the KVM encoder/quality policy, but the container adapter enforces
            // loopback-only services, allocation-scoped NVIDIA Xorg and XTEST input.
            let sunshine = super::sunshine::SunshineService {
                defaults: context.config.sunshine.clone(),
            };
            let configuration = STANDARD.encode(sunshine.render_config("nvfbc", ""));
            // Normalize to base64 before putting EDID into the fixed SSH command; the
            // remote adapter also validates every EDID block and checksum before use.
            let edid = STANDARD
                .decode(snapshot.sunshine.headless_edid_base64.trim())
                .map_err(|_| {
                    AppError::InvalidInput(
                        "The saved display EDID is invalid. Regenerate it in Settings.".into(),
                    )
                })?;
            if edid.is_empty() {
                return Err(AppError::InvalidInput(
                    "Save a display EDID in Settings before provisioning the NVIDIA desktop."
                        .into(),
                ));
            }
            let edid = STANDARD.encode(edid);
            job.check_authorization().await?;
            run_desktop_configuration_step(
                job,
                &remote,
                &known_hosts,
                instance_id,
                "NOLAND_SUNSHINE_STARTUP_V1",
                &desktop_command(&configuration, &edid, "replace-configure", desktop_username),
                Duration::from_secs(115),
            )
            .await?;
            Ok((configuration, edid))
        })
        .await?;
    job.stage(ProvisionStage::InstallSharedStorage, async {
        job.check_authorization().await?;
        // Keep the rental's pinned SSH transport and allocation check for the
        // helper, including when the state-agent artifact is already installed.
        let helper = format!(
            r#"if ready=$(python3 -I -B - <<'NOLAND_RCLONE_PY'
{}
NOLAND_RCLONE_PY
) && [ "$ready" = RCLONE_READY ]; then
    printf 'NOLAND_RCLONE_V1 %s started\n' "$nonce"
else
    printf 'NOLAND_RCLONE_V1 %s rclone_failed\n' "$nonce"
    exit 1
fi"#,
            super::shared_storage::RCLONE_INSTALLER
        );
        run_scoped_step(
            &remote,
            &known_hosts,
            instance_id,
            "NOLAND_RCLONE_V1",
            &helper,
            Duration::from_secs(240),
        )
        .await?;
        job.check_authorization().await?;
        let uploaded = upload_artifact(
            &remote,
            &known_hosts,
            instance_id,
            "state-agent",
            storage,
            job,
        )
        .await?;
        job.check_authorization().await?;
        measure(
            "docker_install_shared_storage",
            install_artifact(&remote, &known_hosts, instance_id, uploaded),
        )
        .await
    })
    .await?;
    job.stage(ProvisionStage::StartSunshine, async {
        let startup = desktop_command(&configuration, &edid, "replace-start", desktop_username);
        run_scoped_step(
            &remote,
            &known_hosts,
            instance_id,
            "NOLAND_SUNSHINE_STARTUP_V1",
            &startup,
            Duration::from_secs(230),
        )
        .await
    })
    .await?;
    if let Some(runtime) = runtime {
        job.stage(ProvisionStage::InstallAppRuntime, async {
            job.check_authorization().await?;
            let uploaded = upload_artifact(
                &remote,
                &known_hosts,
                instance_id,
                "runtime-sources",
                runtime,
                job,
            )
            .await?;
            job.check_authorization().await?;
            measure(
                "docker_install_app_runtime",
                install_artifact(&remote, &known_hosts, instance_id, uploaded),
            )
            .await
        })
        .await?;
        job.stage(ProvisionStage::InstallDefaultApps, async {
            job.check_authorization().await?;
            let script = format!(
                "timeout --kill-after=5s 1500s python3 -I -B - \"$1\" \
                 <<'NOLAND_DEFAULT_APPS_PY'\n{INSTALL_DEFAULT_APPS}\nNOLAND_DEFAULT_APPS_PY"
            );
            run_scoped_step(
                &remote,
                &known_hosts,
                instance_id,
                "NOLAND_DEFAULT_APPS_V1",
                &script,
                DEFAULT_APPS_TIMEOUT,
            )
            .await
            .map_err(|error| match error {
                AppError::Timeout(message) => {
                    AppError::Timeout(format!("Installing Steam timed out: {message}"))
                }
                other => AppError::Provisioning(format!("Installing Steam failed: {other}")),
            })
        })
        .await?;
    }
    let mut cleanup = job.stage(ProvisionStage::StartRelay, async {
    let mapped_port = instance.docker_relay_udp_port.ok_or_else(|| AppError::Provisioning(
        "Vast has no explicit mapping for 6240/UDP. Sunshine is installed and running; the relay cannot connect until that port is mapped.".into()
    ))?;
    measure("docker_relay", super::docker_stream_transport::start(
        context, &remote, &known_hosts, instance_id, &instance.public_ip, mapped_port,
    )).await.map(|relay| RelayCleanup(Some(relay)))
    }).await?;
    let relay = cleanup.0.as_ref().expect("new provisioning relay");
    let paired = job
        .stage(ProvisionStage::PairMoonlight, async {
            measure(
                "moonlight_pairing",
                super::docker_pairing::pair(
                    context,
                    moonlight,
                    &remote,
                    &known_hosts,
                    instance_id,
                    relay.loopback,
                    &snapshot.credentials,
                ),
            )
            .await?;
            if !relay.is_running() {
                return Err(AppError::Provisioning(
                    "The Docker relay stopped before provisioning completed.".into(),
                ));
            }
            Ok(())
        })
        .await;
    // Provisioning only needs a temporary control session. Play creates a fresh relay.
    let stopped = relay.stop().await;
    if stopped.is_ok() {
        cleanup.0 = None;
    }
    paired?;
    stopped?;
    if snapshot
        .provisioned_servers
        .iter()
        .any(|s| s.instance_id == instance_id && !s.setup_steps.is_empty())
    {
        job.stage(ProvisionStage::CustomSetup, async {
            // The allocation recorded before wait_for_rental can still have a pending SSH endpoint.
            context
                .update_state(|state| {
                    if let Some(server) = state
                        .provisioned_servers
                        .iter_mut()
                        .find(|s| s.instance_id == instance_id)
                    {
                        server.ssh_host.clone_from(&instance.ssh_host);
                        server.ssh_port = instance.ssh_port;
                    }
                })
                .await?;
            if let Err(message) = super::custom_setup::automatic(context, instance_id).await {
                job.update(|snapshot| snapshot.custom_setup_warning = Some(message))
                    .await?;
            }
            Ok(())
        })
        .await?;
    }
    // Pairing/control access is not evidence of decoded video or delivered input.
    Ok(())
}

fn desktop_command(configuration: &str, edid: &str, phase: &str, username: &str) -> String {
    let timeout = if phase == "replace-start" { 215 } else { 100 };
    // argv[5] is the optional GPU bus ID. Leave it empty for single-GPU
    // selection so the desktop username reaches argv[6].
    format!("timeout --kill-after=3s {timeout}s python3 -I -B - \"$1\" '{configuration}' {phase} '{edid}' '' '{username}' <<'NOLAND_STARTUP_PY'\n{SUNSHINE_STARTUP}\nNOLAND_STARTUP_PY")
}

struct RelayCleanup(Option<super::docker_stream_transport::RelaySession>);
impl Drop for RelayCleanup {
    fn drop(&mut self) {
        if let Some(relay) = self.0.take() {
            tauri::async_runtime::spawn(async move {
                let _ = relay.stop().await;
            });
        }
    }
}

async fn wait_for_rental(job: &jobs::Run) -> AppResult<VastInstance> {
    let context = &job.context;
    let vast = VastApiClient::new(
        context.http_client.clone(),
        context.config.vast_base_url.clone(),
        job.initial.credentials.vast_api_key.clone(),
    );
    let deadline = tokio::time::Instant::now() + Duration::from_secs(300);
    loop {
        job.check_boundary().await?;
        let result = tokio::time::timeout(PROVIDER_TIMEOUT, vast.list_instances()).await;
        job.check_boundary().await?;
        match result {
            Ok(Ok(rows)) => {
                let mut owned = rows.into_iter().filter(|row| row.id == job.instance_id);
                let instance = owned.next();
                if owned.next().is_some() {
                    return Err(AppError::InvalidInput(
                        "Vast returned ambiguous rental ownership data".into(),
                    ));
                }
                if let Some(instance) = instance {
                    if instance
                        .execution_backend()
                        .is_some_and(|backend| backend != ExecutionBackend::Docker)
                    {
                        return Err(AppError::InvalidInput(
                            "This owned rental is not a Docker container".into(),
                        ));
                    }
                    if matches!(
                        instance.status.trim().to_ascii_lowercase().as_str(),
                        "inactive"
                            | "stopped"
                            | "exited"
                            | "destroyed"
                            | "deleted"
                            | "failed"
                            | "error"
                    ) {
                        return Err(AppError::Provisioning("The Docker rental stopped before startup completed. It was not restarted or replaced.".into()));
                    }
                    if instance.execution_backend() == Some(ExecutionBackend::Docker)
                        && instance.status.eq_ignore_ascii_case("running")
                        && instance.ssh_port > 0
                        && valid_ssh_host(&instance.ssh_host)
                    {
                        return Ok(instance);
                    }
                }
            }
            Ok(Err(AppError::Authentication)) => return Err(AppError::Authentication),
            _ => {}
        }
        if tokio::time::Instant::now() >= deadline {
            return Err(AppError::Timeout("Vast did not confirm an owned, running Docker rental with SSH metadata within five minutes. Resume this rental; no replacement was requested.".into()));
        }
        wait_between_probes(job).await?;
    }
}

async fn wait_between_probes(job: &jobs::Run) -> AppResult<()> {
    for _ in 0..16 {
        job.check_boundary().await?;
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
    Ok(())
}

async fn wait_for_ssh(
    job: &jobs::Run,
    remote: &RemoteExec,
    known_hosts: &Path,
) -> AppResult<RentalArch> {
    if remote.private_key_path.trim().is_empty() || !Path::new(&remote.private_key_path).is_file() {
        return Err(AppError::InvalidInput(
            "The managed SSH private key is unavailable".into(),
        ));
    }
    let deadline = tokio::time::Instant::now() + Duration::from_secs(180);
    loop {
        job.check_boundary().await?;
        let nonce = uuid::Uuid::new_v4().simple().to_string();
        let id = job.instance_id;
        let line = format!(
            r#"if {{ [ -f /.dockerenv ] || [ -f /run/.containerenv ]; }} && {{ [ -z "${{CONTAINER_ID:-}}" ] || [ "$CONTAINER_ID" = '{id}' ]; }}; then
  distro=$(sed -n 's/^ID=//p' /etc/os-release 2>/dev/null | tr -d '"')
  version=$(sed -n 's/^VERSION_ID=//p' /etc/os-release 2>/dev/null | tr -d '"')
  libc=$(getconf GNU_LIBC_VERSION 2>/dev/null || true)
  case "$libc" in 'glibc '*) libc=${{libc#glibc }} ;; *) libc=unknown ;; esac
  printf 'NOLAND_SSH_READY {nonce} %s %s %s %s\n' "$(uname -m)" "$(dpkg --print-architecture)" "${{distro:-linux}}-${{version:-unknown}}" "$libc"
fi"#
        );
        let mut command = remote.automation_command(&line, known_hosts)?;
        command
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let result = tokio::time::timeout(Duration::from_secs(20), async {
            let mut child = command
                .spawn()
                .map_err(|_| AppError::Command("Could not start managed SSH".into()))?;
            let stdout = child.stdout.take().ok_or_else(invalid_report)?;
            let stderr = child.stderr.take().ok_or_else(invalid_report)?;
            let (output, diagnostics) =
                tokio::try_join!(read_ssh_output(stdout), read_ssh_output(stderr))?;
            let status = child.wait().await.map_err(|_| invalid_report())?;
            if status.success() {
                let report = String::from_utf8_lossy(&output);
                if let Some(host) = report
                    .trim_end()
                    .strip_prefix(&format!("NOLAND_SSH_READY {nonce} "))
                {
                    return artifacts::docker_rental_architecture(host).map(Some);
                }
                return Err(AppError::Provisioning(
                    "SSH answered but did not confirm this container's scope".into(),
                ));
            }
            let text = String::from_utf8_lossy(&diagnostics).to_ascii_lowercase();
            if text.contains("permission denied")
                || text.contains("host key verification failed")
                || text.contains("remote host identification has changed")
            {
                return Err(AppError::Provisioning(
                    ssh_failure_hint(&diagnostics).into(),
                ));
            }
            Ok(None)
        })
        .await;
        job.check_boundary().await?;
        match result {
            Ok(Ok(Some(arch))) => return Ok(arch),
            Ok(Err(error)) => return Err(error),
            _ => {}
        }
        if tokio::time::Instant::now() >= deadline {
            return Err(AppError::Timeout(
                "The owned Docker rental did not accept managed SSH within three minutes".into(),
            ));
        }
        wait_between_probes(job).await?;
    }
}

async fn run_scoped_step(
    remote: &RemoteExec,
    known_hosts: &Path,
    instance_id: u64,
    marker: &str,
    script: &str,
    deadline: Duration,
) -> AppResult<()> {
    let nonce = uuid::Uuid::new_v4().simple().to_string();
    let remote_script = format!(
        r#"
        nonce="$1"
        instance_id="$2"
        if {{ [ ! -f /.dockerenv ] && [ ! -f /run/.containerenv ]; }} ||
           {{ [ -n "${{CONTAINER_ID:-}}" ] && [ "$CONTAINER_ID" != "$instance_id" ]; }}; then
            printf '{marker} %s invalid_scope\n' "$nonce"
            exit 0
        fi
        # Bind Python setup to the authorized rental, not the report nonce or
        # an optional provider environment variable.
        export NOLAND_INSTANCE_ID="$instance_id"
        {script}
    "#
    );
    let command = format!("sh -s -- {nonce} {instance_id}");
    let mut command = remote.pinned_automation_command(&command, known_hosts)?;
    command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    tokio::time::timeout(deadline, async {
        let started = tokio::time::Instant::now();
        let mut child = command.spawn().map_err(|error| {
            tracing::warn!(
                stage = marker,
                instance_id,
                error_kind = ?error.kind(),
                "Could not spawn SSH process for Docker setup stage"
            );
            AppError::Command("Could not start managed SSH for the Docker setup stage".into())
        })?;
        let mut stdin = child.stdin.take().ok_or_else(invalid_report)?;
        let stdout = child.stdout.take().ok_or_else(invalid_report)?;
        let stderr = child.stderr.take().ok_or_else(invalid_report)?;
        let input = remote_script.into_bytes();
        let transmit = async move {
            let written = stdin.write_all(&input).await;
            let closed = stdin.shutdown().await;
            drop(stdin);
            Ok::<_, AppError>(written.and(closed))
        };
        let (sent, buffer, diagnostics) = tokio::try_join!(
            transmit,
            read_ssh_output(stdout),
            read_ssh_output(stderr)
        )?;
        let status = child.wait().await.map_err(|_| invalid_report())?;
        let text = std::str::from_utf8(&buffer).map_err(|_| invalid_report())?;
        let prefix = format!("{marker} {nonce} ");
        let mut rows = text.lines().filter_map(|line| line.strip_prefix(&prefix));
        let result = rows.next().filter(|_| rows.next().is_none());
        if result.is_none() || sent.is_err() {
            let failure_category = if sent.is_err() {
                "ssh_stdin_write_failed"
            } else if status.success() {
                "missing_or_malformed_scoped_response"
            } else {
                ssh_failure_category(&diagnostics)
            };
            tracing::warn!(
                stage = marker,
                instance_id,
                exit_code = ?status.code(),
                failure_category,
                stdin_write_succeeded = sent.is_ok(),
                elapsed_ms = started.elapsed().as_millis() as u64,
                stdout_bytes = buffer.len(),
                stderr_bytes = diagnostics.len(),
                "Docker remote SSH stage returned no valid scoped response"
            );
        }
        if marker == "NOLAND_DEFAULT_APPS_V1" {
            return match result {
                Some("started") if status.success() && sent.is_ok() => Ok(()),
                Some("invalid_scope") => Err(AppError::Provisioning("The installer could not confirm the container scope. Verify the rental's SSH endpoint before resuming.".into())),
                Some("namespace_blocked") => Err(AppError::Provisioning("The rental denied a namespace operation needed by Flatpak during installation. Ask the provider about sandbox support; sandbox protections were not disabled. Existing desktop and Sunshine services were retained.".into())),
                Some("install_failed" | "app_error" | "launcher_missing" | "steam_package_modified") => Err(AppError::Provisioning("Steam installation or launcher verification failed. Check available disk space, Ubuntu repository access, and /opt/noland/runtime/default-apps/last-status.log, then Resume. Existing downloads were retained.".into())),
                Some("root_required") => Err(AppError::Provisioning("The default-app installer requires root SSH access before dropping privileges to the managed desktop user. Check the rental's SSH user, then Resume.".into())),
                Some("managed_runtime_required") => Err(AppError::Provisioning("The expected managed NVIDIA Xorg desktop manifest was not found or did not match. Resume to revalidate desktop configuration before installing apps.".into())),
                Some("wrong_rental") => Err(AppError::Provisioning("The application runtime belongs to a different rental or its ownership record changed. Existing data was retained; review the allocation and runtime manifests before resuming.".into())),
                Some("proot_probe_failed" | "bottles_compatibility_failed") => Err(AppError::Provisioning("The non-root PRoot application compatibility probe failed. Check /opt/noland/runtime/default-apps/last-status.log; no native or sandbox-disabling fallback was attempted.".into())),
                Some("account_changed") => Err(AppError::Provisioning("The managed desktop account no longer matches its manifest. Review its UID, GID, home and nologin shell before resuming; the installer did not replace the account.".into())),
                Some("unsafe_path") => Err(AppError::Provisioning("A managed runtime or app path failed ownership, permissions or file-safety checks. Review /opt/noland/runtime before resuming; do not bypass these checks.".into())),
                Some("busy") => Err(AppError::Provisioning("Another managed desktop or default-app operation holds the startup lock. Wait for it to finish, then Resume.".into())),
                Some("flatpak_missing") => Err(AppError::Provisioning("The Flatpak prerequisite is missing at /usr/bin/flatpak. Resume to rerun container preparation; if it remains missing, check the prerequisite installation.".into())),
                Some("gpg_missing") => Err(AppError::Provisioning("The GPG prerequisite is missing. Resume to rerun container preparation; signing-key validation was not bypassed.".into())),
                Some("trust_verification_failed") => Err(AppError::Provisioning("Flathub signing-key fingerprints could not be verified. Review the managed Flatpak trust configuration before resuming.".into())),
                Some("desktop_config_invalid") => Err(AppError::Provisioning("The managed user's desktop-directory setting is unsupported or outside the managed home. Existing settings were retained.".into())),
                Some("menu_refresh_failed") => Err(AppError::Provisioning("Steam was installed, but the KDE application-menu cache could not be refreshed. Resume to retry without removing installed apps.".into())),
                Some("unsupported_arch") => Err(AppError::Provisioning("The default-app installer does not support this container architecture. Use a supported rental architecture; retrying this allocation unchanged will not resolve it.".into())),
                Some("remote_download_failed") => Err(AppError::Provisioning("The official Flathub repository description could not be downloaded or validated. Check HTTPS access to flathub.org and dl.flathub.org, then Resume. No alternate repository was trusted.".into())),
                Some("remote_conflict") => Err(AppError::Provisioning("The managed user's Flatpak remote configuration or signing key conflicts with the official Flathub definition. Review the existing remotes and trust keys before resuming; they were not overwritten.".into())),
                Some("remote_add_failed") => Err(AppError::Provisioning("Flatpak could not add the official Flathub user remote. Check network access, disk space and managed-user directory permissions, then Resume.".into())),
                Some("command_timeout" | "total_timeout") => Err(AppError::Timeout("The default-app installer reached its command or overall deadline. Check network access and the fixed status records in /opt/noland/runtime/default-apps/last-status.log, then Resume. Partial downloads were retained.".into())),
                Some("output_limit") => Err(AppError::Provisioning("A Flatpak setup command exceeded the bounded output limit. Raw output was discarded. Review the rental's Flatpak setup before resuming.".into())),
                Some("invalid_nonce" | "invalid_arguments") => Err(AppError::Provisioning("The default-app installer rejected the invocation protocol. Update or repair the app's installer integration before retrying.".into())),
                Some("installer_error") => Err(AppError::Provisioning("The default-app installer encountered an internal error. Check the managed runtime and Flatpak prerequisites, then Resume. Exception text and raw command output were not exposed.".into())),
                None if matches!(status.code(), Some(124 | 137)) => Err(AppError::Timeout("The remote default-app installer was terminated at its timeout boundary. Resume to revalidate the installation.".into())),
                None if !status.success() => Err(AppError::Provisioning(ssh_failure_hint(&diagnostics).into())),
                _ => Err(AppError::Provisioning("The installer did not return a verified successful result. Steam installation is not confirmed.".into())),
            };
        }
        match result {
            Some("started") if status.success() && sent.is_ok() => Ok(()),
            Some("rclone_failed") => Err(AppError::Provisioning("Could not prepare the verified Shared Storage rclone. Check access to downloads.rclone.org and wait for active transfers to finish, then Resume.".into())),
            Some("session_not_ready") => Err(AppError::Provisioning("The managed desktop, audio, or Sunshine service failed to start. Bounded service logs are retained under /opt/noland/runtime/control/ on the rental.".into())),
            Some("configuration_changed") => Err(AppError::Provisioning("The installed managed desktop has a different configuration. It was retained without restarting or overwriting the existing session.".into())),
            Some("missing_tools") => Err(AppError::Provisioning("The container desktop dependencies were not installed completely.".into())),
            Some("wrong_rental" | "allocation_identity_required") => Err(AppError::Provisioning("The managed application runtime could not be bound to this authorized rental. Resume with this app build to revalidate the allocation; existing runtime data was retained.".into())),
            Some("app_runtime_conflict") => Err(AppError::Provisioning("The installed application compatibility helper differs from this build. Existing files were preserved; review the managed helper before replacing it.".into())),
            Some("app_launcher_refresh_failed") => Err(AppError::Provisioning("Managed application launcher refresh failed before desktop startup. Check managed-user launcher directory ownership and permissions. Existing desktop services were not replaced.".into())),
            Some("audio_configuration_changed" | "audio_migration_conflict") => Err(AppError::Provisioning("The managed audio files differ from a recognized configuration. Existing files were retained; review the private PipeWire configuration before resuming.".into())),
            Some("pipewire_policy_unsupported") => Err(AppError::Provisioning("The managed PipeWire desktop requires WirePlumber's profile-based configuration (0.5 or newer). The provider audio session was not changed.".into())),
            Some("proot_probe_failed") => Err(AppError::Provisioning("PRoot could not run as the managed desktop user. Check container ptrace permissions and the pinned runtime; no root or native fallback was attempted.".into())),
            Some("invalid_edid" | "edid_required") => Err(AppError::Provisioning("A valid saved display EDID is required for the NVIDIA Xorg desktop. Regenerate it in Settings.".into())),
            Some("missing_nvidia_xorg") => Err(AppError::Provisioning("The assigned NVIDIA driver's Xorg modules are missing from the container. The host driver was not changed.".into())),
            Some("invalid_gpu_bus_id" | "gpu_not_assigned" | "gpu_selection_required" | "invalid_driver_version") => Err(AppError::Provisioning("The NVIDIA desktop could not select one assigned GPU and matching driver.".into())),
            Some("replacement_required" | "incomplete_replacement" | "supervisor_shutdown_timeout") => Err(AppError::Provisioning("Replacing the previous managed display did not complete safely. Its configuration and pairing data are retained.".into())),
            Some("unsafe_runtime_path" | "incomplete_runtime" | "account_changed" | "account_exists" | "invalid_account") => Err(AppError::Provisioning("The managed desktop directory or account conflicts with existing state. Existing files and services were retained.".into())),
            Some("supervisor_unreachable" | "startup_busy" | "no_free_display") => Err(AppError::Provisioning("The managed desktop supervisor or display is unavailable. No existing desktop was stopped.".into())),
            Some("stream_active") => Err(AppError::Provisioning("Stop the Sunshine session before provisioning a different display output. No existing desktop was stopped.".into())),
            Some("invalid_config" | "invalid_arguments" | "invalid_nonce") => Err(AppError::Provisioning("The shared Sunshine configuration could not be applied to the container.".into())),
            Some("invalid_scope") => Err(AppError::Provisioning("Docker setup could not confirm the container scope.".into())),
            Some("unavailable") => Err(AppError::Provisioning("Vast's NVIDIA runtime is not usable in this container. No VM driver repair or reboot was attempted.".into())),
            Some("no_desktop_session") => Err(AppError::Provisioning("Sunshine needs one non-root local X11 session with an owned Xauthority file and runtime directory. No matching desktop session was found.".into())),
            Some("missing_sunshine") => Err(AppError::Provisioning("The patched Sunshine executable is missing.".into())),
            Some("sunshine_exited") => Err(AppError::Provisioning("Patched Sunshine exited before serving GameStream on loopback.".into())),
            Some("serverinfo_timeout") => Err(AppError::Provisioning("Sunshine started but did not answer its loopback GameStream endpoint in time.".into())),
            Some("port_unavailable" | "startup_error") => Err(AppError::Provisioning("Could not start the managed private desktop and Sunshine service. Existing services were not replaced.".into())),
            None if !status.success() => Err(AppError::Provisioning(ssh_failure_hint(&diagnostics).into())),
            _ => Err(AppError::Provisioning("Docker setup did not return a valid stage result.".into())),
        }
    }).await.map_err(|_| {
        tracing::warn!(
            stage = marker,
            instance_id,
            timeout_ms = deadline.as_millis() as u64,
            "Docker remote SSH stage timed out"
        );
        AppError::Timeout("Docker setup stage timed out".into())
    })?
}

async fn run_desktop_configuration_step(
    job: &jobs::Run,
    remote: &RemoteExec,
    known_hosts: &Path,
    instance_id: u64,
    marker: &str,
    script: &str,
    deadline: Duration,
) -> AppResult<()> {
    for attempt in 1..=DESKTOP_CONFIGURATION_ATTEMPTS {
        job.check_boundary().await?;
        tracing::info!(
            stage = "configureDesktop",
            instance_id,
            attempt,
            "Starting Docker desktop configuration SSH attempt"
        );
        match run_scoped_step(remote, known_hosts, instance_id, marker, script, deadline).await {
            Ok(()) => return Ok(()),
            Err(error)
                if attempt < DESKTOP_CONFIGURATION_ATTEMPTS
                    && retryable_desktop_configuration_error(&error) =>
            {
                tracing::warn!(
                    stage = "configureDesktop",
                    instance_id,
                    attempt,
                    "SSH failure configuring the Docker desktop; retrying"
                );
                tokio::time::sleep(Duration::from_secs(2 * attempt as u64)).await;
            }
            Err(error) => return Err(error),
        }
    }
    unreachable!("the final desktop configuration attempt returns its result")
}

fn retryable_desktop_configuration_error(error: &AppError) -> bool {
    let AppError::Provisioning(message) = error else {
        return false;
    };
    matches!(
        message.as_str(),
        "SSH to the rented container did not complete. Check the instance's SSH connection in Vast."
            | "The Vast SSH endpoint is unreachable or timed out. The managed key could not be tested."
            | "Vast's SSH endpoint did not complete the handshake. No managed key was authenticated. Check the instance's SSH connection in Vast."
    )
}

async fn install_compatibility_runtime(
    remote: &RemoteExec,
    known_hosts: &Path,
    instance_id: u64,
    packaged: Option<Artifact>,
) -> AppResult<()> {
    // Unlike nonce-based stages, this installer requires the allocation ID. Rental
    // verification and pinned SSH supply authorization; the ID only checks scope.
    let line = if packaged.is_some() {
        format!(
            "python3 -I -B -c '{}' {instance_id} packaged",
            INSTALL_COMPATIBILITY_RUNTIME.replace('\'', "'\\''")
        )
    } else {
        format!("python3 -I -B - {instance_id}")
    };
    let mut command = remote.pinned_automation_command(&line, known_hosts)?;
    command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    tokio::time::timeout(COMPATIBILITY_RUNTIME_TIMEOUT, async {
        let mut child = command.spawn().map_err(|_| AppError::Command(
            "Could not start managed SSH for PRoot Next installation".into(),
        ))?;
        let mut stdin = child.stdin.take().ok_or_else(invalid_report)?;
        let stdout = child.stdout.take().ok_or_else(invalid_report)?;
        let stderr = child.stderr.take().ok_or_else(invalid_report)?;
        let transmit = async move {
            let bytes = packaged.as_ref().map_or(INSTALL_COMPATIBILITY_RUNTIME.as_bytes(), |artifact| artifact.bytes.as_slice());
            let result = stdin.write_all(bytes).await;
            let closed = stdin.shutdown().await;
            Ok::<_, AppError>(result.and(closed))
        };
        let (sent, output, diagnostics) =
            tokio::try_join!(transmit, read_ssh_output(stdout), read_ssh_output(stderr))?;
        let status = child.wait().await.map_err(|_| invalid_report())?;
        if status.code() == Some(255) {
            return Err(AppError::Provisioning(ssh_failure_hint(&diagnostics).into()));
        }
        parse_compatibility_runtime_result(&output, instance_id, sent.is_ok(), status.success())
    }).await.map_err(|_| AppError::Timeout(
        "PRoot Next installation timed out. Resume to revalidate the pinned runtime; missing output is not installation readiness.".into(),
    ))?
}

fn parse_compatibility_runtime_result(
    output: &[u8],
    instance_id: u64,
    transmitted: bool,
    success: bool,
) -> AppResult<()> {
    // Require exactly one protocol line, not a success substring among diagnostics.
    let text = std::str::from_utf8(output).unwrap_or("");
    let line = text.strip_suffix('\n').unwrap_or(text);
    let prefix = format!("NOLAND_DOCKER_SETUP_V1 {instance_id} ");
    let result = line.strip_prefix(&prefix);
    let reason = match result {
        Some("proot_next_ready") if transmitted && success => return Ok(()),
        Some("total_timeout") => return Err(AppError::Timeout("PRoot Next reached its installation deadline. Check HTTPS access and disk space, then Resume to revalidate.".into())),
        Some("invalid_scope" | "wrong_rental" | "root_required") => "the authorized container identity or root SSH account could not be confirmed",
        Some("unsupported_arch") => "the rental does not match a supported Linux PRoot Next architecture",
        Some("artifact_unverified" | "artifact_mismatch" | "size_limit") => "the artifact failed the pinned size, SHA256 or architecture checks; no alternate binary was trusted",
        Some("download_failed") => "the pinned GitHub release could not be downloaded; check system CA trust and HTTPS access to GitHub and release-assets.githubusercontent.com",
        Some("unsafe_path" | "manifest_invalid" | "managed_runtime_required" | "account_changed" | "existing_install_conflict") => "managed paths, ownership records or the desktop account conflict with existing state; review /opt/noland/tools/proot-next and /opt/noland/runtime without relaxing safeguards",
        Some("backup_conflict") => "a retained PRoot Next backup conflicts with its expected contents; review it without overwriting recovery data",
        Some("busy") => "another managed runtime operation holds a lock; wait for it to finish before resuming",
        Some("invalid_arguments" | "isolated_python_required") => "the installer rejected the invocation protocol; update or repair the app integration",
        Some("interrupted") => "the installer was interrupted; Resume to revalidate the installed bytes",
        Some("install_failed" | "installer_error") => "the installer could not finish; check disk space and managed path permissions before resuming",
        _ => "no single verified successful result was returned for this rental",
    };
    Err(AppError::Provisioning(format!(
        "PRoot Next installation failed: {reason}."
    )))
}

struct UploadedArtifact {
    nonce: String,
    kind: &'static str,
    byte_len: usize,
    digest: String,
    already_installed: bool,
}

struct ArtifactPhaseFailure {
    error: AppError,
    retryable: bool,
}

impl From<AppError> for ArtifactPhaseFailure {
    fn from(error: AppError) -> Self {
        Self {
            error,
            retryable: false,
        }
    }
}

async fn upload_artifact(
    remote: &RemoteExec,
    known_hosts: &Path,
    instance_id: u64,
    kind: &'static str,
    artifact: Artifact,
    job: &jobs::Run,
) -> AppResult<UploadedArtifact> {
    job.check_boundary().await?;
    let mut existing = UploadedArtifact {
        nonce: uuid::Uuid::new_v4().simple().to_string(),
        kind,
        byte_len: artifact.bytes.len(),
        digest: artifact.digest.clone(),
        already_installed: false,
    };
    if artifact_is_current(remote, known_hosts, instance_id, &existing).await? {
        existing.already_installed = true;
        tracing::info!(kind, "Reusing live-verified installed Docker artifact");
        return Ok(existing);
    }
    for attempt in 1..=ARTIFACT_UPLOAD_ATTEMPTS {
        // Stop/account/destruction requests must prevent another upload attempt.
        job.check_boundary().await?;
        let uploaded = UploadedArtifact {
            // A retry never trusts/reuses a partially received staging directory.
            nonce: uuid::Uuid::new_v4().simple().to_string(),
            kind,
            byte_len: artifact.bytes.len(),
            digest: artifact.digest.clone(),
            already_installed: false,
        };
        match artifact_phase(
            remote,
            known_hosts,
            instance_id,
            &uploaded,
            Some(&artifact.bytes),
        )
        .await
        {
            Ok(()) => return Ok(uploaded),
            Err(failure) if failure.retryable && attempt < ARTIFACT_UPLOAD_ATTEMPTS => {
                tracing::warn!(kind, attempt, "Retrying interrupted Docker artifact upload");
                tokio::time::sleep(Duration::from_secs(2 * attempt as u64)).await;
            }
            Err(failure) => return Err(failure.error),
        }
    }
    unreachable!("every final upload attempt returns its result")
}

async fn install_artifact(
    remote: &RemoteExec,
    known_hosts: &Path,
    instance_id: u64,
    artifact: UploadedArtifact,
) -> AppResult<()> {
    if artifact.already_installed {
        // Recheck across the stage boundary; never trust a stale earlier probe.
        return if artifact_is_current(remote, known_hosts, instance_id, &artifact).await? {
            Ok(())
        } else {
            Err(AppError::Provisioning(format!(
                "The installed {} changed after verification. Resume to revalidate and upload it again.",
                artifact.kind
            )))
        };
    }
    // Never automatically retry package installation or service mutations.
    artifact_phase(remote, known_hosts, instance_id, &artifact, None)
        .await
        .map_err(|failure| failure.error)
}

async fn artifact_is_current(
    remote: &RemoteExec,
    known_hosts: &Path,
    instance_id: u64,
    artifact: &UploadedArtifact,
) -> AppResult<bool> {
    let line = format!(
        "sh -c '{}' noland-check {} {instance_id} {} {} {} check",
        INSTALL_ARTIFACT.replace('\'', "'\\''"),
        artifact.nonce,
        artifact.kind,
        artifact.byte_len,
        artifact.digest,
    );
    let mut command = remote.pinned_automation_command(&line, known_hosts)?;
    command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    tokio::time::timeout(Duration::from_secs(30), async {
        let mut child = command
            .spawn()
            .map_err(|_| AppError::Command("Could not start artifact precheck".into()))?;
        let stdout = child.stdout.take().ok_or_else(invalid_report)?;
        let stderr = child.stderr.take().ok_or_else(invalid_report)?;
        let (output, diagnostics) =
            tokio::try_join!(read_ssh_output(stdout), read_ssh_output(stderr))?;
        if !child.wait().await.map_err(|_| invalid_report())?.success() {
            return Err(AppError::Provisioning(
                ssh_failure_hint(&diagnostics).into(),
            ));
        }
        parse_artifact_precheck(&output, &artifact.nonce)
    })
    .await
    .map_err(|_| AppError::Timeout("Docker artifact precheck timed out".into()))?
}

fn parse_artifact_precheck(output: &[u8], nonce: &str) -> AppResult<bool> {
    let output = std::str::from_utf8(output).map_err(|_| invalid_report())?;
    let marker = format!("NOLAND_DOCKER_INSTALL_V1 {nonce} ");
    let mut rows = output.lines().filter_map(|line| line.strip_prefix(&marker));
    match (rows.next(), rows.next()) {
        (Some("current"), None) => Ok(true),
        (Some("needs_install"), None) => Ok(false),
        _ => Err(AppError::Provisioning("Artifact precheck could not verify the rental and installed files. Nothing was skipped.".into())),
    }
}

async fn transmit_artifact(
    mut stdin: tokio::process::ChildStdin,
    bytes: Option<&[u8]>,
) -> std::io::Result<()> {
    let sent = if let Some(bytes) = bytes {
        stdin.write_all(bytes).await
    } else {
        Ok(())
    };
    let closed = stdin.shutdown().await;
    // Closing a pipe explicitly guarantees EOF independently of future/drop
    // scheduling while stdout and stderr are still being drained.
    drop(stdin);
    sent.and(closed)
}

async fn artifact_phase(
    remote: &RemoteExec,
    known_hosts: &Path,
    instance_id: u64,
    artifact: &UploadedArtifact,
    bytes: Option<&[u8]>,
) -> Result<(), ArtifactPhaseFailure> {
    let phase = if bytes.is_some() { "upload" } else { "install" };
    let deadline = if bytes.is_some() {
        ARTIFACT_UPLOAD_TIMEOUT
    } else if artifact.kind == "runtime-sources" {
        Duration::from_secs(2730)
    } else {
        ARTIFACT_INSTALL_TIMEOUT
    };
    let script = if artifact.kind == "state-agent" && bytes.is_none() {
        format!("install_state_agent() {{\npython3 -I - \"$@\" <<'NOLAND_STORAGE_INSTALLER'\n{INSTALL_SHARED_STORAGE}\nNOLAND_STORAGE_INSTALLER\n}}\n{INSTALL_ARTIFACT}")
    } else {
        INSTALL_ARTIFACT.to_owned()
    };
    let line = format!(
        "sh -c '{}' noland-install {} {instance_id} {} {} {} {phase}",
        script.replace("\r\n", "\n").replace('\'', "'\\''"),
        artifact.nonce,
        artifact.kind,
        artifact.byte_len,
        artifact.digest
    );
    let mut command = remote.pinned_automation_command(&line, known_hosts)?;
    command
        .kill_on_drop(true)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    tokio::time::timeout(deadline, async {
        let mut child = command.spawn().map_err(|_| {
            AppError::Command(format!("Could not start managed SSH for artifact {phase}"))
        })?;
        let stdin = child.stdin.take().ok_or_else(invalid_report)?;
        let stdout = child.stdout.take().ok_or_else(invalid_report)?;
        let stderr = child.stderr.take().ok_or_else(invalid_report)?;
        let transmit = async move { Ok::<_, AppError>(transmit_artifact(stdin, bytes).await) };
        let (sent, buffer, diagnostics) =
            tokio::try_join!(transmit, read_ssh_output(stdout), read_ssh_output(stderr))?;
        if !child.wait().await.map_err(|_| invalid_report())?.success() {
            return Err(ArtifactPhaseFailure {
                error: AppError::Provisioning(ssh_failure_hint(&diagnostics).into()),
                retryable: bytes.is_some() && retryable_ssh_transfer(&diagnostics),
            });
        }
        let result = if bytes.is_some() {
            parse_artifact_result(
                &buffer,
                &artifact.nonce,
                artifact.kind,
                sent.is_ok(),
                "uploaded",
            )
        } else {
            parse_install_result(&buffer, &artifact.nonce, artifact.kind, sent.is_ok())
        };
        result.map_err(|error| ArtifactPhaseFailure {
            retryable: bytes.is_some() && retryable_upload_report(&buffer, &artifact.nonce),
            error,
        })
    })
    .await
    .map_err(|_| ArtifactPhaseFailure {
        error: AppError::Timeout(format!("Docker {} {phase} timed out", artifact.kind)),
        retryable: bytes.is_some(),
    })?
}

fn retryable_upload_report(output: &[u8], nonce: &str) -> bool {
    let Ok(output) = std::str::from_utf8(output) else {
        return false;
    };
    let marker = format!("NOLAND_DOCKER_INSTALL_V1 {nonce} ");
    let mut rows = output.lines().filter_map(|line| line.strip_prefix(&marker));
    matches!(
        (rows.next(), rows.next()),
        (Some("transfer_failed" | "invalid_size"), None)
    )
}

fn retryable_ssh_transfer(diagnostics: &[u8]) -> bool {
    let text = String::from_utf8_lossy(diagnostics).to_ascii_lowercase();
    // Authentication/trust failures are never transient transport retries.
    if text.contains("permission denied")
        || text.contains("host key verification failed")
        || text.contains("remote host identification has changed")
    {
        return false;
    }
    [
        "timed out",
        "connection reset",
        "connection closed",
        "broken pipe",
        "connection refused",
        "could not resolve hostname",
        "kex_exchange_identification",
    ]
    .iter()
    .any(|message| text.contains(message))
}
fn parse_install_result(
    output: &[u8],
    nonce: &str,
    kind: &str,
    transmitted: bool,
) -> AppResult<()> {
    parse_artifact_result(output, nonce, kind, transmitted, "installed")
}

fn parse_artifact_result(
    output: &[u8],
    nonce: &str,
    kind: &str,
    transmitted: bool,
    expected: &str,
) -> AppResult<()> {
    let output = std::str::from_utf8(output).map_err(|_| invalid_report())?;
    let marker = format!("NOLAND_DOCKER_INSTALL_V1 {nonce} ");
    let mut rows = output.lines().filter_map(|line| line.strip_prefix(&marker));
    let reason = match rows.next().filter(|_| rows.next().is_none()) {
        Some(result) if result == expected && transmitted => return Ok(()),
        Some("not_container" | "wrong_rental" | "needs_root") => "the remote container identity or install permissions could not be confirmed",
        Some("transfer_failed") => "SSH did not finish receiving the artifact within the transfer deadline; the installed artifact was not replaced",
        Some("invalid_size") => "SSH delivered a different byte count than the selected artifact; the installed artifact was not replaced",
        Some("invalid_digest") => "the received or installed artifact did not match the pinned package contents",
        Some("wrong_package" | "package_hooks") => "expected the hook-free No Land X11 package for the pinned Sunshine version and container architecture",
        Some("apt_update") => "Apt could not refresh the container repositories",
        Some("apt_install") => "Apt could not install Sunshine and resolve its dependencies",
        Some("missing_binary") => "the installed package did not provide /opt/noland/sunshine-x11/bin/sunshine",
        Some("temp_failed" | "relay_install") => "could not write the container installation files",
        Some("staging_missing") => "the verified upload staging file is missing or unsafe; Resume to upload it again",
        Some("storage_install") => "Shared Storage installation or its live health check failed; check the managed state-agent service and wait for active storage operations before resuming",
        Some("runtime_install") => "the application runtime image, companion, or live doctor checks failed; inspect /opt/noland/runtime/control/runtime-install.log and Resume to reuse verified downloads",
        _ => "no verified installation result was returned",
    };
    Err(AppError::Provisioning(format!(
        "Docker {kind} {} failed: {reason}.",
        if expected == "uploaded" {
            "upload"
        } else {
            "installation"
        }
    )))
}

async fn read_ssh_output(stream: impl tokio::io::AsyncRead + Unpin) -> AppResult<Vec<u8>> {
    let mut buffer = Vec::new();
    stream
        .take(MAX_OUTPUT + 1)
        .read_to_end(&mut buffer)
        .await
        .map_err(|_| invalid_report())?;
    if buffer.len() as u64 > MAX_OUTPUT {
        return Err(invalid_report());
    }
    Ok(buffer)
}

fn ssh_failure_hint(diagnostics: &[u8]) -> &'static str {
    // SSH diagnostics can include provider output or local paths; don't expose them.
    let text = String::from_utf8_lossy(diagnostics).to_ascii_lowercase();
    if text.contains("permission denied (publickey") {
        "The rental's SSH server rejected the managed public key. Check the public key attached to this instance in Vast."
    } else if text.contains("remote host identification has changed")
        || text.contains("host key verification failed")
    {
        "The SSH host key could not be verified. Check the current endpoint in Vast before retrying."
    } else if text.contains("banner exchange") || text.contains("kex_exchange_identification") {
        "Vast's SSH endpoint did not complete the handshake. No managed key was authenticated. Check the instance's SSH connection in Vast."
    } else if text.contains("timed out")
        || text.contains("connection refused")
        || text.contains("could not resolve hostname")
    {
        "The Vast SSH endpoint is unreachable or timed out. The managed key could not be tested."
    } else {
        "SSH to the rented container did not complete. Check the instance's SSH connection in Vast."
    }
}

fn ssh_failure_category(diagnostics: &[u8]) -> &'static str {
    let text = String::from_utf8_lossy(diagnostics).to_ascii_lowercase();
    if text.trim().is_empty() {
        "empty_ssh_diagnostics"
    } else if text.contains("permission denied (publickey") {
        "public_key_rejected"
    } else if text.contains("remote host identification has changed")
        || text.contains("host key verification failed")
    {
        "host_key_verification_failed"
    } else if text.contains("banner exchange") || text.contains("kex_exchange_identification") {
        "ssh_handshake_failed"
    } else if text.contains("timed out") {
        "connection_timed_out"
    } else if text.contains("connection refused") {
        "connection_refused"
    } else if text.contains("could not resolve hostname") {
        "hostname_resolution_failed"
    } else if text.contains("connection reset") {
        "connection_reset"
    } else if text.contains("connection closed") {
        "connection_closed"
    } else if text.contains("broken pipe") {
        "broken_pipe"
    } else if text.contains("no route to host") || text.contains("network is unreachable") {
        "network_unreachable"
    } else {
        "unclassified_ssh_failure"
    }
}

fn valid_ssh_host(host: &str) -> bool {
    host.parse::<std::net::IpAddr>().is_ok()
        || (!host.is_empty()
            && !host.starts_with('-')
            && host.len() <= 253
            && host
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'.'))
}

fn invalid_report() -> AppError {
    AppError::Provisioning("Docker package setup did not return a valid result".into())
}

fn parse_setup_result(output: &[u8], nonce: &str) -> AppResult<()> {
    let output = std::str::from_utf8(output).map_err(|_| invalid_report())?;
    let marker = format!("NOLAND_DOCKER_SETUP_V1 {nonce} ");
    let mut rows = output.lines().filter_map(|line| line.strip_prefix(&marker));
    match rows.next().filter(|_| rows.next().is_none()) {
        Some("pass") => Ok(()),
        Some("not_container") => Err(AppError::Provisioning("Package setup refused to run without a container marker.".into())),
        Some("not_detected") => Err(AppError::Provisioning("Could not install the required packages in the container. Check root SSH access and the configured Apt repositories.".into())),
        _ => Err(invalid_report()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn desktop_startup_command_uses_the_frozen_profile_username() {
        for phase in ["replace-configure", "replace-start"] {
            let command = desktop_command("Y29uZmln", "ZWRpZA==", phase, "felipe");
            assert!(command.lines().next().unwrap().ends_with(&format!(
                "\"$1\" 'Y29uZmln' {phase} 'ZWRpZA==' '' 'felipe' <<'NOLAND_STARTUP_PY'"
            )));
        }
    }

    #[test]
    fn artifact_precheck_requires_current_scoped_live_success() {
        assert_eq!(
            parse_artifact_precheck(b"NOLAND_DOCKER_INSTALL_V1 run current\n", "run").unwrap(),
            true
        );
        assert_eq!(
            parse_artifact_precheck(b"NOLAND_DOCKER_INSTALL_V1 run needs_install\n", "run")
                .unwrap(),
            false
        );
        for output in [
            "NOLAND_DOCKER_INSTALL_V1 other current\n",
            "NOLAND_DOCKER_INSTALL_V1 run current\nNOLAND_DOCKER_INSTALL_V1 run current\n",
            "NOLAND_DOCKER_INSTALL_V1 run wrong_rental\n",
            "NOLAND_DOCKER_INSTALL_V1 run uploaded\n",
            "",
        ] {
            assert!(parse_artifact_precheck(output.as_bytes(), "run").is_err());
        }
    }

    #[test]
    fn upload_retries_only_transient_scoped_transfer_reports() {
        for reason in ["transfer_failed", "invalid_size"] {
            let line = format!("NOLAND_DOCKER_INSTALL_V1 run {reason}\n");
            assert!(retryable_upload_report(line.as_bytes(), "run"));
            assert!(!retryable_upload_report(line.as_bytes(), "other"));
            assert!(!retryable_upload_report(
                format!("{line}{line}").as_bytes(),
                "run"
            ));
        }
        for reason in [
            "invalid_digest",
            "wrong_rental",
            "needs_root",
            "staging_missing",
            "temp_failed",
            "uploaded",
            "installed",
        ] {
            assert!(!retryable_upload_report(
                format!("NOLAND_DOCKER_INSTALL_V1 run {reason}\n").as_bytes(),
                "run"
            ));
        }
        assert!(!retryable_upload_report(&[0xff], "run"));
        assert_eq!(ARTIFACT_UPLOAD_ATTEMPTS, 3);
    }

    #[test]
    fn upload_never_retries_ssh_authentication_or_host_identity_failures() {
        for message in [
            "Connection timed out",
            "Connection reset by peer",
            "Broken pipe",
            "Connection closed by remote host",
            "Connection refused",
        ] {
            assert!(retryable_ssh_transfer(message.as_bytes()));
        }
        for message in [
            "Permission denied (publickey)",
            "Host key verification failed",
            "REMOTE HOST IDENTIFICATION HAS CHANGED",
            "",
            "Permission denied (publickey). Connection closed",
            "Host key verification failed. Connection reset",
        ] {
            assert!(!retryable_ssh_transfer(message.as_bytes()));
        }
    }

    #[test]
    fn ssh_failure_category_is_normalized_and_never_returns_raw_diagnostics() {
        for (message, expected) in [
            ("", "empty_ssh_diagnostics"),
            ("Permission denied (publickey)", "public_key_rejected"),
            (
                "Host key verification failed",
                "host_key_verification_failed",
            ),
            (
                "kex_exchange_identification: closed",
                "ssh_handshake_failed",
            ),
            ("Connection timed out", "connection_timed_out"),
            ("Connection refused", "connection_refused"),
            (
                "Could not resolve hostname rental",
                "hostname_resolution_failed",
            ),
            ("Connection reset by peer", "connection_reset"),
            ("Connection closed by remote host", "connection_closed"),
            ("Broken pipe", "broken_pipe"),
            ("No route to host", "network_unreachable"),
            ("provider-specific detail", "unclassified_ssh_failure"),
        ] {
            assert_eq!(ssh_failure_category(message.as_bytes()), expected);
        }
    }

    #[test]
    fn desktop_configuration_retries_only_transient_ssh_errors() {
        for message in [
            "SSH to the rented container did not complete. Check the instance's SSH connection in Vast.",
            "The Vast SSH endpoint is unreachable or timed out. The managed key could not be tested.",
            "Vast's SSH endpoint did not complete the handshake. No managed key was authenticated. Check the instance's SSH connection in Vast.",
        ] {
            assert!(retryable_desktop_configuration_error(
                &AppError::Provisioning(message.into())
            ));
        }
        for message in [
            "The rental's SSH server rejected the managed public key. Check the public key attached to this instance in Vast.",
            "The SSH host key could not be verified. Check the current endpoint in Vast before retrying.",
            "A valid saved display EDID is required for the NVIDIA Xorg desktop. Regenerate it in Settings.",
        ] {
            assert!(!retryable_desktop_configuration_error(
                &AppError::Provisioning(message.into())
            ));
        }
        assert!(!retryable_desktop_configuration_error(&AppError::Timeout(
            "Docker setup stage timed out".into()
        )));
        assert_eq!(DESKTOP_CONFIGURATION_ATTEMPTS, 3);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn artifact_sender_closes_stdin_before_waiting_for_remote_output() {
        let mut child = tokio::process::Command::new("sh")
            .args(["-c", "cat >/dev/null; printf 'received\\n'"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let stdin = child.stdin.take().unwrap();
        let stdout = child.stdout.take().unwrap();
        let stderr = child.stderr.take().unwrap();
        let payload = vec![42; 1024 * 1024];
        let result = tokio::time::timeout(Duration::from_secs(5), async {
            let transmit =
                async { Ok::<_, AppError>(transmit_artifact(stdin, Some(&payload)).await) };
            tokio::try_join!(transmit, read_ssh_output(stdout), read_ssh_output(stderr))
        })
        .await
        .expect("receiver must observe EOF without a transfer deadline");
        let (sent, output, _) = result.unwrap();
        assert!(sent.is_ok());
        assert_eq!(output, b"received\n");
        assert!(child.wait().await.unwrap().success());
    }

    #[test]
    fn upload_acknowledgement_is_not_an_installation_result() {
        let uploaded = b"NOLAND_DOCKER_INSTALL_V1 run uploaded\n";
        let installed = b"NOLAND_DOCKER_INSTALL_V1 run installed\n";
        assert!(parse_artifact_result(uploaded, "run", "sunshine", true, "uploaded").is_ok());
        assert!(parse_artifact_result(uploaded, "other", "sunshine", true, "uploaded").is_err());
        assert!(parse_artifact_result(uploaded, "run", "sunshine", false, "uploaded").is_err());
        assert!(parse_artifact_result(installed, "run", "sunshine", true, "uploaded").is_err());
        assert!(parse_install_result(uploaded, "run", "sunshine", true).is_err());
        assert!(parse_install_result(installed, "run", "sunshine", true).is_ok());
        assert!(parse_artifact_result(
            &[uploaded.as_slice(), uploaded.as_slice()].concat(),
            "run",
            "sunshine",
            true,
            "uploaded"
        )
        .is_err());
    }

    #[test]
    fn ssh_banner_timeout_is_not_reported_as_key_rejection() {
        let hint = ssh_failure_hint(
            b"Connection timed out during banner exchange\nfixture private detail",
        );
        assert!(hint.contains("handshake"));
        assert!(!hint.contains("fixture"));
        assert!(
            ssh_failure_hint(b"root@host: Permission denied (publickey).")
                .contains("rejected the managed public key")
        );
    }

    #[test]
    fn compatibility_runtime_requires_exact_scoped_success_and_complete_transfer() {
        let line = b"NOLAND_DOCKER_SETUP_V1 42 proot_next_ready\n";
        assert!(parse_compatibility_runtime_result(line, 42, true, true).is_ok());
        assert!(parse_compatibility_runtime_result(line, 43, true, true).is_err());
        assert!(parse_compatibility_runtime_result(line, 42, false, true).is_err());
        assert!(parse_compatibility_runtime_result(line, 42, true, false).is_err());
        assert!(parse_compatibility_runtime_result(
            &[line.as_slice(), line.as_slice()].concat(),
            42,
            true,
            true
        )
        .is_err());
        assert!(parse_compatibility_runtime_result(
            b"NOLAND_DOCKER_SETUP_V1 42 pass\n",
            42,
            true,
            true
        )
        .is_err());
        assert!(parse_compatibility_runtime_result(
            b"NOLAND_DOCKER_SETUP_V1 42 artifact_mismatch\n",
            42,
            true,
            false
        )
        .is_err());
        assert!(parse_compatibility_runtime_result(b"", 42, true, true).is_err());
        assert!(parse_compatibility_runtime_result(
            &[b"banner\n".as_slice(), line.as_slice()].concat(),
            42,
            true,
            true
        )
        .is_err());
    }

    #[test]
    fn setup_requires_a_single_success_for_this_run() {
        let line = "NOLAND_DOCKER_SETUP_V1 run pass";
        assert!(parse_setup_result(format!("banner\n{line}\n").as_bytes(), "run").is_ok());
        assert!(parse_setup_result(line.as_bytes(), "other").is_err());
        assert!(parse_setup_result(format!("{line}\n{line}").as_bytes(), "run").is_err());
        assert!(parse_setup_result(b"NOLAND_DOCKER_SETUP_V1 run not_container", "run").is_err());
        assert!(parse_setup_result(b"NOLAND_DOCKER_SETUP_V1 run not_detected", "run").is_err());
    }
}
