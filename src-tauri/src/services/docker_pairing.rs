//! Pair an already-running Docker QUIC endpoint using the embedded Moonlight core.
//! No relay lifecycle, WireGuard, public management listener, or readiness transition.
use std::{net::Ipv4Addr, path::Path, process::Stdio, time::Duration};

use tokio::io::AsyncWriteExt;

use super::{app_context::AppContext, remote_exec::RemoteExec};
use crate::{
    errors::{AppError, AppResult},
    models::app_state::CredentialsState,
    moonlight::{
        application::{
            apps::{list_remote_apps, RefreshPolicy},
            bootstrap::load_existing_identity,
            hosts::{register_host, RegisterHostRequest},
            pairing,
        },
        composition::MoonlightManager,
        domain::{AddressType, HostAddresses, HostPorts, MoonlightError, PairingStatus},
        infrastructure::{
            gamestream::ReqwestGameStreamHttpClient,
            persistence::{JsonMoonlightStateRepository, MoonlightStateRepository},
        },
    },
};

// Fixed code only in argv. Credentials, PIN and pairing ID travel exclusively on stdin.
// The API runs as the startup script's dedicated user, and never rewrites state itself.
const AUTHORIZE: &str = r#"
import base64
import fcntl
import http.client
import json
import os
from pathlib import Path
import pwd
import re
import ssl
import sys
import time


def main():
    request = json.load(sys.stdin)
    root = Path('/opt/noland/runtime')
    state = root / 'session'
    meta = json.loads((root / 'manifest.json').read_text())
    username = meta.get('user', 'noland-stream')
    if not isinstance(username, str) or not re.fullmatch(r'[a-z_][a-z0-9_-]{2,31}', username):
        raise RuntimeError()
    user = pwd.getpwnam(username)
    if user.pw_uid == 0 or user.pw_dir != str(state):
        raise RuntimeError()
    if not (Path('/.dockerenv').is_file() or Path('/run/.containerenv').is_file()):
        raise RuntimeError()
    if meta['uid'] != user.pw_uid or meta['gid'] != user.pw_gid:
        raise RuntimeError()
    config = {}
    for line in (root / 'sunshine.conf').read_text().splitlines():
        if '=' in line and not line.lstrip().startswith('#'):
            key, value = line.split('=', 1)
            config[key.strip()] = value.strip()
    expected = {
        'port': '47989', 'bind_address': '127.0.0.1',
        'origin_web_ui_allowed': 'pc',
        'file_state': str(state / 'sunshine-state.json'),
        'credentials_file': str(state / 'sunshine-state.json'),
        'pkey': str(state / 'credentials/cakey.pem'),
        'cert': str(state / 'credentials/cacert.pem'),
    }
    if any(config.get(key) != value for key, value in expected.items()):
        raise RuntimeError()
    if os.geteuid() == 0:
        os.setgroups([])
        os.setgid(user.pw_gid)
        os.setuid(user.pw_uid)
    if os.geteuid() != user.pw_uid:
        raise RuntimeError()
    os.umask(0o077)
    os.chdir(state)
    lock = os.open(state / 'pairing.lock', os.O_CREAT | os.O_RDWR | os.O_NOFOLLOW, 0o600)
    with os.fdopen(lock, 'w'):
        fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
        authorize(request, state)


