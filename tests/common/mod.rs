//! A fake Incus server for integration tests: HTTPS with a self-signed certificate that
//! requires (and accepts any) client certificate, as Incus does.

use std::{
    net::{SocketAddr, TcpListener},
    sync::Arc,
};

use axum::Router;
use axum_server::tls_rustls::RustlsConfig;
use rustls::{
    DigitallySignedStruct, DistinguishedName, Error, SignatureScheme,
    client::danger::HandshakeSignatureValid,
    crypto::{CryptoProvider, ring},
    pki_types::{CertificateDer, PrivatePkcs8KeyDer, UnixTime},
    server::{
        ServerConfig,
        danger::{ClientCertVerified, ClientCertVerifier},
    },
};
use sha2::{Digest, Sha256};

pub struct Cert {
    pub cert_pem: String,
    pub key_pem: String,
    pub der: Vec<u8>,
}

impl Cert {
    pub fn new() -> Self {
        let k = rcgen::generate_simple_self_signed(vec!["127.0.0.1".into()]).unwrap();
        Self {
            cert_pem: k.cert.pem(),
            key_pem: k.signing_key.serialize_pem(),
            der: k.cert.der().to_vec(),
        }
    }

    pub fn fp(&self) -> String {
        Sha256::digest(&self.der)
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect()
    }
}

/// Requires a client certificate but accepts any (Incus trusts by fingerprint).
#[derive(Debug)]
struct AnyClient(Arc<CryptoProvider>);

impl ClientCertVerifier for AnyClient {
    fn root_hint_subjects(&self) -> &[DistinguishedName] {
        &[]
    }
    fn verify_client_cert(
        &self,
        _: &CertificateDer<'_>,
        _: &[CertificateDer<'_>],
        _: UnixTime,
    ) -> Result<ClientCertVerified, Error> {
        Ok(ClientCertVerified::assertion())
    }
    fn verify_tls12_signature(
        &self,
        m: &[u8],
        c: &CertificateDer<'_>,
        d: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, Error> {
        rustls::crypto::verify_tls12_signature(m, c, d, &self.0.signature_verification_algorithms)
    }
    fn verify_tls13_signature(
        &self,
        m: &[u8],
        c: &CertificateDer<'_>,
        d: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, Error> {
        rustls::crypto::verify_tls13_signature(m, c, d, &self.0.signature_verification_algorithms)
    }
    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.0.signature_verification_algorithms.supported_schemes()
    }
}

/// Serves `router` over TLS on a free local port: returns the `https://` url and the
/// server's certificate.
pub fn serve_tls(router: Router) -> (String, Cert) {
    #[allow(deprecated)]
    let provider = Arc::new(ring::default_provider());
    let server_cert = Cert::new();
    let tls = ServerConfig::builder_with_provider(provider.clone())
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_client_cert_verifier(Arc::new(AnyClient(provider)))
        .with_single_cert(
            vec![CertificateDer::from(server_cert.der.clone())],
            PrivatePkcs8KeyDer::from(
                rcgen::KeyPair::from_pem(&server_cert.key_pem)
                    .unwrap()
                    .serialize_der(),
            )
            .into(),
        )
        .unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let addr: SocketAddr = listener.local_addr().unwrap();
    let server =
        axum_server::from_tcp_rustls(listener, RustlsConfig::from_config(Arc::new(tls))).unwrap();
    tokio::spawn(async move { server.serve(router.into_make_service()).await.unwrap() });
    (format!("https://{addr}"), server_cert)
}
