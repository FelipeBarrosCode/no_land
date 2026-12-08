use std::{net::IpAddr, sync::Arc};

use rustls::{
    client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier},
    pki_types::{pem::PemObject, CertificateDer, PrivateKeyDer, ServerName, UnixTime},
    CertificateError, DigitallySignedStruct, SignatureScheme,
};
use sha2::{Digest, Sha256};

use async_trait::async_trait;
use x509_parser::{parse_x509_certificate, pem::parse_x509_pem};

use super::{request::PinnedCertificate, GameStreamRequest, GameStreamResponse};
use crate::moonlight::{domain::MoonlightError, infrastructure::secrets::SecretStore};

#[async_trait]
pub trait GameStreamHttpClient: Send + Sync {
    async fn execute(
        &self,
        request: GameStreamRequest,
    ) -> Result<GameStreamResponse, MoonlightError>;
}

#[derive(Clone)]
pub struct ReqwestGameStreamHttpClient {
    client: reqwest::Client,
    secret_store: Arc<dyn SecretStore>,
}

impl ReqwestGameStreamHttpClient {
    pub fn new(secret_store: Arc<dyn SecretStore>) -> Result<Self, MoonlightError> {
        let client = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .no_proxy()
            .build()
            .map_err(safe_http_error)?;
        Ok(Self {
            client,
            secret_store,
        })
    }

    fn validate_https_prerequisites(
        pinned: &Option<PinnedCertificate>,
        has_identity: bool,
    ) -> Result<(), MoonlightError> {
        if pinned.is_none() {
            return Err(MoonlightError::Validation(
                "HTTPS GameStream requests require a pinned server certificate".to_string(),
            ));
        }
        if !has_identity {
            return Err(MoonlightError::Validation(
                "HTTPS GameStream requests require a client identity reference".to_string(),
            ));
        }
        Ok(())
    }

    async fn https_client_for_request(
        &self,
        request: &GameStreamRequest,
    ) -> Result<reqwest::Client, MoonlightError> {
        let identity = request.identity.as_ref().ok_or_else(|| {
            MoonlightError::Validation(
                "HTTPS GameStream requests require a client identity reference".to_string(),
            )
        })?;
        let pinned = request.pinned_certificate.as_ref().ok_or_else(|| {
            MoonlightError::Validation(
                "HTTPS GameStream requests require a pinned server certificate".to_string(),
            )
        })?;
        let private_key_bytes = self
            .secret_store
            .get(&identity.private_key_ref)
            .await?
            .ok_or_else(|| {
                MoonlightError::IdentityInvalid(
                    "private key is missing for the persisted Moonlight identity".to_string(),
                )
            })?;
        let private_key = PrivateKeyDer::from_pem_slice(&private_key_bytes.0).map_err(|_| {
            MoonlightError::IdentityInvalid("invalid client private key PEM".into())
        })?;
        let chain = CertificateDer::pem_slice_iter(identity.certificate_pem.as_bytes())
            .collect::<Result<Vec<_>, _>>()
            .map_err(|_| {
                MoonlightError::IdentityInvalid("invalid client certificate PEM".into())
            })?;
        let verifier = PairedLeafVerifier::new(pinned)?;
        let tls = rustls::ClientConfig::builder_with_provider(Arc::new(
            rustls::crypto::ring::default_provider(),
        ))
        .with_safe_default_protocol_versions()
        .map_err(|error| {
            MoonlightError::Persistence(format!("GameStream TLS configuration: {error}"))
        })?
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(verifier))
        .with_client_auth_cert(chain, private_key)
        .map_err(|error| {
            MoonlightError::IdentityInvalid(format!("GameStream client identity: {error}"))
        })?;

        reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .no_proxy()
            .use_preconfigured_tls(tls)
            .build()
            .map_err(safe_http_error)
    }
}

#[async_trait]
impl GameStreamHttpClient for ReqwestGameStreamHttpClient {
    async fn execute(
        &self,
        request: GameStreamRequest,
    ) -> Result<GameStreamResponse, MoonlightError> {
        if matches!(request.scheme, super::request::GameStreamScheme::Https) {
            Self::validate_https_prerequisites(
                &request.pinned_certificate,
                request.identity.is_some(),
            )?;
        }

        let url_host = request_url_host(&request.address);
        let url = format!(
            "{}://{}:{}{}",
            request.scheme.as_str(),
            url_host,
            request.port,
            request.endpoint
        );
        let client = if matches!(request.scheme, super::request::GameStreamScheme::Https) {
            self.https_client_for_request(&request).await?
        } else {
            self.client.clone()
        };
        let response = client
            .get(url)
            .query(&request.query)
            .timeout(request.timeout)
            .send()
            .await
            .map_err(safe_http_error)?;

        let body = response.text().await.map_err(safe_http_error)?;

        Ok(GameStreamResponse { body })
    }
}

