// SPDX-License-Identifier: GPL-3.0-only
//! One authenticated rcd per guarded backup/config generation. Requests use
//! private sockets directly. No CLI client, shell, TCP port or shared rc state.
use super::upload_attempt::Event;
use super::*;
use base64::{engine::general_purpose::STANDARD, Engine};
use serde_json::{json, Value};
use std::collections::VecDeque;
use std::os::unix::fs::{DirBuilderExt, FileTypeExt, MetadataExt};
use std::sync::Mutex;
use std::time::Duration;
use tokio::net::UnixStream;
use uuid::Uuid;

type Reply<T> = std::result::Result<T, RcloneFailure>;
fn invalid() -> RcloneFailure {
    RcloneFailure {
        class: RemoteErrorClass::Permanent,
        message: "invalid private rclone response".into(),
    }
}
fn unavailable() -> RcloneFailure {
    RcloneFailure {
        class: RemoteErrorClass::Retryable,
        message: "private rclone session unavailable".into(),
    }
}
fn remote(message: &str) -> RcloneFailure {
    let class = classify_remote_error(None, message);
    RcloneFailure {
        class: if class == RemoteErrorClass::NotFound {
            RemoteErrorClass::Permanent
        } else {
            class
        },
        message: "private rclone request failed; provider diagnostics withheld".into(),
    }
}

#[derive(Default)]
pub(super) struct Pool {
    current: Mutex<Option<Arc<Server>>>,
    starting: tokio::sync::Mutex<()>,
}

impl Drop for Pool {
    fn drop(&mut self) {
        self.close();
    }
}

type Identity = (u64, u64, i64, i64);
fn identity(path: &Path) -> Reply<Identity> {
    let m = path.symlink_metadata().map_err(|_| invalid())?;
    if !m.is_file() || !path.is_absolute() {
        return Err(invalid());
    }
    Ok((m.dev(), m.ino(), m.ctime(), m.ctime_nsec()))
}

pub(super) struct Server {
    identity: Identity,
    process: Mutex<Option<DaemonProcess>>,
    socket: PathBuf,
    authorization: String,
}

impl Drop for Server {
    fn drop(&mut self) {
        self.stop();
        let _ = std::fs::remove_file(&self.socket);
        if let Some(parent) = self.socket.parent() {
            let _ = std::fs::remove_dir(parent);
        }
    }
}

