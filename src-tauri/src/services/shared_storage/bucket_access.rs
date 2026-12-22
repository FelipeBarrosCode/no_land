//! The settings preview lists at most one entry directly from the desktop.
//! It never sends credentials to a VM or changes the backup-readiness record.

mod b2;
mod cloud_services;
mod s3;

use std::time::Duration;

use reqwest::{Client, RequestBuilder, Response, StatusCode};
use serde::de::DeserializeOwned;

use crate::{
    models::application_bundle::{StorageCredential, StorageProvider},
    services::app_context::AppContext,
};

use super::rclone_adapter::{map_provider, to_input};
use super::shared_storage_manager::ActiveSharedStorageProfile;
use crate::models::application_bundle::SharedStorageTestResult;

pub(crate) async fn test_faststore(
    mut active: ActiveSharedStorageProfile,
) -> SharedStorageTestResult {
    let start = std::time::Instant::now();
    let result = tokio::time::timeout(Duration::from_secs(12), async {
        super::faststore::authorize(&mut active, true)
            .await
            .map_err(|_| "FastStore read authorization failed. Sign in again and retry.")?;
        let bucket = active
            .profile
            .bucket
            .as_deref()
            .ok_or("Missing FastStore bucket.")?;
        let input = to_input(
            &active.profile.provider,
            &active.credentials,
            &active.provider_fields,
            Some(bucket),
            None,
            "bucket_access",
        )
        .map_err(|_| "Invalid FastStore settings.")?;
        s3::list(&listing_client()?, &input, bucket, "").await
    })
    .await
    .unwrap_or(Err("The FastStore list request timed out."));
    listing_result(result, start.elapsed())
}

fn listing_result(result: Result<(), &'static str>, elapsed: Duration) -> SharedStorageTestResult {
    SharedStorageTestResult {
        authenticated: result.is_ok(),
        can_list: result.is_ok(),
        repository_accessible: result.is_ok(),
        can_read: false,
        can_write: false,
        can_delete_test_object: false,
        latency_ms: Some(elapsed.as_millis() as u64),
        error: result.err().map(String::from),
    }
}

fn listing_client() -> Result<Client, &'static str> {
    Client::builder()
        .https_only(true)
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .retry(reqwest::retry::never())
        .connect_timeout(Duration::from_secs(3))
        .timeout(Duration::from_secs(6))
        .build()
        .map_err(|_| "Could not start the automatic bucket access check.")
}

pub(crate) async fn check(context: &AppContext, profile_id: &str) -> Result<(), &'static str> {
    let state = context.load_state().await;
    let profile = state
        .shared_storage_profiles
        .iter()
        .find(|profile| profile.active)
        .or_else(|| state.shared_storage_profiles.first())
        .filter(|profile| profile.id == profile_id)
        .ok_or("The active storage profile changed before the access check could start.")?;
    let provider = profile.provider.as_ref().ok_or(
        "This profile is missing provider settings. Reconnect it to check access automatically.",
    )?;
    let bucket = profile
        .bucket
        .as_deref()
        .filter(|name| {
            !name.is_empty()
                && !matches!(*name, "." | "..")
                && !name.chars().any(|ch| {
                    ch.is_whitespace() || ch.is_control() || matches!(ch, '/' | '\\' | ':')
                })
        })
        .ok_or("Save an explicit bucket or container before checking access.")?;
    let prefix = listing_prefix(profile.prefix.as_deref())?;
    let mut saved = state
        .shared_storage_credentials
        .profiles
        .get(profile_id)
        .cloned()
        .ok_or("The saved storage credentials are unavailable. Reconnect the provider.")?;
    let client = listing_client()?;

    tokio::time::timeout(Duration::from_secs(12), async {
        if *provider == StorageProvider::FastStore {
            let mut active =
                super::shared_storage_manager::SharedStorageManager::profile_from_state(
                    &state,
                    Some(profile_id),
                )
                .map_err(|_| "The FastStore repository profile is unavailable.")?;
            super::faststore::authorize(&mut active, true)
                .await
                .map_err(|_| {
                    "FastStore authorization failed. Reconnect the account and repository."
                })?;
            saved.credentials = active.credentials;
            saved.provider_fields = active.provider_fields;
        }
        match (provider, &saved.credentials) {
            (
                StorageProvider::BackblazeB2,
                StorageCredential::BackblazeB2 {
                    key_id,
                    application_key,
                },
            ) => b2::list(&client, key_id, application_key, bucket, &prefix).await,
            (
                StorageProvider::AzureBlob,
                StorageCredential::UsernamePassword { username, password },
            ) => cloud_services::list_azure(&client, username, password, bucket, &prefix).await,
            (StorageProvider::GoogleCloudStorage, StorageCredential::ServiceAccount { json }) => {
                cloud_services::list_gcs(&client, json, bucket, &prefix).await
            }
            (_, StorageCredential::S3 { .. })
                if map_provider(provider).is_ok_and(|kind| kind.backend_type() == "s3") =>
            {
                let input = to_input(
                    provider,
                    &saved.credentials,
                    &saved.provider_fields,
                    Some(bucket),
                    None,
                    "bucket_access",
                )
                .map_err(|_| "The saved S3 provider settings are invalid.")?;
                s3::list(&client, &input, bucket, &prefix).await
            }
            _ => Err("Automatic listing is not available for this storage profile."),
        }
    })
    .await
    .map_err(|_| "The automatic bucket access check timed out.")?
}