fn request_url_host(address: &str) -> String {
    let address = address.trim();
    match address.parse::<IpAddr>() {
        Ok(IpAddr::V6(ip)) => format!("[{ip}]"),
        _ => address.to_owned(),
    }
}

#[derive(Debug)]
struct PairedLeafVerifier {
    leaf: CertificateDer<'static>,
    algorithms: rustls::crypto::WebPkiSupportedAlgorithms,
}

impl PairedLeafVerifier {
    fn new(pinned: &PinnedCertificate) -> Result<Self, MoonlightError> {
        // Pairing persists the hash of the PEM text, not the decoded DER.
        let hash = hex::encode(Sha256::digest(pinned.certificate_pem.as_bytes()));
        if !hash.eq_ignore_ascii_case(&pinned.sha256_hex) {
            return Err(MoonlightError::Validation(
                "paired certificate hash mismatch".into(),
            ));
        }
        let (remaining, pem) = parse_x509_pem(pinned.certificate_pem.as_bytes())
            .map_err(|_| MoonlightError::Validation("invalid paired certificate PEM".into()))?;
        if pem.label != "CERTIFICATE" || !remaining.iter().all(u8::is_ascii_whitespace) {
            return Err(MoonlightError::Validation(
                "expected one paired leaf certificate".into(),
            ));
        }
        let (remaining, _) = parse_x509_certificate(&pem.contents)
            .map_err(|_| MoonlightError::Validation("invalid paired certificate DER".into()))?;
        if !remaining.is_empty() {
            return Err(MoonlightError::Validation(
                "trailing paired certificate data".into(),
            ));
        }
        Ok(Self {
            leaf: CertificateDer::from(pem.contents),
            algorithms: rustls::crypto::ring::default_provider().signature_verification_algorithms,
        })
    }
}

impl ServerCertVerifier for PairedLeafVerifier {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        now: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        // Pairing explicitly trusts this leaf, not its issuer or CN/SAN. The
        // transport address may be a relay; handshake signatures prove key ownership.
        if end_entity != &self.leaf {
            return Err(rustls::Error::InvalidCertificate(
                CertificateError::ApplicationVerificationFailure,
            ));
        }
        let (_, certificate) = parse_x509_certificate(end_entity.as_ref())
            .map_err(|_| rustls::Error::InvalidCertificate(CertificateError::BadEncoding))?;
        let seconds =
            i64::try_from(now.as_secs()).map_err(|_| rustls::Error::FailedToGetCurrentTime)?;
        let validity = certificate.validity();
        if seconds < validity.not_before.timestamp() {
            return Err(rustls::Error::InvalidCertificate(
                CertificateError::NotValidYet,
            ));
        }
        if seconds > validity.not_after.timestamp() {
            return Err(rustls::Error::InvalidCertificate(CertificateError::Expired));
        }
        Ok(ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls12_signature(message, cert, dss, &self.algorithms)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls13_signature(message, cert, dss, &self.algorithms)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.algorithms.supported_schemes()
    }
}

