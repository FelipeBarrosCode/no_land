//! Pinned rental artifacts and a platform-gated native desktop relay default.
use std::{
    env,
    path::{Path, PathBuf},
};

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
    fn descriptor(self) -> Descriptor {
        // These pins identify the existing local snapshots, not arbitrary future
        // builder output. Updating a snapshot requires an explicit pin review.
        match self {
            Self::Sunshine => Descriptor {
                label: "patched Sunshine package (Linux x86-64)",
                filename: "noland-sunshine-x11-fixed.deb",
                sha256: "41c7ab5286c54e4c8b4aa32b4f4c8407bcb3d03cb3c250b71a63ac6e49f48afb",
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
        }
    }
}

pub(super) async fn read(kind: Kind) -> AppResult<Artifact> {
    read_descriptor(kind.descriptor(), true).await
}

pub(in crate::services) async fn read_desktop_relay() -> AppResult<Artifact> {
    let mut descriptor = Kind::Relay.descriptor();
    descriptor.label = "native desktop relay binary";
    // Never share a native override with Linux rental uploads.
    descriptor.path_var = "NOLAND_DESKTOP_RELAY_ARTIFACT";
    descriptor.pin_var = "NOLAND_DESKTOP_RELAY_SHA256";
    if cfg!(all(target_os = "macos", target_arch = "aarch64")) {
        descriptor.directory = "macos-aarch64";
        descriptor.filename = "noland-docker-relay";
        descriptor.sha256 = "c2f6fb490e53399584f9c05862c4252e29a48ababe9c77c14c0720b6f2d6f08f";
    }
    let artifact = read_descriptor(
        descriptor,
        cfg!(all(target_os = "linux", target_arch = "x86_64"))
            || cfg!(all(target_os = "macos", target_arch = "aarch64")),
    )
    .await?;
    validate_native_executable(&artifact.bytes)?;
    Ok(artifact)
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
}
