use std::{
    path::{Path, PathBuf},
    process::{Command, Stdio},
};

use tokio::fs;

use crate::{
    errors::{AppError, AppResult},
    utils::{managed_binaries::configure_bundled_linux_runtime, process::configure_no_window},
};

use super::{os_detection::OsDetection, vast_api::VastApiClient};

fn locate_ssh_key_tool(tool: &str) -> Option<PathBuf> {
    let os = OsDetection::new();

    match tool {
        "ssh" => os.locate_app_managed_binary("ssh", "NOLAND_SSH_BIN", cfg!(target_os = "windows")),
        "ssh-keygen" => os.locate_app_managed_binary(
            "ssh-keygen",
            "NOLAND_SSH_KEYGEN_BIN",
            cfg!(target_os = "windows"),
        ),
        _ => None,
    }
}

fn resolve_ssh_key_tool(tool: &str) -> AppResult<PathBuf> {
    let os = OsDetection::new();
    locate_ssh_key_tool(tool).ok_or_else(|| {
        AppError::Command(format!(
            "`{tool}` is not available in the app bundle. {}",
            os.install_hint_for_tool(tool)
        ))
    })
}

#[derive(Debug, Clone)]
pub struct SshKeyPaths {
    pub private_key_path: PathBuf,
    pub public_key_path: PathBuf,
}

#[derive(Debug, Clone)]
pub struct SshKeyService {
    pub key_name: String,
}

impl SshKeyService {
    pub fn new(key_name: impl Into<String>) -> Self {
        Self {
            key_name: key_name.into(),
        }
    }

    pub async fn ensure_keypair(&self, root_dir: &Path) -> AppResult<SshKeyPaths> {
        let ssh_keygen_bin = resolve_ssh_key_tool("ssh-keygen")?;

        let keys_dir = root_dir.join("keys");
        fs::create_dir_all(&keys_dir).await?;

        let private_key_path = keys_dir.join(&self.key_name);
        let public_key_path = keys_dir.join(format!("{}.pub", &self.key_name));

        if private_key_path.exists() {
            let derived_public_key = derive_public_key(&ssh_keygen_bin, &private_key_path).await?;
            let stored_public_key = fs::read_to_string(&public_key_path)
                .await
                .unwrap_or_default();
            if normalize_key(&stored_public_key) != normalize_key(&derived_public_key) {
                fs::write(
                    &public_key_path,
                    format!("{} noland-connect\n", normalize_key(&derived_public_key)),
                )
                .await?;
            }
            return Ok(SshKeyPaths {
                private_key_path,
                public_key_path,
            });
        }

        // A public key without its private half can never authenticate. Remove
        // it before generating a complete replacement pair.
        if public_key_path.exists() {
            fs::remove_file(&public_key_path).await?;
        }

        let private_path_string = private_key_path.display().to_string();
        tokio::task::spawn_blocking(move || {
            let mut command = Command::new(&ssh_keygen_bin);
            configure_bundled_linux_runtime(
                &mut command,
                &ssh_keygen_bin,
                "ssh-runtime",
                OsDetection::new().managed_binary_target_triple(),
            );
            configure_no_window(&mut command);
            let output = command
                .stdin(Stdio::null())
                .arg("-t")
                .arg("ed25519")
                .arg("-f")
                .arg(&private_path_string)
                .arg("-N")
                .arg("")
                .arg("-C")
                .arg("noland-connect")
                .output()
                .map_err(|error| AppError::Command(format!("ssh-keygen failed: {error}")))?;

            if !output.status.success() {
                return Err(AppError::Command(format!(
                    "ssh-keygen exited with {}: {}",
                    output.status,
                    String::from_utf8_lossy(&output.stderr)
                )));
            }

            Ok::<(), AppError>(())
        })
        .await
        .map_err(|error| AppError::Command(format!("ssh-keygen task join failure: {error}")))??;

        Ok(SshKeyPaths {
            private_key_path,
            public_key_path,
        })
    }

    pub async fn load_key_into_agent(&self, key_path: &Path, _passphrase: &str) -> AppResult<()> {
        if !key_path.exists() {
            return Err(AppError::NotFound(format!(
                "SSH private key not found at {}",
                key_path.display()
            )));
        }

        Ok(())
    }

