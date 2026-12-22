//! Staging-only native OAuth. The vault holds the installation ID and the
//! current refresh token, never the access token or account profile.
//!
//! Rotation is destructive locally before it is attempted remotely. A crash,
//! lost response, or failed verification after that point requires signing in
//! again; replaying the old refresh token can revoke the server-side family.

use std::{
    net::Ipv4Addr,
    time::{Duration, Instant},
};

use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine as _};
use rand::{rngs::OsRng, RngCore};
use reqwest::{Client, RequestBuilder, Response, StatusCode, Url};
use serde::{de::DeserializeOwned, Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tauri_plugin_opener::OpenerExt;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    sync::Mutex,
    time::timeout,
};
use uuid::Uuid;

use super::secure_store;
use crate::errors::{AppError, AppResult};

const ISSUER: &str = "https://quicksave-api-staging.no-land.net/auth";
const RESOURCE: &str = "https://quicksave-api-staging.no-land.net/api/v1";
const CLIENT_ID: &str = "quicksave-native-staging";
const SCOPES: &str =
    "account:read account:write storage:read storage:write storage:cleanup encryption:manage offline_access";
const PRE_CLEANUP_SCOPES: &str =
    "account:read account:write storage:read storage:write encryption:manage offline_access";
const READ_SCOPES: &str = "account:read account:write storage:read offline_access";
const LEGACY_SCOPES: &str = "account:read account:write offline_access";
const VAULT_SERVICE: &str = "noland-connect.quicksave.staging";
const INSTALLATION_ID: &str = "installation-id";
const REFRESH_TOKEN: &str = "refresh-token";
const CALLBACK_PATH: &str = "/callback";
const SIGN_IN_TIMEOUT: Duration = Duration::from_secs(5 * 60);
const CALLBACK_IO_TIMEOUT: Duration = Duration::from_secs(2);
const MAX_CALLBACK_HEADERS: usize = 8 * 1024;
const MAX_RESPONSE_BODY: usize = 16 * 1024;
const ACCESS_TTL_LIMIT: u64 = 900;
const ACCESS_EXPIRY_MARGIN: Duration = Duration::from_secs(30);
const RECONNECT: &str =
    "No Land could not restore your FastStore sign-in. Sign in with FastStore again.";

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AccountView {
    pub id: String,
    pub email: String,
    pub display_name: String,
    pub device_id: String,
}

impl AccountView {
    fn matches_binding(&self, device_id: Option<&str>, user_id: Option<&str>) -> bool {
        valid_id(&self.id)
            && valid_id(&self.device_id)
            && !self.email.trim().is_empty()
            && device_id.is_none_or(|expected| self.device_id == expected)
            && user_id.is_none_or(|expected| self.id == expected)
    }
}

// Held across every operation, including the browser callback, within this app
// process. Neither a second status call nor disconnect can race a rotation.
static SESSION: Mutex<SessionState> = Mutex::const_new(SessionState::RestoreFromVault);

enum SessionState {
    RestoreFromVault,
    Disconnected,
    Connected(Session),
}

struct Session {
    can_cleanup: bool,
    access_token: String,
    usable_until: Instant,
    user_id: String,
    device_id: String,
}

#[derive(Deserialize)]
struct Tokens {
    access_token: String,
    refresh_token: String,
    token_type: String,
    expires_in: u64,
    scope: String,
}

impl Tokens {
    fn has_exact_scopes(&self, expected: &str) -> bool {
        let scopes: Vec<_> = self.scope.split(' ').collect();
        scopes.len() == expected.split(' ').count()
            && expected.split(' ').all(|scope| scopes.contains(&scope))
    }

    fn valid_token_fields(&self, previous_refresh_token: Option<&str>) -> bool {
        let mut jwt_parts = self.access_token.split('.');
        self.token_type == "Bearer"
            && (1..=ACCESS_TTL_LIMIT).contains(&self.expires_in)
            && self.access_token.len() <= 8192 - "Bearer ".len()
            && (0..3).all(|_| {
                jwt_parts.next().is_some_and(|part| {
                    !part.is_empty()
                        && part
                            .bytes()
                            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
                })
            })
            && jwt_parts.next().is_none()
            && valid_refresh_token(&self.refresh_token)
            && previous_refresh_token != Some(self.refresh_token.as_str())
    }

