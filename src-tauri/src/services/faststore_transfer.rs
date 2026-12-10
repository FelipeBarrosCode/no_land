//! Disposable staging transfers; independent of Shared Storage profiles and repository keys.

use std::{
    io::Read,
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

use reqwest::{header, Client, Response, StatusCode, Url};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tauri::{State, WebviewWindow};
use tauri_plugin_dialog::{DialogExt, FilePath};
use tokio::{
    io::AsyncWriteExt,
    sync::{oneshot, Mutex},
};

use super::{
    app_context::AppContext,
    quicksave_account::{self, TransferTestRequest},
};

mod remote;

const MAX_BYTES: u64 = 64 * 1024 * 1024;
const BUCKET: &str = "faststore-staging-transfers";
const R2_SUFFIX: &str = ".r2.cloudflarestorage.com";
const CONTENT_TYPE: &str = "application/octet-stream";
const DOWNLOAD_NAME: &str = "faststore-test.bin";
const HASH_HEADER: &str = "x-amz-meta-sha256";
static TRANSFER: Mutex<()> = Mutex::const_new(());

type Result<T> = std::result::Result<T, TransferError>;

#[derive(Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum TransferError {
    Busy,
    SignIn,
    NotEnabled,
    NotAllowed,
    RateLimited,
    BadFile,
    SourceChanged,
    DestinationExists,
    SaveFailed,
    NoFile,
    UploadUnconfirmed,
    DownloadFailed,
    Integrity,
    RemoteUnavailable,
    Unavailable,
}

#[derive(serde::Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct TransferStatus {
    max_bytes: u64,
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct SignedTransfer {
    url: String,
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct TransferStats {
    size_bytes: u64,
    elapsed_ms: u64,
    sha256: String,
}

#[derive(Clone, Copy, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RemoteTransferDirection {
    Upload,
    Download,
}

fn main_window(window: &WebviewWindow) -> Result<()> {
    if !super::shared_storage::faststore::is_available() || window.label() != "main" {
        return Err(TransferError::NotAllowed);
    }
    Ok(())
}

async fn authorize(
    account_id: &str,
    device_id: &str,
    request: TransferTestRequest,
) -> Result<Response> {
    let response = quicksave_account::transfer_test_request(account_id, device_id, request)
        .await
        .map_err(|_| TransferError::Unavailable)?
        .ok_or(TransferError::SignIn)?;
    match response.status() {
        StatusCode::OK => Ok(response),
        StatusCode::UNAUTHORIZED => Err(TransferError::SignIn),
        StatusCode::NOT_FOUND => Err(TransferError::NotEnabled),
        StatusCode::FORBIDDEN => Err(TransferError::NotAllowed),
        StatusCode::TOO_MANY_REQUESTS => Err(TransferError::RateLimited),
        _ => Err(TransferError::Unavailable),
    }
}

#[tauri::command]
pub async fn faststore_transfer_test_status(
    window: WebviewWindow,
    account_id: String,
    device_id: String,
) -> Result<TransferStatus> {
    main_window(&window)?;
    let response = authorize(&account_id, &device_id, TransferTestRequest::Status).await?;
    let status: TransferStatus = quicksave_account::read_json(response, "file transfer status")
        .await
        .map_err(|_| TransferError::Unavailable)?;
    if !(1..=MAX_BYTES).contains(&status.max_bytes) {
        return Err(TransferError::Unavailable);
    }
    Ok(status)
}

#[tauri::command]
pub async fn faststore_transfer_test_remote(
    window: WebviewWindow,
    context: State<'_, AppContext>,
    instance_id: u64,
    account_id: String,
    device_id: String,
    direction: RemoteTransferDirection,
    file_name: String,
) -> Result<TransferStats> {
    main_window(&window)?;
    let _transfer = TRANSFER.try_lock().map_err(|_| TransferError::Busy)?;
    remote::transfer(
        context.inner(),
        instance_id,
        &account_id,
        &device_id,
        direction,
        &file_name,
    )
    .await
}

