//! Loopback-only service allowlist for the experimental socket-only Docker profile.
//! This is not a wire format or an authorization check; the transport must also
//! authenticate the current allocation and reject unnegotiated destinations.

use std::net::{Ipv4Addr, SocketAddrV4};

use serde::{Deserialize, Serialize};

/// Internal UDP port for the restricted Docker relay's provider mapping.
pub const DOCKER_RELAY_UDP_PORT: u16 = 6240;

/// Conservative GameStream packetSize, not an interface MTU or measured PMTU.
/// Keep this below QUIC's minimum-path budget until negotiated capacity is
/// reported to the desktop runtime. Lower user packet sizes must be preserved.
pub const DOCKER_GAMESTREAM_PACKET_CEILING: u16 = 1024;
/// Reserve for media framing beyond packetSize (currently RTP plus optional
/// video encryption headers fit within 64 bytes). This is not QUIC overhead.
pub const DOCKER_MEDIA_FRAMING_RESERVE: usize = 64;
pub const DOCKER_SERVICE_TAG_BYTES: usize = 2;
/// Quinn's application-datagram capacity already excludes QUIC framing. Both
/// peers must support this budget; it is not a claim about audio/control sizes,
/// which remain subject to the per-datagram negotiated-capacity check.
pub const DOCKER_REQUIRED_DATAGRAM_CAPACITY: usize = DOCKER_GAMESTREAM_PACKET_CEILING as usize
    + DOCKER_MEDIA_FRAMING_RESERVE
    + DOCKER_SERVICE_TAG_BYTES;

/// Local desktop helper/supervisor IPC only; not part of the QUIC /1 wire
/// protocol. The supervisor supplies generation identity through its fresh,
/// private per-process directory; snapshots must never be shared across leases.
pub const DOCKER_RELAY_DIAGNOSTICS_VERSION: u16 = 1;
pub const DOCKER_RELAY_DIAGNOSTICS_FILE: &str = "diagnostics-v1.json";
pub const DOCKER_RELAY_DIAGNOSTICS_MAX_BYTES: usize = 8192;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DockerRelayState {
    Starting,
    Active,
    Stopped,
    Failed,
}

/// Deliberately excludes free-form errors, addresses and credential material.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DockerRelayFailure {
    SessionFailed,
    DatagramsUnavailable,
    CapacityBelowBudget,
    LifetimeExpired,
    TurnAllocationFailed,
    TurnTransportFailed,
    QuicSetupFailed,
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DockerRelayRoute {
    #[default]
    Direct,
    CloudflareTurn,
}