    fn validate(self, previous_refresh_token: Option<&str>) -> AppResult<Option<Self>> {
        if self.valid_token_fields(previous_refresh_token) {
            if self.has_exact_scopes(SCOPES)
                || (previous_refresh_token.is_some() && self.has_exact_scopes(PRE_CLEANUP_SCOPES))
                || (previous_refresh_token.is_some() && self.has_exact_scopes(READ_SCOPES))
            {
                return Ok(Some(self));
            }
            // Refresh cannot add storage consent to a pre-migration grant.
            if previous_refresh_token.is_some() && self.has_exact_scopes(LEGACY_SCOPES) {
                return Ok(None);
            }
        }
        Err(AppError::Api(
            "Invalid FastStore token exchange response".into(),
        ))
    }
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct DeviceRegistration<'a> {
    installation_id: &'a str,
    label: &'static str,
}

#[derive(Deserialize)]
struct Device {
    id: String,
    status: String,
}

/// Open a fresh staging sign-in and install the grant only after device binding.
pub async fn connect(app: &tauri::AppHandle) -> AppResult<AccountView> {
    let app = app.clone();
    complete_operation(async move {
        let mut state = SESSION.lock().await;
        let client = native_client()?;
        let installation_id = installation_id().await?;
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await?;
        let port = listener.local_addr()?.port();
        if port < 1024 {
            return Err(AppError::State("Invalid FastStore callback port".into()));
        }
        let authority = format!("127.0.0.1:{port}");
        let redirect_uri = format!("http://{authority}{CALLBACK_PATH}");
        let verifier = random_parameter()?;
        let oauth_state = random_parameter()?;
        let url = authorize_url(&redirect_uri, &verifier, &oauth_state)?;
        app.opener()
            .open_url(url.as_str(), None::<&str>)
            .map_err(|_| {
                AppError::Command("Could not open FastStore sign-in in the browser".into())
            })?;
        let code = wait_for_code(listener, &authority, &oauth_state).await?;

        let started = Instant::now();
        let response = send(
            token_request(&client).form(&[
                ("grant_type", "authorization_code"),
                ("client_id", CLIENT_ID),
                ("resource", RESOURCE),
                ("code", &code),
                ("code_verifier", &verifier),
                ("redirect_uri", &redirect_uri),
            ]),
            "authorization code exchange",
        )
        .await?;
        let tokens = read_tokens(response, None)
            .await?
            .ok_or_else(reconnect_error)?;
        // Receipts include the server's token family; a new sign-in uses a new
        // key even when it is for the same installation. Do not replay this POST.
        let response = send(
            client
                .post(format!("{RESOURCE}/devices"))
                .bearer_auth(&tokens.access_token)
                .header("Idempotency-Key", Uuid::new_v4().to_string())
                .json(&DeviceRegistration {
                    installation_id: &installation_id,
                    label: "No Land Desktop",
                }),
            "device registration",
        )
        .await?;
        require_status(
            &response,
            &[StatusCode::OK, StatusCode::CREATED],
            "device registration",
        )?;
        let device: Device = read_json(response, "device registration").await?;
        if device.status != "active" || !valid_id(&device.id) {
            return Err(binding_error());
        }
        // The original access token resolves to the bound device on this GET.
        // There is no need to spend a refresh token during connect.
        let view = read_account(&client, &tokens.access_token)
            .await?
            .filter(|view| view.matches_binding(Some(&device.id), None))
            .ok_or_else(binding_error)?;
        *state = SessionState::Disconnected;
        clear_refresh_token().await?;
        *state = SessionState::Connected(save_session(tokens, started, &view).await?);
        Ok(view)
    })
    .await
}

