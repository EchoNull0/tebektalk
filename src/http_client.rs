//! A small HTTPS client for talking to an identity provider (discovery,
//! keys, token exchange). HTTP without TLS only to this machine.

use http_body_util::{BodyExt, Full, Limited};
use hyper::body::Bytes;
use hyper_util::rt::TokioIo;
use std::sync::Arc;
use std::time::Duration;
use tokio::net::TcpStream;

const TIMEOUT: Duration = Duration::from_secs(15);
const MAX_BODY: usize = 1024 * 1024;

pub struct Reply {
    pub status: u16,
    pub body: Vec<u8>,
    /// `Retry-After` in seconds, if the server sent one in that form.
    pub retry_after: Option<u64>,
}

// ring: the provider Tebekey uses; no post-quantum key exchange yet.
#[allow(deprecated)]
pub fn tls_connector() -> tokio_rustls::TlsConnector {
    let mut roots = tokio_rustls::rustls::RootCertStore::empty();
    roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
    let cfg = tokio_rustls::rustls::ClientConfig::builder_with_provider(Arc::new(
        tokio_rustls::rustls::crypto::ring::default_provider(),
    ))
    .with_safe_default_protocol_versions()
    .expect("TLS versions")
    .with_root_certificates(roots)
    .with_no_client_auth();
    tokio_rustls::TlsConnector::from(Arc::new(cfg))
}

/// Scheme, host, port and path of an http(s) URL. Plain http is accepted only
/// for loopback hosts.
pub fn split_url(url: &str) -> Result<(bool, String, u16, String), String> {
    let (tls, rest) = if let Some(r) = url.strip_prefix("https://") {
        (true, r)
    } else if let Some(r) = url.strip_prefix("http://") {
        (false, r)
    } else {
        return Err(format!("{url}: not an http(s) URL"));
    };
    let (hostport, path) = match rest.find('/') {
        Some(i) => (&rest[..i], &rest[i..]),
        None => (rest, "/"),
    };
    if hostport.contains('@') {
        return Err(format!("{url}: no user info in URLs"));
    }
    let (host, port) = match hostport.rsplit_once(':') {
        Some((h, p)) if !h.ends_with(']') || hostport.starts_with('[') => {
            (h, p.parse().map_err(|_| format!("{url}: bad port"))?)
        }
        _ => (hostport, if tls { 443 } else { 80 }),
    };
    let host = host.trim_matches(['[', ']']).to_string();
    if host.is_empty() {
        return Err(format!("{url}: no host"));
    }
    if !tls && !matches!(host.as_str(), "localhost" | "127.0.0.1" | "::1") {
        return Err(format!(
            "{url}: https required (http only for this machine)"
        ));
    }
    Ok((tls, host, port, path.to_string()))
}

pub async fn request(
    method: &str,
    url: &str,
    headers: &[(&str, String)],
    body: Option<Vec<u8>>,
) -> Result<Reply, String> {
    tokio::time::timeout(TIMEOUT, request_inner(method, url, headers, body))
        .await
        .map_err(|_| format!("{url}: timed out"))?
}

async fn request_inner(
    method: &str,
    url: &str,
    headers: &[(&str, String)],
    body: Option<Vec<u8>>,
) -> Result<Reply, String> {
    let (tls, host, port, path) = split_url(url)?;
    let tcp = TcpStream::connect((host.as_str(), port))
        .await
        .map_err(|e| format!("{host}:{port}: {e}"))?;
    let mut req = hyper::Request::builder()
        .method(method)
        .uri(&path)
        .header(
            "host",
            if port == 443 || port == 80 {
                host.clone()
            } else {
                format!("{host}:{port}")
            },
        )
        .header("user-agent", "tebektalk")
        .header("accept", "application/json");
    for (k, v) in headers {
        req = req.header(*k, v);
    }
    let req = req
        .body(Full::new(Bytes::from(body.unwrap_or_default())))
        .map_err(|e| e.to_string())?;
    let resp = if tls {
        let name = tokio_rustls::rustls::pki_types::ServerName::try_from(host.clone())
            .map_err(|_| format!("bad host name {host}"))?;
        let stream = tls_connector()
            .connect(name, tcp)
            .await
            .map_err(|e| format!("TLS {host}: {e}"))?;
        send(TokioIo::new(stream), req).await?
    } else {
        send(TokioIo::new(tcp), req).await?
    };
    Ok(resp)
}

async fn send<S>(io: TokioIo<S>, req: hyper::Request<Full<Bytes>>) -> Result<Reply, String>
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send + 'static,
{
    let (mut sender, conn) = hyper::client::conn::http1::handshake(io)
        .await
        .map_err(|e| e.to_string())?;
    tokio::spawn(async move {
        let _ = conn.await;
    });
    let resp = sender.send_request(req).await.map_err(|e| e.to_string())?;
    let status = resp.status().as_u16();
    let retry_after = resp
        .headers()
        .get("retry-after")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.trim().parse().ok());
    let body = Limited::new(resp.into_body(), MAX_BODY)
        .collect()
        .await
        .map_err(|_| "response too large or cut off".to_string())?
        .to_bytes()
        .to_vec();
    Ok(Reply {
        status,
        body,
        retry_after,
    })
}

#[cfg(test)]
mod tests {
    use super::split_url;

    #[test]
    fn urls() {
        assert_eq!(
            split_url("https://id.example.com/realms/x/.well-known").unwrap(),
            (
                true,
                "id.example.com".into(),
                443,
                "/realms/x/.well-known".into()
            )
        );
        assert_eq!(split_url("http://127.0.0.1:9000").unwrap().2, 9000);
        assert!(
            split_url("http://id.example.com/").is_err(),
            "plain http only to this machine"
        );
        assert!(split_url("https://u:p@id.example.com/").is_err());
        assert!(split_url("ftp://x").is_err());
    }
}
