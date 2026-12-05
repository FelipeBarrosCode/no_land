use super::*;
use quinn::Endpoint;
use rcgen::{
    BasicConstraints, Certificate, CertificateParams, ExtendedKeyUsagePurpose, IsCa, KeyPair,
    KeyUsagePurpose,
};
use rustls::pki_types::PrivatePkcs8KeyDer;
use tokio::{io::AsyncReadExt, time::sleep};

const LOCAL: SocketAddrV4 = SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0);
const DESKTOP_IP: Ipv4Addr = Ipv4Addr::new(127, 0, 0, 2);
const TEST_DEADLINE: Duration = Duration::from_secs(10);

struct Issuer(Certificate, KeyPair);

impl Issuer {
    fn new() -> Self {
        let key = KeyPair::generate().unwrap();
        let mut params = CertificateParams::default();
        params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
        params.key_usages = vec![
            KeyUsagePurpose::KeyCertSign,
            KeyUsagePurpose::DigitalSignature,
        ];
        Self(params.self_signed(&key).unwrap(), key)
    }

    fn identity(&self, server: bool) -> (CertificateDer<'static>, TlsIdentity) {
        let key = KeyPair::generate().unwrap();
        let names = if server {
            vec![SERVER_NAME.to_string()]
        } else {
            Vec::new()
        };
        let mut params = CertificateParams::new(names).unwrap();
        params.extended_key_usages = vec![if server {
            ExtendedKeyUsagePurpose::ServerAuth
        } else {
            ExtendedKeyUsagePurpose::ClientAuth
        }];
        let leaf = params
            .signed_by(&key, &self.0, &self.1)
            .unwrap()
            .der()
            .clone();
        let identity = TlsIdentity {
            chain: vec![leaf.clone()],
            key: PrivatePkcs8KeyDer::from(key.serialize_der()).into(),
        };
        (leaf, identity)
    }
}

fn endpoints(
    wrong_client_leaf: bool,
) -> (
    Endpoint,
    Endpoint,
    CertificateDer<'static>,
    CertificateDer<'static>,
) {
    let issuer = Issuer::new();
    let ca = issuer.0.der();
    let (expected_client, client_identity) = issuer.identity(false);
    let (server_leaf, server_identity) = issuer.identity(true);
    let client_identity = if wrong_client_leaf {
        issuer.identity(false).1
    } else {
        client_identity
    };
    let server = Endpoint::server(
        server_config(server_identity, ca.clone()).unwrap(),
        LOCAL.into(),
    )
    .unwrap();
    let mut client = Endpoint::client(LOCAL.into()).unwrap();
    client.set_default_client_config(client_config(client_identity, ca.clone()).unwrap());
    (server, client, expected_client, server_leaf)
}

