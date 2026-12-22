use chrono::{DateTime, Utc};
use hmac::{Hmac, Mac};
use noland_rclone_adapter::{adapter_for, AdapterInput, ProviderKind};
use reqwest::{
    header::{HeaderValue, AUTHORIZATION},
    Client, RequestBuilder, Url,
};
use sha2::{Digest, Sha256};

use super::{response_body, send};

const EMPTY_HASH: &str = "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855";
const INVALID_SETTINGS: &str = "The saved S3 endpoint, region, or credentials are invalid.";

pub(super) async fn list(
    client: &Client,
    input: &AdapterInput,
    bucket: &str,
    prefix: &str,
) -> Result<(), &'static str> {
    let response = send(list_request(client, input, bucket, prefix, Utc::now())?).await?;
    let body = response_body(response).await?;
    let list = std::str::from_utf8(&body)
        .ok()
        .and_then(|text| roxmltree::Document::parse(text).ok());
    if list.is_some_and(|document| document.root_element().has_tag_name("ListBucketResult")) {
        Ok(())
    } else {
        Err("The endpoint did not return an S3 bucket listing. Check the saved endpoint.")
    }
}

fn list_request(
    client: &Client,
    input: &AdapterInput,
    bucket: &str,
    prefix: &str,
    now: DateTime<Utc>,
) -> Result<RequestBuilder, &'static str> {
    let provider = input.provider;
    if matches!(provider, ProviderKind::CloudflareR2 | ProviderKind::FastStore)
        && !input
            .fields
            .get("account_id")
            .is_some_and(|id| id.len() == 32 && id.bytes().all(|byte| byte.is_ascii_hexdigit()))
    {
        return Err("Use the 32-character Cloudflare account ID, not a bucket URL or API token.");
    }
    // Reuse the transfer adapter's provider settings rather than separately mapping endpoints.
    let config = adapter_for(provider)
        .create_config(input)
        .map_err(|_| INVALID_SETTINGS)?;
    let entry = |key| {
        config
            .config_entries
            .iter()
            .find(|(name, _)| name == key)
            .map(|(_, value)| value.as_str())
    };
    let region = entry("region").ok_or(INVALID_SETTINGS)?;
    if region.is_empty()
        || region.len() > 64
        || !region
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
    {
        return Err(INVALID_SETTINGS);
    }
    let endpoint = if provider == ProviderKind::AmazonS3 {
        let domain = if region.starts_with("cn-") {
            "amazonaws.com.cn"
        } else {
            "amazonaws.com"
        };
        format!("https://s3.{region}.{domain}")
    } else {
        let endpoint = entry("endpoint").ok_or(INVALID_SETTINGS)?;
        if provider == ProviderKind::DigitalOceanSpaces {
            format!("https://{endpoint}")
        } else {
            endpoint.to_string()
        }
    };
    let mut url = endpoint_url(&endpoint)?;
    if provider == ProviderKind::Wasabi
        && !url
            .domain()
            .is_some_and(|host| host.ends_with(".wasabisys.com"))
    {
        return Err("Automatic access checking only uses official Wasabi service URLs.");
    }
    if bucket.is_empty()
        || bucket.len() > 253
        || !bucket
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_'))
    {
        return Err("The S3 bucket name is invalid.");
    }
    let virtual_host =
        provider == ProviderKind::DigitalOceanSpaces || entry("force_path_style") == Some("false");
    if virtual_host {
        if bucket.split('.').any(|part| {
            part.is_empty()
                || part.starts_with('-')
                || part.ends_with('-')
                || !part
                    .bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
        }) {
            return Err("The S3 bucket name cannot be used as part of the endpoint hostname.");
        }
        let host = url.domain().ok_or(INVALID_SETTINGS)?;
        url.set_host(Some(&format!("{bucket}.{host}")))
            .map_err(|_| INVALID_SETTINGS)?;
    } else {
        url.set_path(&format!("/{bucket}"));
    }
    let query = format!(
        "encoding-type=url&list-type=2&max-keys=1&prefix={}",
        urlencoding::encode(prefix)
    );
    url.set_query(Some(&query));

    let access_key = entry("access_key_id")
        .filter(|key| {
            !key.is_empty()
                && key
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
        })
        .ok_or(INVALID_SETTINGS)?;
    let secret = entry("secret_access_key")
        .filter(|secret| !secret.is_empty())
        .ok_or(INVALID_SETTINGS)?;
    let token = entry("session_token");
    let host = match url.port() {
        Some(port) => format!("{}:{port}", url.host_str().ok_or(INVALID_SETTINGS)?),
        None => url.host_str().ok_or(INVALID_SETTINGS)?.to_owned(),
    };
    let date = now.format("%Y%m%d");
    let timestamp = now.format("%Y%m%dT%H%M%SZ").to_string();
    let mut headers =
        format!("host:{host}\nx-amz-content-sha256:{EMPTY_HASH}\nx-amz-date:{timestamp}\n");
    let mut signed = "host;x-amz-content-sha256;x-amz-date";
    if let Some(token) = token {
        if token.bytes().any(|b| b.is_ascii_whitespace()) {
            return Err(INVALID_SETTINGS);
        }
        headers.push_str(&format!("x-amz-security-token:{token}\n"));
        signed = "host;x-amz-content-sha256;x-amz-date;x-amz-security-token";
    }
    let canonical = format!(
        "GET\n{}\n{query}\n{headers}\n{signed}\n{EMPTY_HASH}",
        url.path()
    );
    // Spaces is addressed by its datacenter endpoint, not by the signing region.
    let region = if provider == ProviderKind::DigitalOceanSpaces {
        "us-east-1"
    } else {
        region
    };
    let scope = format!("{date}/{region}/s3/aws4_request");
    let string_to_sign = format!(
        "AWS4-HMAC-SHA256\n{timestamp}\n{scope}\n{}",
        hex::encode(Sha256::digest(canonical))
    );
    let date_key = hmac256(format!("AWS4{secret}").as_bytes(), &date.to_string());
    let region_key = hmac256(&date_key, region);
    let service_key = hmac256(&region_key, "s3");
    let signing_key = hmac256(&service_key, "aws4_request");
    let signature = hex::encode(hmac256(&signing_key, &string_to_sign));
    let mut auth = HeaderValue::from_str(&format!("AWS4-HMAC-SHA256 Credential={access_key}/{scope}, SignedHeaders={signed}, Signature={signature}")).map_err(|_| INVALID_SETTINGS)?;
    auth.set_sensitive(true);
    let mut request = client
        .get(url)
        .header(AUTHORIZATION, auth)
        .header("x-amz-date", timestamp)
        .header("x-amz-content-sha256", EMPTY_HASH);
    if let Some(token) = token {
        let mut header = HeaderValue::from_str(token).map_err(|_| INVALID_SETTINGS)?;
        header.set_sensitive(true);
        request = request.header("x-amz-security-token", header);
    }
    Ok(request)
}

