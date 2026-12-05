use super::{json, send};
use reqwest::header::{HeaderValue, AUTHORIZATION};
use reqwest::{Client, RequestBuilder, Url};
use serde::Deserialize;

const AUTHORIZE_URL: &str = "https://api.backblazeb2.com/b2api/v4/b2_authorize_account";
const INVALID_TOKEN: &str = "Backblaze B2 returned an invalid authorization token.";

pub(super) async fn list(
    client: &Client,
    key_id: &str,
    application_key: &str,
    bucket: &str,
    prefix: &str,
) -> Result<(), &'static str> {
    let account: AuthorizedAccount = json(
        client
            .get(AUTHORIZE_URL)
            .basic_auth(key_id, Some(application_key)),
    )
    .await?;
    let storage = account.api_info.storage_api;
    let origin = trusted_api_origin(&storage.api_url)?;
    let mut token =
        HeaderValue::from_str(&account.authorization_token).map_err(|_| INVALID_TOKEN)?;
    if token.is_empty() {
        return Err(INVALID_TOKEN);
    }
    token.set_sensitive(true);

    let bucket_id = match storage.allowed.buckets.restricted_id(bucket)? {
        Some(id) => id.to_owned(),
        None => {
            // B2's bucket listing is read-only even though it uses POST.
            let listed: BucketList = json(
                post(client, &origin, &token, "/b2api/v4/b2_list_buckets").json(
                    &serde_json::json!({
                        "accountId": account.account_id,
                        "bucketName": bucket,
                    }),
                ),
            )
            .await?;
            listed.exact_id(bucket)?
        }
    };

    send(list_file_names_request(
        client, &origin, &token, &bucket_id, prefix,
    ))
    .await
    .map(|_| ())
}

fn trusted_api_origin(raw: &str) -> Result<Url, &'static str> {
    const INVALID_ORIGIN: &str = "Backblaze B2 returned an untrusted API origin.";
    let (scheme, authority) = raw.split_once("://").ok_or(INVALID_ORIGIN)?;
    let authority = authority.strip_suffix('/').unwrap_or(authority);
    let origin = Url::parse(raw).map_err(|_| INVALID_ORIGIN)?;
    let host = origin.domain().ok_or(INVALID_ORIGIN)?;

    // Compare the raw authority too: URL parsing can normalize away empty userinfo,
    // default ports, and dot segments.
    if !scheme.eq_ignore_ascii_case("https")
        || !authority.eq_ignore_ascii_case(host)
        || !host.ends_with(".backblazeb2.com")
        || host.split('.').any(|label| {
            label.is_empty()
                || label.starts_with('-')
                || label.ends_with('-')
                || !label
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'-')
        })
    {
        return Err(INVALID_ORIGIN);
    }
    Ok(origin)
}

fn post(client: &Client, origin: &Url, token: &HeaderValue, path: &str) -> RequestBuilder {
    let mut url = origin.clone();
    url.set_path(path);
    client.post(url).header(AUTHORIZATION, token.clone())
}

