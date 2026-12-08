//! Experimental socket-only Moonlight relay. Not started by the default agent.
//! The provisioner must supply ephemeral, allocation-scoped TLS identities and
//! end the session on rental or client changes. No tunnel devices are used.

use std::{
    net::{Ipv4Addr, SocketAddr, SocketAddrV4},
    sync::{Arc, Mutex, OnceLock},
    time::{Duration, Instant},
};

use anyhow::{anyhow, ensure, Context, Result};
use futures_util::future::try_join_all;
use noland_network_contracts::docker_stream::{
    DockerRelayFailure, DockerRelayMediaCounters, DockerRelaySnapshot, DockerRelayState,
    DockerStreamService as Service, TransportKind, DOCKER_REQUIRED_DATAGRAM_CAPACITY,
    DOCKER_SERVICE_TAG_BYTES,
};
use quinn::{
    crypto::rustls::{HandshakeData, QuicClientConfig, QuicServerConfig},
    ClientConfig, Connecting, Connection, Endpoint, Incoming, RecvStream, SendDatagramError,
    SendStream, ServerConfig, TransportConfig,
};
use rustls::{
    pki_types::{CertificateDer, PrivateKeyDer},
    server::WebPkiClientVerifier,
    RootCertStore,
};
use tokio::{
    io::AsyncWriteExt,
    net::{TcpListener, TcpStream, UdpSocket},
    sync::Semaphore,
    task::JoinSet,
    time::timeout,
};

pub const SERVER_NAME: &str = "noland-docker-relay.invalid";
const ALPN: &[u8] = b"noland-docker-relay/1";
const MAX_TCP_STREAMS: u32 = 12;
const MAX_MEDIA_PAYLOAD: usize = 1400;
const SETUP_DEADLINE: Duration = Duration::from_secs(5);

/// One local session only. No addresses, certificates, payloads or error strings.
/// Snapshot sampling is independent of forwarding; no history is retained.
pub struct RelayDiagnostics {
    started: Instant,
    snapshot: Mutex<DockerRelaySnapshot>,
    connection: Mutex<Option<Connection>>,
}

impl Default for RelayDiagnostics {
    fn default() -> Self {
        Self {
            started: Instant::now(),
            snapshot: Mutex::new(DockerRelaySnapshot::default()),
            connection: Mutex::new(None),
        }
    }
}

impl RelayDiagnostics {
    pub fn set_route(&self, route: noland_network_contracts::docker_stream::DockerRelayRoute) {
        self.snapshot.lock().unwrap().route = route;
    }

    fn record(&self, update: impl FnOnce(&mut DockerRelayMediaCounters)) {
        update(&mut self.snapshot.lock().unwrap().media);
    }

    fn active(&self) {
        self.snapshot.lock().unwrap().state = DockerRelayState::Active;
    }

    pub fn finish(&self, failure: Option<DockerRelayFailure>) {
        let mut snapshot = self.snapshot.lock().unwrap();
        snapshot.failure = snapshot.failure.or(failure);
        snapshot.state = if snapshot.failure.is_some() {
            DockerRelayState::Failed
        } else {
            DockerRelayState::Stopped
        };
    }

    fn check_capacity(&self, connection: &Connection) -> Result<usize> {
        let result = require_datagram_capacity(connection);
        if result.is_err() {
            self.finish(Some(if connection.max_datagram_size().is_none() {
                DockerRelayFailure::DatagramsUnavailable
            } else {
                DockerRelayFailure::CapacityBelowBudget
            }));
        }
        result
    }