fn endpoint_url(raw: &str) -> Result<Url, &'static str> {
    const INVALID_ENDPOINT: &str = "An automatic S3 access check requires an HTTPS endpoint without a path, credentials, or URL parameters.";
    let authority = raw.strip_prefix("https://").ok_or(INVALID_ENDPOINT)?;
    if authority
        .trim_end_matches('/')
        .contains(['/', '@', '?', '#', '\\'])
        || authority
            .chars()
            .any(|ch| ch.is_control() || ch.is_whitespace())
    {
        return Err(INVALID_ENDPOINT);
    }
    let url = Url::parse(raw).map_err(|_| INVALID_ENDPOINT)?;
    if url.path() != "/" || url.host_str().is_none() {
        return Err(INVALID_ENDPOINT);
    }
    Ok(url)
}

fn hmac256(key: &[u8], value: &str) -> [u8; 32] {
    let mut mac = Hmac::<Sha256>::new_from_slice(key).expect("HMAC accepts any key length");
    mac.update(value.as_bytes());
    mac.finalize().into_bytes().into()
}

#[cfg(test)]
mod tests {
    use super::*;
    use noland_rclone_adapter::AdapterCredential;
    use reqwest::Method;

    fn input(provider: ProviderKind) -> AdapterInput {
        AdapterInput {
            provider,
            remote_name: "fixture".into(),
            credentials: AdapterCredential::S3 {
                access_key_id: "example-key".into(),
                secret_access_key: "example-secret".into(),
                session_token: None,
            },
            fields: Default::default(),
            bucket: Some("example-bucket".into()),
            prefix: None,
        }
    }

    #[test]
    fn lists_one_key_in_the_exact_prefix_with_sigv4() {
        let mut input = input(ProviderKind::CloudflareR2);
        input.fields.insert(
            "account_id".into(),
            "00000000000000000000000000000001".into(),
        );
        let request = list_request(
            &Client::new(),
            &input,
            "example-bucket",
            "my games/+%/",
            "2026-01-02T03:04:05Z".parse().unwrap(),
        )
        .unwrap()
        .build()
        .unwrap();
        assert_eq!(request.method(), Method::GET);
        assert_eq!(request.url().as_str(), "https://00000000000000000000000000000001.r2.cloudflarestorage.com/example-bucket?encoding-type=url&list-type=2&max-keys=1&prefix=my%20games%2F%2B%25%2F");
        let authorization = &request.headers()[AUTHORIZATION];
        assert!(authorization.is_sensitive());
        assert_eq!(
            authorization.to_str().unwrap(),
            concat!(
                "AWS4-HMAC-SHA256 Credential=example-key/20260102/auto/s3/aws4_request, ",
                "SignedHeaders=host;x-amz-content-sha256;x-amz-date, ",
                "Signature=15c76fff81677edce33bbf95253ee4e6471237e7a9eae23757a1bbe49f195e1b",
            )
        );
        assert!(request.body().is_none());
    }

    #[test]
    fn user_supplied_endpoint_must_be_a_clean_tls_origin() {
        for invalid in [
            "http://example.test",
            "https://user@example.test",
            "https://example.test/custom/path",
            "https://example.test/?x=1",
            "https://example.test/#fragment",
        ] {
            assert!(endpoint_url(invalid).is_err());
        }
        assert!(endpoint_url("https://example.test:9443/").is_ok());
    }
}
