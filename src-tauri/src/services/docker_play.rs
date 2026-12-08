//! Resume an explicitly paired Docker rental without provisioning or pairing it.
use std::{future::Future, net::IpAddr, path::Path, sync::atomic::Ordering, time::Duration};

use noland_network_contracts::docker_stream::DockerRelayRoute;

use super::{
    app_context::AppContext,
    docker_stream_transport::{self, RelaySession},
    instance_lifecycle::{ActionAccess, InstanceActionGuard, InstanceLifecycleService},
    remote_exec::RemoteExec,
    runtime_backend::require_docker_test_build,
    vast_api::VastApiClient,
};
use crate::{
    errors::{AppError, AppResult},
    models::{
        app_state::{ConnectionPreference, ExecutionBackend, ProvisionedServerState},
        vast::VastInstance,
    },
    moonlight::{
        application::{bootstrap::load_existing_identity, hosts::refresh_host},
        composition::MoonlightManager,
        domain::{AddressType, HostAddresses, HostPorts, MoonlightError, PairingStatus},
        infrastructure::{
            gamestream::ReqwestGameStreamHttpClient, persistence::MoonlightStateRepository,
        },
    },
};

// Independent of lifecycle actions: a live stream must block provisioning without
// making normal destroy-with-backup admission treat it as a machine mutation.
static PLAY_ADMISSION: std::sync::Mutex<Option<uuid::Uuid>> = std::sync::Mutex::new(None);

pub(crate) struct PlayAdmission {
    generation: uuid::Uuid,
}

impl Drop for PlayAdmission {
    fn drop(&mut self) {
        if let Ok(mut active) = PLAY_ADMISSION.lock() {
            if *active == Some(self.generation) {
                *active = None;
            }
        }
    }
}

/// Caller keeps the lease through native teardown and relay cleanup, including
/// reconnect delays. Admission and provisioning use the same orchestration gate.
pub(crate) async fn reserve_play(
    context: &AppContext,
    generation: uuid::Uuid,
) -> AppResult<PlayAdmission> {
    let orchestration = context
        .orchestration_guard
        .try_lock()
        .map_err(|_| AppError::Provisioning("Another orchestration operation is running".into()))?;
    if *orchestration || context.is_stream_network_active() {
        return Err(AppError::Provisioning(
            "Stop provisioning or streaming before Docker Play".into(),
        ));
    }
    if context.quit_rental_cleanup.load(Ordering::SeqCst) {
        return Err(AppError::Cancelled);
    }
    let mut active = PLAY_ADMISSION
        .lock()
        .map_err(|_| AppError::State("Docker Play admission lock unavailable".into()))?;
    if active.is_some() {
        return Err(AppError::Provisioning(
            "Another Docker Play session is still stopping".into(),
        ));
    }
    *active = Some(generation);
    Ok(PlayAdmission { generation })
}

/// Called while provisioning holds orchestration_guard, before it claims work.
pub(crate) fn ensure_play_idle() -> AppResult<()> {
    let active = PLAY_ADMISSION
        .lock()
        .map_err(|_| AppError::State("Docker Play admission lock unavailable".into()))?;
    if active.is_some() {
        return Err(AppError::Provisioning(
            "Stop Docker Play before starting provisioning".into(),
        ));
    }
    Ok(())
}

pub(crate) fn manual_route(preference: ConnectionPreference) -> Option<DockerRelayRoute> {
    match preference {
        ConnectionPreference::Auto => None,
        ConnectionPreference::Direct => Some(DockerRelayRoute::Direct),
        ConnectionPreference::CloudflareTurn => Some(DockerRelayRoute::CloudflareTurn),
    }
}

#[derive(Clone, Copy)]
pub(crate) enum RelaySelection {
    SavedPreference,
    AfterDisconnect(DockerRelayRoute),
}

fn moonlight_error(error: MoonlightError) -> AppError {
    AppError::Provisioning(format!("Docker Play: {error}"))
}

