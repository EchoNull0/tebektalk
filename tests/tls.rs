//! Built-in TLS: HTTPS and WSS from PEM files, renewed files picked up
//! without a restart, HSTS and Secure cookies, and no plain HTTP to the
//! network by accident.

use futures_util::StreamExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
use tebektalk::store::{Role, Store};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio_rustls::rustls;
use tokio_rustls::rustls::pki_types::pem::PemObject;
use tokio_rustls::rustls::pki_types::{CertificateDer, ServerName};
use tokio_tungstenite::tungstenite::client::IntoClientRequest;

fn fixture(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures")
        .join(name)
}

/// A client trusting the test CA (its key is not kept; the two certificates
/// for localhost were issued once and are valid for a hundred years).
#[allow(deprecated)]
fn client() -> tokio_rustls::TlsConnector {
    let mut roots = rustls::RootCertStore::empty();
    roots
        .add(CertificateDer::from_pem_file(fixture("tls-ca.crt")).unwrap())
        .unwrap();
    let cfg = rustls::ClientConfig::builder_with_provider(Arc::new(
        rustls::crypto::ring::default_provider(),
    ))
    .with_safe_default_protocol_versions()
    .unwrap()
    .with_root_certificates(roots)
    .with_no_client_auth();
    tokio_rustls::TlsConnector::from(Arc::new(cfg))
}

async fn tls_connect(addr: &str) -> tokio_rustls::client::TlsStream<TcpStream> {
    let tcp = TcpStream::connect(addr).await.unwrap();
    client()
        .connect(ServerName::try_from("localhost").unwrap(), tcp)
        .await
        .unwrap()
}

/// One HTTPS request; returns status line + headers and the body.
async fn https(addr: &str, method: &str, path: &str, body: &str) -> (String, String) {
    let mut s = tls_connect(addr).await;
    let req = format!(
        "{method} {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\
         Content-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
        body.len()
    );
    s.write_all(req.as_bytes()).await.unwrap();
    let mut out = Vec::new();
    let _ = s.read_to_end(&mut out).await;
    let text = String::from_utf8_lossy(&out).to_string();
    let (head, body) = text.split_once("\r\n\r\n").unwrap_or((&text, ""));
    (head.to_string(), body.to_string())
}

/// Subject CN of the certificate the server presents now.
async fn presented_cn(addr: &str) -> String {
    let s = tls_connect(addr).await;
    let der = s.get_ref().1.peer_certificates().unwrap()[0].clone();
    // The CN is in the DER as plain text: "localhost-a" or "localhost-b".
    let bytes = der.as_ref();
    for n in ["localhost-a", "localhost-b"] {
        if bytes.windows(n.len()).any(|w| w == n.as_bytes()) {
            return n.to_string();
        }
    }
    panic!("unknown certificate");
}

#[tokio::test]
async fn https_and_wss_with_hsts_and_secure_cookies() {
    tebektalk::api::SECURE_COOKIES.store(true, std::sync::atomic::Ordering::Relaxed);
    let store = Arc::new(Store::open_in_memory().unwrap());
    let hash = tebektalk::auth::hash_password("password-123").unwrap();
    store.create_user("ana", "", &hash, Role::Member).unwrap();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap().to_string();
    let tls = tebektalk::tls::acceptor(fixture("tls-a.crt"), fixture("tls-a.key")).unwrap();
    tokio::spawn(tebektalk::server::serve_tls(
        listener,
        tebektalk::server::App::new(store.clone()),
        tls,
    ));

    let (head, _) = https(&addr, "GET", "/", "").await;
    assert!(head.starts_with("HTTP/1.1 200"), "{head}");
    assert!(
        head.to_ascii_lowercase()
            .contains("strict-transport-security: max-age=31536000"),
        "{head}"
    );

    let (head, body) = https(
        &addr,
        "POST",
        "/api/login",
        r#"{"name":"ana","password":"password-123"}"#,
    )
    .await;
    assert!(head.starts_with("HTTP/1.1 200"), "{head}");
    let cookie = head
        .lines()
        .find(|l| l.to_ascii_lowercase().starts_with("set-cookie:"))
        .unwrap();
    assert!(cookie.contains("; Secure"), "{cookie}");
    let token = serde_json::from_str::<serde_json::Value>(&body).unwrap()["token"]
        .as_str()
        .unwrap()
        .to_string();

    // The event stream over the same TLS port.
    let stream = tls_connect(&addr).await;
    let mut req = "wss://localhost/api/ws".into_client_request().unwrap();
    req.headers_mut()
        .insert("authorization", format!("Bearer {token}").parse().unwrap());
    let (mut ws, _) = tokio_tungstenite::client_async(req, stream).await.unwrap();
    let hello = ws.next().await.unwrap().unwrap();
    assert!(hello.to_text().unwrap().contains("\"hello\""));

    // Plain HTTP to the TLS port gets no answer.
    let mut plain = TcpStream::connect(&addr).await.unwrap();
    plain
        .write_all(b"GET / HTTP/1.1\r\nHost: localhost\r\n\r\n")
        .await
        .unwrap();
    let mut out = Vec::new();
    let _ = tokio::time::timeout(Duration::from_secs(3), plain.read_to_end(&mut out)).await;
    assert!(!String::from_utf8_lossy(&out).contains("200 OK"));
}