/// Revalidate the account with the API and rotate only when the access token cannot be used.
pub async fn status() -> AppResult<Option<AccountView>> {
    complete_operation(async {
        let mut state = SESSION.lock().await;
        if matches!(*state, SessionState::Disconnected) {
            return Ok(None);
        }
        let client = native_client()?;
        if let SessionState::Connected(session) = &*state {
            if Instant::now() < session.usable_until {
                if let Some(view) = read_account(&client, &session.access_token).await? {
                    if view.matches_binding(Some(&session.device_id), Some(&session.user_id)) {
                        return Ok(Some(view));
                    }
                    *state = SessionState::Disconnected;
                    clear_refresh_token().await?;
                    return Err(binding_error());
                }
                // The token may have expired while the computer slept. Try one
                // rotation; a revoked grant will also be rejected on refresh.
            }
        }

        let refresh_token = take_refresh_token().await?;
        let previous = std::mem::replace(&mut *state, SessionState::Disconnected);
        let Some(refresh_token) = refresh_token else {
            return Ok(None);
        };
        let started = Instant::now();
        let response = send(
            token_request(&client).form(&[
                ("grant_type", "refresh_token"),
                ("client_id", CLIENT_ID),
                ("resource", RESOURCE),
                ("refresh_token", refresh_token.as_str()),
            ]),
            "token refresh",
        )
        .await
        .map_err(|_| reconnect_error())?;
        if response.status() == StatusCode::BAD_REQUEST {
            let error: OAuthError = read_json(response, "token refresh")
                .await
                .map_err(|_| reconnect_error())?;
            return if error.error == "invalid_grant" {
                Ok(None)
            } else {
                Err(reconnect_error())
            };
        }
        let Some(tokens) = read_tokens(response, Some(&refresh_token))
            .await
            .map_err(|_| reconnect_error())?
        else {
            return Ok(None);
        };
        let Some(view) = read_account(&client, &tokens.access_token)
            .await
            .map_err(|_| reconnect_error())?
        else {
            return Ok(None);
        };
        let bound = match previous {
            SessionState::Connected(session) => {
                view.matches_binding(Some(&session.device_id), Some(&session.user_id))
            }
            // Only the rotating refresh token survives a restart. The API
            // requires a bound, active device both for refresh and for /me.
            _ => view.matches_binding(None, None),
        };
        if !bound {
            return Err(reconnect_error());
        }
        *state = SessionState::Connected(save_session(tokens, started, &view).await?);
        Ok(Some(view))
    })
    .await
}

pub(crate) enum RepositoryRequest {
    Configuration,
    ReadCredentials,
    RestoreCredentials,
    Storage,
    Envelope,
    Enroll(String, Vec<u8>),
    BackupCredentials,
}

impl RepositoryRequest {
    fn build(&self, client: &Client, access_token: &str) -> RequestBuilder {
        match self {
            Self::Storage => client.get(format!("{RESOURCE}/storage")),
            Self::Envelope => client.get(format!("{RESOURCE}/storage/encryption/envelope")),
            Self::Enroll(key, body) => client
                .put(format!("{RESOURCE}/storage/encryption/envelope"))
                .header("Idempotency-Key", key)
                .header("Content-Type", "application/json")
                .body(body.clone()),
            Self::BackupCredentials => client.post(format!("{RESOURCE}/storage/credentials")).json(
                &serde_json::json!({"intent":"backup","requestedOperations":BACKUP_OPERATIONS}),
            ),
            Self::Configuration => client.get(format!("{RESOURCE}/storage/config")),
            Self::ReadCredentials | Self::RestoreCredentials => {
                let mut body = serde_json::json!({
                    "intent": "read",
                    "requestedOperations": ["get", "head", "list"]
                });
                if matches!(self, Self::RestoreCredentials) {
                    body["repositoryAccess"] = serde_json::json!("restore");
                }
                client.post(format!("{RESOURCE}/storage/credentials")).json(&body)
            }
        }
        .bearer_auth(access_token)
    }
}

pub(crate) const BACKUP_OPERATIONS: &[&str] = &[
    "get",
    "head",
    "list",
    "put",
    "createMultipart",
    "uploadPart",
    "completeMultipart",
    "listParts",
    "abortMultipart",
    "delete",
];

