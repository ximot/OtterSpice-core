//! Trust-on-first-use: Incus is self-signed, so the server certificate is
//! trusted only if its SHA-256 matches the pinned fingerprint (no CA chain).

use std::{error::Error as StdError, fmt, io, sync::Arc};

use rustls::{
    CertificateError, ClientConfig, DigitallySignedStruct, Error, OtherError, SignatureScheme,
    client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier},
    crypto::{CryptoProvider, ring},
    pki_types::{CertificateDer, PrivateKeyDer, ServerName, UnixTime, pem::PemObject},
};
use sha2::{Digest, Sha256};

use super::client::IncusError;

pub(crate) fn fingerprint(der: &[u8]) -> String {
    Sha256::digest(der)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// Lowercase hex without ':' or whitespace, so `AB:CD:..` pins (openssl/incus style) compare equal.
fn normalize(fp: &str) -> String {
    fp.chars()
        .filter(|c| *c != ':' && !c.is_whitespace())
        .collect::<String>()
        .to_ascii_lowercase()
}

/// Why the verifier refused a certificate; travels inside the rustls error so it stays
/// attached to the one connection that failed (no shared state between connections).
#[derive(Clone, Debug)]
enum PinError {
    NotPinned { actual: String },
    Mismatch { expected: String, actual: String },
}

impl fmt::Display for PinError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotPinned { actual } => {
                write!(f, "server certificate {actual} is not pinned yet")
            }
            Self::Mismatch { expected, actual } => {
                write!(
                    f,
                    "server certificate {actual} does not match pinned {expected}"
                )
            }
        }
    }
}

impl StdError for PinError {}

#[derive(Debug)]
struct PinVerifier {
    pinned: Option<String>,
    /// Probe mode: accept whatever the server presents (the fingerprint is shown to the user).
    accept_any: bool,
    provider: Arc<CryptoProvider>,
}

impl ServerCertVerifier for PinVerifier {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        _: &[CertificateDer<'_>],
        _: &ServerName<'_>,
        _: &[u8],
        _: UnixTime,
    ) -> Result<ServerCertVerified, Error> {
        let actual = fingerprint(end_entity);
        let err = match &self.pinned {
            _ if self.accept_any => return Ok(ServerCertVerified::assertion()),
            Some(p) if *p == actual => return Ok(ServerCertVerified::assertion()),
            Some(p) => PinError::Mismatch {
                expected: p.clone(),
                actual,
            },
            None => PinError::NotPinned { actual },
        };
        Err(Error::InvalidCertificate(CertificateError::Other(
            OtherError(Arc::new(err)),
        )))
    }

    fn verify_tls12_signature(
        &self,
        m: &[u8],
        c: &CertificateDer<'_>,
        d: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, Error> {
        rustls::crypto::verify_tls12_signature(
            m,
            c,
            d,
            &self.provider.signature_verification_algorithms,
        )
    }

    fn verify_tls13_signature(
        &self,
        m: &[u8],
        c: &CertificateDer<'_>,
        d: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, Error> {
        rustls::crypto::verify_tls13_signature(
            m,
            c,
            d,
            &self.provider.signature_verification_algorithms,
        )
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.provider
            .signature_verification_algorithms
            .supported_schemes()
    }
}

/// One rustls config shared by the HTTP client and the websockets of an operation.
#[derive(Clone)]
pub(crate) struct Tls {
    pub config: Arc<ClientConfig>,
}

impl Tls {
    /// `identity` is the client (cert PEM, key PEM); `None` means no client auth.
    pub fn new(
        pinned: Option<String>,
        accept_any: bool,
        identity: Option<(&str, &str)>,
    ) -> Result<Self, IncusError> {
        // ring's provider is flagged only for lacking post-quantum kx; irrelevant for a LAN Incus.
        #[allow(deprecated)]
        let provider = Arc::new(ring::default_provider());
        let builder = ClientConfig::builder_with_provider(provider.clone())
            .with_safe_default_protocol_versions()
            .map_err(|e| IncusError::Io(e.to_string()))?
            .dangerous()
            .with_custom_certificate_verifier(Arc::new(PinVerifier {
                pinned: pinned.as_deref().map(normalize),
                accept_any,
                provider,
            }));
        let config = match identity {
            None => builder.with_no_client_auth(),
            Some((cert, key)) => {
                let certs = CertificateDer::pem_slice_iter(cert.as_bytes())
                    .collect::<Result<Vec<_>, _>>()
                    .map_err(|e| IncusError::Io(format!("client certificate: {e}")))?;
                let key = PrivateKeyDer::from_pem_slice(key.as_bytes())
                    .map_err(|e| IncusError::Io(format!("client key: {e}")))?;
                builder
                    .with_client_auth_cert(certs, key)
                    .map_err(|e| IncusError::Io(e.to_string()))?
            }
        };
        Ok(Self {
            config: Arc::new(config),
        })
    }
}

/// Finds our `PinError` anywhere in the error (io::Error wrappers hide inner errors from `source()`).
fn find_pin_error(e: &(dyn StdError + 'static)) -> Option<PinError> {
    if let Some(p) = e.downcast_ref::<PinError>() {
        return Some(p.clone());
    }
    if let Some(Error::InvalidCertificate(CertificateError::Other(OtherError(inner)))) =
        e.downcast_ref::<Error>()
    {
        return find_pin_error(inner.as_ref());
    }
    if let Some(inner) = e.downcast_ref::<io::Error>().and_then(|io| io.get_ref()) {
        if let Some(p) = find_pin_error(inner) {
            return Some(p);
        }
    }
    e.source().and_then(find_pin_error)
}

/// Turns a failed connection into `NotPinned`/`CertMismatch` when our verifier was the cause.
pub(crate) fn classify(e: &(dyn StdError + 'static)) -> IncusError {
    match find_pin_error(e) {
        Some(PinError::NotPinned { actual }) => return IncusError::NotPinned { actual },
        Some(PinError::Mismatch { expected, actual }) => {
            return IncusError::CertMismatch { expected, actual };
        }
        None => {}
    }
    let mut msg = e.to_string();
    let mut src = e.source();
    while let Some(s) = src {
        msg.push_str(": ");
        msg.push_str(&s.to_string());
        src = s.source();
    }
    IncusError::Io(msg)
}
