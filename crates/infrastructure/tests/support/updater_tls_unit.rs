//! Private trust root and TLS listener for local HTTPS updater tests.
//!
//! @author kongweiguang

use std::{io::Cursor, net::SocketAddr, sync::Arc};

use cargo_packager_updater::reqwest::{Certificate, Url};
use tokio::net::TcpListener;
use tokio_rustls::{TlsAcceptor, rustls};

const ROOT_CA_PEM: &[u8] = include_bytes!("../../../../tests/fixtures/updater/tls/root-ca.pem");
const SERVER_CERTIFICATE_PEM: &[u8] =
    include_bytes!("../../../../tests/fixtures/updater/tls/server.pem");
const SERVER_PRIVATE_KEY_PEM: &[u8] =
    include_bytes!("../../../../tests/fixtures/updater/tls/server-key.pem");

/// Injects the synthetic test CA only into the current reqwest client, never touching process or system trust stores.
pub(crate) fn trusted_test_root() -> Certificate {
    Certificate::from_pem(ROOT_CA_PEM).expect("parse isolated updater test root certificate")
}

/// Builds the server with an explicit ring provider so feature unification from other workspace crates cannot change the provider selection.
pub(crate) fn test_tls_acceptor() -> TlsAcceptor {
    let mut certificate_reader = Cursor::new(SERVER_CERTIFICATE_PEM);
    let certificates = rustls_pemfile::certs(&mut certificate_reader)
        .collect::<Result<Vec<_>, _>>()
        .expect("parse isolated updater server certificate");
    let mut key_reader = Cursor::new(SERVER_PRIVATE_KEY_PEM);
    let private_key = rustls_pemfile::private_key(&mut key_reader)
        .expect("parse isolated updater server private key")
        .expect("test TLS server key exists");
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let config = rustls::ServerConfig::builder_with_provider(provider)
        .with_protocol_versions(&[&rustls::version::TLS13, &rustls::version::TLS12])
        .expect("select supported test TLS protocol versions")
        .with_no_client_auth()
        .with_single_cert(certificates, private_key)
        .expect("pair synthetic TLS certificate and key");
    TlsAcceptor::from(Arc::new(config))
}

/// Binds IPv4 loopback so the test listener is never exposed on external interfaces.
pub(crate) async fn bind_loopback() -> (TcpListener, SocketAddr) {
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind isolated updater TLS listener");
    let address = listener
        .local_addr()
        .expect("read isolated updater TLS address");
    (listener, address)
}

/// Converts the dynamic loopback socket into a test address that still satisfies the product HTTPS URL policy.
pub(crate) fn https_url(address: SocketAddr, path: &str) -> Url {
    Url::parse(&format!("https://{address}{path}")).expect("format isolated updater HTTPS URL")
}
