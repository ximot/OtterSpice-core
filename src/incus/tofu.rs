//! Trust-on-first-use: Incus is self-signed, so the server certificate is
//! trusted only if its SHA-256 matches the pinned fingerprint (no CA chain).

use std::sync::{Arc, Mutex};

use rustls::{
    ClientConfig, DigitallySignedStruct, Error, SignatureScheme,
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

#[derive(Debug)]
struct PinVerifier {
    pinned: Option<String>,
    /// Probe mode: accept whatever the server presents (the fingerprint is shown to the user).
    accept_any: bool,
    provider: Arc<CryptoProvider>,
    /// Fingerprint of the rejected certificate, so callers can report `CertMismatch`.
    mismatch: Arc<Mutex<Option<String>>>,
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
        if self.accept_any
            || self
                .pinned
                .as_deref()
                .is_some_and(|p| p.eq_ignore_ascii_case(&actual))
        {
            return Ok(ServerCertVerified::assertion());
        }
        *self.mismatch.lock().unwrap() = Some(actual);
        Err(Error::General(
            "server certificate does not match the pinned fingerprint".into(),
        ))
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
    pinned: Option<String>,
    mismatch: Arc<Mutex<Option<String>>>,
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
        let mismatch = Arc::new(Mutex::new(None));
        let builder = ClientConfig::builder_with_provider(provider.clone())
            .with_safe_default_protocol_versions()
            .map_err(|e| IncusError::Io(e.to_string()))?
            .dangerous()
            .with_custom_certificate_verifier(Arc::new(PinVerifier {
                pinned: pinned.clone(),
                accept_any,
                provider,
                mismatch: mismatch.clone(),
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
            pinned,
            mismatch,
        })
    }

    /// Turns a failed connection into `CertMismatch` when our verifier was the cause.
    pub fn classify(&self, e: &dyn std::error::Error) -> IncusError {
        if let Some(actual) = self.mismatch.lock().unwrap().take() {
            return IncusError::CertMismatch {
                expected: self.pinned.clone().unwrap_or_default(),
                actual,
            };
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
}