    pub async fn upload_public_key_if_missing(
        &self,
        vast_api: &VastApiClient,
        public_key_path: &Path,
    ) -> AppResult<bool> {
        let public_key = fs::read_to_string(public_key_path)
            .await?
            .trim()
            .to_string();
        if public_key.is_empty() {
            return Err(AppError::InvalidInput(
                "Generated SSH public key file is empty".to_string(),
            ));
        }

        let keys = vast_api.list_ssh_keys().await?;
        let already_uploaded = keys
            .iter()
            .any(|existing| normalize_key(&existing.key) == normalize_key(&public_key));

        if already_uploaded {
            return Ok(false);
        }

        vast_api.upload_ssh_key(&public_key).await?;
        Ok(true)
    }
}

async fn derive_public_key(ssh_keygen_bin: &Path, private_key_path: &Path) -> AppResult<String> {
    let ssh_keygen_bin = ssh_keygen_bin.to_path_buf();
    let private_key_path = private_key_path.to_path_buf();
    tokio::task::spawn_blocking(move || {
        let mut command = Command::new(&ssh_keygen_bin);
        configure_bundled_linux_runtime(
            &mut command,
            &ssh_keygen_bin,
            "ssh-runtime",
            OsDetection::new().managed_binary_target_triple(),
        );
        configure_no_window(&mut command);
        let output = command
            .stdin(Stdio::null())
            .arg("-y")
            .arg("-f")
            .arg(&private_key_path)
            .output()
            .map_err(|error| {
                AppError::Command(format!(
                    "Failed deriving the managed SSH public key from {}: {error}",
                    private_key_path.display()
                ))
            })?;
        if !output.status.success() {
            return Err(AppError::Command(format!(
                "Could not validate managed SSH private key {}: {}",
                private_key_path.display(),
                String::from_utf8_lossy(&output.stderr).trim()
            )));
        }
        let public_key = String::from_utf8_lossy(&output.stdout).trim().to_string();
        if normalize_key(&public_key).is_empty() {
            return Err(AppError::InvalidInput(
                "Managed SSH private key produced an empty public key".to_string(),
            ));
        }
        Ok(public_key)
    })
    .await
    .map_err(|error| AppError::Command(format!("ssh-keygen task join failure: {error}")))?
}

pub fn normalize_ssh_state_from_disk(
    state: &mut crate::models::app_state::PersistedAppState,
    app_data_dir: &Path,
) -> bool {
    let mut changed = false;
    let key_name = if state.ssh.key_name.trim().is_empty() {
        "nolandConnectSSH"
    } else {
        state.ssh.key_name.as_str()
    };

    let private_key_path = app_data_dir.join("keys").join(key_name);
    let public_key_path = app_data_dir.join("keys").join(format!("{key_name}.pub"));

    if private_key_path.exists() && public_key_path.exists() {
        let private_key_path = private_key_path.display().to_string();
        let public_key_path = public_key_path.display().to_string();

        if state.ssh.key_name != key_name {
            state.ssh.key_name = key_name.to_string();
            changed = true;
        }
        if state.ssh.private_key_path != private_key_path {
            state.ssh.private_key_path = private_key_path;
            changed = true;
        }
        if state.ssh.public_key_path != public_key_path {
            state.ssh.public_key_path = public_key_path;
            changed = true;
        }
    }

    changed
}

fn normalize_key(key: &str) -> String {
    key.trim()
        .split_whitespace()
        .take(2)
        .collect::<Vec<_>>()
        .join(" ")
}

#[cfg(all(test, unix))]
mod tests {
    use std::{
        collections::VecDeque,
        env,
        ffi::OsString,
        fs,
        os::unix::fs::PermissionsExt,
        path::{Path, PathBuf},
        sync::{Arc, Mutex as StdMutex},
    };