/// Native account authorization is never included in the rental's rclone session.
pub(crate) async fn repository_request(
    account_id: &str,
    device_id: &str,
    request: RepositoryRequest,
) -> AppResult<Response> {
    for restore in [true, false] {
        let state = SESSION.lock().await;
        match &*state {
            SessionState::Disconnected => return Err(reconnect_error()),
            SessionState::Connected(session) => {
                if session.user_id != account_id || session.device_id != device_id {
                    return Err(binding_error());
                }
                if Instant::now() < session.usable_until {
                    if matches!(request, RepositoryRequest::BackupCredentials) && !session.can_cleanup {
                        return Err(AppError::State("Sign in to FastStore once more to approve backup retention and deletion.".into()));
                    }
                    let client = native_client()?;
                    let response = send(
                        request.build(&client, &session.access_token),
                        "repository authorization",
                    )
                    .await?;
                    let allowed: &[StatusCode] = match request {
                        RepositoryRequest::Envelope => &[StatusCode::OK, StatusCode::NOT_FOUND],
                        RepositoryRequest::Enroll(..) => &[StatusCode::CREATED],
                        _ => &[StatusCode::OK],
                    };
                    if response.status() == StatusCode::FORBIDDEN
                        && matches!(request, RepositoryRequest::BackupCredentials)
                    {
                        let problem = read_json::<RepositoryProblem>(response, "repository authorization")
                            .await
                            .ok();
                        return Err(repository_denial(problem.as_ref()));
                    }
                    require_status(&response, allowed, "repository authorization")?;
                    return Ok(response);
                }
            }
            SessionState::RestoreFromVault => {}
        }
        drop(state);
        if restore && status().await?.is_none() {
            return Err(reconnect_error());
        }
    }
    Err(reconnect_error())
}

/// Clear the local grant without revoking the remote device or losing its installation ID.
pub async fn disconnect() -> AppResult<()> {
    complete_operation(async {
        let mut state = SESSION.lock().await;
        *state = SessionState::Disconnected;
        clear_refresh_token().await
    })
    .await
}

async fn complete_operation<T: Send + 'static>(
    operation: impl std::future::Future<Output = AppResult<T>> + Send + 'static,
) -> AppResult<T> {
    // Dropping an IPC caller must not release the lock while a blocking vault
    // write is still in flight, or interrupt a rotation that can still finish.
    tokio::spawn(operation)
        .await
        .map_err(|_| AppError::State("FastStore account operation stopped unexpectedly".into()))?
}

async fn vault<T: Send + 'static>(
    operation: impl FnOnce() -> AppResult<T> + Send + 'static,
) -> AppResult<T> {
    tokio::task::spawn_blocking(operation)
        .await
        .map_err(|_| {
            AppError::SecureStorage("FastStore vault operation stopped unexpectedly".into())
        })?
        .map_err(|_| AppError::SecureStorage("Could not access the FastStore credentials".into()))
}

async fn installation_id() -> AppResult<String> {
    vault(|| {
        if let Some(id) = secure_store::get(VAULT_SERVICE, INSTALLATION_ID)? {
            if Uuid::parse_str(&id).is_err() {
                return Err(AppError::SecureStorage(
                    "Invalid No Land installation ID for FastStore".into(),
                ));
            }
            return Ok(id);
        }
        let id = Uuid::new_v4().to_string();
        secure_store::put(VAULT_SERVICE, INSTALLATION_ID, &id)?;
        Ok(id)
    })
    .await
}

async fn clear_refresh_token() -> AppResult<()> {
    vault(|| secure_store::delete(VAULT_SERVICE, REFRESH_TOKEN)).await
}

async fn take_refresh_token() -> AppResult<Option<String>> {
    let token = vault(|| {
        let token = secure_store::get(VAULT_SERVICE, REFRESH_TOKEN)?;
        if token.is_some() {
            // Verify local removal via secure_store before any network use.
            secure_store::delete(VAULT_SERVICE, REFRESH_TOKEN)?;
        }
        Ok(token)
    })
    .await?;
    token
        .map(|token| {
            if valid_refresh_token(&token) {
                Ok(token)
            } else {
                Err(reconnect_error())
            }
        })
        .transpose()
}

async fn save_session(tokens: Tokens, started: Instant, view: &AccountView) -> AppResult<Session> {
    let can_cleanup = tokens.has_exact_scopes(SCOPES);
    let Tokens {
        refresh_token,
        access_token,
        expires_in,
        ..
    } = tokens;
    vault(move || secure_store::put(VAULT_SERVICE, REFRESH_TOKEN, &refresh_token)).await?;
    Ok(Session {
        can_cleanup,
        access_token,
        usable_until: started
            + Duration::from_secs(expires_in).saturating_sub(ACCESS_EXPIRY_MARGIN),
        user_id: view.id.clone(),
        device_id: view.device_id.clone(),
    })
}