async fn check_scope(context: &AppContext, api_key: &str, instance_id: u64) -> AppResult<()> {
    let current_api_key = context.load_state().await.credentials.vast_api_key;
    if context.cancel_requested.load(Ordering::SeqCst)
        || context.quit_rental_cleanup.load(Ordering::SeqCst)
        || current_api_key != api_key
    {
        return Err(AppError::Cancelled);
    }
    InstanceLifecycleService::ensure_not_destroying(instance_id)
}

// Also interrupt in-flight requests when the account changes, not just the next step.
async fn scoped<T>(
    context: &AppContext,
    api_key: &str,
    instance_id: u64,
    work: impl Future<Output = AppResult<T>>,
) -> AppResult<T> {
    check_scope(context, api_key, instance_id).await?;
    tokio::select! {
        result = work => {
            check_scope(context, api_key, instance_id).await?;
            result
        }
        error = async {
            loop {
                tokio::time::sleep(Duration::from_millis(100)).await;
                if let Err(error) = check_scope(context, api_key, instance_id).await {
                    break error;
                }
            }
        } => Err(error),
    }
}

async fn owned_instance(
    context: &AppContext,
    api_key: &str,
    instance_id: u64,
) -> AppResult<VastInstance> {
    if instance_id == 0 {
        return Err(AppError::InvalidInput(
            "A rental instance ID is required".into(),
        ));
    }
    if api_key.trim().is_empty() {
        return Err(AppError::Authentication);
    }
    let vast = VastApiClient::new(
        context.http_client.clone(),
        context.config.vast_base_url.clone(),
        api_key.to_owned(),
    );
    let owned = scoped(context, api_key, instance_id, async {
        tokio::time::timeout(Duration::from_secs(10), vast.list_instances())
            .await
            .map_err(|_| {
                AppError::Timeout("Vast did not confirm rental ownership in time".into())
            })?
    })
    .await?;
    let mut matches = owned.into_iter().filter(|row| row.id == instance_id);
    let instance = matches.next().ok_or_else(|| {
        AppError::NotFound("The rental was not found in the current Vast account".into())
    })?;
    if matches.next().is_some() {
        return Err(AppError::InvalidInput(
            "Vast returned ambiguous rental ownership data".into(),
        ));
    }
    Ok(instance)
}

/// Resolve only from the current account's own rentals. Unknown is an error, not KVM.
pub async fn is_docker(context: &AppContext, instance_id: u64) -> AppResult<bool> {
    let api_key = context.load_state().await.credentials.vast_api_key;
    match owned_instance(context, &api_key, instance_id)
        .await?
        .execution_backend()
    {
        Some(ExecutionBackend::Docker) => Ok(true),
        Some(ExecutionBackend::Kvm) => Ok(false),
        None => Err(AppError::InvalidInput(
            "Vast did not unambiguously identify the rental backend".into(),
        )),
    }
}

// A cancelled prepare must stop only its relay generation, never a later Play's.
struct RelayCleanup(Option<RelaySession>);
impl Drop for RelayCleanup {
    fn drop(&mut self) {
        if let Some(relay) = self.0.take() {
            tauri::async_runtime::spawn(async move {
                if let Err(error) = relay.stop().await {
                    tracing::warn!(instance_id = relay.instance_id, %error, "Cancelled Docker Play relay cleanup failed");
                }
            });
        }
    }
}

fn set_endpoint(
    moonlight: &MoonlightManager,
    host_id: &str,
    relay: &RelaySession,
) -> AppResult<()> {
    moonlight
        .repository
        .update(|configuration| {
            let host = configuration.hosts.get_mut(host_id).ok_or_else(|| {
                MoonlightError::Validation("Docker pairing host disappeared".into())
            })?;
            host.addresses = HostAddresses {
                overlay: Some(relay.loopback.to_string()),
                lan: None,
                external: None,
            };
            host.active_address_type = AddressType::Overlay;
            host.ports = HostPorts {
                http: 47989,
                https: Some(47984),
            };
            Ok(())
        })
        .map_err(moonlight_error)
}

