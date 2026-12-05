use base64::{
    engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD},
    Engine as _,
};
use chrono::Utc;
use hmac::{Hmac, Mac};
use rand_core::OsRng;
use reqwest::{
    header::{HeaderValue, AUTHORIZATION},
    Client, RequestBuilder, Url,
};
use rsa::{
    pkcs1::DecodeRsaPrivateKey,
    pkcs1v15::SigningKey,
    pkcs8::DecodePrivateKey,
    signature::{RandomizedSigner, SignatureEncoding},
    RsaPrivateKey,
};
use serde::Deserialize;
use sha2::Sha256;

use super::{json, send};

const AZURE_VERSION: &str = "2023-05-03";
const AZURE_INVALID_KEY: &str = "The Azure Blob account key must be valid base64.";
const GCS_TOKEN_ENDPOINT: &str = "https://oauth2.googleapis.com/token";
const GCS_READ_ONLY_SCOPE: &str = "https://www.googleapis.com/auth/devstorage.read_only";
const GCS_JWT_GRANT: &str = "urn:ietf:params:oauth:grant-type:jwt-bearer";
const GCS_ASSERTION_LIFETIME_SECS: i64 = 300;
const GCS_MAX_TOKEN_LIFETIME_SECS: u64 = 3600;
const GCS_INVALID_CREDENTIALS: &str =
    "Use a Google Cloud service account JSON key for the standard Google OAuth endpoint.";
const GCS_INVALID_PRIVATE_KEY: &str =
    "The Google Cloud service account key must contain a valid RSA private key in PEM format.";

pub(super) async fn list_azure(
    client: &Client,
    account: &str,
    account_key: &str,
    container: &str,
    prefix: &str,
) -> Result<(), &'static str> {
    let date = Utc::now().format("%a, %d %b %Y %H:%M:%S GMT").to_string();
    send(azure_list_request(
        client,
        account,
        account_key,
        container,
        prefix,
        &date,
    )?)
    .await
    .map(|_| ())
}

fn azure_list_request(
    client: &Client,
    account: &str,
    account_key: &str,
    container: &str,
    prefix: &str,
    date: &str,
) -> Result<RequestBuilder, &'static str> {
    if !(3..=24).contains(&account.len()) || !account.bytes().all(lower_alphanumeric) {
        return Err(
            "The Azure Storage account name must contain 3–24 lowercase letters or digits.",
        );
    }
    // Azure's system containers can start with '$'; all containers are one path segment.
    let name = container.strip_prefix('$').unwrap_or(container);
    if !(3..=63).contains(&container.len())
        || !name
            .split('-')
            .all(|part| !part.is_empty() && part.bytes().all(lower_alphanumeric))
    {
        return Err("The Azure Blob container name is invalid.");
    }
    if prefix.bytes().any(|byte| matches!(byte, b'\r' | b'\n')) {
        return Err("The Azure Blob prefix must not contain line breaks.");
    }

    let key = STANDARD
        .decode(account_key.trim())
        .map_err(|_| AZURE_INVALID_KEY)?;
    if key.is_empty() {
        return Err(AZURE_INVALID_KEY);
    }
    let mut url = Url::parse(&format!(
        "https://{account}.blob.core.windows.net/{container}"
    ))
    .map_err(|_| "The Azure Blob listing URL is invalid.")?;
    // Shared Key signs the encoded path and the decoded query values, sorted by lowercase key.
    let query = [
        ("comp", "list"),
        ("maxresults", "1"),
        ("prefix", prefix),
        ("restype", "container"),
    ];
    let encoded_query = form_urlencoded::Serializer::new(String::new())
        .extend_pairs(query)
        .finish();
    // Use URI escapes, not form '+' for spaces. Literal '+' is already escaped.
    url.set_query(Some(&encoded_query.replace('+', "%20")));

    // A bodyless GET using x-ms-date leaves all eleven standard header values empty.
    let mut string_to_sign = format!(
        "GET\n{}x-ms-date:{date}\nx-ms-version:{AZURE_VERSION}\n/{account}{}",
        "\n".repeat(11),
        url.path(),
    );
    for (name, value) in query {
        string_to_sign.push('\n');
        string_to_sign.push_str(name);
        string_to_sign.push(':');
        string_to_sign.push_str(value);
    }
    let mut mac = Hmac::<Sha256>::new_from_slice(&key).map_err(|_| AZURE_INVALID_KEY)?;
    mac.update(string_to_sign.as_bytes());
    let signature = STANDARD.encode(mac.finalize().into_bytes());
    let mut authorization = HeaderValue::from_str(&format!("SharedKey {account}:{signature}"))
        .map_err(|_| "Could not authorize the Azure Blob listing.")?;
    authorization.set_sensitive(true);
    Ok(client
        .get(url)
        .header("x-ms-date", date)
        .header("x-ms-version", AZURE_VERSION)
        .header(AUTHORIZATION, authorization))
}

