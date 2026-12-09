//! One Drive backend and connection pool shared by a restore's pack workers.
//! It exposes only the pack directory over a Unix socket in the private
//! credential workspace. No local file cache, listener port, or OAuth copy.

use std::os::unix::fs::{FileTypeExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;
use std::time::Duration;

use tokio::process::Command;
use tokio::sync::OnceCell;

use super::ReapedChild;
use crate::RemoteKey;

pub(super) struct DrivePackReader {
    socket: PathBuf,
    server: OnceCell<Option<Mutex<ReapedChild>>>,
}

impl DrivePackReader {
    pub(super) fn in_private_session(config: &Path) -> Option<Self> {
        let directory = config.parent()?;
        let info = directory.symlink_metadata().ok()?;
        if !directory.is_absolute() || !info.is_dir() || info.permissions().mode() & 0o077 != 0 {
            return None;
        }
        let socket = directory.join(format!("packs-{}.sock", uuid::Uuid::new_v4().simple()));
        Some(Self {
            socket,
            server: OnceCell::new(),
        })
    }

    #[cfg(test)]
    pub(super) fn running_fixture(socket: PathBuf) -> Self {
        let mut child = Command::new("sleep");
        child.arg("30").kill_on_drop(true);
        let server = OnceCell::new();
        assert!(server
            .set(Some(Mutex::new(ReapedChild(child.spawn().unwrap()))))
            .is_ok());
        Self { socket, server }
    }

    pub(super) async fn stream_command(
        &self,
        extra_args: &[String],
        packs_remote: &str,
        key: &RemoteKey,
        invocations: &AtomicU64,
    ) -> Option<Command> {
        let mut command = pack_request(&self.socket, key)?;
        let server = self
            .server
            .get_or_init(|| async {
                self.start(extra_args, packs_remote, invocations)
                    .await
                    .map(Mutex::new)
            })
            .await
            .as_ref()?;
        let alive = server.lock().ok()?.try_wait().ok()?.is_none();
        if !alive {
            return None;
        }
        command
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        Some(command)
    }

    async fn start(
        &self,
        extra_args: &[String],
        packs_remote: &str,
        invocations: &AtomicU64,
    ) -> Option<ReapedChild> {
        let address = format!("unix://{}", self.socket.to_str()?);
        let mut child = ReapedChild(
            Command::new("rclone")
                .args(extra_args)
                .args(["serve", "http", packs_remote, "--addr", &address])
                .args([
                    "--rc=false",
                    "--read-only",
                    "--disable-dir-list",
                    "--disable-zip",
                    "--poll-interval",
                    "0",
                    "--vfs-cache-mode",
                    "off",
                    "--vfs-read-chunk-size",
                    "0",
                    "--vfs-handle-caching",
                    "0s",
                    "--server-write-timeout",
                    "0s",
                ])
                // rclone otherwise prefers inherited activation sockets over --addr.
                .env_remove("LISTEN_FDS")
                .env_remove("LISTEN_PID")
                .env_remove("LISTEN_FDNAMES")
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .kill_on_drop(true)
                .spawn()
                .ok()?,
        );
        invocations.fetch_add(1, Ordering::Relaxed);
        tokio::time::timeout(Duration::from_secs(15), async {
            loop {
                if child.try_wait().ok()?.is_some() {
                    return None;
                }
                if self
                    .socket
                    .symlink_metadata()
                    .is_ok_and(|info| info.file_type().is_socket())
                {
                    return Some(child);
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        })
        .await
        .ok()?
    }
}

fn pack_request(socket: &Path, key: &RemoteKey) -> Option<Command> {
    let (shard, file) = key.as_str().strip_prefix("packs/")?.split_once('/')?;
    let id = file.strip_suffix(".pack")?;
    if shard.len() != 2
        || !shard.bytes().all(|byte| byte.is_ascii_alphanumeric())
        || id.is_empty()
        || !id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"-_".contains(&byte))
    {
        return None;
    }
    let mut command = Command::new("curl");
    command.args([
        "--disable",
        "--silent",
        "--show-error",
        "--fail",
        "--globoff",
        "--noproxy",
        "*",
        "--proto",
        "=http",
        "--connect-timeout",
        "5",
        "--location",
        "--max-redirs",
        "0",
        "--unix-socket",
    ]);
    command
        .arg(socket)
        .arg(format!("http://localhost/{shard}/{file}"));
    Some(command)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::OsStr;

    #[test]
    fn a_pack_request_is_bound_to_the_private_socket_and_cannot_redirect() {
        let socket = Path::new("/run/noland/private/packs.sock");
        let command = pack_request(socket, &RemoteKey::new("packs/ab/ab01-23.pack")).unwrap();
        let args = command.as_std().get_args().collect::<Vec<_>>();
        assert_eq!(args.first().copied(), Some(OsStr::new("--disable")));
        assert!(args
            .windows(2)
            .any(|pair| pair == [OsStr::new("--unix-socket"), socket.as_os_str()]));
        assert!(args
            .windows(2)
            .any(|pair| pair == [OsStr::new("--max-redirs"), OsStr::new("0")]));
        assert_eq!(
            args.last().copied(),
            Some(OsStr::new("http://localhost/ab/ab01-23.pack"))
        );
        for key in [
            "packs/ab/a%2f.pack",
            "packs/ab/nested/x.pack",
            "catalog/LATEST",
            "packs/../a.pack",
        ] {
            assert!(pack_request(socket, &RemoteKey::new(key)).is_none());
        }
    }
}
