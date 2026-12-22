use super::super::faststore_envelope as keys;
use super::*;
use crate::services::secure_store;
use keys::{KeyVault, MasterKey};
use serde_json::{json, Value};
use std::sync::Mutex;
use zeroize::Zeroizing;

const SERVICE: &str = "noland-connect.faststore.staging.repositories";
struct Vault(String);
impl KeyVault for Vault {
    fn load(&self, _: &keys::Repository) -> Result<Option<MasterKey>, keys::Error> {
        let raw = secure_store::get(SERVICE, &self.0).map_err(|_| keys::Error::VaultUnavailable)?;
        raw.map(|v| {
            decode(v)
                .map(|b| MasterKey::from_vault_bytes(&b))
                .map_err(|_| keys::Error::VaultUnavailable)
        })
        .transpose()
    }
    fn store(&mut self, repo: &keys::Repository, key: &MasterKey) -> Result<(), keys::Error> {
        if self.load(repo)?.is_none() {
            let value = key.with_local_bytes(|b| Zeroizing::new(hex::encode(b)));
            secure_store::put(SERVICE, &self.0, &value)
                .map_err(|_| keys::Error::VaultUnavailable)?;
        }
        let stored = self.load(repo)?.ok_or(keys::Error::VaultUnavailable)?;
        if !stored.with_local_bytes(|a| key.with_local_bytes(|b| a == b)) {
            return Err(keys::Error::CommitMismatch);
        }
        Ok(())
    }
}
fn missing() -> AppError {
    AppError::State(
        "Enable FastStore backups in Cloud Storage and verify your recovery code.".into(),
    )
}
fn decode(raw: String) -> AppResult<[u8; 32]> {
    let mut bytes = [0; 32];
    hex::decode_to_slice(Zeroizing::new(raw).as_bytes(), &mut bytes).map_err(|_| missing())?;
    Ok(bytes)
}
pub(crate) fn local_key(id: &str) -> AppResult<[u8; 32]> {
    decode(secure_store::get(SERVICE, id)?.ok_or_else(missing)?)
}
pub(super) fn field<'a>(active: &'a ActiveSharedStorageProfile, k: &str) -> AppResult<&'a str> {
    active
        .provider_fields
        .get(k)
        .map(String::as_str)
        .ok_or_else(missing)
}
fn repo(active: &ActiveSharedStorageProfile) -> AppResult<keys::Repository> {
    keys::Repository::new(
        field(active, "faststore_bucket_id")?,
        field(active, "faststore_generation")?
            .parse()
            .map_err(|_| missing())?,
    )
    .map_err(|_| missing())
}
pub(super) async fn request(
    active: &ActiveSharedStorageProfile,
    req: RepositoryRequest,
) -> AppResult<reqwest::Response> {
    quicksave_account::repository_request(
        field(active, "faststore_user_id")?,
        field(active, "faststore_device_id")?,
        req,
    )
    .await
}
async fn envelope(active: &ActiveSharedStorageProfile) -> AppResult<Option<keys::Envelope>> {
    let response = request(active, RepositoryRequest::Envelope).await?;
    if response.status() == 404 {
        let p: Value = quicksave_account::read_json(response, "envelope status").await?;
        if p["status"] == 404
            && p["code"] == "NOT_FOUND"
            && p["type"] == "about:blank"
            && p["requestId"].is_string()
        {
            return Ok(None);
        }
        return Err(missing());
    }
    Ok(Some(
        quicksave_account::read_json(response, "key envelope").await?,
    ))
}
pub(super) async fn verify(active: &ActiveSharedStorageProfile) -> AppResult<()> {
    let key = MasterKey::from_vault_bytes(&local_key(&active.profile.id)?);
    if !envelope(active)
        .await?
        .ok_or_else(missing)?
        .matches(&repo(active)?, &key)
    {
        return Err(missing());
    }
    Ok(())
}
struct Pending {
    profile: String,
    draft: Option<keys::DraftWrite>,
    at: std::time::Instant,
}
static PENDING: Mutex<Option<Pending>> = Mutex::new(None);
async fn profile(context: &AppContext, id: &str) -> AppResult<ActiveSharedStorageProfile> {
    let state = context.state.read().await;
    let active = super::super::shared_storage_manager::SharedStorageManager::profile_from_state(
        &state,
        Some(id),
    )?;
    if active.profile.provider != StorageProvider::FastStore {
        return Err(missing());
    }
    Ok(active)
}
async fn ready(active: &ActiveSharedStorageProfile) -> AppResult<bool> {
    let status: Value = quicksave_account::read_json(
        request(active, RepositoryRequest::Storage).await?,
        "backup access",
    )
    .await?;
    let r = repo(active)?;
    if status["config"]["bucketId"] != r.bucket_id()
        || status["config"]["generation"] != r.generation()
        || status["config"]["capabilities"]["multipart"] != true
        || status["access"]["canRead"] != true
        || status["access"]["canList"] != true
        || status["status"] != "ready"
        || status["lifecycle"]["state"] != "active"
        || status["lifecycle"]["deletionInProgress"] != false
        || status["config"]["localUploadsEnabled"] != true
        || status["config"]["capabilities"]["cleanup"] != true
    {
        return Err(AppError::State("FastStore has not authorized uploads for this repository. Check quota and storage status.".into()));
    }
    // canUpload requires the envelope that first-time setup is about to create.
    let fresh = status["usage"]["observedAt"]
        .as_str()
        .and_then(|s| chrono::DateTime::parse_from_rfc3339(s).ok())
        .is_some_and(|at| (0..300).contains(&(chrono::Utc::now().timestamp() - at.timestamp())));
    Ok(fresh
        && status["usage"]["accountingStatus"] == "observed"
        && status["usage"]["completedBytesKnown"] == true
        && status["usage"]["remainingBytes"].as_u64().unwrap_or(0) > 0
        && status["access"]["canUpload"] == false
        && status["usage"]["pendingEstimateBytes"].is_null()
        && status["usage"]["completedBytes"] == 0
        && status["usage"]["incompleteMultipartBytes"] == 0
        && status["usage"]["remainingBytes"] == status["usage"]["entitledBytes"])
}
pub(crate) async fn begin(
    context: &AppContext,
    id: String,
) -> AppResult<Value> {
    require_available()?;
    *PENDING.lock().map_err(|_| missing())? = None;
    let prior = profile(context, &id).await?;
    let account = quicksave_account::status().await?.ok_or_else(missing)?;
    if account.id != field(&prior, "faststore_user_id")? {
        return Err(missing());
    }
    if connect(context).await?.id != id {
        return Err(missing());
    }
    let active = profile(context, &id).await?;
    let empty = ready(&active).await?;
    let r = repo(&active)?;
    let existing = Vault(id.clone()).load(&r).map_err(|_| missing())?;
    let draft = match (envelope(&active).await?, existing) {
        (Some(e), Some(k)) if e.matches(&r, &k) => return Ok(json!({"ready":true})),
        (Some(_), None) => None,
        (None, None) if empty => Some(keys::enrollment(r).map_err(|_| missing())?),
        _ => return Err(missing()),
    };
    let view = draft
        .as_ref()
        .map(|d| d.with_local_code(|code| json!({"code":code})))
        .unwrap_or(json!({"recover":true}));
    *PENDING.lock().map_err(|_| missing())? = Some(Pending {
        profile: id,
        draft,
        at: std::time::Instant::now(),
    });
    Ok(view)
}
pub(crate) async fn finish(context: &AppContext, id: String, code: String) -> AppResult<()> {
    require_available()?;
    let code = Zeroizing::new(code);
    let secret = keys::RecoverySecret::from_code(code.trim()).map_err(|_| missing())?;
    let pending = PENDING
        .lock()
        .map_err(|_| missing())?
        .take()
        .ok_or_else(missing)?;
    if pending.profile != id || pending.at.elapsed() > Duration::from_secs(600) {
        return Err(missing());
    }
    let active = profile(context, &id).await?;
    let empty = ready(&active).await?;
    let r = repo(&active)?;
    let mut vault = Vault(id);
    match (pending.draft, envelope(&active).await?) {
        (Some(draft), None) if empty => {
            let write = draft.confirm(&secret).map_err(|_| missing())?;
            let response = request(
                &active,
                RepositoryRequest::Enroll(
                    write.idempotency_key().into(),
                    write.body().map_err(|_| missing())?,
                ),
            )
            .await?;
            let committed = quicksave_account::read_json(response, "key enrollment").await?;
            write
                .accept(&committed, &secret, &mut vault)
                .map_err(|_| missing())?;
        }
        (None, Some(e)) => {
            let key = keys::recover(&r, &e, &secret).map_err(|_| missing())?;
            vault.store(&r, &key).map_err(|_| missing())?;
        }
        _ => return Err(missing()),
    }
    verify(&active).await
}