pub struct PreparedDockerPlay {
    pub host_id: String,
    pub transport_profile: crate::moonlight::runtime::StreamTransportProfile,
    cleanup: RelayCleanup,
}

impl PreparedDockerPlay {
    pub fn into_parts(
        mut self,
    ) -> (
        String,
        crate::moonlight::runtime::StreamTransportProfile,
        RelaySession,
    ) {
        let relay = self.cleanup.0.take().expect("prepared relay");
        (self.host_id, self.transport_profile, relay)
    }
}

/// Return the shared host and its fresh relay's native-only transport profile.
/// Pass the profile to `start_with_transport`; never reuse it for a reconnect.
/// The account key is captured by the original Play, never recaptured on retry.
/// The command owns stream launch/teardown after success; this is not qualification.
/// Its matching PlayAdmission must remain alive for both initial start and reconnect.
pub async fn prepare_with_transport(
    context: &AppContext,
    moonlight: &MoonlightManager,
    instance_id: u64,
    api_key: &str,
    play_generation: uuid::Uuid,
    action: Option<&InstanceActionGuard>,
    selection: RelaySelection,
) -> AppResult<PreparedDockerPlay> {
    require_docker_test_build()?;
    if *PLAY_ADMISSION
        .lock()
        .map_err(|_| AppError::State("Docker Play admission lock unavailable".into()))?
        != Some(play_generation)
    {
        return Err(AppError::Cancelled);
    }
    check_scope(context, api_key, instance_id).await?;
    // A library launch already holds the rental through app startup. Standalone
    // Play and reconnects acquire their own reservation before locking orchestration.
    let _action = match action {
        Some(action) if action.instance_id() == instance_id => None,
        Some(_) => {
            return Err(AppError::InvalidInput(
                "Play reservation is for another rental".into(),
            ))
        }
        None => Some(
            InstanceLifecycleService::begin_compatible_action(
                context,
                instance_id,
                "stream connection",
                ActionAccess::Stream,
            )
            .await?,
        ),
    };
    let orchestration = context
        .orchestration_guard
        .try_lock()
        .map_err(|_| AppError::Provisioning("Another orchestration operation is running".into()))?;
    if *orchestration || context.is_stream_network_active() {
        return Err(AppError::Provisioning(
            "Stop provisioning or streaming before Docker Play".into(),
        ));
    }
    InstanceLifecycleService::ensure_not_destroying(instance_id)?;
    // The command's PlayAdmission excludes provisioning for the whole session;
    // these per-attempt guards additionally exclude machine mutations during prep.
    let snapshot = context.load_state().await;
    if snapshot.credentials.vast_api_key != api_key {
        return Err(AppError::Cancelled);
    }
    let instance = owned_instance(context, api_key, instance_id).await?;
    if instance.execution_backend() != Some(ExecutionBackend::Docker)
        || !instance.status.eq_ignore_ascii_case("running")
        || instance.ssh_port == 0
        || instance.ssh_host.is_empty()
        || instance.ssh_host.starts_with('-')
        || !instance
            .ssh_host
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || b".-:".contains(&c))
    {
        return Err(AppError::InvalidInput(
            "Vast must confirm a running Docker rental with a usable SSH endpoint".into(),
        ));
    }
    let public_ip = instance.public_ip.parse::<IpAddr>().map_err(|_| {
        AppError::InvalidInput("Vast did not supply a valid Docker public IP".into())
    })?;
    if public_ip.is_unspecified() || public_ip.is_loopback() || public_ip.is_multicast() {
        return Err(AppError::InvalidInput(
            "Vast did not supply a usable Docker public IP".into(),
        ));
    }
    let mapped_udp = instance
        .docker_relay_udp_port
        .filter(|port| *port != 0)
        .ok_or_else(|| {
            AppError::InvalidInput("Vast must provide an explicit 6240/UDP mapping".into())
        })?;
    let key = &snapshot.ssh.private_key_path;
    if key.trim().is_empty() || !Path::new(key).is_file() {
        return Err(AppError::InvalidInput(
            "The managed SSH private key is unavailable".into(),
        ));
    }
    let directory = context
        .state_store
        .path()
        .parent()
        .ok_or_else(|| AppError::State("App data is unavailable".into()))?;
    let known_hosts = directory.join(format!("docker-preflight-{instance_id}.known-hosts"));
    if !std::fs::metadata(&known_hosts)
        .is_ok_and(|metadata| metadata.is_file() && metadata.len() > 0)
    {
        return Err(AppError::InvalidInput("Docker Play requires the existing per-rental SSH host pins; run explicit preflight first".into()));
    }
    let host_id = format!("instance-{instance_id}");
    let configuration = moonlight.repository.snapshot().map_err(moonlight_error)?;
    let pairing = configuration
        .hosts
        .get(&host_id)
        .and_then(|host| host.pairing.as_ref())
        .ok_or_else(|| {
            AppError::InvalidInput(
                "This Docker rental is not paired; explicit provisioning/pairing is required"
                    .into(),
            )
        })?;
    if pairing.status != PairingStatus::Paired
        || pairing.server_certificate_pem.trim().is_empty()
        || pairing.server_certificate_sha256.len() != 64
        || !pairing
            .server_certificate_sha256
            .bytes()
            .all(|c| c.is_ascii_hexdigit())
    {
        return Err(AppError::InvalidInput(
            "The persisted Docker pairing is invalid; explicit repair is required".into(),
        ));
    }
    let identity = configuration.identity.clone().ok_or_else(|| {
        AppError::State(
            "The paired Moonlight identity is missing; explicit repair is required".into(),
        )
    })?;
    scoped(context, api_key, instance_id, async {
        load_existing_identity(identity, moonlight.secret_store.as_ref())
            .await
            .map_err(moonlight_error)
    })
    .await?;
    let remote = RemoteExec {
        ssh_user: context.config.ssh_user.clone(),
        ssh_host: instance.ssh_host.clone(),
        ssh_port: instance.ssh_port,
        private_key_path: key.clone(),
        ssh_password: String::new(),
    };
    super::docker_display::recover_for_play(context, instance_id, api_key, &orchestration).await?;
    let preference = snapshot
        .provisioned_servers
        .iter()
        .find(|server| server.instance_id == instance_id)
        .map(|server| server.docker_connection_preference)
        .unwrap_or_default();
    let manual = manual_route(preference);
    let turn_enabled =
        snapshot.cloudflare_turn.enabled && docker_stream_transport::desktop_turn_supported();
    let first_route = manual.unwrap_or(match selection {
        RelaySelection::AfterDisconnect(DockerRelayRoute::Direct) if turn_enabled => {
            DockerRelayRoute::CloudflareTurn
        }
        _ => DockerRelayRoute::Direct,
    });
    // Always replace the session: the last stream's UDP source pins are not reusable.
    // Install the drop guard inside scoped so a post-start cancellation cannot leak it.
    let mut cleanup = scoped(context, api_key, instance_id, async {
        let remote = &remote;
        let known_hosts = &known_hosts;
        let endpoint = instance.public_ip.as_str();
        let start = |route| async move {
            let turn = if route == DockerRelayRoute::CloudflareTurn {
                if !turn_enabled {
                    return Err(AppError::InvalidInput(
                        "Cloudflare TURN needs enabled credentials and a TURN-capable desktop relay.".into(),
                    ));
                }
                let generated = tokio::time::timeout(
                    Duration::from_secs(15),
                    super::cloudflare_turn::generate_runtime_credentials(&context.http_client),
                ).await;
                match generated {
                    Ok(Ok(credentials)) => Some(credentials),
                    _ => return Err(AppError::DockerRelayUnavailable(
                        "Cloudflare TURN could not issue session credentials. Check Connection Settings.".into(),
                    )),
                }
            } else {
                None
            };
            docker_stream_transport::start_on_route(
                context,
                remote,
                known_hosts,
                instance_id,
                endpoint,
                mapped_udp,
                turn,
            )
            .await
            .map(|relay| RelayCleanup(Some(relay)))
        };
        match start(first_route).await {
            Err(AppError::DockerRelayUnavailable(first_error)) if manual.is_none() && turn_enabled => {
                check_scope(context, api_key, instance_id).await?;
                let alternative = match first_route {
                    DockerRelayRoute::Direct => DockerRelayRoute::CloudflareTurn,
                    DockerRelayRoute::CloudflareTurn => DockerRelayRoute::Direct,
                };
                match start(alternative).await {
                    Err(AppError::Cancelled) => Err(AppError::Cancelled),
                    Err(alternate_error) => Err(AppError::DockerRelayUnavailable(format!(
                        "{first_error}. The alternate Docker relay route also failed: {alternate_error}"
                    ))),
                    result => result,
                }
            }
            result => result,
        }
    })
    .await?;
    let relay = cleanup.0.as_ref().expect("new relay cleanup guard");
    let result = scoped(context, api_key, instance_id, async {
        set_endpoint(moonlight, &host_id, relay)?;
        let client = ReqwestGameStreamHttpClient::new(moonlight.secret_store.clone())
            .map_err(moonlight_error)?;
        tokio::time::timeout(
            Duration::from_secs(15),
            refresh_host(moonlight.repository.as_ref(), &client, &host_id),
        )
        .await
        .map_err(|_| AppError::Timeout("Docker serverinfo refresh timed out".into()))?
        .map_err(moonlight_error)?;
        // Serverinfo's advertised addresses/ports must never bypass the relay.
        set_endpoint(moonlight, &host_id, relay)?;
        tokio::time::timeout(
            Duration::from_secs(15),
            refresh_paired_apps(moonlight, &client, &host_id, &configuration),
        )
        .await
        .map_err(|_| AppError::Timeout("Docker authenticated app-list refresh timed out".into()))?
        .map_err(moonlight_error)?;
        check_scope(context, api_key, instance_id).await?;
        if !relay.is_running() {
            return Err(AppError::Provisioning(
                "The fresh Docker relay stopped during Play preparation".into(),
            ));
        }
        let mut saved = false;
        context
            .update_state(|state| {
                if state.credentials.vast_api_key != *api_key
                    || context.cancel_requested.load(Ordering::SeqCst)
                    || context.quit_rental_cleanup.load(Ordering::SeqCst)
                {
                    return;
                }
                let index = state
                    .provisioned_servers
                    .iter()
                    .position(|server| server.instance_id == instance_id)
                    .unwrap_or_else(|| {
                        state
                            .provisioned_servers
                            .push(ProvisionedServerState::new(instance_id));
                        state.provisioned_servers.len() - 1
                    });
                let server = &mut state.provisioned_servers[index];
                server.execution_backend = Some(ExecutionBackend::Docker);
                server.moonlight_host_address = relay.loopback.to_string();
                server.embedded_moonlight_host_id = host_id.clone();
                server.embedded_moonlight_paired = true;
                server.embedded_moonlight_pipeline_enabled = true;
                saved = true;
            })
            .await?;
        if !saved {
            return Err(AppError::Cancelled);
        }
        if !relay.is_running() {
            return Err(AppError::Provisioning(
                "The Docker relay stopped before Play preparation completed".into(),
            ));
        }
        Ok(())
    })
    .await;
    if let Err(error) = result {
        if let Err(cleanup_error) = relay.stop().await {
            tracing::warn!(instance_id, %error, %cleanup_error, "Docker Play failed and relay cleanup failed");
            return Err(AppError::Provisioning(format!(
                "{error}; relay cleanup also failed: {cleanup_error}"
            )));
        }
        cleanup.0 = None;
        return Err(error);
    }
    let transport_profile = relay.transport_profile();
    Ok(PreparedDockerPlay {
        host_id,
        transport_profile,
        cleanup,
    })
}