fn native_client() -> AppResult<Client> {
    Client::builder()
        .https_only(true)
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .retry(reqwest::retry::never())
        .connect_timeout(Duration::from_secs(5))
        .timeout(Duration::from_secs(15))
        .build()
        .map_err(|_| AppError::Api("Could not initialize the FastStore HTTP client".into()))
}

fn token_request(client: &Client) -> RequestBuilder {
    client.post(format!("{ISSUER}/oauth2/token"))
}

async fn send(request: RequestBuilder, operation: &str) -> AppResult<Response> {
    request
        .send()
        .await
        .map_err(|_| AppError::Api(format!("FastStore {operation} request failed")))
}

fn require_status(response: &Response, statuses: &[StatusCode], operation: &str) -> AppResult<()> {
    if statuses.contains(&response.status()) {
        Ok(())
    } else {
        Err(AppError::Api(format!(
            "FastStore {operation} returned HTTP {}",
            response.status().as_u16()
        )))
    }
}

pub(super) async fn read_json<T: DeserializeOwned>(
    mut response: Response,
    operation: &str,
) -> AppResult<T> {
    // Never include the response body, URL, or raw parser errors in app errors.
    let invalid = || AppError::Api(format!("Invalid FastStore {operation} response"));
    let mut bytes = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(|_| invalid())? {
        if chunk.len() > MAX_RESPONSE_BODY - bytes.len() {
            return Err(invalid());
        }
        bytes.extend_from_slice(&chunk);
    }
    serde_json::from_slice(&bytes).map_err(|_| invalid())
}

#[derive(Deserialize)]
struct RepositoryProblem {
    code: String,
}

fn repository_denial(problem: Option<&RepositoryProblem>) -> AppError {
    if problem.is_some_and(|p| p.code == "QUOTA_EXCEEDED") {
        return AppError::Api(
            "FastStore reports that your storage limit has been reached. Recent deletions may still be processing. Backup and deletion both require space to write recovery information.".into(),
        );
    }
    AppError::Api("FastStore repository authorization returned HTTP 403".into())
}

#[derive(Deserialize)]
struct OAuthError {
    error: String,
}

async fn read_tokens(
    response: Response,
    previous_refresh_token: Option<&str>,
) -> AppResult<Option<Tokens>> {
    require_status(&response, &[StatusCode::OK], "token exchange")?;
    let tokens: Tokens = read_json(response, "token exchange").await?;
    tokens.validate(previous_refresh_token)
}

async fn read_account(client: &Client, access_token: &str) -> AppResult<Option<AccountView>> {
    let response = send(
        client
            .get(format!("{RESOURCE}/me"))
            .bearer_auth(access_token),
        "account lookup",
    )
    .await?;
    if matches!(
        response.status(),
        StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN
    ) {
        return Ok(None);
    }
    require_status(&response, &[StatusCode::OK], "account lookup")?;
    read_json(response, "account lookup").await.map(Some)
}

fn binding_error() -> AppError {
    AppError::Api("FastStore could not confirm the account's device binding".into())
}

fn reconnect_error() -> AppError {
    AppError::State(RECONNECT.into())
}

fn valid_id(value: &str) -> bool {
    value.len() <= 128
        && value
            .as_bytes()
            .first()
            .is_some_and(u8::is_ascii_alphanumeric)
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._~-".contains(&b))
}

fn valid_refresh_token(value: &str) -> bool {
    value.len() == 32 && value.bytes().all(|b| b.is_ascii_alphabetic())
}

fn random_parameter() -> AppResult<String> {
    let mut random = [0u8; 32];
    OsRng
        .try_fill_bytes(&mut random)
        .map_err(|_| AppError::State("Could not generate FastStore OAuth parameters".into()))?;
    Ok(URL_SAFE_NO_PAD.encode(random))
}

fn authorize_url(redirect_uri: &str, verifier: &str, state: &str) -> AppResult<Url> {
    let mut url = Url::parse(&format!("{ISSUER}/oauth2/authorize"))
        .map_err(|_| AppError::State("Invalid FastStore authorization endpoint".into()))?;
    url.query_pairs_mut().extend_pairs([
        ("client_id", CLIENT_ID),
        ("resource", RESOURCE),
        ("response_type", "code"),
        ("redirect_uri", redirect_uri),
        ("scope", SCOPES),
        ("state", state),
        (
            "code_challenge",
            &URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes())),
        ),
        ("code_challenge_method", "S256"),
        // The server permits only one native family per browser session.
        ("prompt", "login"),
    ]);
    Ok(url)
}