def authorize(request, state):
    username, password = request['username'], request['password']
    auth = 'Basic ' + base64.b64encode((username + ':' + password).encode()).decode()
    # Self-signed TLS is confined to this remote loopback hop. The network trust
    # boundary is SSH StrictHostKeyChecking=yes with the caller's existing pin.
    tls = ssl._create_unverified_context()

    def api(path, body=None):
        connection = http.client.HTTPSConnection('127.0.0.1', 47990, timeout=4, context=tls)
        try:
            headers = {'Authorization': auth, 'Content-Type': 'application/json',
                       'Origin': 'https://127.0.0.1:47990'}
            connection.request('GET' if body is None else 'POST', path,
                               None if body is None else json.dumps(body), headers)
            response = connection.getresponse()
            data = response.read(65537)
            if response.status != 200 or len(data) > 65536:
                raise RuntimeError()
            return json.loads(data)
        finally:
            connection.close()

    credentials = state / 'sunshine-state.json'
    existing = json.loads(credentials.read_text()) if credentials.exists() else {}
    # Never reset credentials or replace the shared pairing-state document. The
    # first-run API preserves other state keys and reloads credentials in process.
    if not existing.get('username'):
        if existing.get('password') or existing.get('salt'):
            raise RuntimeError()
        result = api('/api/password', {
            'currentUsername': '', 'currentPassword': '', 'newUsername': username,
            'newPassword': password, 'confirmNewPassword': password})
        if result.get('status') is not True:
            raise RuntimeError()
    pairing_id = request['pairing_id'].lower()
    if len(pairing_id) == 16:
        pairing_id += pairing_id
    if len(pairing_id) != 32 or any(c not in '0123456789abcdef' for c in pairing_id):
        raise RuntimeError()
    for attempt in range(8):
        result = api('/api/pin', {'pin': request['pin'], 'pairing_id': pairing_id,
                                  'name': request['name']})
        if result.get('status') is True:
            return
        if result.get('status') is not False:
            raise RuntimeError()
        time.sleep(0.25)
    raise RuntimeError()

try:
    main()
except Exception:
    # Do not emit exceptions or response bodies: they may contain credentials.
    sys.exit(1)
"#;

fn pairing_error(error: MoonlightError) -> AppError {
    AppError::Provisioning(format!("Docker Moonlight pairing: {error}"))
}

/// Returns `instance-{instance_id}` only after pairing persists and a fresh,
/// authenticated GameStream HTTPS app-list request succeeds.
///
/// Caller must have authorized this rental, verified its SSH host key into
/// `known_hosts`, and keep its QUIC relay alive at `loopback` (47989/47984).
/// Requires root or the dedicated session user over key-only SSH; no sudo fallback.
/// Uses app credentials for first-run Sunshine setup; existing credentials must match.
///
/// Uses the same repository, secrets, sessions and internal mutexes as KVM pairing.
/// The manager has no operation-wide pairing/identity lock: callers must still avoid
/// concurrent pairing or identity repair for this operation, as with the KVM flow.
/// An error can leave a registered host, initialized web credentials, or a remotely
/// accepted pairing. There is no rollback that could delete another client's state.
/// App-list failure does not undo persisted pairing. Success confirms authenticated
/// control access only, not stream/NVENC qualification or a Ready state.
pub(crate) async fn pair(
    context: &AppContext,
    moonlight: &MoonlightManager,
    remote: &RemoteExec,
    known_hosts: &Path,
    instance_id: u64,
    loopback: Ipv4Addr,
    credentials: &CredentialsState,
) -> AppResult<String> {
    if instance_id == 0 || !loopback.is_loopback() || !known_hosts.is_file() {
        return Err(AppError::InvalidInput(
            "Pairing requires an instance, a relay IPv4 loopback, and existing SSH host pins"
                .into(),
        ));
    }
    check_authorization(context, credentials, instance_id).await?;
    // Credentials belong to the admitted job, never to whichever account is current later.
    let username = &credentials.app_username;
    let password = &credentials.app_password;
    if username.trim().is_empty() || username.contains(':') || password.is_empty() {
        return Err(AppError::InvalidInput(
            "Sunshine app credentials are required".into(),
        ));
    }
    let repository = moonlight.repository.as_ref();
    let secrets = moonlight.secret_store.as_ref();
    let sessions = &moonlight.pairing_sessions;
    // Do not let bootstrap silently repair an existing, damaged identity.
    let configuration = repository.snapshot().map_err(pairing_error)?;
    if let Some(identity) = configuration.identity {
        load_existing_identity(identity, secrets)
            .await
            .map_err(pairing_error)?;
    } else if configuration
        .hosts
        .values()
        .any(|host| host.pairing.is_some())
    {
        return Err(AppError::State(
            "Existing pairings have no Moonlight identity; explicit repair is required".into(),
        ));
    }
    check_authorization(context, credentials, instance_id).await?;
    let host_id = ensure_host(repository, instance_id, loopback)
        .await
        .map_err(pairing_error)?;
    if configuration
        .hosts
        .get(&host_id)
        .and_then(|host| host.pairing.as_ref())
        .is_some_and(|pairing| pairing.status == PairingStatus::Paired)
    {
        // A saved flag alone is not completion: prove current authenticated control
        // access with the existing identity/certificate instead of pairing again.
        verify_apps(moonlight, &host_id).await?;
        check_authorization(context, credentials, instance_id).await?;
        return Ok(host_id);
    }
    let session = pairing::begin_pairing(repository, sessions, &host_id)
        .await
        .map_err(pairing_error)?;
    let cleanup = PairingSessionCleanup {
        sessions,
        id: session.id.clone(),
    };
    let result = tokio::time::timeout(Duration::from_secs(120),
        pairing::complete_pairing_with_stage1_authorization(
            repository, secrets, sessions, &session.id,
            |pairing_id| async move {
                check_authorization(context, credentials, instance_id).await
                    .map_err(|_| MoonlightError::Validation("Docker pairing authorization changed".into()))?;
                let payload = serde_json::to_vec(&serde_json::json!({
                    "username": username, "password": password, "pin": session.pin,
                    "pairing_id": pairing_id, "name": format!("Noland Connect instance-{instance_id}"),
                })).map_err(|_| MoonlightError::Persistence("Could not encode PIN authorization".into()))?;
                authorize(remote, known_hosts, &payload).await
                    .map_err(|error| MoonlightError::Persistence(error.to_string()))
            },
        ),
    ).await;
    drop(cleanup);
    check_authorization(context, credentials, instance_id).await?;
    result
        .map_err(|_| AppError::Timeout("Docker Moonlight pairing timed out".into()))?
        .map_err(pairing_error)?;

    verify_apps(moonlight, &host_id).await?;
    check_authorization(context, credentials, instance_id).await?;
    Ok(host_id)
}

