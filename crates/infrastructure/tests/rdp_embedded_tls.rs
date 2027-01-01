//! Use isolated local TLS services to verify the extraction of RDP certificate metadata.
//!
//! @author kongweiguang

use std::{io::Cursor, sync::Arc};

use kerminal_infrastructure::connections::rdp_embedded::tls::{
    certificate_sha256, rdp_tls_client_config, upgrade_rdp_tls,
};
use tokio::net::{TcpListener, TcpStream};
use tokio_rustls::{TlsAcceptor, rustls};

const CERTIFICATE: &[u8] = include_bytes!("../../../tests/fixtures/updater/tls/server.pem");
const PRIVATE_KEY: &[u8] = include_bytes!("../../../tests/fixtures/updater/tls/server-key.pem");

/// Uses synthetic test certificates that are only valid for loopback scenarios. Does not rely on local trust libraries or user credentials.
fn acceptor() -> TlsAcceptor {
    let certificates = rustls_pemfile::certs(&mut Cursor::new(CERTIFICATE))
        .collect::<Result<Vec<_>, _>>()
        .expect("test certificates");
    let key = rustls_pemfile::private_key(&mut Cursor::new(PRIVATE_KEY))
        .expect("parse test key")
        .expect("test key exists");
    let config = rustls::ServerConfig::builder_with_provider(Arc::new(
        rustls::crypto::ring::default_provider(),
    ))
    .with_protocol_versions(&[&rustls::version::TLS13, &rustls::version::TLS12])
    .expect("TLS versions")
    .with_no_client_auth()
    .with_single_cert(certificates, key)
    .expect("certificate and key");
    TlsAcceptor::from(Arc::new(config))
}

/// By fixing the SHA-256 test vectors, it’s possible to independently verify the byte order, case sensitivity, and separator used in the vectors.
#[test]
fn rdp_tls_fingerprint_uses_sha256_uppercase_colons() {
    assert_eq!(
        certificate_sha256(b"abc"),
        "BA:78:16:BF:8F:01:CF:EA:41:41:40:DE:5D:AE:22:23:B0:03:61:A3:96:17:7A:9C:B4:10:FF:61:F2:00:15:AD"
    );
}

/// The sub-process has a separate setting for SSLKEYLOGFILE. It can be verified that the key records are overwritten, and this does not affect the environment used for parallel testing.
#[test]
fn rdp_tls_disables_key_logging_even_when_environment_requests_it() {
    const CHILD_MARKER: &str = "KERMINAL_RDP_TEST_KEYLOG_CHILD";
    if std::env::var_os(CHILD_MARKER).is_some() {
        let config = rdp_tls_client_config("example.test").expect("TLS configuration");
        assert!(!config.key_log.will_log("CLIENT_RANDOM"));
        assert!(!config.key_log.will_log("CLIENT_HANDSHAKE_TRAFFIC_SECRET"));
        return;
    }
    let directory = tempfile::tempdir().expect("isolated key log directory");
    let log_path = directory.path().join("keys.log");
    let result = std::process::Command::new(std::env::current_exe().expect("test executable"))
        .args([
            "--exact",
            "rdp_tls_disables_key_logging_even_when_environment_requests_it",
        ])
        .env(CHILD_MARKER, "1")
        .env("SSLKEYLOGFILE", &log_path)
        .output()
        .expect("run isolated child test");
    assert!(
        result.status.success(),
        "child failed: {}",
        String::from_utf8_lossy(&result.stderr)
    );
    if log_path.exists() {
        assert!(std::fs::read(&log_path).expect("read key log").is_empty());
    }
}

/// The real handshake confirms that the host name is valid. The selected policy is also applied, and the public key and fingerprint of the same certificate are extracted.
#[tokio::test]
async fn rdp_tls_accepts_untrusted_certificate_and_reports_metadata() {
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("loopback listener");
    let addr = listener.local_addr().expect("listener address");
    let server = tokio::spawn(async move {
        let (stream, _) = listener.accept().await.expect("accept connection");
        acceptor()
            .accept(stream)
            .await
            .expect("TLS server handshake")
    });
    let stream = TcpStream::connect(addr).await.expect("loopback connect");
    let connection = upgrade_rdp_tls(stream, "unmatched.example.test")
        .await
        .expect("TLS client handshake");
    let certificate = rustls_pemfile::certs(&mut Cursor::new(CERTIFICATE))
        .next()
        .expect("first cert")
        .expect("parse cert");
    assert_eq!(
        connection.cert_sha256,
        certificate_sha256(certificate.as_ref())
    );
    assert!(!connection.cert_subject.is_empty());
    assert!(!connection.server_public_key.is_empty());
    drop(connection);
    drop(server.await.expect("server task"));
}
