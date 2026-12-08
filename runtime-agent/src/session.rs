use crate::store::{private_dir, private_file, Store};
use anyhow::{Context, Result};
use std::{
    fs,
    io::Write,
    path::PathBuf,
    process::{Command, Stdio},
};

use noland_runtime_contracts::session::{ExecutionEngine, RuntimeSessionV1};
use noland_runtime_contracts::SessionDescriptor as Descriptor;

pub struct Session {
    pub descriptor: Descriptor,
    pub dir: PathBuf,
    pub authority: PathBuf,
    pub x_socket: PathBuf,
    pub engine: ExecutionEngine,
    pub config_home: PathBuf,
    pub generation: Option<String>,
}

pub fn clean_command(program: &str) -> Command {
    let mut c = Command::new(program);
    // Do not inherit launcher/provider environment hints that force software
    // graphics, restrict GPU visibility or clamp application worker counts.
    // CPU scheduling/affinity and device permissions remain parent-owned.
    c.env_clear()
        .env("PATH", "/usr/local/bin:/usr/bin:/bin:/usr/sbin:/sbin")
        .env("LANG", "C.UTF-8");
    c
}

/// Preserve store selection across env_clear without passing arbitrary loader,
/// display or sandbox overrides into a detached worker.
pub fn inherit_store_environment(command: &mut Command) {
    for key in ["XDG_DATA_HOME", "XDG_STATE_HOME", "XDG_CONFIG_HOME"] {
        if let Some(value) = std::env::var_os(key) {
            command.env(key, value);
        }
    }
}

fn create_workspace(store: &Store) -> Result<PathBuf> {
    // Driver copies and probe homes can be large. /run/user/<uid> is a
    // systemd-managed tmpfs with its own quota, even when RAM and the main disk
    // have plenty of room. Share the runtime state filesystem instead; Noland
    // imposes no separate workspace size limit and does not remount system tmpfs.
    let base = store.state.join("sessions");
    private_dir(&base)?;
    let dir = base.join(uuid::Uuid::new_v4().to_string());
    private_dir(&dir)?;
    Ok(dir)
}

