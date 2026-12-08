//! Opt-in Docker QUIC startup. No provisioning, firewall, or management-port changes.
//!
//! `start` replaces the same instance's session. The registry owns the processes;
//! callers need not retain the returned handle. Call `stop(instance_id)` at rental
//! teardown, or `RelaySession::stop` to stop only that generation. Dropping an
//! unfinished `start` cancels it. Context cancellation/quit/drop and an eight-hour
//! lease also stop the session. A returned endpoint is not a Sunshine health check.
use std::{
    collections::HashMap,
    net::{Ipv4Addr, SocketAddr},
    path::{Path, PathBuf},
    process::Stdio,
    sync::{atomic::Ordering, Arc, OnceLock},
    time::{Duration, Instant},
};

use base64::{engine::general_purpose::STANDARD, Engine};
use noland_network_contracts::docker_stream::{
    DockerRelayFailure, DockerRelayRoute, DockerRelaySnapshot, DockerRelayState,
    DOCKER_GAMESTREAM_PACKET_CEILING, DOCKER_RELAY_DIAGNOSTICS_FILE,
    DOCKER_RELAY_DIAGNOSTICS_MAX_BYTES, DOCKER_RELAY_DIAGNOSTICS_VERSION,
    DOCKER_REQUIRED_DATAGRAM_CAPACITY,
};
use rcgen::{
    BasicConstraints, CertificateParams, ExtendedKeyUsagePurpose, IsCa, KeyPair, KeyUsagePurpose,
};
use sha2::{Digest, Sha256};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream, UdpSocket},
    process::{Child, Command},
    sync::{oneshot, watch, Mutex},
    time::{sleep, timeout},
};
use uuid::Uuid;

use super::{
    app_context::AppContext, cloudflare_turn::GeneratedTurnCredentials, remote_exec::RemoteExec,
};
use crate::errors::{AppError, AppResult};

pub(crate) use super::docker_provisioning::artifacts::desktop_turn_supported;

const HELPER: &str = include_str!("../../../streaming-images/vast-docker/start-relay.py");
const START_TIMEOUT: Duration = Duration::from_secs(45);
const LIFETIME: Duration = Duration::from_secs(28800);
const MAX_ARTIFACT: u64 = 128 * 1024 * 1024;
const DIAGNOSTICS_READ_TIMEOUT: Duration = Duration::from_millis(250);
const DIAGNOSTICS_STALE_AFTER: Duration = Duration::from_secs(5);
const TCP: [u16; 3] = [47989, 47984, 48010];
const UDP: [u16; 3] = [47998, 47999, 48000];

fn failure(message: &str) -> AppError {
    AppError::Provisioning(message.into())
}

#[derive(Clone)]
struct Control {
    generation: Uuid,
    cancel: watch::Sender<bool>,
    done: watch::Receiver<bool>,
}
#[derive(Default)]
struct Slot {
    start_lock: Mutex<()>,
    current: parking_lot::Mutex<Option<Control>>,
    diagnostics: parking_lot::Mutex<Option<SharedDiagnostics>>,
}
fn slots() -> &'static parking_lot::Mutex<HashMap<u64, Arc<Slot>>> {
    static SLOTS: OnceLock<parking_lot::Mutex<HashMap<u64, Arc<Slot>>>> = OnceLock::new();
    SLOTS.get_or_init(Default::default)
}
fn slot(instance: u64) -> Arc<Slot> {
    slots().lock().entry(instance).or_default().clone()
}

#[derive(Debug, Clone, Copy, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum RelayDiagnosticsIssue {
    Missing,
    Invalid,
    UnsupportedVersion,
    ReadTimedOut,
    Stale,
    HelperExited,
    LeaseClosed,
}

/// Safe to surface locally. Check generation, running and sample_age_ms before
/// treating a snapshot as live. `running` means the supervisor has not completed
/// cleanup, not that the sampled relay state is Active. No remote diagnostics or
/// delivery-loss estimate; QUIC loss counters are desktop outbound only.
#[derive(Debug, Clone, serde::Serialize)]
pub struct RelaySessionDiagnostics {
    pub generation: Uuid,
    pub running: bool,
    pub sample_age_ms: Option<u64>,
    pub issue: Option<RelayDiagnosticsIssue>,
    pub snapshot: Option<DockerRelaySnapshot>,
}

struct DiagnosticsState {
    generation: Uuid,
    sample: Option<(DockerRelaySnapshot, Instant)>,
    issue: Option<RelayDiagnosticsIssue>,
}
type SharedDiagnostics = Arc<parking_lot::Mutex<DiagnosticsState>>;