fn listing_prefix(raw: Option<&str>) -> Result<String, &'static str> {
    let prefix = raw.unwrap_or_default().trim_matches('/');
    if prefix.is_empty() {
        return Ok(String::new());
    }
    if prefix.chars().any(|ch| ch.is_control() || ch == '\\')
        || prefix
            .split('/')
            .any(|part| matches!(part, "" | "." | ".."))
    {
        return Err("Use a bucket prefix without empty segments, dot segments, or backslashes.");
    }
    Ok(format!("{prefix}/"))
}

async fn send(request: RequestBuilder) -> Result<Response, &'static str> {
    let response = request.send().await.map_err(|error| {
        if error.is_timeout() {
            "The storage provider did not respond in time."
        } else {
            "Could not reach the storage provider securely from this computer."
        }
    })?;
    match response.status() {
        StatusCode::OK => Ok(response),
        StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN => {
            Err("Access was denied. Check the saved credentials and list permission for the destination.")
        }
        StatusCode::NOT_FOUND => Err("The provider reported that the saved bucket or container was not found."),
        StatusCode::TOO_MANY_REQUESTS => Err("The provider rate limited the access check."),
        status if status.is_redirection() => Err("The provider redirected the check. Verify the endpoint or region."),
        _ => Err("The storage provider rejected the check. Verify the saved destination and provider settings."),
    }
}

async fn response_body(mut response: Response) -> Result<Vec<u8>, &'static str> {
    const LIMIT: usize = 128 * 1024;
    let mut bytes = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|_| "Could not read the provider response.")?
    {
        if chunk.len() > LIMIT - bytes.len() {
            return Err("The provider access-check response exceeded the size limit.");
        }
        bytes.extend_from_slice(&chunk);
    }
    Ok(bytes)
}

async fn json<T: DeserializeOwned>(request: RequestBuilder) -> Result<T, &'static str> {
    let body = response_body(send(request).await?).await?;
    serde_json::from_slice(&body).map_err(|_| "The provider sent an invalid access-check response.")
}

#[cfg(test)]
mod tests {
    use super::listing_prefix;

    #[test]
    fn faststore_listing_does_not_claim_write_or_object_read_access() {
        let ok = super::listing_result(Ok(()), std::time::Duration::ZERO);
        assert!(ok.can_list && ok.authenticated && ok.repository_accessible);
        assert!(!ok.can_read && !ok.can_write && !ok.can_delete_test_object);
        let denied = super::listing_result(Err("denied"), std::time::Duration::ZERO);
        assert!(!denied.can_list && !denied.repository_accessible && !denied.authenticated);
        assert_eq!(denied.error.as_deref(), Some("denied"));
    }

    #[test]
    fn listing_stays_inside_the_saved_prefix() {
        assert_eq!(listing_prefix(None), Ok(String::new()));
        assert_eq!(
            listing_prefix(Some("/repos/my games/")),
            Ok("repos/my games/".into())
        );
        for invalid in [
            "repos/../elsewhere",
            "repos/./packs",
            "repos//packs",
            "repos\\packs",
            "repos\n",
        ] {
            assert!(listing_prefix(Some(invalid)).is_err());
        }
    }
}