#[derive(Deserialize)]
struct GcsServiceAccount {
    #[serde(rename = "type")]
    key_type: String,
    client_email: String,
    private_key: String,
    private_key_id: Option<String>,
    token_uri: String,
    universe_domain: Option<String>,
}

#[derive(Deserialize)]
struct GcsAccessToken {
    access_token: String,
    token_type: String,
    expires_in: u64,
    scope: Option<String>,
}

pub(super) async fn list_gcs(
    client: &Client,
    service_account_json: &str,
    bucket: &str,
    prefix: &str,
) -> Result<(), &'static str> {
    let list_request = gcs_list_request(client, bucket, prefix)?;
    let token_request = gcs_token_request(client, service_account_json, Utc::now().timestamp())?;
    let token: GcsAccessToken = json(token_request).await?;
    if !token.token_type.eq_ignore_ascii_case("Bearer")
        || !(1..=GCS_MAX_TOKEN_LIFETIME_SECS).contains(&token.expires_in)
        || token
            .scope
            .as_deref()
            .is_some_and(|scope| scope != GCS_READ_ONLY_SCOPE)
        || token.access_token.trim().is_empty()
    {
        return Err("Google did not return a valid short-lived read-only access token.");
    }
    send(list_request.bearer_auth(token.access_token))
        .await
        .map(|_| ())
}

fn gcs_list_request(
    client: &Client,
    bucket: &str,
    prefix: &str,
) -> Result<RequestBuilder, &'static str> {
    if !(3..=222).contains(&bucket.len())
        || !lower_alphanumeric(bucket.as_bytes()[0])
        || !lower_alphanumeric(bucket.as_bytes()[bucket.len() - 1])
        || !bucket
            .bytes()
            .all(|byte| lower_alphanumeric(byte) || matches!(byte, b'.' | b'_' | b'-'))
    {
        return Err("The Google Cloud Storage bucket name is invalid.");
    }
    Ok(client
        .get(format!(
            "https://storage.googleapis.com/storage/v1/b/{bucket}/o"
        ))
        .query(&[("maxResults", "1"), ("prefix", prefix), ("fields", "kind")]))
}

fn gcs_token_request(
    client: &Client,
    service_account_json: &str,
    issued_at: i64,
) -> Result<RequestBuilder, &'static str> {
    // Bound locally supplied credentials before decoding the key or performing RSA operations.
    if service_account_json.len() > 32 * 1024 {
        return Err("The Google Cloud service account key is too large.");
    }
    let credentials: GcsServiceAccount =
        serde_json::from_str(service_account_json).map_err(|_| GCS_INVALID_CREDENTIALS)?;
    if credentials.key_type != "service_account"
        || credentials.token_uri != GCS_TOKEN_ENDPOINT
        || credentials
            .universe_domain
            .as_deref()
            .unwrap_or("googleapis.com")
            != "googleapis.com"
        || !is_google_service_account_email(&credentials.client_email)
    {
        return Err(GCS_INVALID_CREDENTIALS);
    }
    let private_key = RsaPrivateKey::from_pkcs8_pem(&credentials.private_key)
        .or_else(|_| RsaPrivateKey::from_pkcs1_pem(&credentials.private_key))
        .map_err(|_| GCS_INVALID_PRIVATE_KEY)?;
    let mut header = serde_json::json!({ "alg": "RS256", "typ": "JWT" });
    if let Some(key_id) = credentials.private_key_id.filter(|id| !id.is_empty()) {
        header["kid"] = serde_json::Value::String(key_id);
    }
    let claims = serde_json::json!({
        "iss": credentials.client_email,
        "aud": GCS_TOKEN_ENDPOINT,
        "scope": GCS_READ_ONLY_SCOPE,
        "iat": issued_at,
        "exp": issued_at + GCS_ASSERTION_LIFETIME_SECS,
    });
    let signing_input = format!(
        "{}.{}",
        URL_SAFE_NO_PAD.encode(header.to_string()),
        URL_SAFE_NO_PAD.encode(claims.to_string()),
    );
    let signature = SigningKey::<Sha256>::new(private_key)
        .try_sign_with_rng(&mut OsRng, signing_input.as_bytes())
        .map_err(|_| GCS_INVALID_PRIVATE_KEY)?;
    let assertion = format!(
        "{signing_input}.{}",
        URL_SAFE_NO_PAD.encode(signature.to_bytes())
    );
    Ok(client.post(GCS_TOKEN_ENDPOINT).form(&[
        ("grant_type", GCS_JWT_GRANT),
        ("assertion", assertion.as_str()),
    ]))
}

