//! Cloud-desktop runtime installed automatically through the provisioning SSH channel.
use super::remote_exec::RemoteExec;
use crate::errors::{AppError, AppResult};
use flate2::{write::GzEncoder, Compression};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::path::Path;
use std::time::Duration;

const BINARY: &str = "/usr/local/bin/noland-runtime";

pub(crate) fn docker_pin(
    context: &super::app_context::AppContext,
    instance_id: u64,
) -> AppResult<std::path::PathBuf> {
    let path = context
        .state_store
        .path()
        .parent()
        .ok_or_else(|| AppError::State("App data unavailable".into()))?
        .join(format!("docker-preflight-{instance_id}.known-hosts"));
    if !std::fs::metadata(&path).is_ok_and(|m| m.is_file() && m.len() > 0) {
        return Err(AppError::InvalidInput(
            "Managed Docker SSH host pin is missing".into(),
        ));
    }
    Ok(path)
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RuntimeStatus {
    pub enabled: bool,
    // Kept for compatibility with older clients. Provisioning does not require
    // a separate runtime release, public key, or signing secret.
    pub release_configured: bool,
    pub details: Option<serde_json::Value>,
}

impl RuntimeStatus {
    pub fn registered_apps(self) -> AppResult<Vec<RuntimeApp>> {
        let value = self
            .details
            .and_then(|mut details| details.get_mut("apps").map(serde_json::Value::take))
            .unwrap_or_else(|| serde_json::json!([]));
        serde_json::from_value(value).map_err(|error| AppError::Serialization(error.to_string()))
    }
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RuntimeApp {
    pub id: String,
    pub name: String,
    pub file: String,
    pub profile: String,
}

fn quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\"'\"'"))
}

pub async fn run(remote: &RemoteExec, user: &str, args: &[&str]) -> AppResult<serde_json::Value> {
    let command = format!(
        "sudo -n -i -u {} -- {} {}",
        quote(user),
        BINARY,
        args.iter().map(|s| quote(s)).collect::<Vec<_>>().join(" ")
    );
    let remote = remote.clone();
    let output =
        tokio::task::spawn_blocking(move || remote.ssh(&command, Duration::from_secs(240)))
            .await
            .map_err(|e| AppError::Command(e.to_string()))??;
    if output.status_code != 0 {
        return Err(AppError::Command(format!(
            "Runtime companion: {}",
            output.stderr.trim()
        )));
    }
    serde_json::from_str(output.stdout.trim())
        .map_err(|e| AppError::Serialization(format!("Invalid runtime response: {e}")))
}