#[tauri::command]
pub async fn faststore_transfer_test_upload(
    window: WebviewWindow,
    account_id: String,
    device_id: String,
) -> Result<Option<TransferStats>> {
    main_window(&window)?;
    let _transfer = TRANSFER.try_lock().map_err(|_| TransferError::Busy)?;
    let Some(path) = choose_file(&window, false).await? else {
        return Ok(None);
    };
    // Keep a bounded snapshot so the signed length and digest describe exactly the bytes sent.
    let (bytes, digest) = tokio::task::spawn_blocking(move || upload_snapshot(&path))
        .await
        .map_err(|_| TransferError::BadFile)??;
    let size = bytes.len() as u64;
    let response = authorize(
        &account_id,
        &device_id,
        TransferTestRequest::Upload {
            size_bytes: size,
            sha256: digest.clone(),
        },
    )
    .await?;
    let url = signed_target(response, &account_id, true).await?;
    let client = r2_client()?;
    let started = Instant::now();
    let response = client
        .put(url)
        .header(header::CONTENT_TYPE, CONTENT_TYPE)
        .header(header::CONTENT_LENGTH, size.to_string())
        .header("x-amz-content-sha256", &digest)
        .header(HASH_HEADER, &digest)
        .body(bytes)
        .send()
        .await
        .map_err(|_| TransferError::UploadUnconfirmed)?;
    // Never automatically repeat an ambiguous PUT, which may already have replaced the slot.
    if response.status() != StatusCode::OK {
        return Err(TransferError::UploadUnconfirmed);
    }
    Ok(Some(stats(size, started, digest)))
}

#[tauri::command]
pub async fn faststore_transfer_test_download(
    window: WebviewWindow,
    account_id: String,
    device_id: String,
) -> Result<Option<TransferStats>> {
    main_window(&window)?;
    let _transfer = TRANSFER.try_lock().map_err(|_| TransferError::Busy)?;
    let Some(destination) = choose_file(&window, true).await? else {
        return Ok(None);
    };
    let temporary = stage_download(&destination)?;
    let response = authorize(&account_id, &device_id, TransferTestRequest::Download).await?;
    let url = signed_target(response, &account_id, false).await?;
    let client = r2_client()?;
    let started = Instant::now();
    let mut response = client
        .get(url)
        .header(header::ACCEPT_ENCODING, "identity")
        .send()
        .await
        .map_err(|_| TransferError::DownloadFailed)?;
    match response.status() {
        StatusCode::NOT_FOUND => return Err(TransferError::NoFile),
        StatusCode::OK => {}
        _ => return Err(TransferError::DownloadFailed),
    }
    if response.headers().contains_key(header::CONTENT_RANGE)
        || response
            .headers()
            .get(header::CONTENT_ENCODING)
            .is_some_and(|v| v.as_bytes() != b"identity")
        || response
            .headers()
            .get(header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            != Some(CONTENT_TYPE)
    {
        return Err(TransferError::Integrity);
    }
    let mut integrity = DownloadIntegrity::new(
        response.content_length(),
        response
            .headers()
            .get(HASH_HEADER)
            .and_then(|v| v.to_str().ok()),
    )?;
    let (file, temporary) = temporary.into_parts();
    let mut output = tokio::fs::File::from_std(file);
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|_| TransferError::DownloadFailed)?
    {
        integrity.accept(&chunk)?;
        output
            .write_all(&chunk)
            .await
            .map_err(|_| TransferError::SaveFailed)?;
    }
    let (size, digest) = integrity.finish()?;
    let report = stats(size, started, digest);
    output
        .flush()
        .await
        .map_err(|_| TransferError::SaveFailed)?;
    output
        .sync_all()
        .await
        .map_err(|_| TransferError::SaveFailed)?;
    drop(output);
    // A different program may create the destination while we are downloading.
    temporary
        .persist_noclobber(destination)
        .map_err(|error| save_error(&error.error))?;
    Ok(Some(report))
}

async fn choose_file(window: &WebviewWindow, saving: bool) -> Result<Option<PathBuf>> {
    let (send, selected) = oneshot::channel();
    let picker = window.dialog().file().set_parent(window);
    if saving {
        picker
            .set_title("Save FastStore test file")
            .set_file_name(DOWNLOAD_NAME)
            .save_file(move |path| {
                let _ = send.send(path);
            });
    } else {
        picker
            .set_title("Choose a disposable FastStore test file")
            .pick_file(move |path| {
                let _ = send.send(path);
            });
    }
    match selected.await.map_err(|_| TransferError::BadFile)? {
        None => Ok(None),
        Some(FilePath::Path(path)) if path.is_absolute() => Ok(Some(path)),
        _ => Err(TransferError::BadFile),
    }
}

fn upload_snapshot(path: &Path) -> Result<(Vec<u8>, String)> {
    let meta = path
        .symlink_metadata()
        .map_err(|_| TransferError::BadFile)?;
    if !meta.is_file() || !(1..=MAX_BYTES).contains(&meta.len()) {
        return Err(TransferError::BadFile);
    }
    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    let file = options.open(path).map_err(|_| TransferError::BadFile)?;
    let before = file.metadata().map_err(|_| TransferError::BadFile)?;
    if !before.is_file() || !(1..=MAX_BYTES).contains(&before.len()) {
        return Err(TransferError::BadFile);
    }
    let mut bytes = Vec::with_capacity(before.len() as usize);
    (&file)
        .take(before.len() + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| TransferError::BadFile)?;
    let after = file.metadata().map_err(|_| TransferError::BadFile)?;
    if bytes.len() as u64 != before.len()
        || after.len() != before.len()
        || before.modified().ok() != after.modified().ok()
    {
        return Err(TransferError::BadFile);
    }
    let digest = sha256(&bytes);
    Ok((bytes, digest))
}