#[derive(PartialEq, Eq)]
enum Callback {
    Code(String),
    Denied,
}

fn parse_callback(headers: &[u8], authority: &str, state: &str) -> Option<Callback> {
    let mut lines = std::str::from_utf8(headers).ok()?.split("\r\n");
    let mut request = lines.next()?.split(' ');
    if request.next()? != "GET" {
        return None;
    }
    let (path, query) = request.next()?.split_once('?')?;
    if path != CALLBACK_PATH
        || request.next()? != "HTTP/1.1"
        || request.next().is_some()
        || !query.bytes().all(|b| b.is_ascii_graphic() && b != b'#')
    {
        return None;
    }
    let mut host = None;
    for header in lines {
        let (name, value) = header.split_once(':')?;
        if name.eq_ignore_ascii_case("host") && host.replace(value.trim()).is_some() {
            return None;
        }
    }
    if host != Some(authority) {
        return None;
    }
    let (mut code, mut error, mut description, mut returned_state, mut issuer) =
        (None, None, None, None, None);
    for (key, value) in form_urlencoded::parse(query.as_bytes()) {
        let field = match key.as_ref() {
            "code" => &mut code,
            "error" => &mut error,
            "error_description" => &mut description,
            "state" => &mut returned_state,
            "iss" => &mut issuer,
            _ => return None,
        };
        if field.replace(value).is_some() {
            return None;
        }
    }
    if returned_state.as_deref() != Some(state) || issuer.as_deref() != Some(ISSUER) {
        return None;
    }
    match (code, error, description) {
        (Some(code), None, None)
            if code.len() == 32 && code.bytes().all(|b| b.is_ascii_alphanumeric()) =>
        {
            Some(Callback::Code(code.into_owned()))
        }
        (None, Some(error), _)
            if !error.is_empty()
                && error.len() <= 64
                && error.bytes().all(|b| b.is_ascii_lowercase() || b == b'_') =>
        {
            Some(Callback::Denied)
        }
        _ => None,
    }
}

async fn read_callback(socket: &mut TcpStream, authority: &str, state: &str) -> Option<Callback> {
    let mut bytes = [0u8; MAX_CALLBACK_HEADERS];
    let mut len = 0;
    while len < bytes.len() {
        let count = socket.read(&mut bytes[len..]).await.ok()?;
        if count == 0 {
            break;
        }
        let start = len.saturating_sub(3);
        len += count;
        if let Some(end) = bytes[start..len]
            .windows(4)
            .position(|part| part == b"\r\n\r\n")
        {
            return parse_callback(&bytes[..start + end], authority, state);
        }
    }
    None
}

async fn wait_for_code(listener: TcpListener, authority: &str, state: &str) -> AppResult<String> {
    timeout(SIGN_IN_TIMEOUT, async {
        loop {
            let (mut socket, _) = listener.accept().await?;
            let callback = timeout(CALLBACK_IO_TIMEOUT, read_callback(&mut socket, authority, state))
                .await.ok().flatten();
            let (status, message) = match &callback {
                Some(Callback::Code(_)) => ("200 OK", "FastStore authorization received. Return to No Land to finish connecting."),
                Some(Callback::Denied) => ("200 OK", "FastStore authorization did not complete. Return to No Land."),
                None => ("400 Bad Request", "Invalid FastStore callback."),
            };
            let response = format!(
                "HTTP/1.1 {status}\r\nContent-Type: text/plain; charset=utf-8\r\nContent-Length: {}\r\nCache-Control: no-store\r\nReferrer-Policy: no-referrer\r\nX-Content-Type-Options: nosniff\r\nConnection: close\r\n\r\n{message}",
                message.len()
            );
            let _ = timeout(CALLBACK_IO_TIMEOUT, socket.write_all(response.as_bytes())).await;
            match callback {
                Some(Callback::Code(code)) => return Ok(code),
                Some(Callback::Denied) => return Err(AppError::Api("FastStore authorization did not complete".into())),
                None => continue,
            }
        }
    }).await.map_err(|_| AppError::Timeout("FastStore browser sign-in expired".into()))?
}

#[cfg(test)]
mod tests {
    use super::*;