/// Docker companion calls use the existing per-rental SSH pin and the observed
/// managed user/session, rather than the configurable KVM login user.
pub async fn run_docker(
    remote: &RemoteExec,
    known_hosts: &Path,
    instance_id: u64,
    args: &[&str],
) -> AppResult<serde_json::Value> {
    let script = include_str!("../../../scripts/runtime/run-managed-runtime.py");
    let line = format!(
        "{}python3 -I -c {} {} {}",
        if remote.is_root() { "" } else { "sudo -n -- " },
        quote(script),
        instance_id,
        args.iter()
            .map(|arg| quote(arg))
            .collect::<Vec<_>>()
            .join(" ")
    );
    let mut command = remote.pinned_automation_command(&line, known_hosts)?;
    command.kill_on_drop(true);
    let output = tokio::time::timeout(Duration::from_secs(240), command.output())
        .await
        .map_err(|_| AppError::Timeout("Runtime companion request timed out".into()))?
        .map_err(|error| AppError::Command(error.to_string()))?;
    if !output.status.success() {
        return Err(AppError::Command(format!(
            "Runtime companion: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        )));
    }
    serde_json::from_slice(&output.stdout)
        .map_err(|error| AppError::Serialization(format!("Invalid runtime response: {error}")))
}

pub async fn docker_status(
    remote: &RemoteExec,
    known_hosts: &Path,
    instance_id: u64,
) -> AppResult<RuntimeStatus> {
    let probe = run_docker(remote, known_hosts, instance_id, &["installed"]).await?;
    if probe.get("installed").and_then(serde_json::Value::as_bool) != Some(true) {
        return Ok(RuntimeStatus {
            enabled: false,
            release_configured: true,
            details: None,
        });
    }
    let details = run_docker(remote, known_hosts, instance_id, &["status", "--json"]).await?;
    Ok(RuntimeStatus {
        enabled: true,
        release_configured: true,
        details: Some(details),
    })
}

pub async fn status(remote: &RemoteExec, user: &str) -> AppResult<RuntimeStatus> {
    let probe = remote.clone();
    let output = tokio::task::spawn_blocking(move || {
        probe.ssh(&format!("test -x {BINARY}"), Duration::from_secs(15))
    })
    .await
    .map_err(|e| AppError::Command(e.to_string()))??;
    let enabled = output.status_code == 0;
    Ok(RuntimeStatus {
        enabled,
        release_configured: true,
        details: if enabled {
            Some(run(remote, user, &["status", "--json"]).await?)
        } else {
            None
        },
    })
}

pub async fn apps(remote: &RemoteExec, user: &str) -> AppResult<Vec<RuntimeApp>> {
    status(remote, user).await?.registered_apps()
}

// Embed the exact locked sources in every client build. No resource-directory
// discovery, published artifact URLs, or source checkout is needed by the user.
const SOURCES: &[(&str, &[u8])] = &[
    (
        "runtime-agent/Cargo.toml",
        include_bytes!("../../../runtime-agent/Cargo.toml"),
    ),
    (
        "runtime-agent/Cargo.lock",
        include_bytes!("../../../runtime-agent/Cargo.lock"),
    ),
    (
        "runtime-agent/src/main.rs",
        include_bytes!("../../../runtime-agent/src/main.rs"),
    ),
    (
        "runtime-agent/src/lib.rs",
        include_bytes!("../../../runtime-agent/src/lib.rs"),
    ),
    (
        "runtime-agent/src/engine.rs",
        include_bytes!("../../../runtime-agent/src/engine.rs"),
    ),
    (
        "runtime-agent/src/session.rs",
        include_bytes!("../../../runtime-agent/src/session.rs"),
    ),
    (
        "runtime-agent/src/elf.rs",
        include_bytes!("../../../runtime-agent/src/elf.rs"),
    ),
    (
        "runtime-agent/src/maintenance.rs",
        include_bytes!("../../../runtime-agent/src/maintenance.rs"),
    ),
    (
        "runtime-agent/src/store.rs",
        include_bytes!("../../../runtime-agent/src/store.rs"),
    ),
    (
        "runtime-agent/src/storage.rs",
        include_bytes!("../../../runtime-agent/src/storage.rs"),
    ),
    (
        "runtime-agent/src/launch_spec.rs",
        include_bytes!("../../../runtime-agent/src/launch_spec.rs"),
    ),
    (
        "runtime-agent/src/portable.rs",
        include_bytes!("../../../runtime-agent/src/portable.rs"),
    ),
    (
        "runtime-agent/src/workspace.rs",
        include_bytes!("../../../runtime-agent/src/workspace.rs"),
    ),
    (
        "runtime-agent/src/artifact.rs",
        include_bytes!("../../../runtime-agent/src/artifact.rs"),
    ),
    (
        "runtime-agent/src/gui.py",
        include_bytes!("../../../runtime-agent/src/gui.py"),
    ),
    (
        "runtime-contracts/Cargo.toml",
        include_bytes!("../../../runtime-contracts/Cargo.toml"),
    ),
    (
        "runtime-contracts/src/lib.rs",
        include_bytes!("../../../runtime-contracts/src/lib.rs"),
    ),
    (
        "runtime-contracts/src/storage.rs",
        include_bytes!("../../../runtime-contracts/src/storage.rs"),
    ),
    (
        "runtime-contracts/src/session.rs",
        include_bytes!("../../../runtime-contracts/src/session.rs"),
    ),
    (
        "runtime-images/ubuntu24/packages.txt",
        include_bytes!("../../../runtime-images/ubuntu24/packages.txt"),
    ),
    (
        "runtime-images/ubuntu24/prerequisites.json",
        include_bytes!("../../../runtime-images/ubuntu24/prerequisites.json"),
    ),
    (
        "scripts/runtime/maintain-runtime.py",
        include_bytes!("../../../scripts/runtime/maintain-runtime.py"),
    ),
    (
        "runtime-images/ubuntu24/glibc-probe.c",
        include_bytes!("../../../runtime-images/ubuntu24/glibc-probe.c"),
    ),
    (
        "scripts/runtime/install-cloud-runtime.sh",
        include_bytes!("../../../scripts/runtime/install-cloud-runtime.sh"),
    ),
];

fn source_bundle() -> AppResult<Vec<u8>> {
    bundle_sources(&[])
}

pub(crate) fn docker_source_bundle(binaries: Option<(&[u8], &[u8])>) -> AppResult<Vec<u8>> {
    let mut files: Vec<(&str, &[u8])> = vec![
        (
            "scripts/runtime/install-container-runtime.sh",
            include_bytes!("../../../scripts/runtime/install-container-runtime.sh"),
        ),
        (
            "scripts/runtime/proot-storage-journal.patch",
            include_bytes!("../../../scripts/runtime/proot-storage-journal.patch"),
        ),
        (
            "streaming-images/vast-docker/startup-sunshine-x11.py",
            include_bytes!("../../../streaming-images/vast-docker/startup-sunshine-x11.py"),
        ),
    ];
    if let Some((companion, audit)) = binaries {
        files.extend([
            ("prebuilt/noland-runtime", companion),
            ("prebuilt/proot-audit", audit),
        ]);
    }
    bundle_sources(&files)
}

fn bundle_sources(extra: &[(&str, &[u8])]) -> AppResult<Vec<u8>> {
    let mut archive = tar::Builder::new(GzEncoder::new(Vec::new(), Compression::default()));
    for (path, bytes) in SOURCES.iter().chain(extra) {
        let mut header = tar::Header::new_gnu();
        header.set_size(bytes.len() as u64);
        header.set_mode(0o644);
        header.set_cksum();
        archive
            .append_data(&mut header, path, *bytes)
            .map_err(|e| AppError::Command(e.to_string()))?;
    }
    archive
        .into_inner()
        .and_then(|gzip| gzip.finish())
        .map_err(|e| AppError::Command(e.to_string()))
}

pub async fn enable(remote: &RemoteExec, user: &str) -> AppResult<()> {
    if user.is_empty()
        || !user
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'_' | b'-'))
    {
        return Err(AppError::InvalidInput("Invalid desktop user".into()));
    }
    let bytes = source_bundle()?;
    let digest = hex::encode(Sha256::digest(&bytes));
    let script = format!(
        r#"set -eu
work=$(mktemp -d /var/tmp/noland-runtime-source.XXXXXXXX)
trap 'rm -rf -- "$work"' EXIT
cat > "$work/source.tgz"
printf '%s  %s\n' {digest} "$work/source.tgz" | sha256sum --check --status
tar -xzf "$work/source.tgz" -C "$work"
 NOLAND_REQUIRE_PREBUILT={require_prebuilt} bash "$work/scripts/runtime/install-cloud-runtime.sh" {user} {digest}
"#,
        digest = quote(&digest),
        user = quote(user),
        require_prebuilt = u8::from(!cfg!(debug_assertions))
    );
    let command = format!(
        "{}sh -c {}",
        if remote.is_root() { "" } else { "sudo -n " },
        quote(&script)
    );
    let remote = remote.clone();
    let output = tokio::task::spawn_blocking(move || {
        remote.ssh_with_stdin(&command, bytes, Duration::from_secs(2700))
    })
    .await
    .map_err(|e| AppError::Command(e.to_string()))??;
    if output.status_code != 0 {
        return Err(AppError::Provisioning(format!(
            "Cloud runtime setup failed (resume Provisioning to retry): {} {}",
            output.stderr.trim(),
            output.stdout.trim()
        )));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    #[test]
    fn quotes_remote_arguments() {
        assert_eq!(
            super::quote("/tmp/a'; $(touch nope)"),
            "'/tmp/a'\"'\"'; $(touch nope)'"
        );
    }

    #[test]
    fn embedded_sources_form_a_complete_locked_workspace_without_signing_configuration() {
        let bytes = super::source_bundle().unwrap();
        let mut archive = tar::Archive::new(flate2::read::GzDecoder::new(&bytes[..]));
        let paths = archive
            .entries()
            .unwrap()
            .map(|entry| {
                entry
                    .unwrap()
                    .path()
                    .unwrap()
                    .to_string_lossy()
                    .into_owned()
            })
            .collect::<Vec<_>>();
        assert!(paths.contains(&"runtime-agent/src/gui.py".into()));
        assert!(paths.contains(&"runtime-agent/Cargo.lock".into()));
        assert!(paths.contains(&"runtime-agent/src/portable.rs".into()));
        assert!(paths.contains(&"runtime-agent/src/workspace.rs".into()));
        assert!(paths.contains(&"runtime-contracts/src/lib.rs".into()));
        assert!(paths.contains(&"runtime-contracts/src/storage.rs".into()));
        assert!(paths.contains(&"runtime-contracts/src/session.rs".into()));
        assert!(paths.contains(&"runtime-agent/src/storage.rs".into()));
        assert!(paths.contains(&"runtime-agent/src/launch_spec.rs".into()));
        assert!(paths.contains(&"scripts/runtime/install-cloud-runtime.sh".into()));
        assert!(paths
            .iter()
            .all(|path| !path.contains("target/") && !path.contains(".pem")));
    }

    #[test]
    fn docker_bundle_contains_container_installer_and_managed_descriptor_helper() {
        let bytes = super::docker_source_bundle(None).unwrap();
        let mut archive = tar::Archive::new(flate2::read::GzDecoder::new(&bytes[..]));
        let paths = archive
            .entries()
            .unwrap()
            .map(|entry| entry.unwrap().path().unwrap().into_owned())
            .collect::<Vec<_>>();
        for path in [
            "runtime-agent/Cargo.lock",
            "runtime-contracts/src/session.rs",
            "runtime-images/ubuntu24/packages.txt",
            "runtime-images/ubuntu24/glibc-probe.c",
            "scripts/runtime/install-container-runtime.sh",
            "scripts/runtime/proot-storage-journal.patch",
            "streaming-images/vast-docker/startup-sunshine-x11.py",
        ] {
            assert!(
                paths.iter().any(|p| p == std::path::Path::new(path)),
                "{path}"
            );
        }
    }
}