impl Pool {
    #[cfg(test)]
    #[allow(dead_code)] // Used by the native OAuth publication fixture.
    pub(super) fn fixture(&self, process: DaemonProcess) {
        *self.current.lock().unwrap() = Some(Arc::new(Server {
            identity: (0, 0, 0, 0),
            process: Mutex::new(Some(process)),
            socket: PathBuf::new(),
            authorization: String::new(),
        }));
    }
    pub(super) fn close(&self) {
        self.current
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take();
    }
    pub(super) async fn server(&self, storage: &RcloneStorage) -> Reply<Arc<Server>> {
        let _guard = self.starting.lock().await;
        storage.check_daemon_grant().map_err(|_| invalid())?;
        let config = match storage.extra_args.as_slice() {
            [flag, path, ..] if flag == "--config" => Path::new(path),
            _ => return Err(invalid()),
        };
        let parent = config.parent().ok_or_else(invalid)?;
        let meta = parent.symlink_metadata().map_err(|_| invalid())?;
        if !meta.is_dir() || meta.mode() & 0o077 != 0 {
            return Err(invalid());
        }
        let id = identity(config)?;
        {
            let mut current = self.current.lock().map_err(|_| invalid())?;
            if let Some(s) = current.as_ref() {
                if s.identity == id && s.alive() {
                    return Ok(s.clone());
                }
            }
            // Outstanding jobs keep their own Arc until they finish.
            current.take();
        }
        let mut command = storage.daemon_command().map_err(|_| invalid())?;
        let name = format!("rc-{}", Uuid::new_v4().simple());
        let mut dir = parent.join(&name);
        // sockaddr_un is only 104 bytes on Darwin. Create an exclusive
        // private directory when the guarded config path is too long.
        if dir.as_os_str().len() > 98 {
            dir = Path::new("/tmp").join(name);
        }
        std::fs::DirBuilder::new()
            .mode(0o700)
            .create(&dir)
            .map_err(|_| invalid())?;
        let password = Uuid::new_v4().simple().to_string();
        let server = Arc::new(Server {
            identity: id,
            process: Mutex::new(None),
            socket: dir.join("s"),
            authorization: STANDARD.encode(format!("backup:{password}")),
        });
        command
            .args(&storage.extra_args)
            .args([
                "rcd",
                "--rc-addr",
                "unix://s",
                "--rc-no-auth=false",
                "--rc-serve",
                "--retries",
                "1",
                "--low-level-retries",
                "1",
                "--rc-job-expire-duration",
                "2m",
                "--rc-job-expire-interval",
                "15s",
                "--fs-cache-expire-duration",
                "2m",
            ])
            .current_dir(dir)
            .env("RCLONE_RC_USER", "backup")
            .env("RCLONE_RC_PASS", password)
            .env_remove("LISTEN_FDS")
            .env_remove("LISTEN_PID")
            .env_remove("LISTEN_FDNAMES")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .kill_on_drop(true);
        let process = storage
            .start_daemon(&mut command)
            .await
            .map_err(|_| invalid())?;
        storage
            .metrics
            .rclone_invocations
            .fetch_add(1, Ordering::Relaxed);
        *server.process.lock().map_err(|_| invalid())? = Some(process);
        tokio::time::timeout(Duration::from_secs(15), async {
            while !server
                .socket
                .symlink_metadata()
                .is_ok_and(|m| m.file_type().is_socket())
            {
                if !server.alive() {
                    return Err(unavailable());
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            Ok(())
        })
        .await
        .map_err(|_| unavailable())??;
        if identity(config)? != id {
            return Err(unavailable());
        }
        storage.check_daemon_grant().map_err(|_| invalid())?;
        *self.current.lock().map_err(|_| invalid())? = Some(server.clone());
        Ok(server)
    }
}

impl Server {
    fn alive(&self) -> bool {
        self.process
            .lock()
            .ok()
            .and_then(|mut p| p.as_mut()?.child.try_wait().ok())
            .is_some_and(|exit| exit.is_none())
    }
    fn stop(&self) {
        self.process
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take();
    }

    // HTTP/1.0 requests deliberately use close framing, including large
    // responses. Only the local control socket is short-lived; provider
    // connection pools live inside rclone.
    async fn request(
        &self,
        path: &str,
        body: Option<Value>,
        bound: usize,
    ) -> Reply<(u16, Vec<u8>)> {
        let method = if body.is_some() { "POST" } else { "GET" };
        let data = body.map(|v| v.to_string()).unwrap_or_default();
        let mut stream = UnixStream::connect(&self.socket)
            .await
            .map_err(|_| unavailable())?;
        let header=format!("{method} /{path} HTTP/1.0\r\nHost: localhost\r\nAuthorization: Basic {}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",self.authorization,data.len());
        stream
            .write_all(header.as_bytes())
            .await
            .map_err(|_| unavailable())?;
        stream
            .write_all(data.as_bytes())
            .await
            .map_err(|_| unavailable())?;
        let mut reader = BufReader::new(stream);
        let mut remaining = 16384u64;
        let mut status = None;
        let mut length = None;
        loop {
            let mut line = String::new();
            let n = (&mut reader)
                .take(remaining)
                .read_line(&mut line)
                .await
                .map_err(|_| unavailable())?;
            if n == 0 || !line.ends_with("\r\n") {
                return Err(unavailable());
            }
            remaining -= n as u64;
            if line == "\r\n" {
                break;
            }
            if status.is_none() {
                status = Some(
                    line.split_whitespace()
                        .nth(1)
                        .and_then(|v| v.parse::<u16>().ok())
                        .ok_or_else(invalid)?,
                );
            } else if let Some((key, v)) = line.split_once(':') {
                if key.eq_ignore_ascii_case("content-length") {
                    length = Some(v.trim().parse::<usize>().map_err(|_| invalid())?);
                } else if key.eq_ignore_ascii_case("transfer-encoding") {
                    return Err(invalid());
                }
            }
        }
        let status = status.ok_or_else(invalid)?;
        let cap = if status == 200 { bound } else { 64 * 1024 };
        let mut bytes = Vec::new();
        let mut chunk = [0u8; 16384];
        while bytes.len() <= cap {
            let count = chunk.len().min(cap + 1 - bytes.len());
            let n = reader
                .read(&mut chunk[..count])
                .await
                .map_err(|_| unavailable())?;
            if n == 0 {
                break;
            }
            if bytes.capacity() < bytes.len() + n {
                let target = (bytes.capacity().max(8192) * 2)
                    .max(bytes.len() + n)
                    .min(cap + 1);
                bytes
                    .try_reserve_exact(target - bytes.len())
                    .map_err(|_| invalid())?;
            }
            bytes.extend_from_slice(&chunk[..n]);
        }
        if bytes.len() <= cap && length.is_some_and(|n| n != bytes.len()) {
            return Err(unavailable());
        }
        if method == "GET" && status == 200 && length.is_none() {
            return Err(invalid());
        }
        Ok((status, bytes))
    }

    async fn post(&self, method: &str, body: Value) -> Reply<Value> {
        let cap = if method == "operations/list" {
            64 << 20
        } else {
            4 << 20
        };
        let (status, bytes) = self.request(method, Some(body), cap).await?;
        if bytes.len() > cap {
            return Err(invalid());
        }
        let value: Value = serde_json::from_slice(&bytes).map_err(|_| invalid())?;
        if status == 200 {
            return Ok(value);
        }
        let message = value["error"].as_str().ok_or_else(invalid)?;
        if status == 404
            && method == "operations/list"
            && value["path"] == method
            && value["status"] == 404
            && message == "error in ListJSON: directory not found"
        {
            return Ok(json!({"list":[]}));
        }
        Err(remote(message))
    }
}

fn escape(s: &str) -> String {
    let mut encoded = String::new();
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || b"-._~/".contains(&b) {
            encoded.push(b as char);
        } else {
            encoded.push_str(&format!("%{b:02X}"));
        }
    }
    encoded
}

/// Backend options belong to an immutable filesystem cache key. Changing
/// options/set globally would race other jobs with different part grants.
fn destination(storage: &RcloneStorage, args: &[String]) -> Reply<String> {
    let mut name = storage.remote.clone();
    for pair in storage
        .transfer_profile()
        .rclone_backend_args
        .chunks_exact(2)
    {
        let value = args
            .windows(2)
            .find(|w| w[0] == pair[0])
            .ok_or_else(invalid)?;
        let (_, option) = pair[0]
            .trim_start_matches("--")
            .split_once('-')
            .ok_or_else(invalid)?;
        if !value[1].bytes().all(|b| b.is_ascii_alphanumeric()) {
            return Err(invalid());
        }
        name.push_str(&format!(",{}={}", option.replace('-', "_"), value[1]));
    }
    Ok(RcloneRoot {
        remote_name: name,
        root: storage.root.clone(),
    }
    .remote_path())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;
    fn fixture() -> (StagingTree, RcloneStorage, PathBuf) {
        let dir = StagingTree::new("persistent-test").unwrap();
        std::fs::set_permissions(&dir.root, std::fs::Permissions::from_mode(0o700)).unwrap();
        let config = dir.root.join("local.conf");
        std::fs::write(&config, "[fixture]\ntype = local\n").unwrap();
        let cloud = dir.root.join("cloud");
        std::fs::create_dir(&cloud).unwrap();
        let mut storage =
            RcloneStorage::new("fixture", cloud.to_string_lossy()).with_upload_session();
        storage.extra_args = vec!["--config".into(), config.display().to_string()];
        (dir, storage, config)
    }

    #[test]
    fn multipart_grants_are_request_scoped() {
        let (_dir, mut storage, _config) = fixture();
        let kind = ProviderKind::FastStore;
        let profile = TransferProfile::for_provider(kind, "s3").unwrap();
        storage.command_builder = RcloneCommandBuilder::new(kind, "s3", profile.clone()).unwrap();
        let mut args = profile.rclone_backend_args;
        let four = destination(&storage, &args).ok().unwrap();
        crate::link::Profile::tune_upload(None, &mut args, 1);
        let one = destination(&storage, &args).ok().unwrap();
        assert!(four.starts_with("fixture,upload_cutoff=128M,chunk_size=16M,upload_concurrency=4:"));
        assert_eq!(
            one,
            four.replace("upload_concurrency=4", "upload_concurrency=1")
        );
        assert_eq!(storage.remote, "fixture");
    }

    #[test]
    fn malformed_inventory_never_authorizes_absence_or_escapes_prefix() {
        let key = RemoteKey::new("maintenance/activity");
        for (data, list) in [
            (
                json!({"list":[{"Path":"elsewhere/key","Size":1,"IsDir":false}]}),
                true,
            ),
            (json!({"list":null}), true),
            (json!({}), false),
            (json!({"item":{"Path":"other"}}), false),
        ] {
            assert!(matches!(
                decode_inventory(data, &key, list),
                Err(RcloneFailure {
                    class: RemoteErrorClass::Permanent,
                    ..
                })
            ));
        }
    }

    #[tokio::test]
    #[ignore = "requires packaged rclone on PATH; local filesystem only"]
    async fn persistent_daemon_abort_reaps_before_retry() {
        let (dir, mut storage, _) = fixture();
        storage
            .extra_args
            .extend(["--bwlimit".into(), "64k".into()]);
        let input = dir.root.join("source");
        std::fs::write(&input, vec![7u8; 1 << 20]).unwrap();
        let key = RemoteKey::new("packs/ab/cancel.pack");
        let pool = storage.upload_pool().unwrap();
        let server = pool.server(&storage).await.ok().unwrap();
        let result = tokio::time::timeout(
            Duration::from_millis(350),
            storage.upload_immutable(&input, &key),
        )
        .await;
        assert!(result.is_err());
        assert!(!server.alive());
        assert_eq!(storage.upload_limiter.active(), 0);
        assert!(storage.stat(&key).await.unwrap().is_none());
        assert_eq!(storage.operation_metrics().rclone_invocations, 2);
        pool.close();
    }

    #[tokio::test]
    #[ignore = "requires packaged rclone on PATH; local filesystem only"]
    async fn persistent_daemon_many_packs_survive_process_replacement() {
        let (dir, storage, _) = fixture();
        let input = dir.root.join("sealed");
        std::fs::write(&input, vec![3; 4096]).unwrap();
        let uploads: Vec<_> = (0..128)
            .map(|i| ImmutableUpload {
                local: input.clone(),
                key: RemoteKey::new(format!("packs/aa/{i}.pack")),
            })
            .collect();
        let pool = storage.upload_pool().unwrap();
        let old = pool.server(&storage).await.ok().unwrap();
        let first = storage.upload_immutable_bulk(&uploads).await.unwrap();
        assert_eq!(first.len(), 128);
        assert_eq!(storage.operation_metrics().rclone_invocations, 1);
        assert_eq!(storage.operation_metrics().bytes_uploaded, 128 * 4096);
        old.stop();
        assert!(!old.alive());
        let second = storage.upload_immutable_bulk(&uploads).await.unwrap();
        assert_eq!(second.len(), 128);
        assert_eq!(storage.operation_metrics().rclone_invocations, 2);
        assert_eq!(storage.operation_metrics().bytes_uploaded, 128 * 4096);
    }

    #[tokio::test]
    #[ignore = "requires packaged rclone on PATH; local filesystem only"]
    async fn persistent_daemon_concurrent_packs_metadata_and_rotation() {
        let (dir, storage, config) = fixture();
        let prefix = RemoteKey::new("packs/ab");
        let a = prefix.join("a.pack");
        let b = prefix.join("b.pack");
        let input = dir.root.join("input");
        let bytes = vec![193u8; 3 << 20];
        std::fs::write(&input, &bytes).unwrap();
        assert!(storage.list_prefix(&prefix).await.unwrap().is_empty());
        assert!(storage.stat(&a).await.unwrap().is_none());
        let (left, right) = tokio::join!(
            storage.upload_immutable(&input, &a),
            storage.upload_immutable(&input, &b)
        );
        left.unwrap();
        right.unwrap();
        assert_eq!(storage.list_prefix(&prefix).await.unwrap().len(), 2);
        assert_eq!(
            storage.stat(&a).await.unwrap().unwrap().size,
            bytes.len() as u64
        );
        assert_eq!(
            storage.read_small(&a, bytes.len() as u64).await.unwrap(),
            bytes
        );
        assert!(matches!(
            storage.read_small(&a, 10).await,
            Err(StateError::Integrity(_))
        ));
        assert!(matches!(
            storage.read_small(&prefix.join("absent"), 10).await,
            Err(StateError::NotFound(_))
        ));
        let key = RemoteKey::new("metadata/a [1].enc");
        storage
            .put_small_versioned(Bytes::from_static(b"\0\xff"), &key)
            .await
            .unwrap();
        assert_eq!(storage.read_small(&key, 2).await.unwrap(), b"\0\xff");
        storage.upload_immutable(&input, &a).await.unwrap();
        assert_eq!(storage.operation_metrics().rclone_invocations, 1);
        assert_eq!(
            storage.operation_metrics().bytes_uploaded,
            2 * bytes.len() as u64 + 2
        );
        let replacement = config.with_extension("next");
        std::fs::copy(&config, &replacement).unwrap();
        std::fs::rename(replacement, &config).unwrap();
        assert!(storage.stat(&a).await.unwrap().is_some());
        assert_eq!(storage.operation_metrics().rclone_invocations, 2);
        let conflict = dir.root.join("different");
        std::fs::write(&conflict, b"different").unwrap();
        assert!(storage.upload_immutable(&conflict, &a).await.is_err());
        assert_eq!(
            std::fs::read(dir.root.join("cloud/packs/ab/a.pack")).unwrap(),
            bytes
        );
        assert_eq!(storage.operation_metrics().rclone_invocations, 2);
        let server = storage
            .persistent
            .as_ref()
            .unwrap()
            .server(&storage)
            .await
            .ok()
            .unwrap();
        let socket = server.socket.clone();
        drop(server);
        drop(storage);
        assert!(!socket.exists());
    }
}

pub(super) struct Job {
    server: Arc<Server>,
    group: String,
    id: u64,
    finished: bool,
    next: tokio::time::Instant,
    interval: Duration,
    pending: VecDeque<Event>,
    expected: HashMap<String, u64>,
}

impl Drop for Job {
    fn drop(&mut self) {
        // Dropping a future cannot await job/stop. Never leave a writer
        // accessing a staging tree after its permit/lease is returned.
        if !self.finished {
            self.server.stop();
        }
    }
}

impl Job {
    pub(super) async fn start(
        pool: &Pool,
        storage: &RcloneStorage,
        args: &[String],
        expected: HashMap<String, u64>,
    ) -> Reply<Self> {
        let number = |flag: &str| {
            args.windows(2)
                .find(|w| w[0] == flag)
                .and_then(|w| w[1].parse::<usize>().ok())
                .filter(|n| *n > 0)
                .ok_or_else(invalid)
        };
        let root = storage.root_remote();
        let source = args.windows(2).find(|w| w[1] == root).ok_or_else(invalid)?;
        if args[0] != "copy" || !Path::new(&source[0]).is_absolute() {
            return Err(invalid());
        }
        let group = Uuid::new_v4().simple().to_string();
        let body = json!({"_async":true,"_group":group,"srcFs":source[0],"dstFs":destination(storage,args)?,
            "_config":{"Immutable":args.iter().any(|s|s=="--immutable"),"NoTraverse":true,
            "Transfers":number("--transfers")?,"Checkers":number("--checkers")?,
            "LowLevelRetries":number("--low-level-retries")?}});
        let server = pool.server(storage).await?;
        let mut job = Self {
            server,
            group,
            id: 0,
            finished: false,
            next: tokio::time::Instant::now() + Duration::from_millis(10),
            interval: Duration::from_millis(20),
            pending: VecDeque::new(),
            expected,
        };
        // Arm cancellation before submission: a lost reply may hide a live job.
        let response =
            tokio::time::timeout(Duration::from_secs(15), job.server.post("sync/copy", body))
                .await
                .map_err(|_| unavailable())??;
        job.id = response["jobid"].as_u64().ok_or_else(invalid)?;
        Ok(job)
    }