    pub fn snapshot(&self) -> DockerRelaySnapshot {
        let connection = self.connection.lock().unwrap();
        let mut snapshot = self.snapshot.lock().unwrap();
        snapshot.sequence = snapshot.sequence.saturating_add(1);
        snapshot.elapsed_ms = self.started.elapsed().as_millis().min(u64::MAX as u128) as u64;
        if let Some(connection) = connection.as_ref() {
            let stats = connection.stats();
            let rtt = stats.path.rtt.as_micros().min(u64::MAX as u128) as u64;
            snapshot.sampled_rtt_change_us = snapshot.rtt_us.map(|previous| previous.abs_diff(rtt));
            snapshot.rtt_us = Some(rtt);
            snapshot.max_datagram_bytes = connection.max_datagram_size();
            snapshot.max_media_payload_bytes = snapshot.max_datagram_bytes.map(|size| {
                size.saturating_sub(DOCKER_SERVICE_TAG_BYTES)
                    .min(MAX_MEDIA_PAYLOAD)
            });
            snapshot.quic_path_udp_payload_mtu = Some(stats.path.current_mtu);
            snapshot.quic_path_sent_packets = stats.path.sent_packets;
            snapshot.quic_path_lost_packets = stats.path.lost_packets;
            snapshot.quic_path_lost_bytes = stats.path.lost_bytes;
            snapshot.quic_path_congestion_events = stats.path.congestion_events;
            snapshot.quic_path_sent_pmtud_probes = stats.path.sent_plpmtud_probes;
            snapshot.quic_path_lost_pmtud_probes = stats.path.lost_plpmtud_probes;
        }
        snapshot.clone()
    }
}

pub struct TlsIdentity {
    pub chain: Vec<CertificateDer<'static>>,
    pub key: PrivateKeyDer<'static>,
}

pub fn server_config(
    identity: TlsIdentity,
    client_issuer: CertificateDer<'static>,
) -> Result<ServerConfig> {
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let mut roots = RootCertStore::empty();
    roots.add(client_issuer)?;
    let verifier =
        WebPkiClientVerifier::builder_with_provider(Arc::new(roots), provider.clone()).build()?;
    let mut tls = rustls::ServerConfig::builder_with_provider(provider)
        .with_protocol_versions(&[&rustls::version::TLS13])?
        .with_client_cert_verifier(verifier)
        .with_single_cert(identity.chain, identity.key)?;
    tls.alpn_protocols = vec![ALPN.to_vec()];
    tls.max_early_data_size = 0;
    let mut config = ServerConfig::with_crypto(Arc::new(QuicServerConfig::try_from(tls)?));
    config.transport_config(Arc::new(transport_config(MAX_TCP_STREAMS)?));
    Ok(config)
}

pub fn client_config(
    identity: TlsIdentity,
    server_issuer: CertificateDer<'static>,
) -> Result<ClientConfig> {
    desktop_client_config(identity, server_issuer, false)
}

pub fn desktop_client_config(
    identity: TlsIdentity,
    server_issuer: CertificateDer<'static>,
    relayed: bool,
) -> Result<ClientConfig> {
    let mut roots = RootCertStore::empty();
    roots.add(server_issuer)?;
    let mut tls = rustls::ClientConfig::builder_with_provider(Arc::new(
        rustls::crypto::ring::default_provider(),
    ))
    .with_protocol_versions(&[&rustls::version::TLS13])?
    .with_root_certificates(roots)
    .with_client_auth_cert(identity.chain, identity.key)?;
    tls.alpn_protocols = vec![ALPN.to_vec()];
    tls.enable_early_data = false;
    let mut config = ClientConfig::new(Arc::new(QuicClientConfig::try_from(tls)?));
    let mut transport = transport_config(0)?;
    if relayed {
        // The socket behind TURN is loopback; probing it would not establish a
        // safe Internet payload size. 1200 is QUIC's required UDP baseline.
        transport.mtu_discovery_config(None);
    }
    config.transport_config(Arc::new(transport));
    Ok(config)
}

fn transport_config(incoming_tcp: u32) -> Result<TransportConfig> {
    let mut config = TransportConfig::default();
    config
        .max_concurrent_bidi_streams(incoming_tcp.into())
        .max_concurrent_uni_streams(0u32.into())
        .max_idle_timeout(Some(Duration::from_secs(20).try_into()?))
        .keep_alive_interval(Some(Duration::from_secs(5)))
        .datagram_receive_buffer_size(Some(128 * 1024))
        .datagram_send_buffer_size(128 * 1024);
    Ok(config)
}

// Never open a service socket before both TLS and the exact peer pin have passed.
struct Session(Connection, Arc<RelayDiagnostics>);