    const AUTHORITY: &str = "127.0.0.1:12345";
    const CODE: &str = "0123456789abcdefghijklmnopqrstuv";
    const STATE: &str = "test-state";

    fn request(target: &str, authority: &str) -> String {
        format!("GET {target} HTTP/1.1\r\nHost: {authority}")
    }

    fn callback(target: &str) -> Option<Callback> {
        parse_callback(request(target, AUTHORITY).as_bytes(), AUTHORITY, STATE)
    }

    #[test]
    fn authorize_uses_staging_resource_and_rfc7636_s256() {
        let redirect = format!("http://{AUTHORITY}/callback");
        let url = authorize_url(
            &redirect,
            "dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk",
            STATE,
        )
        .unwrap();
        assert_eq!(
            url.as_str().split('?').next(),
            Some("https://quicksave-api-staging.no-land.net/auth/oauth2/authorize")
        );
        let fields: std::collections::BTreeMap<_, _> = url.query_pairs().into_owned().collect();
        assert_eq!(fields["resource"], RESOURCE);
        assert_eq!(fields["client_id"], CLIENT_ID);
        assert_eq!(fields["redirect_uri"], redirect);
        assert_eq!(fields["scope"], SCOPES);
        assert_eq!(fields["state"], STATE);
        assert_eq!(fields["code_challenge_method"], "S256");
        assert_eq!(
            fields["code_challenge"],
            "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM"
        );
        assert!(!fields.contains_key("code_verifier"));
    }

    #[test]
    fn callback_requires_exact_target_host_issuer_state_and_unambiguous_response() {
        let query = format!(
            "code={CODE}&state={STATE}&iss=https%3A%2F%2Fquicksave-api-staging.no-land.net%2Fauth"
        );
        let target = format!("/callback?{query}");
        assert!(callback(&target) == Some(Callback::Code(CODE.into())));
        for bad in [
            format!("/wrong?{query}"),
            format!("http://{AUTHORITY}{target}"),
            format!("{target}&state={STATE}"),
            format!("{target}&iss={ISSUER}"),
            format!("{target}&code={CODE}"),
            format!("{target}&error=access_denied"),
            target.replace(STATE, "wrong-state"),
            target.replace("%2Fauth", "%2Fauth%2F"),
            format!("/callback?code={CODE}&state={STATE}"),
        ] {
            assert!(callback(&bad).is_none());
        }
        assert!(parse_callback(
            request(&target, "localhost:12345").as_bytes(),
            AUTHORITY,
            STATE
        )
        .is_none());
        assert!(parse_callback(
            format!("{}\r\nhost: {AUTHORITY}", request(&target, AUTHORITY)).as_bytes(),
            AUTHORITY,
            STATE
        )
        .is_none());
        assert!(
            callback(&format!(
                "/callback?error=access_denied&state={STATE}&iss={ISSUER}"
            )) == Some(Callback::Denied)
        );
        assert!(callback(&format!("/callback?error=access_denied&state={STATE}")).is_none());
    }

    #[tokio::test]
    async fn loopback_ignores_unrelated_requests_and_reads_split_headers() {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let address = listener.local_addr().unwrap();
        let authority = address.to_string();
        let client = async {
            let mut socket = TcpStream::connect(address).await.unwrap();
            socket
                .write_all(format!("{}\r\n\r\n", request("/favicon.ico", &authority)).as_bytes())
                .await
                .unwrap();
            let mut response = String::new();
            socket.read_to_string(&mut response).await.unwrap();
            assert!(response.starts_with("HTTP/1.1 400"));

            let mut socket = TcpStream::connect(address).await.unwrap();
            let target = format!("/callback?code={CODE}&state={STATE}&iss={ISSUER}");
            socket
                .write_all(format!("{}\r\n\r", request(&target, &authority)).as_bytes())
                .await
                .unwrap();
            tokio::task::yield_now().await;
            socket.write_all(b"\n").await.unwrap();
            response.clear();
            socket.read_to_string(&mut response).await.unwrap();
            assert!(response.starts_with("HTTP/1.1 200"));
            assert!(!response.contains(CODE));
        };
        let (result, ()) = timeout(Duration::from_secs(5), async {
            tokio::join!(wait_for_code(listener, &authority, STATE), client)
        })
        .await
        .unwrap();
        assert_eq!(result.unwrap(), CODE);
    }

