use std::{
    net::SocketAddr,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use anyhow::{anyhow, Context};
use futures_util::{SinkExt, StreamExt};
use noland_network_contracts::control::{AuthHello, CONTROL_SUBPROTOCOL};
use serde::{Deserialize, Serialize};
use serde_json::json;
use tokio::{
    net::{TcpListener, TcpStream},
    time::{interval, MissedTickBehavior},
};
use tokio_tungstenite::{
    accept_hdr_async,
    tungstenite::{
        handshake::server::{Request, Response},
        http::HeaderValue,
        Message,
    },
    WebSocketStream,
};
use uuid::Uuid;

use crate::{
    classifier::{classify, thresholds::ClassifierThresholds, Classification, ReasonCode},
    remote_control::RemoteControl,
    telemetry::{
        metrics::{snapshot, MetricsSnapshot},
        sample::MeasurementSample,
        state::StatusTransition,
    },
    SharedState,
};

#[derive(Debug, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum ClientMessage {
    Auth {
        #[serde(rename = "sessionId")]
        session_id: Uuid,
        token: String,
    },
    MeasurementReport {
        #[serde(rename = "sessionId")]
        session_id: Uuid,
        samples: Vec<MeasurementSample>,
        #[serde(default, rename = "batchId")]
        batch_id: Option<Uuid>,
    },
    GetState,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct StateView {
    published_status: crate::classifier::Quality,
    bad_since: Option<u64>,
    alert_eligible: bool,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct StatsUpdate {
    #[serde(rename = "type")]
    message_type: &'static str,
    session_id: Uuid,
    generated_at_ms: u64,
    runtime_seconds: u64,
    metrics: MetricsSnapshot,
    measurement_evidence: Option<noland_network_contracts::feedback::MeasurementEvidence>,
    classification: Classification,
    state: StateView,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct KeyMetrics {
    median_rtt_ms: Option<f64>,
    p95_rtt_ms: Option<f64>,
    jitter_ms: f64,
    loss_percent: f64,
    spike_percent: f64,
    longest_loss_burst: usize,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct StatusChanged {
    #[serde(rename = "type")]
    message_type: &'static str,
    session_id: Uuid,
    previous: crate::classifier::Quality,
    current: crate::classifier::Quality,
    reasons: Vec<ReasonCode>,
    key_metrics: KeyMetrics,
    alert_eligible: bool,
}

struct Evaluation {
    stats: StatsUpdate,
    transition: Option<StatusChanged>,
}

pub async fn run(
    addr: SocketAddr,
    shared: SharedState,
    thresholds: Arc<ClassifierThresholds>,
    remote_control: Option<Arc<RemoteControl>>,
) -> std::io::Result<()> {
    let listener = TcpListener::bind(addr).await?;
    loop {
        let (stream, _) = listener.accept().await?;
        let shared = shared.clone();
        let thresholds = thresholds.clone();
        let remote_control = remote_control.clone();
        tokio::spawn(async move {
            if let Err(error) = handle_connection(stream, shared, thresholds, remote_control).await
            {
                eprintln!("WebSocket connection closed: {error:#}");
            }
        });
    }
}

#[allow(clippy::result_large_err)]
async fn handle_connection(
    stream: TcpStream,
    shared: SharedState,
    thresholds: Arc<ClassifierThresholds>,
    remote_control: Option<Arc<RemoteControl>>,
) -> anyhow::Result<()> {
    let selected_control = Arc::new(AtomicBool::new(false));
    let selected_control_for_handshake = selected_control.clone();
    let control_available = remote_control.is_some();
    let mut websocket =
        accept_hdr_async(stream, move |request: &Request, mut response: Response| {
            let offered_control = request
                .headers()
                .get("sec-websocket-protocol")
                .and_then(|value| value.to_str().ok())
                .is_some_and(|value| {
                    value
                        .split(',')
                        .any(|protocol| protocol.trim() == CONTROL_SUBPROTOCOL)
                });
            if offered_control && control_available {
                response.headers_mut().insert(
                    "sec-websocket-protocol",
                    HeaderValue::from_static(CONTROL_SUBPROTOCOL),
                );
                selected_control_for_handshake.store(true, Ordering::Release);
            }
            Ok(response)
        })
        .await
        .context("WebSocket handshake failed")?;
    let first = websocket
        .next()
        .await
        .ok_or_else(|| anyhow!("connection closed before auth"))??;
    if selected_control.load(Ordering::Acquire) {
        let remote_control = remote_control
            .context("privileged control is unavailable because no host secret is installed")?;
        let hello = parse_json_message::<AuthHello>(first)
            .context("first control message must be AuthHello")?;
        return remote_control.handle(websocket, hello).await;
    }
    let ClientMessage::Auth { session_id, token } = parse_client_message(first)? else {
        send_error(
            &mut websocket,
            "AUTH_REQUIRED",
            "first message must be auth",
        )
        .await?;
        return Ok(());
    };
    let token = decode_token(&token).ok_or_else(|| anyhow!("invalid auth token"));
    let token = match token {
        Ok(token) => token,
        Err(error) => {
            send_error(
                &mut websocket,
                "INVALID_TOKEN",
                "token must be exactly 64 hexadecimal characters",
            )
            .await?;
            return Err(error);
        }
    };

    {
        let mut registry = shared.lock().await;
        registry.register(session_id, token, Instant::now());
    }
    send_evaluation(
        &mut websocket,
        evaluate(&shared, session_id, &token, &thresholds).await?,
    )
    .await?;

    let mut ticker = interval(Duration::from_secs(1));
    ticker.set_missed_tick_behavior(MissedTickBehavior::Delay);
    ticker.tick().await;

    loop {
        tokio::select! {
            _ = ticker.tick() => {
                let evaluation = match evaluate(&shared, session_id, &token, &thresholds).await {
                    Ok(evaluation) => evaluation,
                    Err(_) => {
                        send_error(&mut websocket, "SESSION_REPLACED", "session is no longer registered with this connection").await?;
                        return Ok(());
                    }
                };
                send_evaluation(&mut websocket, evaluation).await?;
            }
            incoming = websocket.next() => {
                let Some(incoming) = incoming else { return Ok(()); };
                let message = match parse_client_message(incoming?) {
                    Ok(message) => message,
                    Err(error) => {
                        send_error(&mut websocket, "INVALID_MESSAGE", &error.to_string()).await?;
                        continue;
                    }
                };
                match message {
                    ClientMessage::Auth { .. } => {
                        send_error(&mut websocket, "ALREADY_AUTHENTICATED", "auth is only accepted as the first message").await?;
                    }
                    ClientMessage::GetState => {
                        let evaluation = evaluate(&shared, session_id, &token, &thresholds).await?;
                        send_evaluation(&mut websocket, evaluation).await?;
                    }
                    ClientMessage::MeasurementReport { session_id: report_session, samples, batch_id } => {
                        if report_session != session_id {
                            send_error(&mut websocket, "WRONG_SESSION", "report sessionId does not match authenticated session").await?;
                            continue;
                        }
                        if samples.len() > 100 {
                            send_error(&mut websocket, "TOO_MANY_SAMPLES", "reports may contain at most 100 samples").await?;
                            continue;
                        }
                        if !samples.iter().all(MeasurementSample::is_valid) {
                            send_error(&mut websocket, "INVALID_SAMPLE", "successful samples require a non-negative rttMs and lost samples must omit it").await?;
                            continue;
                        }
                        {
                            let mut registry = shared.lock().await;
                            let Some(session) = registry.get_mut(&session_id) else {
                                send_error(&mut websocket, "UNKNOWN_SESSION", "session is not registered").await?;
                                return Ok(());
                            };
                            if session.token != token {
                                send_error(&mut websocket, "SESSION_REPLACED", "session is no longer registered with this connection").await?;
                                return Ok(());
                            }
                            if session.window.record_batch(batch_id) {
                                session.window.extend(samples, Instant::now());
                            }
                        }
                        let evaluation = evaluate(&shared, session_id, &token, &thresholds).await?;
                        send_evaluation(&mut websocket, evaluation).await?;
                    }
                }
            }
        }
    }
}

fn parse_client_message(message: Message) -> anyhow::Result<ClientMessage> {
    parse_json_message(message)
}

fn parse_json_message<T: serde::de::DeserializeOwned>(message: Message) -> anyhow::Result<T> {
    match message {
        Message::Text(text) => serde_json::from_str(text.as_ref()).context("invalid JSON message"),
        _ => Err(anyhow!("expected a text JSON message")),
    }
}

async fn evaluate(
    shared: &SharedState,
    session_id: Uuid,
    token: &[u8; 32],
    thresholds: &ClassifierThresholds,
) -> anyhow::Result<Evaluation> {
    let now = Instant::now();
    let generated_at_ms = unix_time_ms();
    let mut registry = shared.lock().await;
    let session = registry
        .get_mut(&session_id)
        .ok_or_else(|| anyhow!("session not registered"))?;
    if &session.token != token {
        return Err(anyhow!("session replaced"));
    }

    session.window.prune(now);
    let runtime_seconds = session.runtime(now).as_secs();
    let metrics = snapshot(&session.window, now);
    let classification = classify(&session.window, now, thresholds);
    let transition = session.state.evaluate(&classification, now);
    let state = StateView {
        published_status: session.state.published(),
        bad_since: session.state.bad_since().map(|bad_since| {
            generated_at_ms
                .saturating_sub(now.saturating_duration_since(bad_since).as_millis() as u64)
        }),
        alert_eligible: session.state.alert_eligible(),
    };
    let transition = transition.map(|transition| status_changed(session_id, transition, &metrics));

    Ok(Evaluation {
        stats: StatsUpdate {
            message_type: "stats_update",
            session_id,
            generated_at_ms,
            runtime_seconds,
            measurement_evidence: session.window.feedback_evidence(now),
            metrics,
            classification,
            state,
        },
        transition,
    })
}

fn status_changed(
    session_id: Uuid,
    transition: StatusTransition,
    metrics: &MetricsSnapshot,
) -> StatusChanged {
    let window = &metrics.last_60_seconds;
    StatusChanged {
        message_type: "status_changed",
        session_id,
        previous: transition.previous,
        current: transition.current,
        reasons: transition.reasons,
        key_metrics: KeyMetrics {
            median_rtt_ms: window.median_rtt_ms,
            p95_rtt_ms: window.p95_rtt_ms,
            jitter_ms: window.jitter_ms,
            loss_percent: window.loss_percent,
            spike_percent: window.spike_percent,
            longest_loss_burst: window.longest_loss_burst,
        },
        alert_eligible: transition.alert_eligible,
    }
}

async fn send_evaluation(
    websocket: &mut WebSocketStream<TcpStream>,
    evaluation: Evaluation,
) -> anyhow::Result<()> {
    websocket
        .send(Message::Text(serde_json::to_string(&evaluation.stats)?))
        .await?;
    if let Some(transition) = evaluation.transition {
        websocket
            .send(Message::Text(serde_json::to_string(&transition)?))
            .await?;
    }
    Ok(())
}

async fn send_error(
    websocket: &mut WebSocketStream<TcpStream>,
    code: &str,
    message: &str,
) -> anyhow::Result<()> {
    websocket
        .send(Message::Text(
            json!({"type": "error", "code": code, "message": message}).to_string(),
        ))
        .await?;
    Ok(())
}

fn decode_token(value: &str) -> Option<[u8; 32]> {
    if value.len() != 64 {
        return None;
    }
    let decoded = hex::decode(value).ok()?;
    decoded.try_into().ok()
}

fn unix_time_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
        .try_into()
        .unwrap_or(u64::MAX)
}

#[cfg(test)]
mod tests {
    use std::{
        net::SocketAddr,
        path::{Path, PathBuf},
        sync::{Arc, Mutex as StdMutex},
        time::Duration,
    };

    use chrono::Utc;
    use futures_util::{SinkExt, StreamExt};
    use noland_network_contracts::{
        control::{
            auth_hello_mac, verify_auth_ok_mac, AuthHello, AuthOk, RpcRequest, RpcResponse,
            CONTROL_SUBPROTOCOL,
        },
        errors::NetworkErrorCode,
        CONTROL_PROTOCOL_VERSION,
    };
    use serde::de::DeserializeOwned;
    use serde_json::{json, Value};
    use tokio::{
        io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt},
        net::{TcpListener, TcpStream},
        task::JoinHandle,
        time::timeout,
    };
    use tokio_tungstenite::{
        client_async,
        tungstenite::{client::IntoClientRequest, http::HeaderValue, Message},
        WebSocketStream,
    };
    use uuid::Uuid;

    use crate::{
        link_profile::LinkController, remote_control::RemoteControl, shared_state,
        turn_manager::TurnManager,
    };

    use super::{decode_token, handle_connection, ClassifierThresholds};

    const TEST_SECRET: [u8; 32] = [0x7b; 32];
    const IO_TIMEOUT: Duration = Duration::from_secs(3);

    struct MemoryLinkController {
        mtu: StdMutex<u16>,
    }

    impl MemoryLinkController {
        fn new(mtu: u16) -> Self {
            Self {
                mtu: StdMutex::new(mtu),
            }
        }
    }

    impl LinkController for MemoryLinkController {
        fn get_mtu(&self, _interface_name: &str) -> anyhow::Result<u16> {
            Ok(*self.mtu.lock().unwrap())
        }

        fn set_mtu(&self, _interface_name: &str, mtu: u16) -> anyhow::Result<()> {
            *self.mtu.lock().unwrap() = mtu;
            Ok(())
        }
    }

    fn test_root(label: &str) -> PathBuf {
        std::env::temp_dir().join(format!("noland-ws-control-{label}-{}", Uuid::new_v4()))
    }

    fn test_manager(root: &Path, shared: crate::SharedState) -> Arc<TurnManager> {
        TurnManager::new_with_test_link_controller(
            "42".into(),
            "test".into(),
            root.join("network-state.json"),
            "127.0.0.1:51820".parse().unwrap(),
            shared,
            "wg0".into(),
            Arc::new(MemoryLinkController::new(1280)),
        )
        .unwrap()
    }

    async fn serve_one(
        remote_control: Option<Arc<RemoteControl>>,
        shared: crate::SharedState,
    ) -> (SocketAddr, JoinHandle<anyhow::Result<()>>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let task = tokio::spawn(async move {
            let (stream, _) = listener.accept().await?;
            handle_connection(
                stream,
                shared,
                Arc::new(ClassifierThresholds::default()),
                remote_control,
            )
            .await
        });
        (address, task)
    }

    async fn connect(
        address: SocketAddr,
        request_control_subprotocol: bool,
    ) -> (
        WebSocketStream<TcpStream>,
        tokio_tungstenite::tungstenite::handshake::client::Response,
    ) {
        let mut request = format!("ws://{address}/").into_client_request().unwrap();
        if request_control_subprotocol {
            request.headers_mut().insert(
                "sec-websocket-protocol",
                HeaderValue::from_static(CONTROL_SUBPROTOCOL),
            );
        }
        let stream = TcpStream::connect(address).await.unwrap();
        timeout(IO_TIMEOUT, client_async(request, stream))
            .await
            .expect("WebSocket client handshake timed out")
            .expect("WebSocket client handshake failed")
    }

    async fn read_json<S, T>(socket: &mut WebSocketStream<S>) -> T
    where
        S: AsyncRead + AsyncWrite + Unpin,
        T: DeserializeOwned,
    {
        let message = timeout(IO_TIMEOUT, socket.next())
            .await
            .expect("WebSocket response timed out")
            .expect("WebSocket closed before response")
            .expect("WebSocket frame failed");
        match message {
            Message::Text(text) => serde_json::from_str(text.as_ref()).unwrap(),
            other => panic!("expected a text response, got {other:?}"),
        }
    }

    async fn open_control(
        label: &str,
    ) -> (
        WebSocketStream<TcpStream>,
        AuthOk,
        JoinHandle<anyhow::Result<()>>,
        Arc<TurnManager>,
        crate::SharedState,
        PathBuf,
    ) {
        let root = test_root(label);
        let shared = shared_state(4, 20);
        let manager = test_manager(&root, shared.clone());
        let remote_control = RemoteControl::new("42".into(), TEST_SECRET, manager.clone());
        let (address, server) = serve_one(Some(remote_control), shared.clone()).await;
        let (mut socket, response) = connect(address, true).await;
        assert_eq!(
            response
                .headers()
                .get("sec-websocket-protocol")
                .and_then(|value| value.to_str().ok()),
            Some(CONTROL_SUBPROTOCOL),
            "the privileged protocol is selected only for a configured control service",
        );

        let client_nonce = "5a".repeat(32);
        let timestamp = Utc::now().to_rfc3339();
        let hello = AuthHello {
            protocol_version: CONTROL_PROTOCOL_VERSION,
            instance_id: "42".into(),
            client_nonce: client_nonce.clone(),
            timestamp: timestamp.clone(),
            mac: auth_hello_mac(
                &TEST_SECRET,
                CONTROL_PROTOCOL_VERSION,
                "42",
                &client_nonce,
                &timestamp,
            ),
        };
        timeout(
            IO_TIMEOUT,
            socket.send(Message::Text(serde_json::to_string(&hello).unwrap())),
        )
        .await
        .expect("sending AuthHello timed out")
        .expect("sending AuthHello failed");
        let auth_ok: AuthOk = read_json(&mut socket).await;
        assert_eq!(auth_ok.protocol_version, CONTROL_PROTOCOL_VERSION);
        assert_eq!(auth_ok.next_sequence, 1);
        assert!(
            verify_auth_ok_mac(&TEST_SECRET, &client_nonce, &auth_ok),
            "AuthOk must authenticate the session and next sequence",
        );
        (socket, auth_ok, server, manager, shared, root)
    }

    fn rpc_request(
        control_session_id: Uuid,
        sequence: u64,
        method: &str,
        expected_host_revision: Option<u64>,
        params: Value,
    ) -> RpcRequest {
        RpcRequest {
            protocol_version: CONTROL_PROTOCOL_VERSION,
            control_session_id,
            request_id: Uuid::new_v4(),
            sequence,
            method: method.into(),
            expected_host_revision,
            params,
        }
    }

    async fn send_rpc(socket: &mut WebSocketStream<TcpStream>, request: &RpcRequest) {
        timeout(
            IO_TIMEOUT,
            socket.send(Message::Text(serde_json::to_string(request).unwrap())),
        )
        .await
        .expect("sending control RPC timed out")
        .expect("sending control RPC failed");
    }

    async fn close_control(
        socket: WebSocketStream<TcpStream>,
        server: JoinHandle<anyhow::Result<()>>,
        root: &Path,
    ) {
        drop(socket);
        if !server.is_finished() {
            server.abort();
        }
        let _ = timeout(IO_TIMEOUT, server)
            .await
            .expect("local WebSocket server task did not stop");
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn token_requires_exact_hex_length_and_accepts_uppercase() {
        assert_eq!(decode_token(&"AA".repeat(32)), Some([0xaa; 32]));
        assert!(decode_token(&"aa".repeat(31)).is_none());
        assert!(decode_token(&"gg".repeat(32)).is_none());
    }

    #[tokio::test]
    async fn authenticated_control_enforces_rpc_identity_revision_size_and_sequence() {
        // V01: a valid RPC is correlated to its request, session, sequence and host revision.
        let (mut socket, auth, server, manager, _shared, root) = open_control("valid").await;
        let first = rpc_request(
            auth.control_session_id,
            1,
            "get_link_state",
            None,
            json!({}),
        );
        let first_id = first.request_id;
        send_rpc(&mut socket, &first).await;
        let response: RpcResponse = read_json(&mut socket).await;
        assert_eq!(response.protocol_version, CONTROL_PROTOCOL_VERSION);
        assert_eq!(response.control_session_id, auth.control_session_id);
        assert_eq!(response.request_id, first_id);
        assert_eq!(response.sequence, 1);
        assert_eq!(response.host_revision, manager.host_revision().await);
        assert!(response.error.is_none());
        assert_eq!(
            response.result.as_ref().unwrap()["observedMtu"],
            1280,
            "V01 returns the synthetic memory link state",
        );
        // V06: the matching success consumes sequence 1 and the next request uses sequence 2.
        let second = rpc_request(
            auth.control_session_id,
            2,
            "get_capabilities",
            None,
            json!({}),
        );
        let second_id = second.request_id;
        send_rpc(&mut socket, &second).await;
        let response: RpcResponse = read_json(&mut socket).await;
        assert_eq!(response.request_id, second_id);
        assert_eq!(response.control_session_id, auth.control_session_id);
        assert_eq!(response.sequence, 2);
        assert!(response.error.is_none());
        close_control(socket, server, &root).await;

        // V02: a request bound to a different session is rejected and echoed exactly.
        let (mut socket, auth, server, _manager, _shared, root) = open_control("session").await;
        let mut wrong_session = rpc_request(
            auth.control_session_id,
            1,
            "get_link_state",
            None,
            json!({}),
        );
        wrong_session.control_session_id = Uuid::new_v4();
        let expected = wrong_session.clone();
        send_rpc(&mut socket, &wrong_session).await;
        let response: RpcResponse = read_json(&mut socket).await;
        assert_eq!(response.request_id, expected.request_id);
        assert_eq!(response.control_session_id, expected.control_session_id);
        assert_eq!(response.sequence, expected.sequence);
        assert_eq!(
            response.error.unwrap().code,
            NetworkErrorCode::Unauthorized,
            "V02 rejects a wrong session",
        );
        close_control(socket, server, &root).await;

        // V03: an out-of-order sequence is rejected before method dispatch.
        let (mut socket, auth, server, _manager, _shared, root) = open_control("sequence").await;
        let stale_sequence = rpc_request(
            auth.control_session_id,
            2,
            "get_link_state",
            None,
            json!({}),
        );
        send_rpc(&mut socket, &stale_sequence).await;
        let response: RpcResponse = read_json(&mut socket).await;
        assert_eq!(response.request_id, stale_sequence.request_id);
        assert_eq!(response.sequence, stale_sequence.sequence);
        assert_eq!(
            response.error.unwrap().code,
            NetworkErrorCode::ReplayedRequest,
            "V03 rejects a stale or skipped sequence",
        );
        close_control(socket, server, &root).await;

        // V04: unsupported request versions are rejected before method dispatch.
        let (mut socket, auth, server, _manager, _shared, root) = open_control("protocol").await;
        let mut unsupported = rpc_request(
            auth.control_session_id,
            1,
            "get_link_state",
            None,
            json!({}),
        );
        unsupported.protocol_version = CONTROL_PROTOCOL_VERSION.saturating_add(1);
        send_rpc(&mut socket, &unsupported).await;
        let response: RpcResponse = read_json(&mut socket).await;
        assert_eq!(response.request_id, unsupported.request_id);
        assert_eq!(
            response.error.unwrap().code,
            NetworkErrorCode::UnsupportedProtocolVersion,
            "V04 rejects an unsupported version",
        );
        close_control(socket, server, &root).await;

        // V05: a stale host revision cannot install a probe session; its rejection
        // is retryable and consumes sequence 1, so sequence 2 remains usable.
        let (mut socket, auth, server, manager, shared, root) = open_control("revision").await;
        let probe_session_id = Uuid::new_v4();
        let stale_revision = rpc_request(
            auth.control_session_id,
            1,
            "install_probe_session",
            Some(manager.host_revision().await.saturating_add(1)),
            json!({
                "probeSessionId": probe_session_id,
                "token": "ab".repeat(32),
                "expiresAt": (Utc::now() + chrono::Duration::minutes(2)).to_rfc3339(),
                "maxPacketsPerSecond": 20,
                "allowedPaths": ["direct"],
            }),
        );
        send_rpc(&mut socket, &stale_revision).await;
        let response: RpcResponse = read_json(&mut socket).await;
        let stale_error = response.error.unwrap();
        assert_eq!(stale_error.code, NetworkErrorCode::StaleRevision);
        assert!(stale_error.retryable);
        assert!(
            shared.lock().await.get_mut(&probe_session_id).is_none(),
            "V05 must reject before probe session dispatch",
        );
        let next = rpc_request(
            auth.control_session_id,
            2,
            "get_link_state",
            None,
            json!({}),
        );
        send_rpc(&mut socket, &next).await;
        let response: RpcResponse = read_json(&mut socket).await;
        assert_eq!(response.request_id, next.request_id);
        assert_eq!(response.sequence, 2);
        assert!(response.error.is_none());
        close_control(socket, server, &root).await;

        // V07: oversized text frames receive InvalidRequest and terminate the RPC loop.
        let (mut socket, auth, server, _manager, _shared, root) = open_control("oversize").await;
        timeout(
            IO_TIMEOUT,
            socket.send(Message::Text("x".repeat(64 * 1024 + 1))),
        )
        .await
        .expect("sending oversized frame timed out")
        .expect("sending oversized frame failed");
        let response: RpcResponse = read_json(&mut socket).await;
        assert_eq!(response.control_session_id, auth.control_session_id);
        assert_eq!(response.request_id, Uuid::nil());
        assert_eq!(response.sequence, 1);
        assert_eq!(
            response.error.unwrap().code,
            NetworkErrorCode::InvalidRequest,
            "V07 rejects frames larger than 64 KiB",
        );
        close_control(socket, server, &root).await;
    }

    async fn telemetry_handshake() -> (
        WebSocketStream<TcpStream>,
        JoinHandle<anyhow::Result<()>>,
        crate::SharedState,
        Uuid,
    ) {
        let shared = shared_state(4, 20);
        let (address, server) = serve_one(None, shared.clone()).await;
        let (mut socket, response) = connect(address, false).await;
        assert!(
            response.headers().get("sec-websocket-protocol").is_none(),
            "the privileged subprotocol must not be negotiated without a host secret",
        );
        let session_id = Uuid::new_v4();
        let auth = json!({
            "type": "auth",
            "sessionId": session_id,
            "token": "cd".repeat(32),
        });
        socket.send(Message::Text(auth.to_string())).await.unwrap();
        let stats: Value = read_json(&mut socket).await;
        assert_eq!(stats["type"], "stats_update");
        assert_eq!(stats["sessionId"], session_id.to_string());
        (socket, server, shared, session_id)
    }

    async fn raw_handshake_offering_control(address: SocketAddr) -> (TcpStream, String) {
        let mut stream = TcpStream::connect(address).await.unwrap();
        let request = format!(
            "GET / HTTP/1.1\r\n\
             Host: {address}\r\n\
             Connection: Upgrade\r\n\
             Upgrade: websocket\r\n\
             Sec-WebSocket-Version: 13\r\n\
             Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n\
             Sec-WebSocket-Protocol: {CONTROL_SUBPROTOCOL}\r\n\
             \r\n"
        );
        stream.write_all(request.as_bytes()).await.unwrap();
        let mut response = Vec::new();
        timeout(IO_TIMEOUT, async {
            let mut buffer = [0; 1024];
            while !response.windows(4).any(|window| window == b"\r\n\r\n") {
                let received = stream.read(&mut buffer).await.unwrap();
                assert_ne!(received, 0, "server closed before the handshake response");
                response.extend_from_slice(&buffer[..received]);
            }
        })
        .await
        .expect("raw WebSocket handshake timed out");
        (
            stream,
            String::from_utf8(response).expect("HTTP response is valid UTF-8"),
        )
    }

    #[tokio::test]
    async fn control_subprotocol_is_not_negotiated_without_a_host_secret() {
        // T004 covers the ordinary telemetry handshake without the privileged
        // subprotocol, then a raw client offer that the no-secret server declines.
        let (socket, server, shared, session_id) = telemetry_handshake().await;
        let mut registered = shared.lock().await;
        assert!(
            registered.get_mut(&session_id).is_some(),
            "ordinary telemetry auth works without the privileged subprotocol",
        );
        drop(registered);
        drop(socket);
        server.abort();
        let _ = timeout(IO_TIMEOUT, server)
            .await
            .expect("telemetry WebSocket task did not stop");

        let shared = shared_state(4, 20);
        let (address, server) = serve_one(None, shared).await;
        let (stream, response) = raw_handshake_offering_control(address).await;
        let response_lower = response.to_ascii_lowercase();
        assert!(
            response_lower.starts_with("http/1.1 101 switching protocols\r\n"),
            "the no-secret server completes the ordinary WebSocket upgrade",
        );
        assert!(
            !response_lower.contains("sec-websocket-protocol:"),
            "the privileged subprotocol is declined without a host secret",
        );
        drop(stream);
        server.abort();
        let _ = timeout(IO_TIMEOUT, server)
            .await
            .expect("no-secret WebSocket task did not stop");
    }
}