impl Session {
    fn verify(connection: Connection, expected_peer: &CertificateDer<'_>) -> Result<Self> {
        Self::verify_with_diagnostics(
            connection,
            expected_peer,
            Arc::new(RelayDiagnostics::default()),
        )
    }

    fn verify_with_diagnostics(
        connection: Connection,
        expected_peer: &CertificateDer<'_>,
        diagnostics: Arc<RelayDiagnostics>,
    ) -> Result<Self> {
        let session = Self(connection, diagnostics);
        let alpn = session
            .0
            .handshake_data()
            .and_then(|value| value.downcast::<HandshakeData>().ok());
        ensure!(
            alpn.as_ref().and_then(|data| data.protocol.as_deref()) == Some(ALPN),
            "Unexpected relay protocol"
        );
        let peer = session
            .0
            .peer_identity()
            .and_then(|value| value.downcast::<Vec<CertificateDer<'static>>>().ok());
        ensure!(
            peer.as_ref()
                .and_then(|chain| chain.first())
                .is_some_and(|leaf| leaf.as_ref() == expected_peer.as_ref()),
            "Unexpected relay peer identity"
        );
        // Check after authentication but before publishing local listeners. The
        // desktop currently uses a conservative packet ceiling, not live PMTU.
        *session.1.connection.lock().unwrap() = Some(session.0.clone());
        session.1.check_capacity(&session.0)?;
        Ok(session)
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        self.0.close(0u32.into(), b"relay stopped");
    }
}

/// Serve one authenticated container allocation, connecting only to fixed loopback services.
/// Dropping this future cancels the session and closes its sockets.
pub async fn run_container(incoming: Incoming, client_leaf: &CertificateDer<'_>) -> Result<()> {
    let session = Session::verify(timeout(SETUP_DEADLINE, incoming).await??, client_leaf)?;
    relay_container_session(session).await
}

/// Wait for the approved client and serve just that session. Failed handshakes
/// do not prevent a later valid client from connecting or open local sockets.
pub async fn run_container_endpoint(
    endpoint: &Endpoint,
    client_leaf: &CertificateDer<'static>,
) -> Result<()> {
    let mut attempts = JoinSet::new();
    let session = loop {
        tokio::select! {
            incoming = endpoint.accept(), if attempts.len() < 4 => {
                let incoming = incoming.context("Container relay endpoint stopped")?;
                let client_leaf = client_leaf.clone();
                attempts.spawn(async move {
                    let connection = timeout(SETUP_DEADLINE, incoming).await.ok()?.ok()?;
                    Session::verify(connection, &client_leaf).ok()
                });
            }
            completed = attempts.join_next(), if !attempts.is_empty() => {
                if let Some(Ok(Some(session))) = completed { break session; }
            }
        }
    };
    drop(attempts);
    // Reject new connection attempts while the authenticated session is active.
    tokio::select! {
        result = relay_container_session(session) => result,
        result = refuse_extra_clients(endpoint) => result,
    }
}

async fn refuse_extra_clients(endpoint: &Endpoint) -> Result<()> {
    while let Some(incoming) = endpoint.accept().await {
        incoming.refuse();
    }
    Ok(())
}

async fn relay_container_session(session: Session) -> Result<()> {
    let media = bind_media(None).await?;
    session.1.active();
    tokio::select! {
        biased;
        _ = session.0.closed() => Ok(()),
        result = serve_tcp(&session.0) => result,
        result = forward_media(&session.0, &media, &session.1) => result,
    }
}

/// Bind only desktop loopback ports, then carry their traffic over this authenticated session.
/// Use a fresh relay per stream session so that local UDP source-port ownership cannot drift.
pub async fn run_desktop(
    connecting: Connecting,
    server_leaf: &CertificateDer<'_>,
    localhost: Ipv4Addr,
) -> Result<()> {
    run_desktop_with_diagnostics(
        connecting,
        server_leaf,
        localhost,
        Arc::new(RelayDiagnostics::default()),
    )
    .await
}

/// Same pinned /1 transport, with a caller-owned, local-only diagnostic snapshot.
pub async fn run_desktop_with_diagnostics(
    connecting: Connecting,
    server_leaf: &CertificateDer<'_>,
    localhost: Ipv4Addr,
    diagnostics: Arc<RelayDiagnostics>,
) -> Result<()> {
    ensure!(
        localhost.is_loopback(),
        "Desktop relay must bind IPv4 loopback"
    );
    let connection = match timeout(SETUP_DEADLINE, connecting).await {
        Ok(Ok(connection)) => connection,
        result => {
            diagnostics.finish(Some(DockerRelayFailure::QuicSetupFailed));
            result??
        }
    };
    let session = Session::verify_with_diagnostics(connection, server_leaf, diagnostics)?;
    let mut listeners = Vec::new();
    for service in Service::ALL
        .into_iter()
        .filter(|svc| svc.transport() == TransportKind::Tcp)
    {
        let address = SocketAddrV4::new(localhost, service.destination().port());
        listeners.push((
            service,
            TcpListener::bind(address)
                .await
                .context("Unable to bind desktop GameStream port")?,
        ));
    }
    let media = bind_media(Some(localhost)).await?;
    session.1.active();
    let limit = Arc::new(Semaphore::new(MAX_TCP_STREAMS as usize));
    let tcp =
        try_join_all(listeners.into_iter().map(|(service, listener)| {
            accept_local_tcp(&session.0, service, listener, limit.clone())
        }));
    tokio::select! {
        biased;
        _ = session.0.closed() => Ok(()),
        result = tcp => result.map(|_| ()),
        result = forward_media(&session.0, &media, &session.1) => result,
    }
}

async fn serve_tcp(connection: &Connection) -> Result<()> {
    let mut jobs = JoinSet::new();
    loop {
        tokio::select! {
            stream = connection.accept_bi(), if jobs.len() < MAX_TCP_STREAMS as usize => {
                let (send, recv) = stream?;
                jobs.spawn(async move { let _ = connect_loopback(send, recv).await; });
            }
            _ = jobs.join_next(), if !jobs.is_empty() => {}
        }
    }
}

async fn connect_loopback(mut send: SendStream, mut recv: RecvStream) -> Result<()> {
    let stream = timeout(SETUP_DEADLINE, async {
        let mut port = [0; 2];
        recv.read_exact(&mut port).await?;
        let service = Service::from_local_port(TransportKind::Tcp, u16::from_be_bytes(port))
            .ok_or_else(|| anyhow!("TCP service was not allowed"))?;
        let stream = TcpStream::connect(service.destination()).await?;
        send.write_all(&[1]).await?;
        Ok::<_, anyhow::Error>(stream)
    })
    .await??;
    pipe_tcp(stream, send, recv).await
}

async fn accept_local_tcp(
    connection: &Connection,
    service: Service,
    listener: TcpListener,
    limit: Arc<Semaphore>,
) -> Result<()> {
    let mut jobs = JoinSet::new();
    loop {
        tokio::select! {
            socket = listener.accept() => {
                let (stream, from) = socket?;
                let Ok(permit) = limit.clone().try_acquire_owned() else { continue };
                if !from.ip().is_loopback() { continue; }
                let connection = connection.clone();
                jobs.spawn(async move {
                    let _permit = permit;
                    let _ = open_loopback(&connection, service, stream).await;
                });
            }
            _ = jobs.join_next(), if !jobs.is_empty() => {}
        }
    }
}

async fn open_loopback(connection: &Connection, service: Service, stream: TcpStream) -> Result<()> {
    let (send, recv) = timeout(SETUP_DEADLINE, async {
        let (mut send, mut recv) = connection.open_bi().await?;
        send.write_all(&service.destination().port().to_be_bytes())
            .await?;
        let mut accepted = [0];
        recv.read_exact(&mut accepted).await?;
        ensure!(accepted == [1], "Remote service did not accept the stream");
        Ok::<_, anyhow::Error>((send, recv))
    })
    .await??;
    pipe_tcp(stream, send, recv).await
}

async fn pipe_tcp(mut socket: TcpStream, mut send: SendStream, mut recv: RecvStream) -> Result<()> {
    socket.set_nodelay(true)?;
    let (mut receive_local, mut send_local) = socket.split();
    let outbound = async {
        tokio::io::copy(&mut receive_local, &mut send).await?;
        send.finish()?;
        Ok::<_, anyhow::Error>(())
    };
    let inbound = async {
        tokio::io::copy(&mut recv, &mut send_local).await?;
        send_local.shutdown().await?;
        Ok::<_, anyhow::Error>(())
    };
    tokio::try_join!(outbound, inbound)?;
    Ok(())
}

struct MediaSocket {
    service: Service,
    socket: UdpSocket,
    // Only desktop sockets receive from an unconnected address: pin the first local peer.
    desktop_peer: Option<OnceLock<SocketAddr>>,
}

async fn bind_media(desktop: Option<Ipv4Addr>) -> Result<Vec<MediaSocket>> {
    let mut sockets = Vec::new();
    for service in Service::ALL
        .into_iter()
        .filter(|svc| svc.transport() == TransportKind::Udp)
    {
        let port = service.destination().port();
        let address = desktop.map_or(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0), |ip| {
            SocketAddrV4::new(ip, port)
        });
        let socket = UdpSocket::bind(address)
            .await
            .context("Unable to bind local media socket")?;
        if desktop.is_none() {
            socket.connect(service.destination()).await?;
        }
        sockets.push(MediaSocket {
            service,
            socket,
            desktop_peer: desktop.map(|_| OnceLock::new()),
        });
    }
    Ok(sockets)
}