async fn verify_apps(moonlight: &MoonlightManager, host_id: &str) -> AppResult<()> {
    let client =
        ReqwestGameStreamHttpClient::new(moonlight.secret_store.clone()).map_err(pairing_error)?;
    tokio::time::timeout(
        Duration::from_secs(15),
        list_remote_apps(moonlight.repository.as_ref(), moonlight.secret_store.as_ref(), &client, host_id, RefreshPolicy::ForceRefresh),
    )
    .await
    .map_err(|_| AppError::Timeout(
        "Docker pairing is saved, but authenticated GameStream app-list verification timed out".into(),
    ))?
    .map_err(|error| AppError::Provisioning(format!(
        "Docker pairing is saved, but authenticated GameStream app-list verification failed. Pairing was retained; explicit repair may be needed: {error}",
    )))?;
    Ok(())
}

async fn check_authorization(
    context: &AppContext,
    expected: &CredentialsState,
    instance_id: u64,
) -> AppResult<()> {
    use std::sync::atomic::Ordering;
    let current = context.load_state().await.credentials;
    if current.vast_api_key != expected.vast_api_key
        || current.app_username != expected.app_username
        || current.app_password != expected.app_password
        || context.cancel_requested.load(Ordering::SeqCst)
        || context.quit_rental_cleanup.load(Ordering::SeqCst)
    {
        return Err(AppError::Cancelled);
    }
    super::instance_lifecycle::InstanceLifecycleService::ensure_not_destroying(instance_id)
}

// Remove only this operation's session, including when its future is cancelled.
struct PairingSessionCleanup<'a> {
    sessions: &'a pairing::PairingSessionStore,
    id: pairing::PairingSessionId,
}

impl Drop for PairingSessionCleanup<'_> {
    fn drop(&mut self) {
        let _ = self.sessions.remove(&self.id);
    }
}

