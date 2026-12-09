//! Pinned rental artifacts and a platform-gated native desktop relay default.
use std::{
    env,
    io::Read,
    path::{Path, PathBuf},
};

use flate2::read::GzDecoder;
use sha2::{Digest, Sha256};
use tokio::io::AsyncReadExt;

use crate::errors::{AppError, AppResult};

const MAX_ARTIFACT_BYTES: u64 = 128 * 1024 * 1024;

pub(in crate::services) struct Artifact {
    pub(in crate::services) bytes: Vec<u8>,
    pub(in crate::services) digest: String,
}

pub(super) enum Kind {
    Sunshine,
    Relay,
    StateAgent,
}

struct Descriptor {
    label: &'static str,
    filename: &'static str,
    sha256: &'static str,
    path_var: &'static str,
    pin_var: &'static str,
    directory: &'static str,
}

impl Kind {
    fn descriptor(&self) -> Descriptor {
        // These pins identify the existing local snapshots, not arbitrary future
        // builder output. Updating a snapshot requires an explicit pin review.
        match self {
            Self::Sunshine => Descriptor {
                label: "patched Sunshine package (Linux x86-64)",
                filename: "noland-sunshine-x11-fixed.deb",
                sha256: "768dbe41b0df63aedcec9d6501d039bb6863d6eab5ffeb6bf0f678f30dc25f39",
                path_var: "NOLAND_DOCKER_SUNSHINE_DEB",
                pin_var: "NOLAND_DOCKER_SUNSHINE_SHA256",
                directory: "linux-x86_64",
            },
            Self::Relay => Descriptor {
                label: "No Land rental relay binary (Linux x86-64)",
                filename: "noland-docker-relay-diagnostics",
                sha256: "66ea89e10a7d1385e49aabca7833be711d32eb7ae0cf67a4c4a3f8f1e6d9143d",
                path_var: "NOLAND_DOCKER_RELAY_ARTIFACT",
                pin_var: "NOLAND_DOCKER_RELAY_SHA256",
                directory: "linux-x86_64",
            },
            Self::StateAgent => Descriptor {
                label: "Shared Storage agent (Linux x86-64 development build)",
                filename: "noland-state-agent",
                sha256: "718e08787c0874b13bb232271de8cb5873e0d8aaa39ca47454ba2b851cb8325c",
                path_var: "NOLAND_DOCKER_STATE_AGENT_BINARY",
                pin_var: "NOLAND_DOCKER_STATE_AGENT_SHA256",
                directory: "linux-x86_64",
            },
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(super) enum RentalArch {
    #[serde(rename = "x86_64")]
    X86_64,
    #[serde(rename = "aarch64")]
    Aarch64,
}

impl RentalArch {
    pub(super) fn detect(kernel: &str, userspace: &str) -> AppResult<Self> {
        match (kernel, userspace) {
            ("x86_64", "amd64") => Ok(Self::X86_64),
            ("aarch64", "arm64") => Ok(Self::Aarch64),
            _ => Err(failure(format!(
                "Unsupported or mismatched Docker rental architecture ({kernel}, {userspace}). Expected x86_64/amd64 or aarch64/arm64."
            ))),
        }
    }

    fn name(self) -> &'static str {
        match self {
            Self::X86_64 => "x86_64",
            Self::Aarch64 => "aarch64",
        }
    }
}

pub(super) fn docker_rental_architecture(report: &str) -> AppResult<RentalArch> {
    let fields: Vec<_> = report.split_ascii_whitespace().collect();
    let [kernel, userspace, distro, libc] = fields.as_slice() else {
        return Err(failure(
            "SSH answered but did not confirm the rental architecture and libc.".into(),
        ));
    };
    let arch = RentalArch::detect(kernel, userspace)?;
    let version = libc
        .split_once('.')
        .and_then(|(major, minor)| Some((major.parse::<u32>().ok()?, minor.parse::<u32>().ok()?)));
    if version.is_none_or(|version| version < (2, 39)) {
        let distro = if distro.len() <= 48
            && distro
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || b"-_.".contains(&byte))
        {
            distro
        } else {
            "Linux"
        };
        let detected = match version {
            Some((major, minor)) => format!("glibc {major}.{minor}"),
            None => "glibc not detected".into(),
        };
        return Err(failure(format!(
            "Docker rental {distro} ({detected}) is incompatible with the streaming bundle. Select an Ubuntu 24.04-compatible Docker image with glibc 2.39 or newer."
        )));
    }
    Ok(arch)
}

pub(super) async fn read(kind: Kind, arch: RentalArch) -> AppResult<Artifact> {
    let descriptor = kind.descriptor();
    let artifact = match (env::var_os(descriptor.path_var), env::var_os(descriptor.pin_var)) {
        (None, None) => match read_built_artifact(arch, descriptor.filename).await? {
            Some(artifact) => artifact,
            None if arch == RentalArch::X86_64 && cfg!(debug_assertions) => {
                read_descriptor(descriptor, true).await?
            }
            None => return Err(failure(format!(
                "The bundled Linux {} {} is missing. Build and package the Docker rental artifacts.",
                arch.name(), descriptor.filename,
            ))),
        },
        _ => read_descriptor(descriptor, false).await?,
    };
    if matches!(kind, Kind::Relay)
        && !native_executable_matches(&artifact.bytes, "linux", arch.name())
    {
        return Err(failure(format!(
            "The rental relay is not a Linux {} executable.",
            arch.name()
        )));
    }
    Ok(artifact)
}

pub(super) async fn read_built_artifact(
    arch: RentalArch,
    filename: &str,
) -> AppResult<Option<Artifact>> {
    let checksums = match arch {
        RentalArch::X86_64 => option_env!("NOLAND_DOCKER_X86_64_CHECKSUMS"),
        RentalArch::Aarch64 => option_env!("NOLAND_DOCKER_AARCH64_CHECKSUMS"),
    };
    let Some(checksums) = checksums else {
        return Ok(None);
    };
    let pin = checksums
        .split(';')
        .find_map(|entry| {
            let (pin, name) = entry.split_once("  ")?;
            (name == filename).then_some(pin)
        })
        .ok_or_else(|| {
            failure(format!(
                "The Linux {} build manifest lacks {filename}.",
                arch.name()
            ))
        })?;
    let directory = format!("linux-{}", arch.name());
    if let Some(artifact) = read_packaged_artifact(&directory, filename, pin).await? {
        return Ok(Some(artifact));
    }
    #[cfg(debug_assertions)]
    {
        let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../streaming-images/vast-docker/bundled")
            .join(directory)
            .join(filename);
        return read_verified(&path, pin, filename).await.map(Some);
    }
    #[cfg(not(debug_assertions))]
    Err(failure(format!(
        "The packaged Linux {} artifact {filename} is missing.",
        arch.name()
    )))
}

async fn read_packaged_artifact(
    directory: &str,
    filename: &str,
    pin: &str,
) -> AppResult<Option<Artifact>> {
    let Some(root) = env::var_os("NOLAND_TAURI_RESOURCE_DIR") else {
        return Ok(None);
    };
    let path = PathBuf::from(root)
        .join("_up_/streaming-images/vast-docker/bundled")
        .join(directory)
        .join(format!("{filename}.gz"));
    match tokio::fs::metadata(&path).await {
        Ok(_) => read_artifact(&path, pin, filename, true).await.map(Some),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(file_error("inspect", &path, filename, error)),
    }
}

/// Use the same release-built agent bundle shipped for VM installations.
/// Development builds may explicitly select a tested Linux binary and its pin.
pub(super) async fn read_state_agent(arch: RentalArch) -> AppResult<Artifact> {
    let path_var = "NOLAND_DOCKER_STATE_AGENT_BINARY";
    let pin_var = "NOLAND_DOCKER_STATE_AGENT_SHA256";
    let artifact = match (env::var_os(path_var), env::var_os(pin_var)) {
        (Some(path), Some(pin)) => {
            let pin = pin.to_str().ok_or_else(|| invalid_pin(pin_var))?;
            if path.is_empty() || pin.len() != 64 || !pin.bytes().all(|b| b.is_ascii_hexdigit()) {
                return Err(invalid_pin(pin_var));
            }
            read_verified(&PathBuf::from(path), pin, "Shared Storage agent").await?
        }
        (None, None) => {
            let archive = Path::new("prebuilt")
                .join(arch.name())
                .join("agents.tar.gz");
            let bundled = env::var_os("NOLAND_TAURI_RESOURCE_DIR")
                .map(|root| PathBuf::from(root).join("_up_/state-agent").join(&archive));
            let path = match bundled {
                Some(path) if !cfg!(debug_assertions) || path.exists() => path,
                _ => super::super::shared_storage::agent_runtime::locate_state_agent_source_dir()?
                    .join(archive),
            };
            if cfg!(debug_assertions) && arch == RentalArch::X86_64 && !path.exists() {
                // Same pinned development-artifact resolver as Sunshine/relay.
                // Release installations always use their full agent bundle.
                read_descriptor(Kind::StateAgent.descriptor(), true).await?
            } else {
                tokio::task::spawn_blocking(move || read_agent_bundle(&path))
                    .await
                    .map_err(|e| failure(format!("Shared Storage artifact reader failed: {e}")))??
            }
        }
        _ => {
            return Err(failure(format!(
                "Set both {path_var} and {pin_var} for a Shared Storage agent override."
            )))
        }
    };
    if !native_executable_matches(&artifact.bytes, "linux", arch.name()) {
        return Err(failure(format!(
            "Shared Storage requires a Linux {} agent binary.",
            arch.name()
        )));
    }
    Ok(artifact)
}

fn read_agent_bundle(path: &Path) -> AppResult<Artifact> {
    use std::io::Read;
    let file = std::fs::File::open(path).map_err(|_| failure(
        "Bundled Shared Storage agent is missing. Build the remote-agent resources or set NOLAND_DOCKER_STATE_AGENT_BINARY and NOLAND_DOCKER_STATE_AGENT_SHA256 to a tested build.".into(),
    ))?;
    if file.metadata()?.len() > MAX_ARTIFACT_BYTES {
        return Err(failure("Shared Storage agent archive is oversized.".into()));
    }
    let mut archive = tar::Archive::new(flate2::read::GzDecoder::new(file));
    let mut binary = None;
    let mut checksums = None;
    for entry in archive.entries()? {
        let mut entry = entry?;
        let name = entry.path()?.into_owned();
        let slot = if name == Path::new("noland-state-agent") {
            &mut binary
        } else if name == Path::new("SHA256SUMS") {
            &mut checksums
        } else {
            continue;
        };
        let limit = if name == Path::new("SHA256SUMS") {
            16384
        } else {
            MAX_ARTIFACT_BYTES
        };
        if slot.is_some() || !entry.header().entry_type().is_file() || entry.size() > limit {
            return Err(failure(
                "Invalid Shared Storage agent archive entry.".into(),
            ));
        }
        let mut bytes = Vec::new();
        entry.read_to_end(&mut bytes)?;
        *slot = Some(bytes);
    }
    let bytes =
        binary.ok_or_else(|| failure("Shared Storage agent missing from bundle.".into()))?;
    let checksums = checksums.ok_or_else(|| failure("Shared Storage checksums missing.".into()))?;
    let checksums = std::str::from_utf8(&checksums)
        .map_err(|_| failure("Invalid Shared Storage checksums.".into()))?;
    let expected: Vec<_> = checksums
        .lines()
        .filter_map(|line| {
            let mut parts = line.split_whitespace();
            let hash = parts.next()?;
            let name = parts.next()?.trim_start_matches('*');
            (name == "noland-state-agent" && parts.next().is_none()).then_some(hash)
        })
        .collect();
    let digest = format!("{:x}", Sha256::digest(&bytes));
    if expected.len() != 1 || expected[0] != digest {
        return Err(failure("Shared Storage agent checksum mismatch.".into()));
    }
    Ok(Artifact { bytes, digest })
}

pub(in crate::services) async fn read_desktop_relay() -> AppResult<Artifact> {
    if env::var_os("NOLAND_DESKTOP_RELAY_ARTIFACT").is_none()
        && env::var_os("NOLAND_DESKTOP_RELAY_SHA256").is_none()
    {
        if cfg!(target_os = "linux") {
            let arch = if cfg!(target_arch = "aarch64") {
                RentalArch::Aarch64
            } else {
                RentalArch::X86_64
            };
            if let Some(artifact) =
                read_built_artifact(arch, Kind::Relay.descriptor().filename).await?
            {
                validate_native_executable(&artifact.bytes)?;
                return Ok(artifact);
            }
        }
        if cfg!(all(target_os = "macos", target_arch = "aarch64")) {
            if let Some(pin) = option_env!("NOLAND_DOCKER_MACOS_AARCH64_RELAY_SHA256") {
                let artifact = read_packaged_artifact("macos-aarch64", "noland-docker-relay", pin)
                    .await?
                    .ok_or_else(|| {
                        failure("The packaged Apple Silicon Docker relay is missing.".into())
                    })?;
                validate_native_executable(&artifact.bytes)?;
                return Ok(artifact);
            }
        }
    }
    let mut descriptor = Kind::Relay.descriptor();
    descriptor.label = "native desktop relay binary";
    // Never share a native override with Linux rental uploads.
    descriptor.path_var = "NOLAND_DESKTOP_RELAY_ARTIFACT";
    descriptor.pin_var = "NOLAND_DESKTOP_RELAY_SHA256";
    if cfg!(all(target_os = "macos", target_arch = "aarch64")) {
        descriptor.directory = "macos-aarch64";
        descriptor.filename = "noland-docker-relay";
        descriptor.sha256 = "07a0115b928ec67883f9f9cf3d9d3f2ae53e1bd747059323edd6322a8189dd75";
    }
    let artifact = read_descriptor(
        descriptor,
        cfg!(debug_assertions)
            && (cfg!(all(target_os = "linux", target_arch = "x86_64"))
                || cfg!(all(target_os = "macos", target_arch = "aarch64"))),
    )
    .await?;
    validate_native_executable(&artifact.bytes)?;
    Ok(artifact)
}

pub(crate) fn desktop_turn_supported() -> bool {
    // The CI Linux and Apple Silicon builds include the TURN adapter.
    match (
        env::var_os("NOLAND_DESKTOP_RELAY_ARTIFACT"),
        env::var_os("NOLAND_DESKTOP_RELAY_SHA256"),
    ) {
        (Some(path), Some(pin)) => {
            Path::new(&path).is_file()
                && pin.to_str().is_some_and(|pin| {
                    pin.len() == 64 && pin.bytes().all(|byte| byte.is_ascii_hexdigit())
                })
        }
        (None, None) => {
            (cfg!(all(target_os = "macos", target_arch = "aarch64"))
                && (cfg!(debug_assertions)
                    || option_env!("NOLAND_DOCKER_MACOS_AARCH64_RELAY_SHA256").is_some()))
                || (cfg!(all(target_os = "linux", target_arch = "x86_64"))
                    && option_env!("NOLAND_DOCKER_X86_64_CHECKSUMS").is_some())
                || (cfg!(all(target_os = "linux", target_arch = "aarch64"))
                    && option_env!("NOLAND_DOCKER_AARCH64_CHECKSUMS").is_some())
        }
        _ => false,
    }
}

fn validate_native_executable(bytes: &[u8]) -> AppResult<()> {
    let compatible = native_executable_matches(bytes, env::consts::OS, env::consts::ARCH);
    if !compatible {
        return Err(failure("The desktop relay artifact does not match this desktop's OS and architecture. Linux rental artifacts cannot run on macOS.".into()));
    }
    Ok(())
}

fn native_executable_matches(bytes: &[u8], os: &str, arch: &str) -> bool {
    if os == "macos" && matches!(arch, "aarch64" | "x86_64") {
        let cpu = if arch == "aarch64" {
            [0x0c, 0x00, 0x00, 0x01]
        } else {
            [0x07, 0x00, 0x00, 0x01]
        };
        bytes.len() >= 8 && bytes[..4] == [0xcf, 0xfa, 0xed, 0xfe] && bytes[4..8] == cpu
    } else if os == "linux" && matches!(arch, "x86_64" | "aarch64") {
        let machine = if arch == "x86_64" { [62, 0] } else { [183, 0] };
        bytes.len() >= 20
            && &bytes[..4] == b"\x7fELF"
            && bytes[4] == 2
            && bytes[5] == 1
            && bytes[18..20] == machine
    } else if os == "windows" && matches!(arch, "x86_64" | "aarch64") {
        if bytes.len() < 64 || &bytes[..2] != b"MZ" {
            return false;
        }
        let pe = u32::from_le_bytes(bytes[60..64].try_into().unwrap()) as usize;
        let Some(header) = bytes.get(pe..).and_then(|tail| tail.get(..6)) else {
            return false;
        };
        let machine = if arch == "x86_64" {
            [0x64, 0x86]
        } else {
            [0x64, 0xaa]
        };
        &header[..4] == b"PE\0\0" && header[4..6] == machine
    } else {
        false
    }
}

async fn read_descriptor(descriptor: Descriptor, allow_default: bool) -> AppResult<Artifact> {
    match (env::var_os(descriptor.path_var), env::var_os(descriptor.pin_var)) {
        (Some(path), Some(pin)) => {
            if path.is_empty() {
                return Err(failure(format!("{} must not be empty.", descriptor.path_var)));
            }
            let pin = pin.to_str().ok_or_else(|| invalid_pin(descriptor.pin_var))?;
            if pin.len() != 64 || !pin.bytes().all(|b| b.is_ascii_hexdigit()) {
                return Err(invalid_pin(descriptor.pin_var));
            }
            // An explicit selection is authoritative, including failure. Never
            // hide a broken override by substituting a different local artifact.
            return read_verified(&PathBuf::from(path), pin, descriptor.label).await;
        }
        (None, None) => {}
        _ => return Err(failure(format!(
            "Incomplete {} override: set both {} and {}. Partial overrides never fall back to defaults.",
            descriptor.label, descriptor.path_var, descriptor.pin_var,
        ))),
    }

    if !allow_default {
        return Err(failure(format!(
            "No pinned native desktop relay is available for {}-{}. Set both {} and {} to a trusted native executable and its SHA-256 pin. The Linux x86-64 default cannot run on this platform.",
            env::consts::OS, env::consts::ARCH, descriptor.path_var, descriptor.pin_var,
        )));
    }

    let mut candidates = Vec::new();
    // Deliberately independent of cwd, the npm launcher, and CARGO_TARGET_DIR.
    // Never consult a build machine's development tree in a release binary.
    #[cfg(debug_assertions)]
    {
        let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("target/host-dev-tools/streaming-artifacts");
        if descriptor.directory == "linux-x86_64" {
            candidates.push(root.join(descriptor.filename));
        }
        candidates.push(root.join(descriptor.directory).join(descriptor.filename));
    }

    // Approved Sunshine and Linux rental relay artifacts are tracked here for
    // fresh development checkouts. Verify compiled pins, not SHA256SUMS.
    // Release binaries must only use bundled resources or explicit overrides.
    #[cfg(debug_assertions)]
    candidates.push(
        PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../streaming-images/vast-docker/artifacts")
            .join(descriptor.directory)
            .join(descriptor.filename),
    );

    // main.rs initializes this from Tauri's platform-specific resource resolver.
    // Use that exact directory, not an ancestor/cwd scan or a downloaded manifest.
    if let Some(root) = env::var_os("NOLAND_TAURI_RESOURCE_DIR") {
        let root = PathBuf::from(root);
        if !root.is_absolute() {
            return Err(failure(
                "The Tauri resource directory must be absolute.".into(),
            ));
        }
        candidates.push(
            root.join("streaming-artifacts")
                .join(descriptor.directory)
                .join(descriptor.filename),
        );
        // Tauri's array resource layout for explicit ../ source files.
        candidates.push(
            root.join("_up_/streaming-images/vast-docker/artifacts")
                .join(descriptor.directory)
                .join(descriptor.filename),
        );
    }

    for path in &candidates {
        match tokio::fs::metadata(path).await {
            Ok(_) => return read_verified(path, descriptor.sha256, descriptor.label).await,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => return Err(file_error("inspect", path, descriptor.label, error)),
        }
    }
    let searched = candidates
        .iter()
        .map(|p| p.display().to_string())
        .collect::<Vec<_>>()
        .join(", ");
    Err(failure(format!(
        "Pinned {} is unavailable. Searched: {}. Stage the approved artifact described in streaming-images/vast-docker/provisioning-artifacts.md, or explicitly set both {} and {}. No download or unpinned fallback is permitted.",
        descriptor.label,
        if searched.is_empty() { "no Tauri resource directory initialized" } else { &searched },
        descriptor.path_var,
        descriptor.pin_var,
    )))
}

async fn read_verified(path: &Path, pin: &str, label: &str) -> AppResult<Artifact> {
    read_artifact(path, pin, label, false).await
}

async fn read_artifact(
    path: &Path,
    pin: &str,
    label: &str,
    compressed: bool,
) -> AppResult<Artifact> {
    // Check before opening so an accidental FIFO/device selection is rejected.
    let metadata = tokio::fs::metadata(path)
        .await
        .map_err(|error| file_error("inspect", path, label, error))?;
    if !metadata.is_file() {
        return Err(failure(format!(
            "The {label} at {} is not a regular file.",
            path.display()
        )));
    }
    let file = tokio::fs::File::open(path)
        .await
        .map_err(|error| file_error("open", path, label, error))?;
    let metadata = file
        .metadata()
        .await
        .map_err(|error| file_error("inspect opened file", path, label, error))?;
    if !metadata.is_file() {
        return Err(failure(format!(
            "The {label} at {} is not a regular file.",
            path.display()
        )));
    }
    if metadata.len() == 0 || metadata.len() > MAX_ARTIFACT_BYTES {
        return Err(invalid_size(path, label));
    }
    let mut bytes = Vec::new();
    file.take(MAX_ARTIFACT_BYTES + 1)
        .read_to_end(&mut bytes)
        .await
        .map_err(|error| file_error("read", path, label, error))?;
    if bytes.is_empty() || bytes.len() as u64 > MAX_ARTIFACT_BYTES {
        return Err(invalid_size(path, label));
    }
    if compressed {
        bytes = tokio::task::spawn_blocking(move || {
            let mut decoded = Vec::new();
            GzDecoder::new(bytes.as_slice())
                .take(MAX_ARTIFACT_BYTES + 1)
                .read_to_end(&mut decoded)?;
            Ok::<_, std::io::Error>(decoded)
        })
        .await
        .map_err(|error| AppError::Command(error.to_string()))?
        .map_err(|error| file_error("decompress", path, label, error))?;
        if bytes.is_empty() || bytes.len() as u64 > MAX_ARTIFACT_BYTES {
            return Err(invalid_size(path, label));
        }
    }
    let digest = hex::encode(Sha256::digest(&bytes));
    if !digest.eq_ignore_ascii_case(pin) {
        return Err(failure(format!(
            "SHA-256 mismatch for {label} at {}: expected {pin}, got {digest}. Refusing to use the artifact or fall back.",
            path.display(),
        )));
    }
    // Callers upload or privately stage these bytes, never reopen the source path.
    Ok(Artifact { bytes, digest })
}

fn invalid_pin(variable: &str) -> AppError {
    failure(format!(
        "{variable} must contain exactly 64 ASCII hexadecimal characters (no whitespace)."
    ))
}

fn invalid_size(path: &Path, label: &str) -> AppError {
    failure(format!(
        "The {label} at {} must be nonempty and at most {MAX_ARTIFACT_BYTES} bytes.",
        path.display()
    ))
}

fn file_error(action: &str, path: &Path, label: &str, error: std::io::Error) -> AppError {
    failure(format!(
        "Could not {action} {label} at {}: {error}",
        path.display()
    ))
}

fn failure(message: String) -> AppError {
    AppError::Provisioning(message)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rental_artifacts_match_the_kernel_and_package_architecture() {
        assert_eq!(
            RentalArch::detect("x86_64", "amd64").unwrap(),
            RentalArch::X86_64
        );
        assert_eq!(
            RentalArch::detect("aarch64", "arm64").unwrap(),
            RentalArch::Aarch64
        );
        for (kernel, userspace) in [
            ("x86_64", "arm64"),
            ("aarch64", "amd64"),
            ("riscv64", "riscv64"),
        ] {
            assert!(RentalArch::detect(kernel, userspace).is_err());
        }
    }

    #[test]
    fn docker_provisioning_checks_glibc_before_selecting_the_bundle() {
        assert_eq!(
            docker_rental_architecture("x86_64 amd64 ubuntu-24.04 2.39").unwrap(),
            RentalArch::X86_64
        );
        assert_eq!(
            docker_rental_architecture("aarch64 arm64 ubuntu-26.04 2.41").unwrap(),
            RentalArch::Aarch64
        );
        let error = docker_rental_architecture("x86_64 amd64 ubuntu-22.04 2.35")
            .unwrap_err()
            .to_string();
        assert!(error.contains("ubuntu-22.04 (glibc 2.35)"));
        assert!(docker_rental_architecture("aarch64 arm64 alpine-3.23 unknown").is_err());
        assert!(docker_rental_architecture("x86_64 arm64 ubuntu-24.04 2.39").is_err());
    }

    #[cfg(any(
        all(target_os = "macos", target_arch = "aarch64"),
        all(target_os = "linux", target_arch = "x86_64")
    ))]
    #[tokio::test]
    async fn included_desktop_relay_is_resolved_and_native() {
        let artifact = read_desktop_relay().await.unwrap();
        validate_native_executable(&artifact.bytes).unwrap();
        assert!(!artifact.digest.is_empty());
    }

    #[test]
    fn native_relay_rejects_wrong_platform_and_truncated_artifacts() {
        assert!(validate_native_executable(b"").is_err());
        assert!(validate_native_executable(b"not an executable").is_err());
        #[cfg(target_os = "macos")]
        assert!(validate_native_executable(b"\x7fELF\x02\x01\x00\x00").is_err());
    }

    #[test]
    fn storage_bundle_requires_one_matching_checksum_and_regular_binary() {
        fn bundle(entries: &[(&str, &[u8])]) -> AppResult<Artifact> {
            let path = std::env::temp_dir().join(format!("agent-{}.tar.gz", uuid::Uuid::new_v4()));
            let encoder = flate2::write::GzEncoder::new(
                std::fs::File::create(&path).unwrap(),
                flate2::Compression::fast(),
            );
            let mut archive = tar::Builder::new(encoder);
            for (name, bytes) in entries {
                let mut header = tar::Header::new_gnu();
                header.set_size(bytes.len() as u64);
                header.set_mode(0o644);
                header.set_cksum();
                archive.append_data(&mut header, name, *bytes).unwrap();
            }
            archive.into_inner().unwrap().finish().unwrap();
            let result = read_agent_bundle(&path);
            std::fs::remove_file(path).unwrap();
            result
        }
        let bytes = b"tested agent";
        let sum = format!("{:x}  noland-state-agent\n", Sha256::digest(bytes));
        let entries = [
            ("noland-state-agent", bytes.as_slice()),
            ("SHA256SUMS", sum.as_bytes()),
        ];
        assert_eq!(bundle(&entries).unwrap().bytes, bytes);
        assert!(bundle(&[entries[0]]).is_err());
        assert!(bundle(&[("noland-state-agent", b"changed"), entries[1]]).is_err());
        assert!(bundle(&[entries[0], entries[0], entries[1]]).is_err());
        assert!(bundle(&[entries[0], ("SHA256SUMS", sum.repeat(2).as_bytes())]).is_err());
    }
}