fn require_datagram_capacity(connection: &Connection) -> Result<usize> {
    let capacity = connection
        .max_datagram_size()
        .context("QUIC datagrams were not negotiated")?;
    ensure!(
        capacity >= DOCKER_REQUIRED_DATAGRAM_CAPACITY,
        "QUIC datagram capacity is below the conservative Docker media budget; start a fresh relay"
    );
    Ok(capacity)
}

async fn forward_media(
    connection: &Connection,
    sockets: &[MediaSocket],
    diagnostics: &RelayDiagnostics,
) -> Result<()> {
    diagnostics.check_capacity(connection)?;
    // Check even on an idle path. A capacity regression must not leave a live
    // listener advertising a budget that can no longer be carried.
    let capacity_guard = async {
        let mut tick = tokio::time::interval(Duration::from_secs(1));
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            tick.tick().await;
            diagnostics.check_capacity(connection)?;
        }
        #[allow(unreachable_code)]
        Ok::<(), anyhow::Error>(())
    };
    let from_quic = async {
        loop {
            let bytes = connection.read_datagram().await?;
            diagnostics.record(|c| c.quic_datagrams_received += 1);
            if bytes.len() > MAX_MEDIA_PAYLOAD + DOCKER_SERVICE_TAG_BYTES {
                diagnostics.record(|c| c.oversize_drops += 1);
                continue;
            }
            let Some((service, payload)) = decode_media(&bytes) else {
                diagnostics.record(|c| c.invalid_media_drops += 1);
                continue;
            };
            let Some(media) = sockets.iter().find(|m| m.service == service) else {
                diagnostics.record(|c| c.invalid_media_drops += 1);
                continue;
            };
            // Drop under pressure rather than queue old frames or stall other ports.
            let send_deadline = Duration::from_millis(3);
            let result = if let Some(peer) = &media.desktop_peer {
                let Some(address) = peer.get() else {
                    diagnostics.record(|c| c.no_local_peer_drops += 1);
                    continue;
                };
                timeout(send_deadline, media.socket.send_to(payload, *address)).await
            } else {
                timeout(send_deadline, media.socket.send(payload)).await
            };
            diagnostics.record(|c| match result {
                Ok(Ok(count)) if count == payload.len() => c.local_udp_sent += 1,
                Ok(_) => c.local_send_error_drops += 1,
                Err(_) => c.local_send_timeout_drops += 1,
            });
        }
        #[allow(unreachable_code)]
        Ok::<(), anyhow::Error>(())
    };
    let to_quic = try_join_all(sockets.iter().map(|media| async move {
        let mut buffer = [0; MAX_MEDIA_PAYLOAD + 1];
        loop {
            let mut desktop_source = None;
            let count = if let Some(peer) = &media.desktop_peer {
                let (count, address) = media.socket.recv_from(&mut buffer).await?;
                diagnostics.record(|c| c.local_udp_received += 1);
                if !address.ip().is_loopback() || peer.get().is_some_and(|owner| owner != &address)
                {
                    diagnostics.record(|c| c.unowned_peer_drops += 1);
                    continue;
                }
                if count == 0 {
                    diagnostics.record(|c| c.invalid_media_drops += 1);
                    continue;
                }
                if count > MAX_MEDIA_PAYLOAD {
                    diagnostics.record(|c| c.oversize_drops += 1);
                    continue;
                }
                desktop_source = Some(address);
                count
            } else {
                match media.socket.recv(&mut buffer).await {
                    Ok(count) => {
                        diagnostics.record(|c| c.local_udp_received += 1);
                        count
                    }
                    // Moonlight starts audio pings after SETUP, before Sunshine
                    // binds media ports at ANNOUNCE. Linux reports the resulting
                    // ICMP refusal here; it must not tear down RTSP or QUIC.
                    Err(error) if error.kind() == std::io::ErrorKind::ConnectionRefused => {
                        diagnostics.record(|c| c.local_receive_refused += 1);
                        tokio::time::sleep(Duration::from_millis(10)).await;
                        continue;
                    }
                    Err(error) => return Err(error.into()),
                }
            };
            // A path change must not silently invalidate the advertised static
            // budget. Larger individual audio/control datagrams still obey the
            // negotiated capacity and are never fragmented by this relay.
            let capacity = diagnostics.check_capacity(connection)?;
            if count == 0 {
                diagnostics.record(|c| c.invalid_media_drops += 1);
                continue;
            }
            if count > MAX_MEDIA_PAYLOAD || count + DOCKER_SERVICE_TAG_BYTES > capacity {
                diagnostics.record(|c| c.oversize_drops += 1);
                continue;
            }
            // Only a packet that fits the current negotiated capacity may
            // claim this session's source pin. Never repin on a later packet.
            if let (Some(peer), Some(address)) = (&media.desktop_peer, desktop_source) {
                peer.get_or_init(|| address);
            }
            let mut bytes = Vec::with_capacity(count + DOCKER_SERVICE_TAG_BYTES);
            bytes.extend_from_slice(&media.service.destination().port().to_be_bytes());
            bytes.extend_from_slice(&buffer[..count]);
            if connection.datagram_send_buffer_space() < bytes.len() {
                diagnostics.record(|c| c.send_queue_pressure_events += 1);
            }
            match connection.send_datagram(bytes.into()) {
                Ok(()) => diagnostics.record(|c| c.quic_datagrams_queued += 1),
                Err(SendDatagramError::TooLarge) => {
                    diagnostics.record(|c| {
                        c.oversize_drops += 1;
                        c.quic_too_large_drops += 1;
                    });
                    // Capacity can shrink between the preflight and enqueue.
                    // Fail closed immediately if the static budget no longer fits.
                    diagnostics.check_capacity(connection)?;
                }
                Err(error) => {
                    diagnostics.record(|c| c.quic_send_errors += 1);
                    return Err(error.into());
                }
            }
        }
        #[allow(unreachable_code)]
        Ok::<(), anyhow::Error>(())
    }));
    tokio::try_join!(from_quic, to_quic, capacity_guard)?;
    Ok(())
}

fn decode_media(bytes: &[u8]) -> Option<(Service, &[u8])> {
    let (port, payload) = bytes.split_first_chunk::<DOCKER_SERVICE_TAG_BYTES>()?;
    if payload.is_empty() || payload.len() > MAX_MEDIA_PAYLOAD {
        return None;
    }
    Some((
        Service::from_local_port(TransportKind::Udp, u16::from_be_bytes(*port))?,
        payload,
    ))
}

#[cfg(test)]
#[path = "docker_relay_tests.rs"]
mod tests;