/// Read the supervisor's cached snapshot without I/O. A stale-generation caller
/// never reads a replacement session's data; the last generation is retained
/// until the next start, including after cleanup. No unbounded sample history.
pub fn diagnostics(instance_id: u64, generation: Uuid) -> Option<RelaySessionDiagnostics> {
    // Polling an unknown instance must not allocate a permanent registry entry.
    let owner = slots().lock().get(&instance_id).cloned()?;
    let shared = owner.diagnostics.lock().clone()?;
    let state = shared.lock();
    if state.generation != generation {
        return None;
    }
    let running = owner.current.lock().as_ref().is_some_and(|control| {
        control.generation == generation
            && !*control.done.borrow()
            && control.done.has_changed().is_ok()
    });
    let sample_age_ms = state
        .sample
        .as_ref()
        .map(|(_, received)| received.elapsed().as_millis().min(u64::MAX as u128) as u64);
    Some(RelaySessionDiagnostics {
        generation,
        running,
        sample_age_ms,
        issue: state.issue.or_else(|| {
            state
                .sample
                .as_ref()
                .filter(|(_, received)| received.elapsed() >= DIAGNOSTICS_STALE_AFTER)
                .map(|_| RelayDiagnosticsIssue::Stale)
        }),
        snapshot: state.sample.as_ref().map(|(snapshot, _)| snapshot.clone()),
    })
}

/// Registry-owned session handle. Dropping this does NOT stop streaming.
#[derive(Clone)]
pub struct RelaySession {
    pub instance_id: u64,
    /// Use this address with Sunshine's default GameStream ports (not 47990).
    pub loopback: Ipv4Addr,
    pub route: DockerRelayRoute,
    control: Control,
}
impl RelaySession {
    pub fn is_running(&self) -> bool {
        !*self.control.done.borrow() && self.control.done.has_changed().is_ok()
    }
    pub async fn stop(&self) -> AppResult<()> {
        stop_control(&self.control).await
    }

    pub fn generation(&self) -> Uuid {
        self.control.generation
    }

    pub fn diagnostics(&self) -> Option<RelaySessionDiagnostics> {
        diagnostics(self.instance_id, self.control.generation)
    }

    /// Mint once for the prepared Play request, not on native reconnect. The
    /// returned profile's clones share a single native-start claim.
    pub(super) fn transport_profile(&self) -> crate::moonlight::runtime::StreamTransportProfile {
        crate::moonlight::runtime::StreamTransportProfile::docker_quic(
            self.instance_id,
            self.control.generation,
            self.loopback,
        )
    }
}

async fn stop_control(control: &Control) -> AppResult<()> {
    control.cancel.send_replace(true);
    let mut done = control.done.clone();
    timeout(Duration::from_secs(5), async {
        while !*done.borrow_and_update() {
            if done.changed().await.is_err() {
                break;
            }
        }
    })
    .await
    .map_err(|_| failure("Relay cleanup timed out"))
}

/// Stops startup or streaming for this instance; does not affect other instances.
pub async fn stop(instance_id: u64) -> AppResult<()> {
    let control = slot(instance_id).current.lock().clone();
    if let Some(control) = control {
        stop_control(&control).await?;
    }
    Ok(())
}

struct CancelOnDrop(Option<watch::Sender<bool>>);
impl Drop for CancelOnDrop {
    fn drop(&mut self) {
        if let Some(sender) = &self.0 {
            sender.send_replace(true);
        }
    }
}

/// Start with a previously pinned SSH known_hosts file and provider UDP mapping.
/// The mapped port is external; the installed remote relay listens on UDP 6240.
/// Linux x86-64 and Apple Silicon macOS use their own pinned relay resources.
/// Native overrides use NOLAND_DESKTOP_RELAY_ARTIFACT and
/// NOLAND_DESKTOP_RELAY_SHA256, independently of Linux rental uploads.
pub async fn start(
    context: &AppContext,
    remote: &RemoteExec,
    known_hosts: &Path,
    instance_id: u64,
    endpoint_host: &str,
    mapped_udp_port: u16,
) -> AppResult<RelaySession> {
    start_on_route(
        context,
        remote,
        known_hosts,
        instance_id,
        endpoint_host,
        mapped_udp_port,
        None,
    )
    .await
}