impl Session {
    pub fn discover(store: &Store) -> Result<Self> {
        anyhow::ensure!(
            cfg!(target_os = "linux"),
            "Runtime execution requires a Linux parent"
        );
        #[cfg(unix)]
        let (uid, gid) = unsafe { (libc::getuid(), libc::getgid()) };
        #[cfg(not(unix))]
        let (uid, gid) = (0, 0);
        anyhow::ensure!(
            uid != 0,
            "Run the companion as the desktop user, never root"
        );
        let home = PathBuf::from(std::env::var("HOME")?);
        anyhow::ensure!(home.is_absolute(), "HOME must be absolute");
        let user_output = clean_command("id").arg("-un").output()?;
        anyhow::ensure!(
            user_output.status.success(),
            "Cannot determine desktop identity"
        );
        let user = String::from_utf8(user_output.stdout)?.trim().to_string();
        let managed = read_managed_session(&home, uid, gid, &user)?;
        let config_home = managed
            .as_ref()
            .map(|s| s.xdg_config_home.clone())
            .or_else(|| crate::store::xdg_path("XDG_CONFIG_HOME"))
            .unwrap_or_else(|| home.join(".config"));
        let pulse_socket = if let Some(managed) = &managed {
            managed.pulse_socket.clone()
        } else {
            [
                PathBuf::from(format!("/run/user/{uid}/pulse/native")),
                config_home.join("pulse/native"),
            ]
            .into_iter()
            .find(|p| p.exists())
        };
        let driver = clean_command("timeout")
            .args([
                "5",
                "nvidia-smi",
                "--query-gpu=driver_version",
                "--format=csv,noheader",
            ])
            .output()
            .ok()
            .filter(|o| o.status.success())
            .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string());
        let descriptor = Descriptor {
            display: managed
                .as_ref()
                .map(|s| s.display.clone())
                .unwrap_or_else(|| crate::DISPLAY.into()),
            authority_source: managed
                .as_ref()
                .map(|s| s.authority_source.to_string_lossy().into_owned())
                .unwrap_or_else(|| crate::XAUTHORITY.into()),
            user,
            uid,
            gid,
            home,
            pulse_socket,
            driver_identity: driver,
        };
        let dir = if managed
            .as_ref()
            .is_some_and(|s| s.engine == ExecutionEngine::Proot)
        {
            private_session_directory(uid)?
        } else {
            create_workspace(store)?
        };
        let authority = dir.join("Xauthority");
        Ok(Self {
            descriptor,
            dir,
            authority,
            x_socket: managed
                .as_ref()
                .map(|s| s.x_socket.clone())
                .unwrap_or_else(|| crate::XSOCKET.into()),
            engine: managed.as_ref().map(|s| s.engine).unwrap_or_default(),
            config_home,
            generation: managed.map(|s| s.generation),
        })
    }
    pub fn refresh_authority(&self) -> Result<()> {
        if self.generation.is_some() {
            let bytes = fs::read(&self.descriptor.authority_source)
                .context("Cannot read the managed session Xauthority")?;
            anyhow::ensure!(
                !bytes.is_empty() && bytes.len() < 65536,
                "Invalid managed display credentials"
            );
            let mut file = private_file(&self.authority)?;
            file.set_len(0)?;
            file.write_all(&bytes)?;
            return Ok(());
        }
        let output = clean_command("sudo")
            .args(["-n", "/usr/local/libexec/noland-runtime-session"])
            .stderr(Stdio::null())
            .output()
            .context("No Land session credential helper is unavailable")?;
        anyhow::ensure!(
            output.status.success() && !output.stdout.is_empty() && output.stdout.len() < 65536,
            "Cannot refresh display credentials; repair the companion installation"
        );
        let mut file = private_file(&self.authority)?;
        file.set_len(0)?;
        file.write_all(&output.stdout)?;
        // Cookie bytes stay in this process/private file, never structured output.
        Ok(())
    }
}

fn private_session_directory(uid: u32) -> Result<PathBuf> {
    // PRoot translates pathname sockets to host paths. A HOME/state fallback can
    // exceed sockaddr_un.sun_path even though the guest uses /tmp/dbus-<id>.
    let candidate = PathBuf::from(format!("/run/user/{uid}"));
    #[cfg(unix)]
    let use_runtime_dir = {
        use std::os::unix::fs::MetadataExt;
        fs::symlink_metadata(&candidate)
            .is_ok_and(|m| m.is_dir() && m.uid() == uid && m.mode() & 0o077 == 0)
    };
    #[cfg(not(unix))]
    let use_runtime_dir = false;
    let base = if use_runtime_dir {
        candidate
    } else {
        PathBuf::from("/tmp")
    };
    let path = base.join(format!("nlr-{}", uuid::Uuid::new_v4().simple()));
    let mut builder = fs::DirBuilder::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    // Atomic creation, never recursively chmod/chown shared /tmp or reuse a link.
    builder.create(&path)?;
    Ok(path)
}

#[cfg(all(test, target_os = "linux"))]
mod proot_tests {
    use super::*;
    use std::os::unix::{fs::MetadataExt, net::UnixListener};

    #[test]
    fn private_proot_session_supports_real_dbus_length_socket_paths() {
        let path = private_session_directory(unsafe { libc::getuid() }).unwrap();
        let meta = fs::symlink_metadata(&path).unwrap();
        assert_eq!(meta.mode() & 0o777, 0o700);
        fs::create_dir(path.join("tmp")).unwrap();
        let socket = path.join("tmp/dbus-0123456789");
        let listener = UnixListener::bind(&socket).unwrap();
        drop(listener);
        fs::remove_dir_all(path).unwrap();
    }
}