async fn ensure_host(
    repository: &JsonMoonlightStateRepository,
    instance_id: u64,
    loopback: Ipv4Addr,
) -> Result<String, MoonlightError> {
    let host_id = format!("instance-{instance_id}");
    let addresses = HostAddresses {
        overlay: Some(loopback.to_string()),
        lan: None,
        external: None,
    };
    let ports = HostPorts {
        http: 47989,
        https: Some(47984),
    };
    if repository.snapshot()?.hosts.contains_key(&host_id) {
        repository.update(|configuration| {
            let host = configuration
                .hosts
                .get_mut(&host_id)
                .ok_or_else(|| MoonlightError::Validation("Pairing host disappeared".into()))?;
            host.display_name = format!("Instance {instance_id}");
            host.addresses = addresses;
            host.active_address_type = AddressType::Overlay;
            host.ports = ports;
            Ok(())
        })?;
    } else {
        register_host(
            repository,
            RegisterHostRequest {
                host_id: host_id.clone(),
                display_name: format!("Instance {instance_id}"),
                addresses,
                ports,
                explicit_address_type: Some(AddressType::Overlay),
            },
        )
        .await?;
    }
    Ok(host_id)
}

async fn authorize(remote: &RemoteExec, known_hosts: &Path, payload: &[u8]) -> AppResult<()> {
    let command_line = format!("python3 -c '{}'", AUTHORIZE.replace('\'', "'\\''"));
    let mut command = remote.pinned_automation_command(&command_line, known_hosts)?;
    command
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    tokio::time::timeout(Duration::from_secs(60), async {
        let failure = || AppError::Provisioning(
            "Private Sunshine PIN authorization failed; check pinned SSH, session configuration and existing app credentials".into());
        let mut child = command.spawn().map_err(|_| failure())?;
        let mut input = child.stdin.take().ok_or_else(failure)?;
        input.write_all(payload).await.map_err(|_| failure())?;
        input.shutdown().await.map_err(|_| failure())?;
        drop(input);
        if !child.wait().await.map_err(|_| failure())?.success() {
            return Err(failure());
        }
        Ok(())
    }).await.map_err(|_| AppError::Timeout("Private Sunshine PIN authorization timed out".into()))?
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn cleanup_removes_only_its_shared_session() {
        let directory =
            std::env::temp_dir().join(format!("docker-pairing-{}", uuid::Uuid::new_v4()));
        let repository = JsonMoonlightStateRepository::new(directory.join("state.json"));
        let host_id = ensure_host(&repository, 123, Ipv4Addr::LOCALHOST)
            .await
            .unwrap();
        let sessions = pairing::PairingSessionStore::default();
        let own = pairing::begin_pairing(&repository, &sessions, &host_id)
            .await
            .unwrap();
        let other = pairing::begin_pairing(&repository, &sessions, &host_id)
            .await
            .unwrap();
        drop(PairingSessionCleanup {
            sessions: &sessions,
            id: own.id.clone(),
        });
        assert!(sessions.get(&own.id).unwrap().is_none());
        assert!(sessions.get(&other.id).unwrap().is_some());
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[tokio::test]
    async fn registration_reuses_host_without_clearing_pair_data() {
        let directory =
            std::env::temp_dir().join(format!("docker-pairing-{}", uuid::Uuid::new_v4()));
        let repository = JsonMoonlightStateRepository::new(directory.join("state.json"));
        let id = ensure_host(&repository, 123, Ipv4Addr::new(127, 0, 0, 2))
            .await
            .unwrap();
        repository
            .update(|configuration| {
                let host = configuration.hosts.get_mut(&id).unwrap();
                host.pairing = Some(crate::moonlight::domain::PersistedPairing {
                    status: crate::moonlight::domain::PairingStatus::Paired,
                    server_certificate_pem: "existing-certificate".into(),
                    server_certificate_sha256: "existing-fingerprint".into(),
                    paired_at: "existing-time".into(),
                });
                host.last_selected_app_id = Some(42);
                Ok(())
            })
            .unwrap();
        assert_eq!(
            ensure_host(&repository, 123, Ipv4Addr::new(127, 0, 0, 3))
                .await
                .unwrap(),
            id
        );
        let host = repository.get_host(&id).unwrap();
        assert_eq!(host.addresses.overlay.as_deref(), Some("127.0.0.3"));
        assert_eq!(host.ports.https, Some(47984));
        assert_eq!(host.last_selected_app_id, Some(42));
        assert_eq!(
            host.pairing.unwrap().server_certificate_pem,
            "existing-certificate"
        );
        assert_eq!(repository.snapshot().unwrap().hosts.len(), 1);
        std::fs::remove_dir_all(directory).unwrap();
    }
}