pub(crate) async fn start_on_route(
    context: &AppContext,
    remote: &RemoteExec,
    known_hosts: &Path,
    instance_id: u64,
    endpoint_host: &str,
    mapped_udp_port: u16,
    turn: Option<GeneratedTurnCredentials>,
) -> AppResult<RelaySession> {
    if instance_id == 0 || endpoint_host.is_empty() || mapped_udp_port == 0 {
        return Err(failure(
            "An instance and explicit relay UDP endpoint are required",
        ));
    }
    if !std::fs::metadata(known_hosts).is_ok_and(|m| m.is_file() && m.len() > 0) {
        return Err(failure(
            "A populated pinned SSH known_hosts file is required",
        ));
    }
    let slot = slot(instance_id);
    // Interrupt an in-flight start before waiting for its serialization gate.
    if let Some(previous) = slot.current.lock().as_ref() {
        previous.cancel.send_replace(true);
    }
    let _serial = timeout(Duration::from_secs(50), slot.start_lock.lock())
        .await
        .map_err(|_| failure("Timed out waiting for the previous relay startup"))?;
    let previous = slot.current.lock().clone();
    if let Some(previous) = previous {
        stop_control(&previous).await?;
    }
    let (cancel, cancel_rx) = watch::channel(false);
    let (done_tx, done) = watch::channel(false);
    let control = Control {
        generation: Uuid::new_v4(),
        cancel,
        done,
    };
    let mut cancel_on_drop = CancelOnDrop(Some(control.cancel.clone()));
    *slot.current.lock() = Some(control.clone());
    let diagnostics = Arc::new(parking_lot::Mutex::new(DiagnosticsState {
        generation: control.generation,
        sample: None,
        issue: Some(RelayDiagnosticsIssue::Missing),
    }));
    *slot.diagnostics.lock() = Some(diagnostics.clone());
    let (ready_tx, ready_rx) = oneshot::channel();
    let remote = remote.clone();
    let known_hosts = known_hosts.to_owned();
    let host = endpoint_host.to_owned();
    let quit = context.quit_rental_cleanup.clone();
    let cancelled = context.cancel_requested.clone();
    let context_alive = Arc::downgrade(&context.state);
    let generation = control.generation;
    let route = if turn.is_some() {
        DockerRelayRoute::CloudflareTurn
    } else {
        DockerRelayRoute::Direct
    };
    let owner = slot.clone();
    tokio::spawn(async move {
        let mut resources = Resources {
            diagnostics: Some(diagnostics),
            ..Resources::default()
        };
        let interrupted = async {
            let mut cancel_rx = cancel_rx;
            loop {
                if *cancel_rx.borrow_and_update()
                    || quit.load(Ordering::SeqCst)
                    || cancelled.load(Ordering::SeqCst)
                    || context_alive.strong_count() == 0
                {
                    break;
                }
                tokio::select! {
                    _ = sleep(Duration::from_millis(100)) => {},
                    _ = cancel_rx.changed() => {},
                }
            }
        };
        tokio::pin!(interrupted);
        let started = tokio::select! {
            _ = &mut interrupted => Err(AppError::Cancelled),
            result = timeout(START_TIMEOUT, launch(&remote, &known_hosts, instance_id, &host, mapped_udp_port, turn, &mut resources)) => {
                result.unwrap_or_else(|_| {
                    if resources.local.is_some() {
                        Err(AppError::DockerRelayUnavailable("The Docker QUIC relay did not become reachable".into()))
                    } else {
                        Err(failure("The pinned Docker relay could not start over SSH before the deadline"))
                    }
                })
            }
        };
        let running = started.is_ok();
        let delivered = ready_tx.send(started).is_ok();
        if running && delivered {
            tokio::select! {
                _ = &mut interrupted => {},
                _ = sleep(LIFETIME) => {},
                _ = resources.monitor() => {},
            }
        }
        resources.cleanup().await;
        // Never let an old generation erase a newer registry entry.
        let mut current = owner.current.lock();
        if current.as_ref().is_some_and(|c| c.generation == generation) {
            *current = None;
        }
        done_tx.send_replace(true);
    });
    let loopback = ready_rx
        .await
        .map_err(|_| failure("Relay supervisor stopped"))??;
    cancel_on_drop.0 = None;
    Ok(RelaySession {
        instance_id,
        loopback,
        route,
        control,
    })
}