    pub(super) async fn stop(&mut self) {
        if self.finished {
            return;
        }
        let stopped = tokio::time::timeout(Duration::from_secs(5), async {
            self.server
                .post("job/stop", json!({"jobid":self.id}))
                .await?;
            loop {
                let state = self
                    .server
                    .post("job/status", json!({"jobid":self.id}))
                    .await?;
                if state["finished"] == true && state["group"] == self.group {
                    return Ok::<(), RcloneFailure>(());
                }
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
        })
        .await;
        if !matches!(stopped, Ok(Ok(()))) {
            self.server.stop();
        }
        self.finished = true;
    }

    pub(super) async fn next(&mut self) -> Reply<Event> {
        if let Some(event) = self.pending.pop_front() {
            return Ok(event);
        }
        tokio::time::sleep_until(self.next).await;
        let state = self
            .server
            .post("job/status", json!({"jobid":self.id}))
            .await?;
        if state["id"] != self.id || state["group"] != self.group {
            return Err(invalid());
        }
        let finished = state["finished"].as_bool().ok_or_else(invalid)?;
        let group = json!({"group":self.group});
        let stats = self.server.post("core/stats", group.clone()).await?;
        if !stats["bytes"].is_u64() {
            return Err(invalid());
        }
        if finished {
            let failure = if state["success"] == true && state["error"] == "" {
                None
            } else {
                Some(remote(state["error"].as_str().ok_or_else(invalid)?))
            };
            let records = self.server.post("core/transferred", group.clone()).await?;
            let transfers = records["transferred"].as_array().ok_or_else(invalid)?;
            let mut receipts = VecDeque::new();
            let mut confirmed = std::collections::HashSet::new();
            for record in transfers {
                if record["group"] != self.group || record["error"] != "" {
                    continue;
                }
                let name = record["name"].as_str().ok_or_else(invalid)?;
                let Some(size) = self.expected.get(name) else {
                    continue;
                };
                if record["size"] != *size {
                    continue;
                }
                if record["checked"] == true && record["what"] == "checking" {
                    confirmed.insert(name);
                } else if record["checked"] == false
                    && record["what"] == "transferring"
                    && record["bytes"] == *size
                {
                    confirmed.insert(name);
                    receipts.push_back(Event::Copied(name.to_owned()));
                }
            }
            // Never infer immutable pack reuse from a missing transfer record.
            let failure = failure.or_else(|| {
                self.expected
                    .keys()
                    .any(|k| k.starts_with("packs/") && !confirmed.contains(k.as_str()))
                    .then(unavailable)
            });
            self.finished = true;
            self.pending = receipts;
            self.pending.push_back(Event::Finished(failure));
            // Cancellation after the receipt must not resubmit this job.
            let _ = self.server.post("core/stats-delete", group).await;
        } else {
            self.next = tokio::time::Instant::now() + self.interval;
            self.interval = (self.interval * 2).min(Duration::from_millis(200));
        }
        Ok(Event::Stats(stats))
    }
}

impl Pool {
    pub(super) async fn read(
        &self,
        storage: &RcloneStorage,
        key: &RemoteKey,
        bound: usize,
    ) -> Reply<Vec<u8>> {
        let fs = storage.root_remote();
        if fs.contains(']') {
            return Err(invalid());
        }
        let path = format!("[{}]/{}", escape(&fs), escape(key.as_str()));
        let server = self.server(storage).await?;
        let (status, data) =
            tokio::time::timeout(storage.control_timeout, server.request(&path, None, bound))
                .await
                .map_err(|_| unavailable())??;
        if status == 200 {
            return Ok(data);
        }
        let error: Value = serde_json::from_slice(&data).map_err(|_| invalid())?;
        let message = error["error"].as_str().ok_or_else(invalid)?;
        if status == 404
            && error["status"] == 404
            && error["path"] == key.as_str()
            && message == "failed to find object: object not found"
        {
            return Err(RcloneFailure {
                class: RemoteErrorClass::NotFound,
                message: "object absent".into(),
            });
        }
        Err(remote(message))
    }