/// Cumulative observations on this relay, not end-to-end delivery accounting.
#[derive(Debug, Default, Clone, Serialize, Deserialize)]
pub struct DockerRelayMediaCounters {
    pub local_udp_received: u64,
    pub quic_datagrams_queued: u64,
    pub quic_datagrams_received: u64,
    pub local_udp_sent: u64,
    /// Local receive-limit/capacity rejections plus QUIC TooLarge rejections.
    /// Includes both directions; quic_too_large_drops is a subset, not additive.
    pub oversize_drops: u64,
    pub invalid_media_drops: u64,
    pub unowned_peer_drops: u64,
    pub no_local_peer_drops: u64,
    pub local_send_timeout_drops: u64,
    pub local_send_error_drops: u64,
    pub local_receive_refused: u64,
    pub quic_too_large_drops: u64,
    pub quic_send_errors: u64,
    /// Queue space was smaller than the submitted datagram. Not an eviction count.
    pub send_queue_pressure_events: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DockerRelaySnapshot {
    pub version: u16,
    pub sequence: u64,
    pub elapsed_ms: u64,
    pub state: DockerRelayState,
    pub failure: Option<DockerRelayFailure>,
    #[serde(default)]
    pub route: DockerRelayRoute,
    /// Quinn's smoothed path RTT; absent until the pinned session authenticates.
    pub rtt_us: Option<u64>,
    /// Absolute difference between successive sampled smoothed RTTs. NOT RTTVAR
    /// or media inter-arrival jitter; sampling is normally once per second.
    pub sampled_rtt_change_us: Option<u64>,
    /// Current outbound QUIC application datagram limit including our two-byte
    /// service tag. Includes peer negotiation AND the local path budget; it does
    /// not measure the remote sender's capacity or an end-to-end media MTU.
    pub max_datagram_bytes: Option<usize>,
    /// Outbound relay payload limit after removing the tag and applying the
    /// relay's hard limit. Media framing still consumes part of this budget.
    pub max_media_payload_bytes: Option<usize>,
    pub required_datagram_bytes: usize,
    pub gamestream_packet_ceiling: u16,
    /// Quinn's current UDP payload MTU estimate; not an IP/interface MTU.
    pub quic_path_udp_payload_mtu: Option<u16>,
    /// Cumulative outbound QUIC path packets, including TCP, media, control and
    /// probes. Desktop observations do NOT describe inbound Sunshine media loss.
    pub quic_path_sent_packets: u64,
    /// Packets Quinn declared lost, not confirmed end-to-end delivery failures.
    /// Loss detection can lag sending; interval lost/sent deltas are not a
    /// same-cohort delivery percentage. Keep raw counts rather than labeling
    /// their ratio as media loss. Absent RTT means no authenticated path sample.
    pub quic_path_lost_packets: u64,
    pub quic_path_lost_bytes: u64,
    pub quic_path_congestion_events: u64,
    pub quic_path_sent_pmtud_probes: u64,
    pub quic_path_lost_pmtud_probes: u64,
    pub media: DockerRelayMediaCounters,
}

impl Default for DockerRelaySnapshot {
    fn default() -> Self {
        Self {
            version: DOCKER_RELAY_DIAGNOSTICS_VERSION,
            sequence: 0,
            elapsed_ms: 0,
            state: DockerRelayState::Starting,
            failure: None,
            route: DockerRelayRoute::Direct,
            rtt_us: None,
            sampled_rtt_change_us: None,
            max_datagram_bytes: None,
            max_media_payload_bytes: None,
            required_datagram_bytes: DOCKER_REQUIRED_DATAGRAM_CAPACITY,
            gamestream_packet_ceiling: DOCKER_GAMESTREAM_PACKET_CEILING,
            quic_path_udp_payload_mtu: None,
            quic_path_sent_packets: 0,
            quic_path_lost_packets: 0,
            quic_path_lost_bytes: 0,
            quic_path_congestion_events: 0,
            quic_path_sent_pmtud_probes: 0,
            quic_path_lost_pmtud_probes: 0,
            media: DockerRelayMediaCounters::default(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TransportKind {
    Tcp,
    Udp,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DockerStreamService {
    GameStreamHttp,
    GameStreamHttps,
    Rtsp,
    Video,
    Control,
    Audio,
}

impl DockerStreamService {
    pub const ALL: [Self; 6] = [
        Self::GameStreamHttp,
        Self::GameStreamHttps,
        Self::Rtsp,
        Self::Video,
        Self::Control,
        Self::Audio,
    ];

    pub fn from_local_port(kind: TransportKind, port: u16) -> Option<Self> {
        Self::ALL
            .into_iter()
            .find(|service| service.transport() == kind && service.port() == port)
    }

    pub const fn transport(self) -> TransportKind {
        match self {
            Self::GameStreamHttp | Self::GameStreamHttps | Self::Rtsp => TransportKind::Tcp,
            Self::Video | Self::Control | Self::Audio => TransportKind::Udp,
        }
    }

    const fn port(self) -> u16 {
        match self {
            Self::GameStreamHttp => 47989,
            Self::GameStreamHttps => 47984,
            Self::Rtsp => 48010,
            Self::Video => 47998,
            Self::Control => 47999,
            Self::Audio => 48000,
        }
    }

    pub const fn destination(self) -> SocketAddrV4 {
        SocketAddrV4::new(Ipv4Addr::LOCALHOST, self.port())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolves_only_supported_protocol_and_port_pairs_to_loopback() {
        use DockerStreamService::*;
        use TransportKind::*;
        for (kind, port, service) in [
            (Tcp, 47989, GameStreamHttp),
            (Tcp, 47984, GameStreamHttps),
            (Tcp, 48010, Rtsp),
            (Udp, 47998, Video),
            (Udp, 47999, Control),
            (Udp, 48000, Audio),
        ] {
            assert_eq!(
                DockerStreamService::from_local_port(kind, port),
                Some(service)
            );
            assert_eq!(
                service.destination(),
                SocketAddrV4::new(Ipv4Addr::LOCALHOST, port)
            );
            let other = if kind == Tcp { Udp } else { Tcp };
            assert_eq!(DockerStreamService::from_local_port(other, port), None);
        }
    }

    #[test]
    fn refuses_ssh_provider_agent_and_sunshine_management_even_over_tcp() {
        for port in [0, 22, 1111, 6202, 47990, 51820, 65535] {
            for kind in [TransportKind::Tcp, TransportKind::Udp] {
                assert_eq!(DockerStreamService::from_local_port(kind, port), None);
            }
        }
    }
}
