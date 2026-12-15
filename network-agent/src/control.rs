use std::{path::PathBuf, sync::Arc};

use anyhow::{Context, Result};
use noland_network_contracts::control::{
    AbortConnectionProfileRequest, CommitConnectionProfileRequest, InstallProbeSessionRequest,
    PrepareConnectionProfileRequest, PrepareTurnRequest, PrepareTurnResponse,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    net::{UnixListener, UnixStream},
};
use uuid::Uuid;

use crate::turn_manager::TurnManager;

const MAX_REQUEST_BYTES: usize = 64 * 1024;

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct LocalControlRequest {
    request_id: Uuid,
    method: String,
    #[serde(default)]
    params: Value,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct LocalControlResponse {
    request_id: Uuid,
    result: Option<Value>,
    error: Option<LocalControlError>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct LocalControlError {
    code: String,
    message: String,
    retryable: bool,
}

pub async fn run(socket_path: PathBuf, manager: Arc<TurnManager>) -> std::io::Result<()> {
    if let Some(parent) = socket_path.parent() {
        tokio::fs::create_dir_all(parent).await?;
    }
    let _ = tokio::fs::remove_file(&socket_path).await;
    let listener = UnixListener::bind(&socket_path)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        tokio::fs::set_permissions(&socket_path, std::fs::Permissions::from_mode(0o600)).await?;
    }

    loop {
        let (stream, _) = listener.accept().await?;
        let manager = manager.clone();
        tokio::spawn(async move {
            if let Err(error) = handle_connection(stream, manager).await {
                eprintln!("No Land network agent control request failed: {error:#}");
            }
        });
    }
}

async fn handle_connection(stream: UnixStream, manager: Arc<TurnManager>) -> Result<()> {
    let (reader, mut writer) = stream.into_split();
    let mut reader = BufReader::new(reader);
    let mut body = Vec::new();
    (&mut reader)
        .take((MAX_REQUEST_BYTES + 1) as u64)
        .read_until(b'\n', &mut body)
        .await
        .context("failed reading local control request")?;
    let response = match decode_local_request(&body) {
        Ok(request) => dispatch(request, manager).await,
        Err(response) => response,
    };
    writer.write_all(&serde_json::to_vec(&response)?).await?;
    writer.write_all(b"\n").await?;
    writer.shutdown().await?;
    Ok(())
}

fn decode_local_request(
    body: &[u8],
) -> std::result::Result<LocalControlRequest, LocalControlResponse> {
    if body.len() > MAX_REQUEST_BYTES {
        return Err(error_response(
            Uuid::nil(),
            "request_too_large",
            "control request exceeds 64 KiB",
            false,
        ));
    }
    if !body.ends_with(b"\n") {
        return Err(error_response(
            Uuid::nil(),
            "invalid_request",
            "control request must end with a newline",
            false,
        ));
    }
    serde_json::from_slice(body).map_err(|error| {
        error_response(
            Uuid::nil(),
            "invalid_request",
            &format!("invalid control request: {error}"),
            false,
        )
    })
}

async fn dispatch(request: LocalControlRequest, manager: Arc<TurnManager>) -> LocalControlResponse {
    let result = dispatch_method(&request.method, request.params, manager).await;

    match result {
        Ok(result) => LocalControlResponse {
            request_id: request.request_id,
            result: Some(result),
            error: None,
        },
        Err(error) => error_response(
            request.request_id,
            "control_operation_failed",
            &error.to_string(),
            true,
        ),
    }
}

pub async fn dispatch_method(
    method: &str,
    params: Value,
    manager: Arc<TurnManager>,
) -> Result<Value> {
    match method {
        "get_capabilities" => Ok(serde_json::json!({
            "agentVersion": env!("CARGO_PKG_VERSION"),
            "protocolVersions": [1],
            "turnProviders": ["cloudflare"],
            "turnTransports": ["udp"],
            "probeProtocolVersions": [1, 2, 3],
            "bridgeSupported": true,
            "connectionProfileSchemaVersions": [1],
            "connectionProfileTransactions": true,
            "policyProfiles": ["gaming-v1"],
        })),
        "get_link_state" => manager
            .get_link_state()
            .await
            .and_then(|state| serde_json::to_value(state).map_err(Into::into)),
        "prepare_connection_profile" => {
            let params = serde_json::from_value::<PrepareConnectionProfileRequest>(params)
                .context("invalid prepare_connection_profile parameters")?;
            manager
                .prepare_connection_profile(params)
                .await
                .and_then(|result| serde_json::to_value(result).map_err(Into::into))
        }
        "commit_connection_profile" => {
            let params = serde_json::from_value::<CommitConnectionProfileRequest>(params)
                .context("invalid commit_connection_profile parameters")?;
            manager
                .commit_connection_profile(params)
                .await
                .and_then(|result| serde_json::to_value(result).map_err(Into::into))
        }
        "abort_connection_profile" => {
            let params = serde_json::from_value::<AbortConnectionProfileRequest>(params)
                .context("invalid abort_connection_profile parameters")?;
            manager
                .abort_connection_profile(params)
                .await
                .and_then(|result| serde_json::to_value(result).map_err(Into::into))
        }
        "prepare_turn" => match serde_json::from_value::<PrepareTurnRequest>(params) {
            Ok(params) => {
                manager
                    .prepare_turn(params)
                    .await
                    .and_then(|result: PrepareTurnResponse| {
                        serde_json::to_value(result).map_err(Into::into)
                    })
            }
            Err(error) => Err(anyhow::anyhow!("invalid prepare_turn parameters: {error}")),
        },
        "get_network_status" => manager.status().await.and_then(|(state, bridge)| {
            serde_json::to_value(serde_json::json!({
                "state": state,
                "bridge": bridge,
            }))
            .map_err(Into::into)
        }),
        "install_probe_session" => {
            match serde_json::from_value::<InstallProbeSessionRequest>(params) {
                Ok(params) => manager
                    .install_probe_session(params)
                    .await
                    .map(|()| serde_json::json!({ "installed": true })),
                Err(error) => Err(anyhow::anyhow!(
                    "invalid install_probe_session parameters: {error}"
                )),
            }
        }
        "stop_turn" => manager
            .stop_turn()
            .await
            .and_then(|state| serde_json::to_value(state).map_err(Into::into)),
        _ => Err(anyhow::anyhow!("unsupported control method `{method}`")),
    }
}

fn error_response(
    request_id: Uuid,
    code: &str,
    message: &str,
    retryable: bool,
) -> LocalControlResponse {
    LocalControlResponse {
        request_id,
        result: None,
        error: Some(LocalControlError {
            code: code.to_string(),
            message: message.to_string(),
            retryable,
        }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{net::SocketAddr, path::PathBuf, sync::Arc, time::Duration};

    use serde_json::Value;
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        time::timeout,
    };
    use uuid::Uuid;

    use crate::{link_profile::LinkController, shared_state};

    struct MemoryLinkController;

    impl LinkController for MemoryLinkController {
        fn get_mtu(&self, _interface_name: &str) -> anyhow::Result<u16> {
            Ok(1280)
        }

        fn set_mtu(&self, _interface_name: &str, _mtu: u16) -> anyhow::Result<()> {
            Ok(())
        }
    }

    fn test_root() -> PathBuf {
        std::env::temp_dir().join(format!("nl-{}", Uuid::new_v4().simple()))
    }

    #[test]
    fn rejects_oversized_malformed_and_unframed_requests() {
        let oversized = vec![b'x'; MAX_REQUEST_BYTES + 1];
        assert_eq!(
            decode_local_request(&oversized)
                .unwrap_err()
                .error
                .unwrap()
                .code,
            "request_too_large"
        );
        assert_eq!(
            decode_local_request(b"{}").unwrap_err().error.unwrap().code,
            "invalid_request"
        );
        assert_eq!(
            decode_local_request(b"not-json\n")
                .unwrap_err()
                .error
                .unwrap()
                .code,
            "invalid_request"
        );
    }

    #[test]
    fn accepts_one_newline_delimited_request() {
        let id = Uuid::from_u128(9);
        let body = format!(
            "{{\"requestId\":\"{id}\",\"method\":\"get_network_status\",\"params\":{{}}}}\n"
        );
        let request = decode_local_request(body.as_bytes()).unwrap();
        assert_eq!(request.request_id, id);
        assert_eq!(request.method, "get_network_status");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn local_socket_is_private_and_correlates_unsupported_method_errors() {
        use std::os::unix::fs::PermissionsExt;

        let root = test_root();
        let socket_path = root.join("c");
        let manager = TurnManager::new_with_test_link_controller(
            "42".into(),
            "test".into(),
            root.join("network-state.json"),
            SocketAddr::from(([127, 0, 0, 1], 51820)),
            shared_state(4, 20),
            "wg0".into(),
            Arc::new(MemoryLinkController),
        )
        .unwrap();
        let mut server = tokio::spawn(run(socket_path.clone(), manager));

        let socket_ready = timeout(Duration::from_secs(3), async {
            loop {
                if let Ok(metadata) = std::fs::metadata(&socket_path) {
                    if metadata.permissions().mode() & 0o777 == 0o600 {
                        break true;
                    }
                }
                if server.is_finished() {
                    break false;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("local control socket was not created");
        if !socket_ready {
            let result = (&mut server).await;
            panic!("local control server exited before binding: {result:?}");
        }
        let mode = std::fs::metadata(&socket_path)
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o600, "local control socket must be private");

        let request_id = Uuid::new_v4();
        let request = format!(
            "{{\"requestId\":\"{request_id}\",\"method\":\"synthetic_unsupported_method\",\"params\":{{}}}}\n"
        );
        let mut client = UnixStream::connect(&socket_path).await.unwrap();
        client.write_all(request.as_bytes()).await.unwrap();
        client.shutdown().await.unwrap();
        let mut response_bytes = Vec::new();
        timeout(
            Duration::from_secs(3),
            client.read_to_end(&mut response_bytes),
        )
        .await
        .expect("local control response timed out")
        .unwrap();
        let response: Value = serde_json::from_slice(
            response_bytes
                .strip_suffix(b"\n")
                .expect("local response is newline-framed"),
        )
        .unwrap();
        assert_eq!(response["requestId"], request_id.to_string());
        assert!(response["result"].is_null());
        assert_eq!(
            response["error"]["code"], "control_operation_failed",
            "unsupported methods use the established local error mapping",
        );
        assert!(response["error"]["message"]
            .as_str()
            .unwrap()
            .contains("unsupported control method"),);

        server.abort();
        let _ = server.await;
        let _ = std::fs::remove_dir_all(root);
    }
}
