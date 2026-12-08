//! Desktop-only UDP transport for the existing authenticated Docker QUIC relay.
use std::{
    io::{self, BufRead, Read},
    net::{Ipv4Addr, SocketAddr},
    sync::Arc,
    time::Duration,
};

use anyhow::{ensure, Context, Result};
use noland_network_agent::turn_bridge::udp_turn_server_address;
use quinn::{Endpoint, EndpointConfig, TokioRuntime};
use serde::Deserialize;
use tokio::{net::UdpSocket, sync::oneshot, time::timeout};
use turn::client::{Client, ClientConfig};
use webrtc_util::Conn;

pub const QUIC_UDP_BYTES: u16 = 1200;
const MAX_HANDOFF: u64 = 8192;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Credentials {
    url: String,
    username: String,
    credential: String,
    expires_at: chrono::DateTime<chrono::Utc>,
}

pub async fn handoff() -> Result<(Credentials, oneshot::Receiver<()>)> {
    let (send, received) = oneshot::channel();
    let (end, closed) = oneshot::channel();
    // A dedicated reader avoids blocking the runtime's shutdown on stdin when
    // Ctrl-C or an independent transport failure ends the session.
    std::thread::Builder::new()
        .name("turn-lease".into())
        .spawn(move || {
            let mut stdin = io::stdin().lock();
            let mut line = Vec::new();
            let request = (|| -> Result<Credentials> {
                (&mut stdin)
                    .take(MAX_HANDOFF + 1)
                    .read_until(b'\n', &mut line)?;
                ensure!(
                    line.len() as u64 <= MAX_HANDOFF && line.ends_with(b"\n"),
                    "Invalid TURN handoff"
                );
                let credentials: Credentials = serde_json::from_slice(&line)
                    .map_err(|_| anyhow::anyhow!("Invalid TURN credentials format"))?;
                ensure!(
                    !credentials.username.is_empty() && !credentials.credential.is_empty(),
                    "Missing TURN credentials"
                );
                Ok(credentials)
            })();
            drop(line);
            if send.send(request).is_ok() {
                // Parent keeps stdin open for exactly this relay generation. EOF
                // (or any unexpected extra input) ends the generation.
                let _ = stdin.read(&mut [0u8; 1]);
            }
            let _ = end.send(());
        })?;
    Ok((
        received.await.context("TURN credential handoff closed")??,
        closed,
    ))
}

impl Credentials {
    pub fn remaining(&self) -> Result<Duration> {
        (self.expires_at - chrono::Utc::now())
            .to_std()
            .context("TURN credentials expired")
    }

    pub async fn client(self) -> Result<Client> {
        let authority = udp_turn_server_address(&self.url)?;
        let address = tokio::net::lookup_host(authority)
            .await?
            .find(SocketAddr::is_ipv4)
            .context("TURN has no usable IPv4 endpoint")?;
        Ok(Client::new(ClientConfig {
            stun_serv_addr: address.to_string(),
            turn_serv_addr: address.to_string(),
            username: self.username,
            password: self.credential,
            realm: String::new(),
            software: "noland-docker-relay".to_string(),
            rto_in_ms: 0,
            conn: Arc::new(UdpSocket::bind("0.0.0.0:0").await?),
            vnet: None,
        })
        .await?)
    }
}

pub async fn quic_endpoint() -> Result<(Endpoint, UdpSocket)> {
    let socket = std::net::UdpSocket::bind((Ipv4Addr::LOCALHOST, 0))?;
    socket.set_nonblocking(true)?;
    let proxy = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).await?;
    proxy.connect(socket.local_addr()?).await?;
    let mut config = EndpointConfig::default();
    // Advertise the same receive limit to constrain peer-to-desktop QUIC.
    config.max_udp_payload_size(QUIC_UDP_BYTES)?;
    let endpoint = Endpoint::new(config, None, socket, Arc::new(TokioRuntime))?;
    Ok((endpoint, proxy))
}

