//! Verify the actual Drive repository tree from the desktop, without a rental.
use std::time::{Duration, Instant};

use serde::Deserialize;
use serde_json::json;

use super::{rclone_adapter::to_input, shared_storage_manager::SharedStorageManager};
use crate::{
    errors::{AppError, AppResult},
    models::application_bundle::{SharedStorageTestResult, StorageCredential, StorageProvider},
    services::app_context::AppContext,
};

const FOLDER: &str = "application/vnd.google-apps.folder";
const REQUIRED: &[&str] = &[
    "bundles",
    "packs",
    "catalog",
    "catalog/commits",
    "checkpoints",
];

#[derive(Deserialize)]
struct Folder {
    id: String,
}

#[derive(Deserialize)]
struct Listing {
    files: Vec<Folder>,
    #[serde(rename = "nextPageToken")]
    next_page: Option<String>,
}

fn segments(path: &str) -> AppResult<Vec<&str>> {
    let parts: Vec<_> = path.split('/').collect();
    if parts.iter().any(|p| {
        p.is_empty() || matches!(*p, "." | "..") || p.chars().any(|c| c.is_control() || c == '\\')
    }) {
        return Err(AppError::InvalidInput(
            "Choose a named Google Drive destination folder.".into(),
        ));
    }
    Ok(parts)
}

fn escape(value: &str) -> String {
    value.replace('\\', "\\\\").replace('\'', "\\'")
}

async fn folder(
    client: &reqwest::Client,
    token: &str,
    parent: &str,
    name: &str,
    create: bool,
) -> AppResult<String> {
    let query = format!(
        "'{}' in parents and name = '{}' and mimeType = '{}' and trashed = false",
        escape(parent),
        escape(name),
        FOLDER
    );
    let response = client
        .get("https://www.googleapis.com/drive/v3/files")
        .bearer_auth(token)
        .query(&[
            ("q", query.as_str()),
            ("pageSize", "2"),
            ("fields", "files(id),nextPageToken"),
        ])
        .send()
        .await
        .map_err(|_| AppError::Command("Google Drive folder check failed.".into()))?;
    if !response.status().is_success() {
        return Err(AppError::Command(format!(
            "Google Drive folder check returned HTTP {}.",
            response.status()
        )));
    }
    let listing: Listing = response
        .json()
        .await
        .map_err(|_| AppError::Serialization("Invalid Google Drive folder response.".into()))?;
    match (listing.files.as_slice(), listing.next_page) {
        ([found], None) => Ok(found.id.clone()),
        ([], None) if create => {
            let response = client.post("https://www.googleapis.com/drive/v3/files")
                .bearer_auth(token).query(&[("fields", "id")])
                .json(&json!({"name": name, "mimeType": FOLDER, "parents": [parent]}))
                .send().await.map_err(|_| AppError::Command("Google Drive folder creation failed.".into()))?;
            if !response.status().is_success() {
                return Err(AppError::Command(format!("Google Drive folder creation returned HTTP {}.", response.status())));
            }
            let created: Folder = response.json().await
                .map_err(|_| AppError::Serialization("Invalid Google Drive folder response.".into()))?;
            Ok(created.id)
        }
        ([], None) => Err(AppError::InvalidInput(format!("Google Drive destination folder '{name}' is missing. Create or verify the storage destination in Settings."))),
        _ => Err(AppError::InvalidInput(format!("More than one Google Drive folder is named '{name}' in this destination. Choose an unambiguous folder."))),
    }
}

pub(crate) async fn verify(
    context: &AppContext,
    profile_id: Option<&str>,
    create: bool,
) -> AppResult<SharedStorageTestResult> {
    static SETUP: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
    let _guard = SETUP.lock().await;
    let started = Instant::now();
    let active = SharedStorageManager::resolve_profile(context, profile_id).await?;
    if active.profile.provider != StorageProvider::GoogleDrive {
        return Err(AppError::InvalidInput(
            "Expected a Google Drive profile.".into(),
        ));
    }
    let StorageCredential::OAuth2 { access_token, .. } = &active.credentials else {
        return Err(AppError::Authentication);
    };
    let input = to_input(
        &active.profile.provider,
        &active.credentials,
        &active.provider_fields,
        active.profile.bucket.as_deref(),
        active.profile.prefix.as_deref(),
        &active.remote_name,
    )?;
    let epoch = context
        .storage_catalog_epoch
        .load(std::sync::atomic::Ordering::SeqCst);
    let root = noland_rclone_adapter::default_storage_root(&input)
        .map_err(|e| AppError::InvalidInput(e.to_string()))?
        .root;
    let client = reqwest::Client::builder()
        .https_only(true)
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(Duration::from_secs(10))
        .timeout(Duration::from_secs(20))
        .build()
        .map_err(|_| AppError::Command("Could not start Google Drive verification.".into()))?;
    let result = tokio::time::timeout(Duration::from_secs(120), async {
        let mut parent = "root".to_owned();
        for name in segments(&root)? {
            parent = folder(&client, access_token, &parent, name, create).await?;
        }
        for path in REQUIRED {
            let mut id = parent.clone();
            for name in segments(path)? {
                id = folder(&client, access_token, &id, name, create).await?;
            }
        }
        Ok::<_, AppError>(())
    })
    .await
    .unwrap_or_else(|_| {
        Err(AppError::Timeout(
            "Google Drive folder verification timed out.".into(),
        ))
    });
    let verified = result.is_ok();
    // A concurrent account/destination change must never inherit this result.
    let mut matched = false;
    let updated = context
        .update_state(|state| {
            if context
                .storage_catalog_epoch
                .load(std::sync::atomic::Ordering::SeqCst)
                != epoch
            {
                return;
            }
            if let Some(reference) = state.shared_storage_profiles.iter_mut().find(|p| {
                p.id == active.profile.id
                    && p.provider.as_ref() == Some(&StorageProvider::GoogleDrive)
                    && p.bucket == active.profile.bucket
                    && p.prefix == active.profile.prefix
            }) {
                if state
                    .shared_storage_credentials
                    .profiles
                    .get(&reference.id)
                    .is_some_and(|saved| {
                        saved.provider_fields == active.provider_fields
                            && serde_json::to_value(&saved.credentials).ok()
                                == serde_json::to_value(&active.credentials).ok()
                    })
                {
                    matched = true;
                    reference.destination_ready = verified;
                }
            }
        })
        .await?;
    if !matched
        || context
            .storage_catalog_epoch
            .load(std::sync::atomic::Ordering::SeqCst)
            != epoch
        || !updated.shared_storage_profiles.iter().any(|p| {
            p.id == active.profile.id
                && p.prefix == active.profile.prefix
                && p.destination_ready == verified
        })
    {
        return Err(AppError::Cancelled);
    }
    Ok(SharedStorageTestResult {
        authenticated: verified,
        can_list: verified,
        can_read: verified,
        // Folder presence does not claim to have tested writing/deleting objects.
        can_write: false,
        can_delete_test_object: false,
        repository_accessible: verified,
        latency_ms: Some(started.elapsed().as_millis() as u64),
        error: result.err().map(|e| e.to_string()),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn folder_paths_are_exact_and_queries_escape_names() {
        assert_eq!(
            segments("No Land/backups").unwrap(),
            vec!["No Land", "backups"]
        );
        for path in ["", "/", "../backup", "a//b", "a/./b", "a\\b"] {
            assert!(segments(path).is_err());
        }
        assert_eq!(escape("Sam's"), "Sam\\'s");
    }
}