#[derive(Default)]
struct Resources {
    local: Option<Child>,
    ssh: Option<Child>,
    directory: Option<PrivateDirectory>,
    diagnostics: Option<SharedDiagnostics>,
}
impl Resources {
    fn diagnostic_issue(&self, issue: RelayDiagnosticsIssue) {
        if let Some(state) = &self.diagnostics {
            state.lock().issue = Some(issue);
        }
    }

    async fn refresh_diagnostics(&self) -> AppResult<()> {
        let (Some(directory), Some(state)) = (&self.directory, &self.diagnostics) else {
            return Ok(());
        };
        let path = directory.0.join(DOCKER_RELAY_DIAGNOSTICS_FILE);
        let read = timeout(DIAGNOSTICS_READ_TIMEOUT, async {
            let metadata = tokio::fs::symlink_metadata(&path).await?;
            if !metadata.is_file() || metadata.len() > DOCKER_RELAY_DIAGNOSTICS_MAX_BYTES as u64 {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    "Invalid diagnostic file",
                ));
            }
            let file = tokio::fs::File::open(&path).await?;
            let metadata = file.metadata().await?;
            if !metadata.is_file() || metadata.len() > DOCKER_RELAY_DIAGNOSTICS_MAX_BYTES as u64 {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    "Invalid diagnostic file",
                ));
            }
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                if metadata.permissions().mode() & 0o077 != 0 {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::InvalidData,
                        "Diagnostic file is not private",
                    ));
                }
            }
            let mut bytes = Vec::new();
            file.take(DOCKER_RELAY_DIAGNOSTICS_MAX_BYTES as u64 + 1)
                .read_to_end(&mut bytes)
                .await?;
            if bytes.len() > DOCKER_RELAY_DIAGNOSTICS_MAX_BYTES {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    "Oversized diagnostic file",
                ));
            }
            Ok::<_, std::io::Error>(bytes)
        })
        .await;
        let bytes = match read {
            Ok(Ok(bytes)) => bytes,
            Err(_) => {
                self.diagnostic_issue(RelayDiagnosticsIssue::ReadTimedOut);
                return Err(failure("Desktop relay diagnostics read timed out"));
            }
            Ok(Err(error)) if error.kind() == std::io::ErrorKind::NotFound => {
                self.diagnostic_issue(RelayDiagnosticsIssue::Missing);
                return Ok(());
            }
            Ok(Err(_)) => {
                self.diagnostic_issue(RelayDiagnosticsIssue::Invalid);
                return Err(failure("Unable to read bounded private relay diagnostics"));
            }
        };
        let snapshot: DockerRelaySnapshot = serde_json::from_slice(&bytes).map_err(|_| {
            self.diagnostic_issue(RelayDiagnosticsIssue::Invalid);
            failure("Invalid desktop relay diagnostics; rebuild the pinned desktop helper")
        })?;
        if snapshot.version != DOCKER_RELAY_DIAGNOSTICS_VERSION {
            self.diagnostic_issue(RelayDiagnosticsIssue::UnsupportedVersion);
            return Err(failure(
                "Unsupported desktop relay diagnostics version; rebuild the pinned desktop helper",
            ));
        }
        if snapshot.required_datagram_bytes != DOCKER_REQUIRED_DATAGRAM_CAPACITY
            || snapshot.gamestream_packet_ceiling != DOCKER_GAMESTREAM_PACKET_CEILING
            || (snapshot.state == DockerRelayState::Active
                && !snapshot
                    .max_datagram_bytes
                    .is_some_and(|size| size >= DOCKER_REQUIRED_DATAGRAM_CAPACITY))
        {
            self.diagnostic_issue(RelayDiagnosticsIssue::Invalid);
            return Err(failure(
                "Desktop relay reported an incompatible media capacity budget",
            ));
        }
        let mut state = state.lock();
        if let Some((previous, _)) = &state.sample {
            if snapshot.sequence < previous.sequence || snapshot.elapsed_ms < previous.elapsed_ms {
                state.issue = Some(RelayDiagnosticsIssue::Invalid);
                return Err(failure("Desktop relay diagnostics sequence regressed"));
            }
            if snapshot.sequence == previous.sequence {
                return Ok(());
            }
        }
        state.sample = Some((snapshot, Instant::now()));
        state.issue = None;
        Ok(())
    }

    fn children_alive(&mut self) -> AppResult<()> {
        let mut exited = false;
        for child in [&mut self.local, &mut self.ssh].into_iter().flatten() {
            if child
                .try_wait()
                .map_err(|_| failure("Unable to inspect relay process"))?
                .is_some()
            {
                exited = true;
                break;
            }
        }
        if exited {
            self.diagnostic_issue(RelayDiagnosticsIssue::HelperExited);
            return Err(failure("Relay exited; desktop artifact must support --diagnostics-directory v1. Check pinned artifact compatibility, UDP mapping, capacity and service ports"));
        }
        Ok(())
    }
    async fn heartbeat(&mut self) -> AppResult<()> {
        let stdin = self
            .ssh
            .as_mut()
            .and_then(|c| c.stdin.as_mut())
            .ok_or_else(|| failure("Relay SSH lease closed"))?;
        timeout(Duration::from_secs(2), stdin.write_all(&[1]))
            .await
            .map_err(|_| failure("Relay SSH lease timed out"))?
            .map_err(|_| failure("Relay SSH lease closed"))
    }
    async fn monitor(&mut self) {
        loop {
            // Telemetry failures do not silently turn into healthy zero counters
            // and do not tear down an otherwise live media session.
            let _ = self.refresh_diagnostics().await;
            if self.children_alive().is_err() {
                break;
            }
            if self.heartbeat().await.is_err() {
                self.diagnostic_issue(RelayDiagnosticsIssue::LeaseClosed);
                break;
            }
            sleep(Duration::from_secs(2)).await;
        }
    }
    async fn cleanup(&mut self) {
        let terminal_issue = self
            .diagnostics
            .as_ref()
            .and_then(|state| state.lock().issue);
        if let Some(mut local) = self.local.take() {
            let graceful = local.stdin.is_some();
            // Close the lease before waiting so the helper can deallocate TURN.
            drop(local.stdin.take());
            if !graceful || timeout(Duration::from_secs(3), local.wait()).await.is_err() {
                let _ = local.start_kill();
                let _ = timeout(Duration::from_secs(1), local.wait()).await;
            }
        }
        if let Some(mut ssh) = self.ssh.take() {
            // EOF asks the remote supervisor to reap its child and unlink keys.
            drop(ssh.stdin.take());
            if timeout(Duration::from_secs(2), ssh.wait()).await.is_err() {
                let _ = ssh.start_kill();
                let _ = timeout(Duration::from_secs(1), ssh.wait()).await;
            }
        }
        let _ = self.refresh_diagnostics().await;
        // Reading a final valid sample must not erase why the supervisor stopped.
        if let Some(issue) = terminal_issue {
            self.diagnostic_issue(issue);
        }
        self.directory.take();
    }
}