// Unlike the generic application helpers, these paths cannot bootstrap or repair
// an identity if it disappears between verification and an authenticated request.
async fn refresh_paired_apps(
    moonlight: &MoonlightManager,
    client: &ReqwestGameStreamHttpClient,
    host_id: &str,
    expected: &crate::moonlight::domain::MoonlightConfiguration,
) -> Result<(), MoonlightError> {
    use crate::moonlight::{
        domain::{AppsCache, CachedRemoteApp},
        infrastructure::gamestream::{
            parse_app_list_response, ClientIdentityReference, GameStreamHttpClient,
            GameStreamRequest, GameStreamScheme, PinnedCertificate,
        },
    };
    let configuration = moonlight.repository.snapshot()?;
    let host = configuration
        .hosts
        .get(host_id)
        .ok_or_else(|| MoonlightError::Validation("Docker host disappeared".into()))?;
    if configuration.identity != expected.identity
        || host.pairing.as_ref()
            != expected
                .hosts
                .get(host_id)
                .and_then(|host| host.pairing.as_ref())
    {
        return Err(MoonlightError::Validation(
            "Docker trust changed during preparation".into(),
        ));
    }
    let identity = configuration.identity.clone().ok_or_else(|| {
        MoonlightError::Validation("Docker identity disappeared; explicit repair required".into())
    })?;
    load_existing_identity(identity.clone(), moonlight.secret_store.as_ref()).await?;
    let pairing = host
        .pairing
        .as_ref()
        .filter(|pairing| pairing.status == PairingStatus::Paired)
        .ok_or_else(|| {
            MoonlightError::Validation(
                "Docker pairing disappeared; explicit pairing required".into(),
            )
        })?;
    let response = client
        .execute(GameStreamRequest {
            address: crate::moonlight::domain::select_active_address(&host, None)?.address,
            port: 47984,
            scheme: GameStreamScheme::Https,
            endpoint: "/applist".into(),
            query: vec![],
            identity: Some(ClientIdentityReference {
                certificate_pem: identity.certificate_pem.clone(),
                private_key_ref: identity.private_key_ref.clone(),
            }),
            pinned_certificate: Some(PinnedCertificate {
                sha256_hex: pairing.server_certificate_sha256.clone(),
                certificate_pem: pairing.server_certificate_pem.clone(),
            }),
            timeout: Duration::from_secs(10),
        })
        .await?;
    let apps = parse_app_list_response(&response.body)?;
    moonlight.repository.update(|configuration| {
        if configuration.identity.as_ref() != Some(&identity) {
            return Err(MoonlightError::Validation(
                "Docker identity changed during verification".into(),
            ));
        }
        let current = configuration
            .hosts
            .get_mut(host_id)
            .ok_or_else(|| MoonlightError::Validation("Docker host disappeared".into()))?;
        if current.pairing != host.pairing {
            return Err(MoonlightError::Validation(
                "Docker pairing changed during verification".into(),
            ));
        }
        current.apps_cache = Some(AppsCache {
            fetched_at: chrono::Utc::now().to_rfc3339(),
            items: apps
                .into_iter()
                .map(|app| CachedRemoteApp {
                    id: app.id,
                    name: app.name,
                    hdr_supported: app.hdr_supported,
                })
                .collect(),
        });
        Ok(())
    })
}