pub async fn forward(relay: &impl Conn, proxy: &UdpSocket, peer: SocketAddr) -> Result<()> {
    let to_turn = async {
        let mut packet = [0; QUIC_UDP_BYTES as usize + 1];
        loop {
            let size = proxy.recv(&mut packet).await?;
            if size != 0 && size <= QUIC_UDP_BYTES as usize {
                // The TURN library creates a permission for the exact peer IP
                // on first send, then refreshes the permission and allocation.
                timeout(Duration::from_secs(8), relay.send_to(&packet[..size], peer)).await??;
            }
        }
    };
    let from_turn = async {
        let mut packet = [0; QUIC_UDP_BYTES as usize + 1];
        loop {
            let (size, source) = relay.recv_from(&mut packet).await?;
            if source == peer && size != 0 && size <= QUIC_UDP_BYTES as usize {
                proxy.send(&packet[..size]).await?;
            }
        }
    };
    tokio::select! {
        result = to_turn => result,
        result = from_turn => result,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use noland_network_agent::docker_relay::{
        desktop_client_config, server_config, TlsIdentity, SERVER_NAME,
    };
    use noland_network_contracts::docker_stream::DOCKER_REQUIRED_DATAGRAM_CAPACITY;
    use rcgen::{BasicConstraints, CertificateParams, ExtendedKeyUsagePurpose, IsCa, KeyPair};
    use rustls::pki_types::{CertificateDer, PrivatePkcs8KeyDer};
    use turn::{
        auth::{generate_auth_key, AuthHandler},
        relay::relay_static::RelayAddressGeneratorStatic,
        server::{
            config::{ConnConfig, ServerConfig},
            Server,
        },
    };

    struct TestAuth;
    impl AuthHandler for TestAuth {
        fn auth_handle(
            &self,
            user: &str,
            realm: &str,
            _: SocketAddr,
        ) -> Result<Vec<u8>, turn::Error> {
            if user == "fixture" && realm == "local-turn-test" {
                Ok(generate_auth_key(user, realm, "fixture-password"))
            } else {
                Err(turn::Error::ErrFakeErr)
            }
        }
    }

    #[tokio::test]
    async fn real_udp_turn_allocation_round_trips_only_the_configured_peer() -> Result<()> {
        timeout(Duration::from_secs(10), async {
            let server_socket = Arc::new(UdpSocket::bind("127.0.0.1:0").await?);
            let endpoint = server_socket.local_addr()?;
            let server = Server::new(ServerConfig {
                conn_configs: vec![ConnConfig {
                    conn: server_socket,
                    relay_addr_generator: Box::new(RelayAddressGeneratorStatic {
                        relay_address: "127.0.0.1".parse()?,
                        address: "127.0.0.1".into(),
                        net: Arc::new(webrtc_util::vnet::net::Net::new(None)),
                    }),
                }],
                realm: "local-turn-test".into(),
                auth_handler: Arc::new(TestAuth),
                channel_bind_timeout: Duration::ZERO,
                alloc_close_notify: None,
            })
            .await?;
            let client = Credentials {
                url: format!("turn:{endpoint}?transport=udp"),
                username: "fixture".into(),
                credential: "fixture-password".into(),
                expires_at: chrono::Utc::now() + chrono::Duration::minutes(1),
            }
            .client()
            .await?;
            client.listen().await?;
            let relay = client.allocate().await?;
            let quinn = UdpSocket::bind("127.0.0.1:0").await?;
            let proxy = UdpSocket::bind("127.0.0.1:0").await?;
            let peer = UdpSocket::bind("127.0.0.1:0").await?;
            let unrelated = UdpSocket::bind("127.0.0.1:0").await?;
            quinn.connect(proxy.local_addr()?).await?;
            proxy.connect(quinn.local_addr()?).await?;
            let exercise = async {
                let mut buf = [0; 1500];
                let payload = [0x42; QUIC_UDP_BYTES as usize];
                quinn.send(&[0; QUIC_UDP_BYTES as usize + 1]).await?;
                quinn.send(&payload).await?;
                let (size, allocation) = peer.recv_from(&mut buf).await?;
                assert_eq!(&buf[..size], &payload);
                assert_eq!(allocation, relay.local_addr()?);
                // TURN permissions are IP-scoped. The additional UDP port filter
                // must reject even a different socket on the same allowed IP.
                unrelated.send_to(b"wrong peer", allocation).await?;
                peer.send_to(&[0; QUIC_UDP_BYTES as usize + 1], allocation)
                    .await?;
                peer.send_to(b"allowed peer", allocation).await?;
                let size = quinn.recv(&mut buf).await?;
                assert_eq!(&buf[..size], b"allowed peer");
                Ok::<_, anyhow::Error>(())
            };
            tokio::select! {
                result = exercise => result?,
                result = forward(&relay, &proxy, peer.local_addr()?) => result?,
            }
            exercise_quic(&relay).await?;
            relay.close().await?;
            client.close().await?;
            server.close().await?;
            Ok::<_, anyhow::Error>(())
        })
        .await?
    }

    async fn exercise_quic(relay: &impl Conn) -> Result<()> {
        let ca_key = KeyPair::generate()?;
        let mut ca_params = CertificateParams::default();
        ca_params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
        let ca = ca_params.self_signed(&ca_key)?;
        let identity = |server: bool| -> Result<TlsIdentity> {
            let names = if server {
                vec![SERVER_NAME.into()]
            } else {
                vec![]
            };
            let mut params = CertificateParams::new(names)?;
            params.extended_key_usages = vec![if server {
                ExtendedKeyUsagePurpose::ServerAuth
            } else {
                ExtendedKeyUsagePurpose::ClientAuth
            }];
            let key = KeyPair::generate()?;
            let leaf = params.signed_by(&key, &ca, &ca_key)?;
            Ok(TlsIdentity {
                chain: vec![leaf.der().clone()],
                key: PrivatePkcs8KeyDer::from(key.serialize_der()).into(),
            })
        };
        let server_identity = identity(true)?;
        let client_identity = identity(false)?;
        let server_leaf = server_identity.chain[0].clone();
        let client_leaf = client_identity.chain[0].clone();
        let server = Endpoint::server(
            server_config(server_identity, ca.der().clone())?,
            (Ipv4Addr::LOCALHOST, 0).into(),
        )?;
        let (mut client, proxy) = quic_endpoint().await?;
        client.set_default_client_config(desktop_client_config(
            client_identity,
            ca.der().clone(),
            true,
        )?);
        let exercise = async {
            let accept = async {
                server
                    .accept()
                    .await
                    .context("No QUIC peer")?
                    .await
                    .context("QUIC accept failed")
            };
            let connect = async {
                client
                    .connect(proxy.local_addr()?, SERVER_NAME)?
                    .await
                    .context("QUIC connect failed")
            };
            let (incoming, outgoing) = tokio::try_join!(accept, connect)?;
            let exact_leaf = |conn: &quinn::Connection, leaf: CertificateDer<'static>| {
                let identity = conn
                    .peer_identity()
                    .unwrap()
                    .downcast::<Vec<CertificateDer<'static>>>()
                    .unwrap();
                assert_eq!(identity.first(), Some(&leaf));
            };
            exact_leaf(&incoming, client_leaf);
            exact_leaf(&outgoing, server_leaf);
            for (sender, recipient) in [(&outgoing, &incoming), (&incoming, &outgoing)] {
                let packet = vec![0x73; DOCKER_REQUIRED_DATAGRAM_CAPACITY];
                sender.send_datagram(packet.clone().into())?;
                assert_eq!(&recipient.read_datagram().await?[..], packet);
            }
            Ok(())
        };
        tokio::select! {
            result = exercise => result,
            result = forward(relay, &proxy, server.local_addr()?) => result,
        }
    }
}