fn list_file_names_request(
    client: &Client,
    origin: &Url,
    token: &HeaderValue,
    bucket_id: &str,
    prefix: &str,
) -> RequestBuilder {
    post(client, origin, token, "/b2api/v4/b2_list_file_names").json(&serde_json::json!({
        "bucketId": bucket_id,
        "maxFileCount": 1,
        "prefix": prefix,
    }))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct AuthorizedAccount {
    account_id: String,
    authorization_token: String,
    api_info: ApiInfo,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ApiInfo {
    storage_api: StorageApi,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct StorageApi {
    api_url: String,
    allowed: Allowed,
}

#[derive(Deserialize)]
struct Allowed {
    buckets: AllowedBuckets,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum AllowedBuckets {
    Listed(Vec<AllowedBucket>),
    Unrestricted,
}

impl AllowedBuckets {
    fn restricted_id(&self, name: &str) -> Result<Option<&str>, &'static str> {
        match self {
            Self::Listed(buckets) if !buckets.is_empty() => buckets
                .iter()
                .find(|bucket| {
                    bucket
                        .name
                        .as_ref()
                        .is_some_and(|saved| saved.eq_ignore_ascii_case(name))
                        && !bucket.id.is_empty()
                })
                .map(|bucket| Some(bucket.id.as_str()))
                .ok_or("The Backblaze B2 key does not allow access to the saved bucket."),
            Self::Listed(_) | Self::Unrestricted => Ok(None),
        }
    }
}

#[derive(Deserialize)]
struct AllowedBucket {
    id: String,
    name: Option<String>,
}

#[derive(Deserialize)]
struct BucketList {
    buckets: Vec<ListedBucket>,
}

impl BucketList {
    fn exact_id(self, name: &str) -> Result<String, &'static str> {
        self.buckets
            .into_iter()
            .find(|bucket| {
                bucket.bucket_name.eq_ignore_ascii_case(name) && !bucket.bucket_id.is_empty()
            })
            .map(|bucket| bucket.bucket_id)
            .ok_or("Backblaze B2 did not return the saved bucket.")
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ListedBucket {
    bucket_id: String,
    bucket_name: String,
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{json, Value};

    #[test]
    fn requires_a_clean_backblaze_https_origin() {
        for raw in [
            "https://api001.backblazeb2.com",
            "https://API002.backblazeb2.com/",
        ] {
            assert!(trusted_api_origin(raw).is_ok(), "rejected {raw}");
        }
        for raw in [
            "http://api001.backblazeb2.com",
            "https://backblazeb2.com",
            "https://notbackblazeb2.com",
            "https://api001.backblazeb2.com.example.test",
            "https://api..backblazeb2.com",
            "https://api001.backblazeb2.com@example.test",
            "https://@api001.backblazeb2.com",
            "https://user@api001.backblazeb2.com",
            "https://api001.backblazeb2.com:443",
            "https://api001.backblazeb2.com:8443",
            "https://api001.backblazeb2.com/path/..",
            "https://api001.backblazeb2.com/path",
            "https://api001.backblazeb2.com/?q=x",
            "https://api001.backblazeb2.com/#fragment",
        ] {
            assert!(trusted_api_origin(raw).is_err(), "accepted {raw}");
        }
    }

    fn authorized_buckets(buckets: Value) -> AllowedBuckets {
        let account: AuthorizedAccount = serde_json::from_value(json!({
            "accountId": "test-account",
            "authorizationToken": "test-token",
            "apiInfo": {
                "storageApi": {
                    "apiUrl": "https://api001.backblazeb2.com",
                    "allowed": { "buckets": buckets, "capabilities": ["listFiles"], "namePrefix": null }
                }
            }
        }))
        .unwrap();
        account.api_info.storage_api.allowed.buckets
    }

    #[test]
    fn restricted_keys_require_an_exact_live_bucket_name() {
        let buckets = authorized_buckets(json!([
            { "id": "deleted-id", "name": null },
            { "id": "other-id", "name": "saved-extra" },
            { "id": "saved-id", "name": "saved" },
        ]));
        assert_eq!(buckets.restricted_id("saved"), Ok(Some("saved-id")));
        assert_eq!(buckets.restricted_id("SAVED"), Ok(Some("saved-id")));
        assert!(buckets.restricted_id("missing").is_err());
    }

    #[test]
    fn unrestricted_keys_resolve_the_exact_name_from_list_buckets() {
        for unrestricted in [Value::Null, json!([])] {
            assert_eq!(
                authorized_buckets(unrestricted).restricted_id("saved"),
                Ok(None)
            );
        }
        let listed: BucketList = serde_json::from_value(json!({
            "buckets": [
                { "bucketId": "other-id", "bucketName": "saved-extra" },
                { "bucketId": "saved-id", "bucketName": "saved" }
            ]
        }))
        .unwrap();
        assert_eq!(listed.exact_id("saved").as_deref(), Ok("saved-id"));
    }

    #[test]
    fn file_listing_requests_one_name_at_the_exact_prefix() {
        let client = Client::builder().no_proxy().build().unwrap();
        let origin = trusted_api_origin("https://api001.backblazeb2.com").unwrap();
        let token = HeaderValue::from_static("test-token");
        for prefix in ["snapshots/with space +?/", ""] {
            let request = list_file_names_request(&client, &origin, &token, "saved-id", prefix)
                .build()
                .unwrap();
            assert_eq!(request.method(), &reqwest::Method::POST);
            assert_eq!(
                request.url().as_str(),
                "https://api001.backblazeb2.com/b2api/v4/b2_list_file_names"
            );
            assert_eq!(request.headers().get(AUTHORIZATION), Some(&token));
            let body = request.body().and_then(reqwest::Body::as_bytes).unwrap();
            assert_eq!(
                serde_json::from_slice::<Value>(body).unwrap(),
                json!({ "bucketId": "saved-id", "maxFileCount": 1, "prefix": prefix })
            );
        }
    }
}