/// Launch/resume with existing credentials only. Reconnect supplies the full
/// resolved preferences, not a patch that could pick up newly changed defaults.
pub async fn prepare_stream_start(
    moonlight: &MoonlightManager,
    host_id: &str,
    app_id: u32,
    patch: Option<&crate::moonlight::domain::StreamPreferencesPatch>,
    replace_existing: bool,
    effective: Option<&crate::moonlight::domain::StreamPreferences>,
) -> Result<crate::moonlight::application::launch::PreparedStreamStart, MoonlightError> {
    use crate::moonlight::{
        domain::*,
        infrastructure::gamestream::{
            build_launch_or_resume_request, parse_launch_response, GameStreamHttpClient,
        },
    };
    let configuration = moonlight.repository.snapshot()?;
    let host = configuration
        .hosts
        .get(host_id)
        .ok_or_else(|| MoonlightError::Validation("Docker host disappeared".into()))?;
    let identity = configuration.identity.clone().ok_or_else(|| {
        MoonlightError::Validation("Docker identity disappeared; explicit repair required".into())
    })?;
    load_existing_identity(identity.clone(), moonlight.secret_store.as_ref()).await?;
    let pairing = host
        .pairing
        .as_ref()
        .filter(|pairing| pairing.status == PairingStatus::Paired)
        .ok_or_else(|| {
            MoonlightError::Validation(
                "Docker pairing disappeared; explicit pairing required".into(),
            )
        })?;
    if !host
        .apps_cache
        .as_ref()
        .is_some_and(|cache| cache.items.iter().any(|app| app.id == app_id))
    {
        return Err(MoonlightError::Validation(
            "The selected Docker application is no longer available".into(),
        ));
    }
    let address = select_active_address(host, None)?.address;
    if !address
        .parse::<std::net::Ipv4Addr>()
        .is_ok_and(|ip| ip.is_loopback())
    {
        return Err(MoonlightError::Validation(
            "Docker launch requires the pinned relay loopback".into(),
        ));
    }
    let mut preferences = effective.cloned().unwrap_or_else(|| {
        merge_preferences(
            &configuration.defaults,
            host.preferences_override.as_ref(),
            patch,
        )
    });
    if effective.is_none() {
        if preferences.network.encryption == EncryptionMode::All {
            preferences.network.encryption = EncryptionMode::Control;
        }
        if app_id == 0
            && patch
                .and_then(|p| p.input.as_ref())
                .and_then(|p| p.mouse_mode)
                .is_none()
            && host
                .preferences_override
                .as_ref()
                .and_then(|p| p.input.as_ref())
                .and_then(|p| p.mouse_mode)
                .is_none()
        {
            preferences.input.mouse_mode = MouseMode::Absolute;
        }
    }
    validate_preferences(&preferences, None)?;
    let server = host.server_info_cache.as_ref().ok_or_else(|| {
        MoonlightError::Validation("Docker server information is unavailable".into())
    })?;
    let negotiated = negotiate_video_format(
        &preferences,
        server.server_codec_mode_support,
        &ClientVideoCapabilities {
            supports_h264: true,
            supports_hevc: !cfg!(target_os = "windows"),
            supports_av1: false,
            supports_hdr10: false,
            supports_yuv444: false,
            supports_10bit: false,
        },
    )?;
    let operation = select_launch_operation(LaunchDecisionInput {
        current_game_id: Some(server.current_game_id).filter(|id| *id != 0),
        requested_app_id: app_id,
        replace_existing,
    })?;
    let crypto = RemoteInputCrypto::generate();
    let params = build_launch_parameters(app_id, operation, &preferences, &crypto);
    let client = ReqwestGameStreamHttpClient::new(moonlight.secret_store.clone())?;
    let response = client
        .execute(build_launch_or_resume_request(
            address.clone(),
            47984,
            &identity,
            pairing,
            operation,
            &params,
            Duration::from_secs(30),
        ))
        .await?;
    let launch_result = parse_launch_response(&response.body, operation)?;
    moonlight.repository.update(|current| {
        if current.identity != configuration.identity
            || current
                .hosts
                .get(host_id)
                .and_then(|host| host.pairing.as_ref())
                != Some(pairing)
        {
            return Err(MoonlightError::Validation(
                "Docker trust changed during launch".into(),
            ));
        }
        current.last_selected_host_id = Some(host_id.to_owned());
        if let Some(host) = current.hosts.get_mut(host_id) {
            host.last_selected_app_id = Some(app_id);
        }
        Ok(())
    })?;
    Ok(crate::moonlight::application::launch::PreparedStreamStart {
        launch_result,
        preferences,
        host_address: address,
        app_version: server.app_version.clone(),
        gfe_version: server.gfe_version.clone(),
        server_codec_mode_support: server.server_codec_mode_support,
        supported_video_formats: negotiated.moonlight_format_mask,
        remote_input_key: crypto.key,
        remote_input_iv: crypto.iv,
    })
}