#[tokio::test]
async fn relays_tcp_half_close_and_udp_with_original_service_port() {
    timeout(TEST_DEADLINE, async {
        let (server, client, client_leaf, server_leaf) = endpoints(false);
        let http = TcpListener::bind(Service::GameStreamHttp.destination())
            .await
            .unwrap();
        let video = UdpSocket::bind(Service::Video.destination()).await.unwrap();
        let server_addr = server.local_addr().unwrap();
        let serving =
            tokio::spawn(async move { run_container_endpoint(&server, &client_leaf).await });
        let connecting = client.connect(server_addr, SERVER_NAME).unwrap();
        let desktop =
            tokio::spawn(async move { run_desktop(connecting, &server_leaf, DESKTOP_IP).await });
        let local_http =
            SocketAddrV4::new(DESKTOP_IP, Service::GameStreamHttp.destination().port());
        let mut stream = loop {
            if let Ok(stream) = TcpStream::connect(local_http).await {
                break stream;
            }
            sleep(Duration::from_millis(10)).await;
        };
        let served = tokio::spawn(async move {
            let (mut stream, origin) = http.accept().await.unwrap();
            assert!(origin.ip().is_loopback());
            let mut bytes = Vec::new();
            stream.read_to_end(&mut bytes).await.unwrap();
            assert_eq!(bytes, b"game-request");
            stream.write_all(b"game-response").await.unwrap();
            stream.shutdown().await.unwrap();
        });
        stream.write_all(b"game-request").await.unwrap();
        stream.shutdown().await.unwrap();
        let mut bytes = Vec::new();
        stream.read_to_end(&mut bytes).await.unwrap();
        assert_eq!(bytes, b"game-response");
        served.await.unwrap();

        let local_video = SocketAddrV4::new(DESKTOP_IP, Service::Video.destination().port());
        let player = UdpSocket::bind(LOCAL).await.unwrap();
        player.send_to(b"ping", local_video).await.unwrap();
        let mut buffer = [0; 32];
        let (len, relay) = video.recv_from(&mut buffer).await.unwrap();
        assert_eq!(&buffer[..len], b"ping");
        assert!(relay.ip().is_loopback());
        video.send_to(b"frame", relay).await.unwrap();
        let (len, source) = player.recv_from(&mut buffer).await.unwrap();
        assert_eq!(source, local_video.into());
        assert_eq!(&buffer[..len], b"frame");

        client.close(0u32.into(), b"test complete");
        desktop.await.unwrap().unwrap();
        serving.await.unwrap().unwrap();
        assert!(TcpListener::bind(local_http).await.is_ok());
        assert!(UdpSocket::bind(local_video).await.is_ok());
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn rejects_a_different_legitimate_leaf_signed_by_the_same_issuer() {
    timeout(TEST_DEADLINE, async {
        let (server, client, pinned_client, _) = endpoints(true);
        let connecting = client
            .connect(server.local_addr().unwrap(), SERVER_NAME)
            .unwrap();
        let accepting =
            async { run_container(server.accept().await.unwrap(), &pinned_client).await };
        let (client_connection, rejected) = tokio::join!(connecting, accepting);
        let _connection = client_connection.expect("the substituted leaf still passes mutual TLS");
        assert!(rejected
            .unwrap_err()
            .to_string()
            .contains("Unexpected relay peer identity"));
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn authenticated_peer_cannot_open_a_management_tcp_port() {
    timeout(TEST_DEADLINE, async {
        let (server, client, client_leaf, _) = endpoints(false);
        let forbidden = TcpListener::bind(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 47990))
            .await
            .unwrap();
        let connecting = client
            .connect(server.local_addr().unwrap(), SERVER_NAME)
            .unwrap();
        let serving = tokio::spawn(async move {
            run_container(server.accept().await.unwrap(), &client_leaf).await
        });
        let conn = connecting.await.unwrap();
        let (mut send, mut recv) = conn.open_bi().await.unwrap();
        send.write_all(&47990u16.to_be_bytes()).await.unwrap();
        send.finish().unwrap();
        let mut ack = [0];
        assert!(recv.read_exact(&mut ack).await.is_err());
        assert!(timeout(Duration::from_millis(100), forbidden.accept())
            .await
            .is_err());
        client.close(0u32.into(), b"test complete");
        serving.await.unwrap().unwrap();
    })
    .await
    .unwrap();
}

#[test]
fn validates_media_service_and_datagram_boundaries() {
    let mut video = 47998u16.to_be_bytes().to_vec();
    video.extend_from_slice(b"frame");
    assert_eq!(decode_media(&video), Some((Service::Video, &b"frame"[..])));
    video.resize(MAX_MEDIA_PAYLOAD + 3, 0);
    assert!(decode_media(&video).is_none());
    assert!(decode_media(&47998u16.to_be_bytes()).is_none());
    for port in [47990u16, 47989, 6202, 22] {
        assert!(decode_media(&[port.to_be_bytes()[0], port.to_be_bytes()[1], 1]).is_none());
    }
}