struct PrivateDirectory(PathBuf);
impl PrivateDirectory {
    fn new(instance: u64) -> AppResult<Self> {
        // Until an ACL-private implementation is available, fail closed on Windows.
        #[cfg(not(unix))]
        {
            let _ = instance;
            Err(failure(
                "Private relay identity storage is not implemented on this platform",
            ))
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            let path =
                std::env::temp_dir().join(format!("noland-relay-{instance}-{}", Uuid::new_v4()));
            std::fs::DirBuilder::new()
                .mode(0o700)
                .create(&path)
                .map_err(|_| failure("Unable to create private relay directory"))?;
            Ok(Self(path))
        }
    }
    fn write(&self, name: &str, bytes: &[u8], executable: bool) -> AppResult<PathBuf> {
        use std::io::Write;
        let path = self.0.join(name);
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(if executable { 0o700 } else { 0o600 });
        }
        let _ = executable;
        options
            .open(&path)
            .and_then(|mut f| f.write_all(bytes))
            .map_err(|_| failure("Unable to write private relay file"))?;
        Ok(path)
    }
}
impl Drop for PrivateDirectory {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

struct Identity {
    leaf: Vec<u8>,
    key: Vec<u8>,
}
struct Credentials {
    issuer: Vec<u8>,
    client: Identity,
    server: Identity,
}
fn credentials() -> AppResult<Credentials> {
    let build = || -> Result<Credentials, rcgen::Error> {
        let mut ca = CertificateParams::default();
        ca.not_before = time::OffsetDateTime::now_utc() - time::Duration::minutes(5);
        ca.not_after = time::OffsetDateTime::now_utc() + time::Duration::hours(9);
        ca.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
        ca.key_usages = vec![
            KeyUsagePurpose::KeyCertSign,
            KeyUsagePurpose::DigitalSignature,
        ];
        let ca_key = KeyPair::generate()?;
        let (not_before, not_after) = (ca.not_before, ca.not_after);
        let issuer = ca.self_signed(&ca_key)?;
        let make = |server: bool| -> Result<Identity, rcgen::Error> {
            let names = if server {
                vec!["noland-docker-relay.invalid".into()]
            } else {
                vec![]
            };
            let mut params = CertificateParams::new(names)?;
            params.not_before = not_before;
            params.not_after = not_after;
            params.extended_key_usages = vec![if server {
                ExtendedKeyUsagePurpose::ServerAuth
            } else {
                ExtendedKeyUsagePurpose::ClientAuth
            }];
            let key = KeyPair::generate()?;
            Ok(Identity {
                leaf: params.signed_by(&key, &issuer, &ca_key)?.der().to_vec(),
                key: key.serialize_der(),
            })
        };
        Ok(Credentials {
            issuer: issuer.der().to_vec(),
            client: make(false)?,
            server: make(true)?,
        })
    };
    build().map_err(|_| failure("Unable to generate ephemeral relay identities"))
}

fn verify_artifact(bytes: &[u8], pin: &str) -> AppResult<()> {
    if bytes.is_empty()
        || bytes.len() as u64 > MAX_ARTIFACT
        || pin.len() != 64
        || !pin.bytes().all(|c| c.is_ascii_hexdigit())
        || !hex::encode(Sha256::digest(bytes)).eq_ignore_ascii_case(pin)
    {
        return Err(failure("Local relay artifact SHA-256 verification failed"));
    }
    Ok(())
}
async fn artifact(directory: &PrivateDirectory) -> AppResult<PathBuf> {
    let artifact = super::docker_provisioning::artifacts::read_desktop_relay().await?;
    verify_artifact(&artifact.bytes, &artifact.digest)?;
    // Execute the verified private copy, never the mutable source pathname.
    directory.write("relay", &artifact.bytes, true)
}

async fn loopback() -> AppResult<Ipv4Addr> {
    #[cfg(target_os = "linux")]
    let ip = {
        let bytes = Uuid::new_v4().into_bytes();
        Ipv4Addr::new(127, 1 + bytes[0] % 254, bytes[1], 1 + bytes[2] % 254)
    };
    #[cfg(not(target_os = "linux"))]
    let ip = Ipv4Addr::LOCALHOST;
    let mut tcp = Vec::new();
    let mut udp = Vec::new();
    for port in TCP {
        tcp.push(
            TcpListener::bind((ip, port))
                .await
                .map_err(|_| failure("Relay loopback TCP port is occupied"))?,
        );
    }
    for port in UDP {
        udp.push(
            UdpSocket::bind((ip, port))
                .await
                .map_err(|_| failure("Relay loopback UDP port is occupied"))?,
        );
    }
    Ok(ip)
}

async fn launch(
    remote: &RemoteExec,
    known_hosts: &Path,
    instance: u64,
    host: &str,
    port: u16,
    turn: Option<GeneratedTurnCredentials>,
    resources: &mut Resources,
) -> AppResult<Ipv4Addr> {
    // The remote supervisor binds IPv4; avoid choosing an unusable AAAA mapping.
    let endpoint: SocketAddr = tokio::net::lookup_host((host, port))
        .await
        .map_err(|_| failure("Unable to resolve relay endpoint"))?
        .find(|a| a.is_ipv4() && !a.ip().is_unspecified() && !a.ip().is_multicast())
        .ok_or_else(|| failure("Relay endpoint needs a usable IPv4 address"))?;
    resources.directory = Some(PrivateDirectory::new(instance)?);
    let directory = resources.directory.as_ref().unwrap();
    let binary = artifact(directory).await?;
    let credentials = credentials()?;
    let cert = directory.write("certificate", &credentials.client.leaf, false)?;
    let key = directory.write("private-key", &credentials.client.key, false)?;
    let issuer = directory.write("peer-issuer", &credentials.issuer, false)?;
    let leaf = directory.write("peer-leaf", &credentials.server.leaf, false)?;
    let payload = serde_json::json!({"instance_id": instance, "files": {
        "certificate": STANDARD.encode(&credentials.server.leaf),
        "private-key": STANDARD.encode(&credentials.server.key),
        "peer-issuer": STANDARD.encode(&credentials.issuer),
        "peer-leaf": STANDARD.encode(&credentials.client.leaf),
    }});
    let mut payload = serde_json::to_vec(&payload)?;
    payload.push(b'\n');
    let ip = loopback().await?;
    let command = format!("exec python3 -c '{}'", HELPER.replace('\'', "'\\''"));
    let mut ssh = remote.pinned_automation_command(&command, known_hosts)?;
    ssh.stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    resources.ssh = Some(
        ssh.spawn()
            .map_err(|_| failure("Unable to start pinned relay SSH session"))?,
    );
    let child = resources.ssh.as_mut().unwrap();
    child
        .stdin
        .as_mut()
        .unwrap()
        .write_all(&payload)
        .await
        .map_err(|_| failure("Unable to upload relay identity over pinned SSH"))?;
    let mut ack = [0u8; 7];
    child
        .stdout
        .as_mut()
        .unwrap()
        .read_exact(&mut ack)
        .await
        .map_err(|_| failure("Remote relay supervisor did not start"))?;
    if &ack != b"READY1\n" {
        return Err(failure("Invalid remote relay supervisor response"));
    }
    // Stderr remains discarded: never surface arbitrary helper or credential
    // errors. Only bounded, typed diagnostics in this private generation are read.
    let mut local = Command::new(binary);
    local
        .arg("--certificate")
        .arg(cert)
        .arg("--private-key")
        .arg(key)
        .arg("--peer-issuer")
        .arg(issuer)
        .arg("--peer-leaf")
        .arg(leaf)
        .arg("--diagnostics-directory")
        .arg(&directory.0)
        .args(["--lifetime-seconds", "28800", "desktop", "--remote"])
        .arg(endpoint.to_string())
        .arg("--moonlight-loopback")
        .arg(ip.to_string())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    let route = if turn.is_some() {
        local.arg("--turn-stdin").stdin(Stdio::piped());
        DockerRelayRoute::CloudflareTurn
    } else {
        local.stdin(Stdio::null());
        DockerRelayRoute::Direct
    };
    resources.local = Some(
        local
            .spawn()
            .map_err(|_| failure("Unable to execute native desktop relay artifact"))?,
    );
    if let Some(turn) = turn {
        let url = turn
            .urls
            .first()
            .ok_or_else(|| failure("Cloudflare did not provide a UDP TURN endpoint"))?;
        let mut credentials = serde_json::to_vec(&serde_json::json!({
            "url": url, "username": turn.username, "credential": turn.credential, "expires_at": turn.expires_at
        })).map_err(|_| failure("Unable to prepare the TURN credential handoff"))?;
        credentials.push(b'\n');
        if credentials.len() > 8192 {
            return Err(failure(
                "Cloudflare TURN credential handoff exceeded its size limit",
            ));
        }
        if resources
            .local
            .as_mut()
            .and_then(|child| child.stdin.as_mut())
            .ok_or_else(|| failure("Desktop helper has no TURN credential input"))?
            .write_all(&credentials)
            .await
            .is_err()
        {
            return Err(failure("Desktop helper rejected TURN setup; select a verified TURN-capable desktop artifact"));
        }
    }
    loop {
        resources.refresh_diagnostics().await?;
        if let Err(error) = resources.children_alive() {
            let _ = resources.refresh_diagnostics().await;
            let reason = resources.diagnostics.as_ref().and_then(|state| {
                state
                    .lock()
                    .sample
                    .as_ref()
                    .and_then(|(snapshot, _)| snapshot.failure)
            });
            if route == DockerRelayRoute::Direct {
                return match reason {
                    Some(
                        DockerRelayFailure::QuicSetupFailed
                        | DockerRelayFailure::DatagramsUnavailable
                        | DockerRelayFailure::CapacityBelowBudget,
                    ) => Err(AppError::DockerRelayUnavailable(
                        "Direct Docker QUIC could not establish a usable connection".into(),
                    )),
                    _ => Err(error),
                };
            }
            return Err(AppError::DockerRelayUnavailable(match reason {
                Some(DockerRelayFailure::TurnAllocationFailed) => "Cloudflare TURN allocation failed",
                Some(DockerRelayFailure::TurnTransportFailed) => "Cloudflare TURN UDP forwarding failed",
                Some(DockerRelayFailure::QuicSetupFailed) => "Docker QUIC authentication or handshake failed over TURN",
                Some(DockerRelayFailure::DatagramsUnavailable | DockerRelayFailure::CapacityBelowBudget) => "Docker QUIC over TURN did not meet the required datagram capacity",
                _ => "Docker relay exited during TURN startup; check the verified desktop artifact, TURN service and rental UDP mapping",
            }.into()));
        }
        resources.heartbeat().await?;
        let mut ready = resources.diagnostics.as_ref().is_some_and(|state| {
            state
                .lock()
                .sample
                .as_ref()
                .is_some_and(|(snapshot, received)| {
                    snapshot.state == DockerRelayState::Active
                        && snapshot.route == route
                        && received.elapsed() < DIAGNOSTICS_STALE_AFTER
                })
        });
        for port in TCP {
            ready &= matches!(
                timeout(Duration::from_millis(100), TcpStream::connect((ip, port))).await,
                Ok(Ok(_))
            );
        }
        if ready {
            // Listeners are created only after TLS and exact pin verification. Allow
            // subsequent UDP binds to fail before publishing the session endpoint.
            sleep(Duration::from_millis(150)).await;
            resources.children_alive()?;
            return Ok(ip);
        }
        sleep(Duration::from_millis(100)).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn artifact_requires_exact_trusted_digest() {
        let bytes = b"native artifact";
        let digest = hex::encode(Sha256::digest(bytes));
        assert!(verify_artifact(bytes, &digest).is_ok());
        assert!(verify_artifact(bytes, &digest.to_uppercase()).is_ok());
        assert!(verify_artifact(b"changed", &digest).is_err());
        assert!(verify_artifact(b"", &digest).is_err());
        assert!(verify_artifact(bytes, "not-a-pin").is_err());
    }

    #[test]
    fn fresh_sessions_have_distinct_issuer_leaf_and_keys() {
        let a = credentials().unwrap();
        let b = credentials().unwrap();
        assert_ne!(a.issuer, b.issuer);
        assert_ne!(a.client.leaf, b.client.leaf);
        assert_ne!(a.server.key, b.server.key);
        assert_ne!(a.client.key, a.server.key);
        assert_ne!(a.client.leaf, a.server.leaf);
    }

    #[cfg(unix)]
    #[test]
    fn private_files_are_exclusive_and_removed() {
        use std::os::unix::fs::PermissionsExt;
        let directory = PrivateDirectory::new(42).unwrap();
        let root = directory.0.clone();
        let key = directory.write("key", b"secret", false).unwrap();
        assert_eq!(
            std::fs::metadata(&root).unwrap().permissions().mode() & 0o777,
            0o700
        );
        assert_eq!(
            std::fs::metadata(key).unwrap().permissions().mode() & 0o777,
            0o600
        );
        assert!(directory.write("key", b"overwrite", false).is_err());
        drop(directory);
        assert!(!root.exists());
    }

    #[tokio::test]
    async fn cancellation_and_stale_handle_are_generation_scoped() {
        let (cancel, rx) = watch::channel(false);
        let guard = CancelOnDrop(Some(cancel));
        drop(guard);
        assert!(*rx.borrow());
        let (old_cancel, old_rx) = watch::channel(false);
        let (new_cancel, new_rx) = watch::channel(false);
        let (_done, done) = watch::channel(true);
        let old = Control {
            generation: Uuid::new_v4(),
            cancel: old_cancel,
            done,
        };
        let current = Control {
            generation: Uuid::new_v4(),
            cancel: new_cancel,
            done: old.done.clone(),
        };
        let instance = u64::MAX;
        *slot(instance).current.lock() = Some(current);
        let stale = RelaySession {
            route: DockerRelayRoute::Direct,
            instance_id: instance,
            loopback: Ipv4Addr::LOCALHOST,
            control: old,
        };
        stale.stop().await.unwrap();
        assert!(*old_rx.borrow());
        assert!(!*new_rx.borrow());
        stop(instance).await.unwrap();
        assert!(*new_rx.borrow());
        slot(instance).current.lock().take();
    }

    #[tokio::test]
    async fn stop_waits_for_cleanup_completion() {
        let (cancel, cancel_rx) = watch::channel(false);
        let (done_tx, done) = watch::channel(false);
        let control = Control {
            generation: Uuid::new_v4(),
            cancel,
            done,
        };
        assert!(timeout(Duration::from_millis(20), stop_control(&control))
            .await
            .is_err());
        assert!(*cancel_rx.borrow());
        done_tx.send_replace(true);
        stop_control(&control).await.unwrap();
    }

    #[test]
    fn helper_has_no_management_service_or_secret_arguments() {
        assert!(HELPER.contains("0.0.0.0:6240"));
        assert!(!HELPER.contains("47990"));
        assert!(HELPER.contains("subprocess.DEVNULL"));
        assert_eq!(TCP, [47989, 47984, 48010]);
        assert_eq!(UDP, [47998, 47999, 48000]);
    }
}