    pub(super) async fn inventory(
        &self,
        storage: &RcloneStorage,
        key: &RemoteKey,
        list: bool,
    ) -> Reply<String> {
        let server = self.server(storage).await?;
        let method = if list {
            "operations/list"
        } else {
            "operations/stat"
        };
        let response = tokio::time::timeout(
            storage.control_timeout,
            server.post(
                method,
                json!({
                    "fs":storage.root_remote(),"remote":key.as_str(),
                    "opt":{"recurse":list,"noModTime":true,"noMimeType":true}
                }),
            ),
        )
        .await
        .map_err(|_| unavailable())??;
        decode_inventory(response, key, list)
    }
}

fn decode_inventory(mut response: Value, key: &RemoteKey, list: bool) -> Reply<String> {
    if list {
        let prefix = format!("{}/", key.as_str());
        let mut items: Vec<ListedObject> =
            serde_json::from_value(response["list"].take()).map_err(|_| invalid())?;
        for item in &mut items {
            item.path = item
                .path
                .strip_prefix(&prefix)
                .ok_or_else(invalid)?
                .to_owned();
        }
        serde_json::to_string(&items).map_err(|_| invalid())
    } else {
        let item = response.get_mut("item").ok_or_else(invalid)?.take();
        if item.is_null() {
            return Err(RcloneFailure {
                class: RemoteErrorClass::NotFound,
                message: "object absent".into(),
            });
        }
        if item["Path"] != key.as_str() {
            return Err(invalid());
        }
        Ok(item.to_string())
    }
}