fn lower_alphanumeric(byte: u8) -> bool {
    byte.is_ascii_lowercase() || byte.is_ascii_digit()
}

fn is_google_service_account_email(email: &str) -> bool {
    let Some((name, domain)) = email.split_once('@') else {
        return false;
    };
    !name.is_empty()
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-'))
        && domain.ends_with(".gserviceaccount.com")
        && domain.split('.').all(|label| {
            !label.is_empty()
                && label
                    .bytes()
                    .all(|byte| lower_alphanumeric(byte) || byte == b'-')
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use rand::{rngs::StdRng, SeedableRng};
    use reqwest::{header::CONTENT_TYPE, Method};
    use rsa::{
        pkcs1v15::{Signature, VerifyingKey},
        pkcs8::{EncodePrivateKey, LineEnding},
        signature::Verifier,
        RsaPublicKey,
    };
    use serde_json::{json as value, Value};

    const DATE: &str = "Fri, 26 Jun 2015 23:39:12 GMT";
    const PREFIX: &str = "folder +&%/café/";
    const ISSUER: &str = "fixture@sample-project.iam.gserviceaccount.com";

    #[test]
    fn azure_list_signs_the_exact_resource_and_prefix() {
        let client = Client::new();
        let key = STANDARD.encode([0xa5; 64]);
        let request = azure_list_request(&client, "myaccount", &key, "my-container", PREFIX, DATE)
            .unwrap()
            .build()
            .unwrap();
        assert_eq!(request.method(), Method::GET);
        assert_eq!(
            request.url().as_str(),
            concat!(
                "https://myaccount.blob.core.windows.net/my-container?",
                "comp=list&maxresults=1&prefix=folder%20%2B%26%25%2Fcaf%C3%A9%2F&restype=container",
            )
        );
        assert!(request.body().is_none());
        assert_eq!(request.headers()["x-ms-date"], DATE);
        assert_eq!(request.headers()["x-ms-version"], "2023-05-03");
        let authorization = &request.headers()[AUTHORIZATION];
        let encoded_mac = authorization
            .to_str()
            .unwrap()
            .strip_prefix("SharedKey myaccount:")
            .unwrap();
        assert_eq!(
            STANDARD.decode(encoded_mac).unwrap(),
            [
                0x9b, 0xc8, 0x10, 0x44, 0x19, 0x89, 0x4f, 0xf1, 0x26, 0x43, 0x35, 0x37, 0xee, 0x08,
                0xce, 0xbf, 0xd8, 0xe5, 0xe9, 0x39, 0xaf, 0x62, 0xae, 0x0f, 0x5a, 0x6b, 0xd6, 0x89,
                0xd1, 0xf4, 0x3d, 0xb7,
            ]
        );
        assert!(authorization.is_sensitive());
    }

    #[test]
    fn storage_targets_cannot_change_the_request_endpoint_or_path() {
        let client = Client::new();
        let key = STANDARD.encode([0xa5; 64]);
        for account in [
            "ab",
            "Myaccount",
            "bad-name",
            "acct.invalid",
            "acct@evil.test",
            "acct/path",
        ] {
            assert!(azure_list_request(&client, account, &key, "my-container", "", DATE).is_err());
        }
        for name in ["../other", "one/two", "one?prefix=", "one%2Ftwo"] {
            assert!(azure_list_request(&client, "myaccount", &key, name, "", DATE).is_err());
            assert!(gcs_list_request(&client, name, "").is_err());
        }
    }

    #[test]
    fn gcs_list_requests_only_one_result_with_no_object_fields() {
        let request = gcs_list_request(&Client::new(), "sample.bucket_name", PREFIX)
            .unwrap()
            .build()
            .unwrap();
        assert_eq!(request.method(), Method::GET);
        assert_eq!(
            request.url().as_str(),
            concat!(
                "https://storage.googleapis.com/storage/v1/b/sample.bucket_name/o?",
                "maxResults=1&prefix=folder+%2B%26%25%2Fcaf%C3%A9%2F&fields=kind",
            )
        );
        assert!(request.body().is_none());
    }

    #[test]
    fn empty_prefix_stays_empty_for_both_providers() {
        let client = Client::new();
        let key = STANDARD.encode([0xa5; 64]);
        let azure = azure_list_request(&client, "myaccount", &key, "my-container", "", DATE)
            .unwrap()
            .build()
            .unwrap();
        let gcs = gcs_list_request(&client, "my-bucket", "")
            .unwrap()
            .build()
            .unwrap();
        assert_eq!(
            azure.url().query(),
            Some("comp=list&maxresults=1&prefix=&restype=container")
        );
        assert_eq!(gcs.url().query(), Some("maxResults=1&prefix=&fields=kind"));
    }

    #[test]
    fn gcs_token_exchange_signs_only_short_lived_read_only_claims() {
        let private_key = RsaPrivateKey::new(&mut StdRng::seed_from_u64(42), 1024).unwrap();
        let public_key = RsaPublicKey::from(&private_key);
        let pem = private_key.to_pkcs8_pem(LineEnding::LF).unwrap();
        let credentials = value!({
            "type": "service_account",
            "client_email": ISSUER,
            "private_key": pem.as_str(),
            "private_key_id": "synthetic-key-id",
            "token_uri": "https://oauth2.googleapis.com/token",
            "universe_domain": "googleapis.com",
            "scope": "https://www.googleapis.com/auth/cloud-platform",
            "sub": "someone@example.invalid",
        });
        let request = gcs_token_request(&Client::new(), &credentials.to_string(), 1_700_000_000)
            .unwrap()
            .build()
            .unwrap();
        assert_eq!(request.method(), Method::POST);
        assert_eq!(
            request.url().as_str(),
            "https://oauth2.googleapis.com/token"
        );
        assert_eq!(
            request.headers()[CONTENT_TYPE],
            "application/x-www-form-urlencoded"
        );
        let body = request.body().and_then(|body| body.as_bytes()).unwrap();
        let form: Vec<_> = form_urlencoded::parse(body).collect();
        assert_eq!(form.len(), 2);
        assert_eq!(form[0].0, "grant_type");
        assert_eq!(form[0].1, "urn:ietf:params:oauth:grant-type:jwt-bearer");
        assert_eq!(form[1].0, "assertion");
        let parts: Vec<_> = form[1].1.split('.').collect();
        assert_eq!(parts.len(), 3);
        let [header, claims, signature] = [parts[0], parts[1], parts[2]];
        let decode_json = |part| -> Value {
            serde_json::from_slice(&URL_SAFE_NO_PAD.decode(part).unwrap()).unwrap()
        };
        assert_eq!(
            decode_json(header),
            value!({"alg": "RS256", "typ": "JWT", "kid": "synthetic-key-id"})
        );
        assert_eq!(
            decode_json(claims),
            value!({
                "iss": ISSUER,
                "aud": "https://oauth2.googleapis.com/token",
                "scope": "https://www.googleapis.com/auth/devstorage.read_only",
                "iat": 1_700_000_000_i64,
                "exp": 1_700_000_300_i64,
            })
        );
        let signature = URL_SAFE_NO_PAD.decode(signature).unwrap();
        let signature = Signature::try_from(signature.as_slice()).unwrap();
        VerifyingKey::<Sha256>::new(public_key)
            .verify(format!("{header}.{claims}").as_bytes(), &signature)
            .unwrap();
    }

    #[test]
    fn gcs_rejects_non_google_credentials_and_invalid_pem_before_exchange() {
        let client = Client::new();
        let credentials = value!({
            "type": "service_account",
            "client_email": ISSUER,
            "private_key": "not a PEM key",
            "token_uri": GCS_TOKEN_ENDPOINT,
        });
        for (field, invalid) in [
            ("type", "authorized_user"),
            ("type", "external_account"),
            (
                "client_email",
                "fixture@sample-project.iam.gserviceaccount.com.evil.test",
            ),
            ("universe_domain", "example.invalid"),
            ("token_uri", "https://oauth2.googleapis.com.evil.test/token"),
            ("token_uri", "https://oauth2.googleapis.com/token?extra=1"),
        ] {
            let mut invalid_credentials = credentials.clone();
            invalid_credentials[field] = value!(invalid);
            assert_eq!(
                gcs_token_request(&client, &invalid_credentials.to_string(), 0).err(),
                Some(GCS_INVALID_CREDENTIALS),
            );
        }
        assert_eq!(
            gcs_token_request(&client, "{", 0).err(),
            Some(GCS_INVALID_CREDENTIALS),
        );
        assert_eq!(
            gcs_token_request(&client, &credentials.to_string(), 0).err(),
            Some(GCS_INVALID_PRIVATE_KEY),
        );
    }
}
