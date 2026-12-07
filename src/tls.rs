//! Built-in TLS: the server speaks HTTPS (and WSS) itself from a PEM
//! certificate chain and key, and picks up renewed files (e.g. from certbot)
//! without a restart.

use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock};
use std::time::{Duration, SystemTime};
use tokio_rustls::rustls;
use tokio_rustls::rustls::pki_types::pem::PemObject;
use tokio_rustls::rustls::pki_types::{CertificateDer, PrivateKeyDer};
use tokio_rustls::rustls::server::{ClientHello, ResolvesServerCert};
use tokio_rustls::rustls::sign::CertifiedKey;

/// How often the certificate files are checked for a renewal.
const RELOAD_EVERY: Duration = Duration::from_secs(60);

/// Reads a certificate chain and its private key (PEM) into a signing key.
// ring: the provider used for outgoing TLS too; no post-quantum key exchange yet.
#[allow(deprecated)]
pub fn load(cert: &Path, key: &Path) -> Result<CertifiedKey, String> {
    let chain: Vec<CertificateDer<'static>> = CertificateDer::pem_file_iter(cert)
        .map_err(|e| format!("{}: {e}", cert.display()))?
        .collect::<Result<_, _>>()
        .map_err(|e| format!("{}: {e}", cert.display()))?;
    if chain.is_empty() {
        return Err(format!("{}: no certificate in the file", cert.display()));
    }
    let key = PrivateKeyDer::from_pem_file(key).map_err(|e| format!("{}: {e}", key.display()))?;
    let provider = rustls::crypto::ring::default_provider();
    let ck = CertifiedKey::from_der(chain, key, &provider)
        .map_err(|e| format!("certificate and key: {e}"))?;
    Ok(ck)
}

/// The current certificate; replaced when the files change.
#[derive(Debug)]
struct Current(RwLock<Arc<CertifiedKey>>);

impl ResolvesServerCert for Current {
    fn resolve(&self, _hello: ClientHello<'_>) -> Option<Arc<CertifiedKey>> {
        Some(self.0.read().unwrap_or_else(|p| p.into_inner()).clone())
    }
}

/// A TLS acceptor serving the certificate in `cert`/`key`, reloaded when the
/// files change. Fails now if the files are not usable.
pub fn acceptor(cert: PathBuf, key: PathBuf) -> Result<tokio_rustls::TlsAcceptor, String> {
    acceptor_checking_every(cert, key, RELOAD_EVERY)
}

/// `acceptor` with a chosen interval between checks for renewed files.
#[allow(deprecated)]
pub fn acceptor_checking_every(
    cert: PathBuf,
    key: PathBuf,
    every: Duration,
) -> Result<tokio_rustls::TlsAcceptor, String> {
    let current = Arc::new(Current(RwLock::new(Arc::new(load(&cert, &key)?))));
    let cfg = rustls::ServerConfig::builder_with_provider(Arc::new(
        rustls::crypto::ring::default_provider(),
    ))
    .with_safe_default_protocol_versions()
    .map_err(|e| e.to_string())?
    .with_no_client_auth()
    .with_cert_resolver(current.clone());
    let mut cfg = cfg;
    cfg.alpn_protocols = vec![b"http/1.1".to_vec()];
    let watched = current.clone();
    tokio::spawn(async move {
        let stamp = |p: &Path| std::fs::metadata(p).and_then(|m| m.modified()).ok();
        let mut seen: (Option<SystemTime>, Option<SystemTime>) = (stamp(&cert), stamp(&key));
        let mut tick = tokio::time::interval(every);
        tick.tick().await;
        loop {
            tick.tick().await;
            let now = (stamp(&cert), stamp(&key));
            if now == seen {
                continue;
            }
            // A renewal may write the two files one after the other: a pair
            // that does not match yet is tried again on the next check.
            match load(&cert, &key) {
                Ok(ck) => {
                    *watched.0.write().unwrap_or_else(|p| p.into_inner()) = Arc::new(ck);
                    seen = now;
                    eprintln!("TLS certificate reloaded");
                }
                Err(e) => eprintln!("TLS certificate not reloaded: {e}"),
            }
        }
    });
    Ok(tokio_rustls::TlsAcceptor::from(Arc::new(cfg)))
}