    #[test]
    fn account_view_has_only_the_public_fields_and_checks_binding() {
        let view: AccountView = serde_json::from_value(serde_json::json!({
            "id": "user-1", "email": "pilot@example.test", "displayName": "Pilot",
            "deviceId": "device-1", "extra": "not forwarded"
        }))
        .unwrap();
        assert!(view.matches_binding(Some("device-1"), Some("user-1")));
        assert!(!view.matches_binding(Some("device-2"), None));
        assert!(!view.matches_binding(Some("device-1"), Some("user-2")));
        assert_eq!(
            serde_json::to_value(view).unwrap(),
            serde_json::json!({
                "id": "user-1", "email": "pilot@example.test", "displayName": "Pilot", "deviceId": "device-1"
            })
        );
        assert!(serde_json::from_value::<AccountView>(serde_json::json!({
            "id": "user-1", "email": "pilot@example.test", "displayName": "Pilot"
        }))
        .is_err());
    }

    #[test]
    fn repository_denials_only_display_known_quota_errors() {
        let quota = RepositoryProblem { code: "QUOTA_EXCEEDED".into() };
        assert!(repository_denial(Some(&quota)).to_string().contains("storage limit"));
        let unknown = RepositoryProblem { code: "private provider detail".into() };
        assert_eq!(repository_denial(Some(&unknown)).to_string(), repository_denial(None).to_string());
        assert!(repository_denial(None).to_string().contains("403"));
    }

    #[test]
    fn repository_requests_use_authenticated_read_only_storage_endpoints() {
        let client = native_client().unwrap();
        let config = RepositoryRequest::Configuration
            .build(&client, "test")
            .build()
            .unwrap();
        assert_eq!(config.method(), reqwest::Method::GET);
        assert_eq!(config.url().as_str(), format!("{RESOURCE}/storage/config"));
        assert_eq!(config.headers()["authorization"], "Bearer test");
        assert!(config.body().is_none());

        let credentials = RepositoryRequest::ReadCredentials
            .build(&client, "test")
            .build()
            .unwrap();
        assert_eq!(credentials.method(), reqwest::Method::POST);
        assert_eq!(
            credentials.url().as_str(),
            format!("{RESOURCE}/storage/credentials")
        );
        assert_eq!(credentials.headers()["authorization"], "Bearer test");
        assert_eq!(credentials.headers()["content-type"], "application/json");
        let body = credentials.body().unwrap().as_bytes().unwrap();
        assert_eq!(
            serde_json::from_slice::<serde_json::Value>(body).unwrap(),
            serde_json::json!({
                "intent": "read", "requestedOperations": ["get", "head", "list"]
            })
        );
    }

    fn tokens(scope: &str) -> Tokens {
        Tokens {
            access_token: "aaa.bbb.ccc".into(),
            refresh_token: "abcdefghijklmnopqrstuvwxyzABCDEF".into(),
            token_type: "Bearer".into(),
            expires_in: 900,
            scope: scope.into(),
        }
    }

    #[test]
    fn tokens_require_exact_scopes_and_rotation() {
        let reordered = "offline_access storage:read account:write account:read encryption:manage storage:write storage:cleanup";
        assert!(tokens(reordered).validate(None).unwrap().is_some());
        assert!(tokens(SCOPES).validate(Some(CODE)).unwrap().is_some());
        let reused = tokens(SCOPES).refresh_token;
        assert!(tokens(SCOPES).validate(Some(&reused)).is_err());
        for scope in [
            "account:read account:read storage:read offline_access",
            "account:read account:write storage:read",
            "account:read account:write storage:write offline_access",
            "account:read account:write storage:read offline_access billing:read",
        ] {
            assert!(tokens(scope).validate(None).is_err());
            assert!(tokens(scope).validate(Some(CODE)).is_err());
        }
    }

    #[test]
    fn only_rotated_legacy_grants_prompt_new_login() {
        let legacy = "offline_access account:write account:read";
        assert!(tokens(legacy).validate(Some(CODE)).unwrap().is_none());
        assert!(tokens(legacy).validate(None).is_err());
        let reused = tokens(legacy).refresh_token;
        assert!(tokens(legacy).validate(Some(&reused)).is_err());
    }
}