    use serde_json::{json, Value};
    use tempfile::TempDir;
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        net::{TcpListener, TcpStream},
        task::JoinHandle,
    };

    use super::{normalize_key, SshKeyService, VastApiClient};

    const PRIVATE_KEY: &str = "SYNTHETIC_PRIVATE_KEY_DO_NOT_UPLOAD";
    const PUBLIC_KEY: &str = "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIFixturePublicKey";
    const API_KEY: &str = "synthetic-onboarding-vast-key";

    static SSH_KEYGEN_ENV_LOCK: StdMutex<()> = StdMutex::new(());

    struct EnvOverride {
        name: &'static str,
        previous: Option<OsString>,
    }

    impl EnvOverride {
        fn set(name: &'static str, value: &Path) -> Self {
            let previous = env::var_os(name);
            env::set_var(name, value);
            Self { name, previous }
        }
    }

    impl Drop for EnvOverride {
        fn drop(&mut self) {
            if let Some(previous) = self.previous.take() {
                env::set_var(self.name, previous);
            } else {
                env::remove_var(self.name);
            }
        }
    }

    #[derive(Clone, Debug)]
    struct RecordedRequest {
        method: String,
        path: String,
        authorization: String,
        body: String,
    }

    struct ProviderReply {
        status: u16,
        body: String,
    }

    impl ProviderReply {
        fn json(status: u16, body: Value) -> Self {
            Self {
                status,
                body: body.to_string(),
            }
        }
    }

    struct LoopbackProvider {
        base_url: String,
        requests: Arc<StdMutex<Vec<RecordedRequest>>>,
        task: JoinHandle<()>,
    }

    impl LoopbackProvider {
        async fn start(replies: Vec<ProviderReply>) -> Self {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let base_url = format!("http://{}", listener.local_addr().unwrap());
            let requests = Arc::new(StdMutex::new(Vec::new()));
            let recorded_requests = requests.clone();
            let replies = Arc::new(StdMutex::new(VecDeque::from(replies)));
            let task = tokio::spawn(async move {
                loop {
                    let Ok((mut stream, _)) = listener.accept().await else {
                        break;
                    };
                    let Some(request) = read_request(&mut stream).await else {
                        continue;
                    };
                    recorded_requests.lock().unwrap().push(request);
                    let reply = replies.lock().unwrap().pop_front().unwrap_or_else(|| {
                        ProviderReply::json(500, json!({"error": "unexpected extra request"}))
                    });
                    let reason = match reply.status {
                        200 => "OK",
                        400 => "Bad Request",
                        401 => "Unauthorized",
                        403 => "Forbidden",
                        404 => "Not Found",
                        500 => "Internal Server Error",
                        503 => "Service Unavailable",
                        _ => "Fixture Response",
                    };
                    let response = format!(
                        "HTTP/1.1 {} {}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        reply.status,
                        reason,
                        reply.body.len(),
                        reply.body,
                    );
                    let _ = stream.write_all(response.as_bytes()).await;
                    let _ = stream.flush().await;
                }
            });
            Self {
                base_url,
                requests,
                task,
            }
        }

        fn requests(&self) -> Vec<RecordedRequest> {
            self.requests.lock().unwrap().clone()
        }
    }

    impl Drop for LoopbackProvider {
        fn drop(&mut self) {
            self.task.abort();
        }
    }

    async fn read_request(stream: &mut TcpStream) -> Option<RecordedRequest> {
        let mut bytes = Vec::new();
        let header_end = loop {
            if let Some(position) = bytes.windows(4).position(|part| part == b"\r\n\r\n") {
                break position;
            }
            let mut chunk = [0; 4096];
            let count = stream.read(&mut chunk).await.ok()?;
            if count == 0 {
                return None;
            }
            bytes.extend_from_slice(&chunk[..count]);
        };
        let headers = String::from_utf8_lossy(&bytes[..header_end]).into_owned();
        let content_length = headers
            .lines()
            .find_map(|line| {
                let (name, value) = line.split_once(':')?;
                name.eq_ignore_ascii_case("content-length")
                    .then(|| value.trim().parse::<usize>().ok())
                    .flatten()
            })
            .unwrap_or(0);
        let body_start = header_end + 4;
        while bytes.len() < body_start + content_length {
            let mut chunk = [0; 4096];
            let count = stream.read(&mut chunk).await.ok()?;
            if count == 0 {
                return None;
            }
            bytes.extend_from_slice(&chunk[..count]);
        }

        let mut request_line = headers.lines().next()?.split_whitespace();
        let method = request_line.next()?.to_string();
        let path = request_line.next()?.to_string();
        let authorization = headers
            .lines()
            .find_map(|line| {
                let (name, value) = line.split_once(':')?;
                name.eq_ignore_ascii_case("authorization")
                    .then(|| value.trim().to_string())
            })
            .unwrap_or_default();
        let body =
            String::from_utf8_lossy(&bytes[body_start..body_start + content_length]).to_string();
        Some(RecordedRequest {
            method,
            path,
            authorization,
            body,
        })
    }

    fn shell_quote(value: &str) -> String {
        format!("'{}'", value.replace('\'', "'\"'\"'"))
    }

    fn install_fake_ssh_keygen(root: &Path) -> (PathBuf, PathBuf) {
        let executable = root.join("fake-ssh-keygen");
        let args_log = root.join("ssh-keygen-args.txt");
        let script = format!(
            "#!/bin/sh\n\
             set -eu\n\
             printf '<%s>\\n' \"$@\" > {}\n\
             if [ \"$1\" = \"-y\" ]; then\n\
               [ \"$2\" = \"-f\" ] || exit 41\n\
               [ -f \"$3\" ] || exit 42\n\
               printf '%s\\n' '{}'\n\
               exit 0\n\
             fi\n\
             private_key=''\n\
             previous=''\n\
             for arg in \"$@\"; do\n\
               if [ \"$previous\" = \"-f\" ]; then private_key=\"$arg\"; fi\n\
               previous=\"$arg\"\n\
             done\n\
             [ -n \"$private_key\" ] || exit 43\n\
             printf '%s\\n' '{}' > \"$private_key\"\n\
             printf '%s\\n' '{} noland-connect' > \"$private_key.pub\"\n",
            shell_quote(&args_log.display().to_string()),
            PUBLIC_KEY,
            PRIVATE_KEY,
            PUBLIC_KEY,
        );
        fs::write(&executable, script).unwrap();
        let mut permissions = fs::metadata(&executable).unwrap().permissions();
        permissions.set_mode(0o755);
        fs::set_permissions(&executable, permissions).unwrap();
        (executable, args_log)
    }

    fn assert_generation_arguments(args_log: &Path, private_key: &Path) {
        let args = fs::read_to_string(args_log).unwrap();
        let expected = format!(
            "<-t>\n<ed25519>\n<-f>\n<{}>\n<-N>\n<>\n<-C>\n<noland-connect>\n",
            private_key.display()
        );
        assert_eq!(args, expected);
    }

    fn assert_derivation_arguments(args_log: &Path, private_key: &Path) {
        let args = fs::read_to_string(args_log).unwrap();
        let expected = format!("<-y>\n<-f>\n<{}>\n", private_key.display());
        assert_eq!(args, expected);
    }

    async fn run_enrollment_case(
        case_id: &str,
        existing_private: bool,
        initial_public: Option<&str>,
        provider_keys: Value,
        list_status: u16,
        expected_result: Result<bool, ()>,
    ) {
        let root = TempDir::new().unwrap();
        let (fake_ssh_keygen, args_log) = install_fake_ssh_keygen(root.path());
        let _env = EnvOverride::set("NOLAND_SSH_KEYGEN_BIN", &fake_ssh_keygen);
        let keys_dir = root.path().join("keys");
        fs::create_dir_all(&keys_dir).unwrap();
        let private_path = keys_dir.join("nolandConnectSSH");
        let public_path = keys_dir.join("nolandConnectSSH.pub");
        if existing_private {
            fs::write(&private_path, PRIVATE_KEY).unwrap();
        }
        if let Some(public) = initial_public {
            fs::write(&public_path, public).unwrap();
        }

        let list_reply = if list_status == 200 {
            ProviderReply::json(200, provider_keys)
        } else {
            ProviderReply::json(
                list_status,
                json!({"error": "synthetic SSH-key list failure"}),
            )
        };
        let mut replies = vec![list_reply];
        if list_status == 200 && !expected_result.unwrap_or(false) && case_id == "V04" {
            // Existing provider key means only the list reply is consumed.
        } else if list_status == 200 {
            replies.push(ProviderReply::json(200, json!({"success": true})));
        }
        let provider = LoopbackProvider::start(replies).await;
        let http = reqwest::Client::builder().no_proxy().build().unwrap();
        let vast = VastApiClient::new(http, provider.base_url.clone(), API_KEY.into());
        let service = SshKeyService::new("nolandConnectSSH");

        let paths = service.ensure_keypair(root.path()).await.unwrap();
        assert_eq!(paths.private_key_path, private_path, "{case_id}");
        assert_eq!(paths.public_key_path, public_path, "{case_id}");
        assert_eq!(
            fs::read_to_string(&private_path).unwrap().trim(),
            PRIVATE_KEY,
            "{case_id}"
        );
        let public_file = fs::read_to_string(&public_path).unwrap();
        assert_eq!(
            normalize_key(&public_file),
            normalize_key(PUBLIC_KEY),
            "{case_id}"
        );
        assert!(
            !public_file.contains(PRIVATE_KEY),
            "{case_id}: private key leaked into public file"
        );

        if existing_private {
            assert_derivation_arguments(&args_log, &private_path);
        } else {
            assert_generation_arguments(&args_log, &private_path);
        }

        let result = service
            .upload_public_key_if_missing(&vast, &paths.public_key_path)
            .await;
        match expected_result {
            Ok(expected) => assert_eq!(result.unwrap(), expected, "{case_id}"),
            Err(()) => assert!(
                result.is_err(),
                "{case_id}: provider list failure must propagate"
            ),
        }

        let requests = provider.requests();
        assert_eq!(
            requests.len(),
            if list_status == 200 && case_id != "V04" {
                2
            } else {
                1
            },
            "{case_id}"
        );
        assert_eq!(requests[0].method, "GET", "{case_id}");
        assert_eq!(requests[0].path, "/api/v0/ssh/", "{case_id}");
        assert_eq!(
            requests[0].authorization,
            format!("Bearer {API_KEY}"),
            "{case_id}"
        );
        assert!(
            !requests[0].body.contains(PRIVATE_KEY),
            "{case_id}: GET body leaked private material"
        );

        if requests.len() == 2 {
            let upload = &requests[1];
            assert_eq!(upload.method, "POST", "{case_id}");
            assert_eq!(upload.path, "/api/v0/ssh/", "{case_id}");
            assert_eq!(
                upload.authorization,
                format!("Bearer {API_KEY}"),
                "{case_id}"
            );
            assert!(
                !upload.body.contains(PRIVATE_KEY),
                "{case_id}: private key was sent to provider"
            );
            assert_eq!(
                serde_json::from_str::<Value>(&upload.body).unwrap(),
                json!({"ssh_key": public_file.trim()}),
                "{case_id}: POST contains only the selected public key"
            );
        }
    }

    // BE-S03-F001-T002 — key generation/repair and idempotent public-only provider enrollment.
    #[tokio::test]
    async fn be_s03_f001_t002_generates_repairs_and_uploads_only_the_public_key() {
        let _env_lock = SSH_KEYGEN_ENV_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);

        let missing_key = json!([]);
        let valid_key = format!("{PUBLIC_KEY} provider-comment");
        run_enrollment_case("V01", false, None, missing_key.clone(), 200, Ok(true)).await;
        run_enrollment_case(
            "V02",
            true,
            Some("ssh-ed25519 AAAAStalePublicMaterial stale-comment\n"),
            missing_key.clone(),
            200,
            Ok(true),
        )
        .await;
        run_enrollment_case(
            "V03",
            false,
            Some("ssh-ed25519 AAAAOrphanPublicMaterial orphan-comment\n"),
            missing_key,
            200,
            Ok(true),
        )
        .await;
        run_enrollment_case(
            "V04",
            true,
            Some(&format!("{PUBLIC_KEY} existing-local-comment\n")),
            json!([{"id": 91, "key": valid_key}]),
            200,
            Ok(false),
        )
        .await;
        run_enrollment_case(
            "V05",
            true,
            Some(&format!("{PUBLIC_KEY} existing-local-comment\n")),
            json!([]),
            503,
            Err(()),
        )
        .await;
    }
}