#[tokio::test]
async fn renewed_certificate_files_are_used_without_a_restart() {
    let dir = std::env::temp_dir().join(format!("tebektalk-tls-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let (cert, key) = (dir.join("cert.pem"), dir.join("key.pem"));
    std::fs::copy(fixture("tls-a.crt"), &cert).unwrap();
    std::fs::copy(fixture("tls-a.key"), &key).unwrap();
    let tls = tebektalk::tls::acceptor_checking_every(
        cert.clone(),
        key.clone(),
        Duration::from_millis(100),
    )
    .unwrap();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap().to_string();
    let store = Arc::new(Store::open_in_memory().unwrap());
    tokio::spawn(tebektalk::server::serve_tls(
        listener,
        tebektalk::server::App::new(store),
        tls,
    ));
    assert_eq!(presented_cn(&addr).await, "localhost-a");

    // Half a renewal (new certificate, old key) is not taken...
    tokio::time::sleep(Duration::from_millis(1100)).await; // a new mtime
    std::fs::copy(fixture("tls-b.crt"), &cert).unwrap();
    tokio::time::sleep(Duration::from_millis(400)).await;
    assert_eq!(presented_cn(&addr).await, "localhost-a");
    // ...the whole one is.
    std::fs::copy(fixture("tls-b.key"), &key).unwrap();
    let mut cn = String::new();
    for _ in 0..30 {
        cn = presented_cn(&addr).await;
        if cn == "localhost-b" {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert_eq!(cn, "localhost-b");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_key_that_does_not_match_the_certificate_is_refused() {
    let e = tebektalk::tls::load(&fixture("tls-a.crt"), &fixture("tls-b.key")).unwrap_err();
    assert!(e.contains("certificate and key"), "{e}");
    assert!(tebektalk::tls::load(&fixture("tls-a.crt"), &fixture("missing.key")).is_err());
}

#[tokio::test]
async fn plain_http_port_redirects_to_https() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap().to_string();
    tokio::spawn(tebektalk::server::redirect_to_https(listener, 8443));
    for (host, want) in [
        (
            "chat.example.com",
            Some("https://chat.example.com:8443/a/b?c=1"),
        ),
        (
            "chat.example.com:80",
            Some("https://chat.example.com:8443/a/b?c=1"),
        ),
        ("[::1]:80", Some("https://[::1]:8443/a/b?c=1")),
        ("evil.com/x", None),
    ] {
        let mut s = TcpStream::connect(&addr).await.unwrap();
        s.write_all(
            format!("GET /a/b?c=1 HTTP/1.1\r\nHost: {host}\r\nConnection: close\r\n\r\n")
                .as_bytes(),
        )
        .await
        .unwrap();
        let mut out = Vec::new();
        s.read_to_end(&mut out).await.unwrap();
        let text = String::from_utf8_lossy(&out).to_ascii_lowercase();
        match want {
            Some(loc) => {
                assert!(text.starts_with("http/1.1 308"), "{text}");
                assert!(
                    text.contains(&format!("location: {}", loc.to_ascii_lowercase())),
                    "{host}: {text}"
                );
            }
            None => assert!(text.starts_with("http/1.1 400"), "{host}: {text}"),
        }
    }
}

/// The program refuses to serve plain HTTP on a network address unless told
/// a TLS proxy is in front.
#[test]
fn serve_refuses_plain_http_on_the_network() {
    let bin = env!("CARGO_BIN_EXE_tebektalk");
    let dir = std::env::temp_dir().join(format!("tebektalk-cli-{}", std::process::id()));
    let out = std::process::Command::new(bin)
        .args(["serve", "--no-push", "--data"])
        .arg(&dir)
        .args(["--listen", "0.0.0.0:0"])
        .output()
        .unwrap();
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("--behind-tls-proxy"));
    for bad in [
        vec!["--tls-cert", "x.pem"],
        vec!["--redirect-http", "127.0.0.1:0"],
    ] {
        let out = std::process::Command::new(bin)
            .args(["serve", "--no-push", "--data"])
            .arg(&dir)
            .args(&bad)
            .output()
            .unwrap();
        assert!(!out.status.success(), "{bad:?}");
    }
    let _ = std::fs::remove_dir_all(&dir);
}