fn read_managed_session(
    home: &std::path::Path,
    uid: u32,
    gid: u32,
    user: &str,
) -> Result<Option<RuntimeSessionV1>> {
    let docker = home == std::path::Path::new("/opt/noland/runtime/session");
    let path = std::path::Path::new(if docker {
        "/opt/noland/runtime/runtime-session.json"
    } else {
        "/etc/noland-runtime/session.json"
    });
    let metadata = match fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound && !docker => return Ok(None),
        Err(error) => {
            return Err(error).context("SESSION_DESCRIPTOR_REQUIRED: repair runtime session setup")
        }
    };
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        anyhow::ensure!(
            metadata.uid() == 0
                && metadata.mode() & 0o022 == 0
                && metadata.is_file()
                && metadata.len() <= 16384,
            "Untrusted runtime session descriptor"
        );
    }
    let descriptor: RuntimeSessionV1 = serde_json::from_slice(&fs::read(path)?)?;
    descriptor.validate().map_err(anyhow::Error::msg)?;
    anyhow::ensure!(
        descriptor.home == home
            && descriptor.uid == uid
            && descriptor.gid == gid
            && descriptor.user == user,
        "Runtime session identity does not match this user"
    );
    if docker {
        anyhow::ensure!(
            descriptor.engine == ExecutionEngine::Proot,
            "Docker session requires the managed PRoot engine"
        );
    }
    Ok(Some(descriptor))
}
impl Drop for Session {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.dir);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn commands_do_not_add_cpu_gpu_or_thread_caps_to_the_clean_environment() {
        let command = clean_command("bwrap");
        let environment = command
            .get_envs()
            .map(|(name, value)| {
                (
                    name.to_string_lossy().into_owned(),
                    value.unwrap().to_string_lossy().into_owned(),
                )
            })
            .collect::<std::collections::BTreeMap<_, _>>();
        assert_eq!(environment.len(), 2);
        assert_eq!(
            environment["PATH"],
            "/usr/local/bin:/usr/bin:/bin:/usr/sbin:/sbin"
        );
        assert_eq!(environment["LANG"], "C.UTF-8");
        assert_eq!(command.get_program(), "bwrap");
        assert_eq!(command.get_args().count(), 0);
        #[cfg(unix)]
        {
            let output = clean_command("/usr/bin/env").output().unwrap();
            assert!(output.status.success());
            let environment = String::from_utf8(output.stdout).unwrap();
            let lines = environment.lines().collect::<Vec<_>>();
            // Do not print inherited environment values if this ever regresses.
            assert!(lines.len() == 2);
            assert!(lines
                .iter()
                .all(|line| line.starts_with("PATH=") || line.starts_with("LANG=")));
        }
    }

    #[test]
    fn workspaces_share_state_storage_without_using_user_runtime_tmpfs() {
        let root = tempfile::tempdir().unwrap();
        let store = Store::from_paths(crate::store::StorePaths {
            data: root.path().join("data"),
            state: root.path().join("state"),
        });
        let first = create_workspace(&store).unwrap();
        let second = create_workspace(&store).unwrap();
        assert_eq!(first.parent(), Some(store.state.join("sessions").as_path()));
        assert_eq!(second.parent(), first.parent());
        assert_ne!(first, second);
        assert!(first.is_dir() && second.is_dir());
        #[cfg(unix)]
        {
            use std::os::unix::fs::{MetadataExt, PermissionsExt};
            assert_eq!(
                fs::metadata(&first).unwrap().dev(),
                fs::metadata(&store.state).unwrap().dev()
            );
            for path in [&first, &second, &store.state.join("sessions")] {
                assert_eq!(
                    fs::metadata(path).unwrap().permissions().mode() & 0o777,
                    0o700
                );
            }
        }
        // Creating a later workspace never cleans or changes another session.
        fs::write(first.join("active-session"), b"keep").unwrap();
        create_workspace(&store).unwrap();
        assert_eq!(fs::read(first.join("active-session")).unwrap(), b"keep");
    }
}