fn safe_http_error(error: reqwest::Error) -> MoonlightError {
    // Never print arbitrary source messages: nested transport errors can retain
    // URLs even after reqwest's top-level URL has been removed.
    let category = if error.is_builder() {
        "builder"
    } else if error.is_timeout() {
        "timeout"
    } else if error.is_connect() {
        "connection"
    } else {
        "request/response"
    };
    let mut message = format!("GameStream HTTP {category} error");
    let mut source = std::error::Error::source(&error);
    for _ in 0..8 {
        let Some(cause) = source else { break };
        if let Some(tls) = cause.downcast_ref::<rustls::Error>() {
            // Debug/Display of arbitrary errors may contain peer-controlled text.
            let detail = match tls {
                rustls::Error::InvalidCertificate(CertificateError::Expired) => {
                    "certificate expired"
                }
                rustls::Error::InvalidCertificate(CertificateError::NotValidYet) => {
                    "certificate not yet valid"
                }
                rustls::Error::InvalidCertificate(
                    CertificateError::ApplicationVerificationFailure,
                ) => "paired certificate mismatch",
                rustls::Error::InvalidCertificate(_) => "invalid certificate or signature",
                _ => "TLS handshake failure",
            };
            message.push_str(": ");
            message.push_str(detail);
            break;
        }
        if let Some(io) = cause.downcast_ref::<std::io::Error>() {
            message.push_str(&format!(": {:?}", io.kind()));
        }
        source = cause.source();
    }
    MoonlightError::Persistence(message)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    fn paired_leaf() -> (PinnedCertificate, CertificateDer<'static>, rcgen::KeyPair) {
        let mut params = rcgen::CertificateParams::new(Vec::<String>::new()).unwrap();
        params.distinguished_name = rcgen::DistinguishedName::new();
        params
            .distinguished_name
            .push(rcgen::DnType::CommonName, "Sunshine Gamestream Host");
        params.not_before = rcgen::date_time_ymd(2025, 1, 1);
        params.not_after = rcgen::date_time_ymd(2030, 1, 1);
        let key = rcgen::KeyPair::generate().unwrap();
        let cert = params.self_signed(&key).unwrap();
        let pem = cert.pem();
        (
            PinnedCertificate {
                sha256_hex: hex::encode(Sha256::digest(pem.as_bytes())),
                certificate_pem: pem,
            },
            cert.der().clone(),
            key,
        )
    }

    #[test]
    fn paired_cn_is_not_a_transport_hostname_and_client_keeps_identity() {
        let (pin, leaf, key) = paired_leaf();
        let (_, cert) = parse_x509_certificate(leaf.as_ref()).unwrap();
        assert!(cert.extensions().is_empty());
        let verifier = PairedLeafVerifier::new(&pin).unwrap();
        let server_name = ServerName::try_from("127.0.0.1").unwrap();
        verifier
            .verify_server_cert(
                &leaf,
                &[],
                &server_name,
                &[],
                UnixTime::since_unix_epoch(Duration::from_secs(1_800_000_000)),
            )
            .unwrap();
        let tls = rustls::ClientConfig::builder_with_provider(Arc::new(
            rustls::crypto::ring::default_provider(),
        ))
        .with_safe_default_protocol_versions()
        .unwrap()
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(verifier))
        .with_client_auth_cert(
            vec![leaf],
            PrivateKeyDer::from_pem_slice(key.serialize_pem().as_bytes()).unwrap(),
        )
        .unwrap();
        assert!(tls.client_auth_cert_resolver.has_certs());
        let client = reqwest::Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .use_preconfigured_tls(tls)
            .build()
            .unwrap();
        let request = client
            .get(format!(
                "https://{}:47984/serverinfo",
                request_url_host("127.0.0.1")
            ))
            .build()
            .unwrap();
        assert_eq!(request.url().host_str(), Some("127.0.0.1"));
        assert_eq!(request_url_host("::1"), "[::1]");
    }

    #[test]
    fn rejects_other_leaf_and_both_invalid_date_ranges() {
        let (pin, leaf, _) = paired_leaf();
        let verifier = PairedLeafVerifier::new(&pin).unwrap();
        let server_name = ServerName::try_from("127.0.0.1").unwrap();
        let verify = |cert: &CertificateDer<'_>, seconds| {
            verifier.verify_server_cert(
                cert,
                &[],
                &server_name,
                &[],
                UnixTime::since_unix_epoch(Duration::from_secs(seconds)),
            )
        };
        let (_, other, _) = paired_leaf();
        assert!(matches!(
            verify(&other, 1_800_000_000),
            Err(rustls::Error::InvalidCertificate(
                CertificateError::ApplicationVerificationFailure
            ))
        ));
        assert!(matches!(
            verify(&leaf, 1_700_000_000),
            Err(rustls::Error::InvalidCertificate(
                CertificateError::NotValidYet
            ))
        ));
        assert!(matches!(
            verify(&leaf, 2_000_000_000),
            Err(rustls::Error::InvalidCertificate(CertificateError::Expired))
        ));
    }

    #[test]
    fn rejects_inconsistent_persisted_hash_and_missing_https_credentials() {
        let (mut pin, _, _) = paired_leaf();
        pin.sha256_hex = "00".repeat(32);
        assert!(PairedLeafVerifier::new(&pin).is_err());
        assert!(ReqwestGameStreamHttpClient::validate_https_prerequisites(&None, true).is_err());
        assert!(
            ReqwestGameStreamHttpClient::validate_https_prerequisites(&Some(pin), false).is_err()
        );
    }

    #[test]
    fn error_messages_do_not_include_urls_or_query_secrets() {
        let error = reqwest::Client::new()
            .get("https://Sunshine Gamestream Host:47984/launch?secret=do-not-log")
            .build()
            .unwrap_err();
        let message = safe_http_error(error).to_string();
        assert!(message.contains("builder"));
        assert!(!message.contains("do-not-log"));
        assert!(!message.contains("Sunshine"));
    }
}