fn stage_download(destination: &Path) -> Result<tempfile::NamedTempFile> {
    match destination.symlink_metadata() {
        Ok(_) => return Err(TransferError::DestinationExists),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(_) => return Err(TransferError::SaveFailed),
    }
    let folder = destination.parent().ok_or(TransferError::SaveFailed)?;
    tempfile::Builder::new()
        .prefix(".faststore-transfer-")
        .tempfile_in(folder)
        .map_err(|_| TransferError::SaveFailed)
}

fn save_error(error: &std::io::Error) -> TransferError {
    if error.kind() == std::io::ErrorKind::AlreadyExists {
        TransferError::DestinationExists
    } else {
        TransferError::SaveFailed
    }
}

fn r2_client() -> Result<Client> {
    Client::builder()
        .https_only(true)
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .retry(reqwest::retry::never())
        .connect_timeout(Duration::from_secs(10))
        .timeout(Duration::from_secs(240))
        .build()
        .map_err(|_| TransferError::Unavailable)
}

async fn signed_target(response: Response, account_id: &str, upload: bool) -> Result<Url> {
    let signed: SignedTransfer =
        quicksave_account::read_json(response, "file transfer authorization")
            .await
            .map_err(|_| TransferError::Unavailable)?;
    validate_target(&signed.url, account_id, upload).ok_or(TransferError::Unavailable)
}

fn lower_hex(value: &str, len: usize) -> bool {
    value.len() == len
        && value
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

fn validate_target(raw: &str, account_id: &str, upload: bool) -> Option<Url> {
    let url = Url::parse(raw).ok()?;
    // Do not normalize a signed URL, or allow the server to redirect the request
    // to another host, bucket, slot, or S3 operation via extra query parameters.
    if raw != url.as_str()
        || url.scheme() != "https"
        || !url.username().is_empty()
        || url.password().is_some()
        || url.port().is_some()
        || url.fragment().is_some()
        || !lower_hex(url.host_str()?.strip_suffix(R2_SUFFIX)?, 32)
        || url.path()
            != format!(
                "/{BUCKET}/faststore-transfer-test/{}/latest",
                sha256(account_id.as_bytes())
            )
    {
        return None;
    }
    let mut params = std::collections::BTreeMap::new();
    for (key, value) in url.query_pairs() {
        if params.insert(key, value).is_some() {
            return None;
        }
    }
    let field = |name: &str| params.get(name).map(|value| value.as_ref());
    let signed_headers = if upload {
        "content-length;content-type;host;x-amz-content-sha256;x-amz-meta-sha256"
    } else {
        "host"
    };
    let date = field("X-Amz-Date")?;
    let expiry = field("X-Amz-Expires")?.parse::<u16>().ok()?;
    let (access_key, scope) = field("X-Amz-Credential")?.split_once('/')?;
    let issued_at = chrono::NaiveDateTime::parse_from_str(date, "%Y%m%dT%H%M%SZ").ok()?;
    if params.len() != 6
        || field("X-Amz-Algorithm")? != "AWS4-HMAC-SHA256"
        || field("X-Amz-SignedHeaders")? != signed_headers
        || !(1..=300).contains(&expiry)
        || !lower_hex(access_key, 32)
        || scope != format!("{}/auto/s3/aws4_request", issued_at.format("%Y%m%d"))
        || !lower_hex(field("X-Amz-Signature")?, 64)
    {
        return None;
    }
    Some(url)
}

struct DownloadIntegrity {
    size: u64,
    received: u64,
    expected: String,
    hash: Sha256,
}

impl DownloadIntegrity {
    fn new(size: Option<u64>, expected: Option<&str>) -> Result<Self> {
        let size = size
            .filter(|n| (1..=MAX_BYTES).contains(n))
            .ok_or(TransferError::Integrity)?;
        let expected = expected
            .filter(|value| lower_hex(value, 64))
            .ok_or(TransferError::Integrity)?
            .to_owned();
        Ok(Self {
            size,
            received: 0,
            expected,
            hash: Sha256::new(),
        })
    }

    fn accept(&mut self, chunk: &[u8]) -> Result<()> {
        if chunk.len() as u64 > self.size - self.received {
            return Err(TransferError::Integrity);
        }
        self.received += chunk.len() as u64;
        self.hash.update(chunk);
        Ok(())
    }

    fn finish(self) -> Result<(u64, String)> {
        let digest = hex::encode(self.hash.finalize());
        if self.received != self.size || digest != self.expected {
            return Err(TransferError::Integrity);
        }
        Ok((self.size, digest))
    }
}

fn sha256(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}

fn stats(size_bytes: u64, started: Instant, sha256: String) -> TransferStats {
    TransferStats {
        size_bytes,
        elapsed_ms: (started.elapsed().as_millis() as u64).max(1),
        sha256,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn url(account: &str, upload: bool) -> String {
        let mut url = Url::parse(&format!(
            "https://{}.r2.cloudflarestorage.com/{BUCKET}/faststore-transfer-test/{}/latest",
            "a".repeat(32),
            sha256(account.as_bytes())
        ))
        .unwrap();
        url.query_pairs_mut().extend_pairs([
            ("X-Amz-Expires", "300"),
            ("X-Amz-Date", "20261130T183100Z"),
            ("X-Amz-Algorithm", "AWS4-HMAC-SHA256"),
            (
                "X-Amz-Credential",
                &format!("{}/20261130/auto/s3/aws4_request", "b".repeat(32)),
            ),
            ("X-Amz-Signature", &"c".repeat(64)),
            (
                "X-Amz-SignedHeaders",
                if upload {
                    "content-length;content-type;host;x-amz-content-sha256;x-amz-meta-sha256"
                } else {
                    "host"
                },
            ),
        ]);
        url.into()
    }

    #[test]
    fn only_accepts_the_expected_test_slot_and_signed_headers() {
        let get = url("account-a", false);
        let put = url("account-a", true);
        assert!(validate_target(&get, "account-a", false).is_some());
        assert!(validate_target(&put, "account-a", true).is_some());
        assert!(validate_target(&get, "account-a", true).is_none());
        assert!(validate_target(&put, "account-b", true).is_none());
        for wrong in [
            get.replace("https:", "http:"),
            get.replace("cloudflarestorage.com", "example.com"),
            get.replace("/latest", "/different"),
            get.replace(BUCKET, "backups"),
            get.replace("Expires=300", "Expires=301"),
            format!("{get}&uploadId=anything"),
            format!("{get}&X-Amz-Expires=300"),
            format!("{get}#fragment"),
        ] {
            assert!(validate_target(&wrong, "account-a", false).is_none());
        }
    }

    #[test]
    fn requires_complete_length_and_matching_digest() {
        let digest = sha256(b"hello");
        let mut good = DownloadIntegrity::new(Some(5), Some(&digest)).unwrap();
        good.accept(b"he").unwrap();
        good.accept(b"llo").unwrap();
        assert_eq!(good.finish(), Ok((5, digest.clone())));
        let mut bad = DownloadIntegrity::new(Some(5), Some(&digest)).unwrap();
        assert_eq!(bad.accept(b"larger"), Err(TransferError::Integrity));
        bad.accept(b"bad!!").unwrap();
        assert_eq!(bad.finish(), Err(TransferError::Integrity));
        let mut truncated = DownloadIntegrity::new(Some(5), Some(&digest)).unwrap();
        truncated.accept(b"hell").unwrap();
        assert_eq!(truncated.finish(), Err(TransferError::Integrity));
        assert!(DownloadIntegrity::new(Some(MAX_BYTES + 1), Some(&digest)).is_err());
        assert!(DownloadIntegrity::new(Some(5), None).is_err());
    }

    #[test]
    fn bounds_source_and_never_overwrites_the_download_target() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("fixture");
        std::fs::write(&source, b"synthetic").unwrap();
        assert_eq!(
            upload_snapshot(&source).unwrap(),
            (b"synthetic".to_vec(), sha256(b"synthetic"))
        );
        assert_eq!(upload_snapshot(dir.path()), Err(TransferError::BadFile));
        let large = dir.path().join("large");
        std::fs::File::create(&large)
            .unwrap()
            .set_len(MAX_BYTES + 1)
            .unwrap();
        assert_eq!(upload_snapshot(&large), Err(TransferError::BadFile));
        let target = dir.path().join("result");
        let temp = stage_download(&target).unwrap().into_temp_path();
        std::fs::write(&target, b"keep").unwrap();
        assert!(matches!(
            stage_download(&target),
            Err(TransferError::DestinationExists)
        ));
        let error = temp.persist_noclobber(&target).unwrap_err();
        assert_eq!(save_error(&error.error), TransferError::DestinationExists);
        assert_eq!(std::fs::read(target).unwrap(), b"keep");
    }
}
