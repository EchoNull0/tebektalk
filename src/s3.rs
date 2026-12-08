//! Uploaded files in an S3-compatible bucket (AWS S3, Girnel, MinIO, …).
//!
//! Path-style addressing (`https://HOST/BUCKET/PREFIX/ab/KEY`), Signature
//! Version 4 in the `Authorization` header with the payload's SHA-256, one
//! connection per request. Objects use the same `ab/KEY` layout as
//! `DATA/files`, so moving from disk is a plain copy of that tree.

use http_body_util::combinators::BoxBody;
use http_body_util::{BodyExt, Empty};
use hyper::body::{Bytes, Incoming};
use hyper_util::rt::TokioIo;
use ring::hmac;
use sha2::{Digest, Sha256};
use std::time::Duration;
use tokio::net::TcpStream;

/// SHA-256 of nothing, for requests without a body.
const EMPTY_SHA256: &str = "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855";
/// Until the answer's headers arrive (the whole body, for an upload).
const HEAD_TIMEOUT: Duration = Duration::from_secs(30);
const PUT_TIMEOUT: Duration = Duration::from_secs(600);

pub type Body = BoxBody<Bytes, std::io::Error>;

#[derive(Clone)]
pub struct Bucket {
    tls: bool,
    host: String,
    port: u16,
    /// `/BUCKET` or `/BUCKET/PREFIX`, URI-encoded, no trailing slash.
    base: String,
    signer: Signer,
}

impl std::fmt::Debug for Bucket {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Bucket({})", self.display())
    }
}

#[derive(Debug, PartialEq)]
pub enum GetError {
    NotFound,
    Failed(String),
}

/// RFC 3986 unreserved characters stay; everything else is %XX (S3 encodes
/// each path segment once).
fn uri_encode(s: &str) -> String {
    let mut out = String::new();
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || b"-._~".contains(&b) {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

/// `YYYYMMDDTHHMMSSZ` for a Unix time.
pub fn amz_date(unix: i64) -> String {
    let (y, m, d) = crate::util::civil(unix.div_euclid(86400));
    let s = unix.rem_euclid(86400);
    format!(
        "{y:04}{m:02}{d:02}T{:02}{:02}{:02}Z",
        s / 3600,
        s % 3600 / 60,
        s % 60
    )
}

/// Who signs, and for which region.
#[derive(Clone)]
pub struct Signer {
    pub region: String,
    pub access_key: String,
    pub secret_key: String,
}

impl Signer {
    /// The `Authorization` header for a request with no query string. `headers`
    /// are the ones to sign, `host` among them.
    pub fn authorization(
        &self,
        method: &str,
        path: &str,
        headers: &[(&str, String)],
        payload_sha256: &str,
        amz_date: &str,
    ) -> String {
        let (region, access_key, secret_key) = (&self.region, &self.access_key, &self.secret_key);
        let mut h: Vec<(String, String)> = headers
            .iter()
            .map(|(k, v)| (k.to_ascii_lowercase(), v.trim().to_string()))
            .collect();
        h.sort();
        let canonical_headers: String = h.iter().map(|(k, v)| format!("{k}:{v}\n")).collect();
        let signed: Vec<&str> = h.iter().map(|(k, _)| k.as_str()).collect();
        let signed = signed.join(";");
        let canonical =
            format!("{method}\n{path}\n\n{canonical_headers}\n{signed}\n{payload_sha256}");
        let day = &amz_date[..8];
        let scope = format!("{day}/{region}/s3/aws4_request");
        let to_sign = format!(
            "AWS4-HMAC-SHA256\n{amz_date}\n{scope}\n{}",
            hex(&Sha256::digest(canonical.as_bytes()))
        );
        let mac = |key: &[u8], data: &str| {
            hmac::sign(&hmac::Key::new(hmac::HMAC_SHA256, key), data.as_bytes())
                .as_ref()
                .to_vec()
        };
        let mut key = mac(format!("AWS4{secret_key}").as_bytes(), day);
        for part in [region.as_str(), "s3", "aws4_request"] {
            key = mac(&key, part);
        }
        let signature = hex(&mac(&key, &to_sign));
        format!(
            "AWS4-HMAC-SHA256 Credential={access_key}/{scope}, SignedHeaders={signed}, Signature={signature}"
        )
    }
}

impl Bucket {
    /// `url` is `https://HOST[:PORT]/BUCKET[/PREFIX]` (plain http only to
    /// this machine).
    pub fn new(
        url: &str,
        region: &str,
        access_key: &str,
        secret_key: &str,
    ) -> Result<Bucket, String> {
        let (tls, host, port, path) = crate::http_client::split_url(url)?;
        if path.contains(['?', '#']) {
            return Err(format!("{url}: no query or fragment"));
        }
        let segments: Vec<&str> = path.split('/').filter(|s| !s.is_empty()).collect();
        if segments.is_empty() {
            return Err(format!(
                "{url}: give the bucket, e.g. https://s3.example.com/BUCKET"
            ));
        }
        if segments.iter().any(|s| *s == "." || *s == "..") {
            return Err(format!("{url}: no . or .. in the path"));
        }
        if access_key.is_empty() || secret_key.is_empty() || region.is_empty() {
            return Err("empty access key, secret key or region".into());
        }
        let base: String = segments
            .iter()
            .map(|s| format!("/{}", uri_encode(s)))
            .collect();
        Ok(Bucket {
            tls,
            host,
            port,
            base,
            signer: Signer {
                region: region.to_string(),
                access_key: access_key.to_string(),
                secret_key: secret_key.to_string(),
            },
        })
    }

    /// Where the bucket is, without credentials, for logs.
    pub fn display(&self) -> String {
        let scheme = if self.tls { "https" } else { "http" };
        format!("{scheme}://{}{}", self.host_header(), self.base)
    }

    fn host_header(&self) -> String {
        let default = if self.tls { 443 } else { 80 };
        let host = if self.host.contains(':') {
            format!("[{}]", self.host)
        } else {
            self.host.clone()
        };
        if self.port == default {
            host
        } else {
            format!("{host}:{}", self.port)
        }
    }

    /// The object for a file key: `BASE/ab/KEY`. Keys are URL-safe already.
    fn object(&self, key: &str) -> String {
        format!("{}/{}/{}", self.base, &key[..2], uri_encode(key))
    }

    async fn send(
        &self,
        method: &str,
        path: &str,
        extra: &[(&str, String)],
        payload_sha256: &str,
        body: Body,
        timeout: Duration,
    ) -> Result<hyper::Response<Incoming>, String> {
        let date = amz_date(crate::util::now());
        let mut signed: Vec<(&str, String)> = vec![
            ("host", self.host_header()),
            ("x-amz-content-sha256", payload_sha256.to_string()),
            ("x-amz-date", date.clone()),
        ];
        signed.extend(extra.iter().cloned());
        let auth = self
            .signer
            .authorization(method, path, &signed, payload_sha256, &date);
        let mut req = hyper::Request::builder()
            .method(method)
            .uri(path)
            .header("user-agent", "tebektalk")
            .header("authorization", auth);
        for (k, v) in &signed {
            req = req.header(*k, v);
        }
        let req = req.body(body).map_err(|e| e.to_string())?;
        let fut = async {
            let tcp = TcpStream::connect((self.host.as_str(), self.port))
                .await
                .map_err(|e| format!("{}: {e}", self.display()))?;
            if self.tls {
                let name = tokio_rustls::rustls::pki_types::ServerName::try_from(self.host.clone())
                    .map_err(|_| format!("bad host name {}", self.host))?;
                let s = crate::http_client::tls_connector()
                    .connect(name, tcp)
                    .await
                    .map_err(|e| format!("TLS {}: {e}", self.host))?;
                exchange(TokioIo::new(s), req).await
            } else {
                exchange(TokioIo::new(tcp), req).await
            }
        };
        tokio::time::timeout(timeout, fut)
            .await
            .map_err(|_| format!("{}: timed out", self.display()))?
    }

    /// Uploads a finished file of `size` bytes whose SHA-256 is known.
    pub async fn put_file(
        &self,
        key: &str,
        file: &std::path::Path,
        size: u64,
        sha256: &str,
    ) -> Result<(), String> {
        let f = tokio::fs::File::open(file)
            .await
            .map_err(|e| e.to_string())?;
        let body = file_body(f, size);
        let path = self.object(key);
        let r = self
            .send(
                "PUT",
                &path,
                &[("content-length", size.to_string())],
                sha256,
                body,
                PUT_TIMEOUT,
            )
            .await?;
        expect_ok(r, "PUT").await
    }

    /// Bytes `start..start+len` (all of them when `whole`). The answer's
    /// length is checked, so a changed or cut object is an error, not a
    /// short download.
    pub async fn get(
        &self,
        key: &str,
        range: Option<(u64, u64)>,
        expect_len: u64,
    ) -> Result<Incoming, GetError> {
        let path = self.object(key);
        let extra: Vec<(&str, String)> = range
            .map(|(a, b)| vec![("range", format!("bytes={a}-{b}"))])
            .unwrap_or_default();
        let r = self
            .send("GET", &path, &extra, EMPTY_SHA256, empty(), HEAD_TIMEOUT)
            .await
            .map_err(GetError::Failed)?;
        let status = r.status().as_u16();
        let want = if range.is_some() { 206 } else { 200 };
        if status == 404 {
            return Err(GetError::NotFound);
        }
        if status != want {
            return Err(GetError::Failed(describe(r, "GET").await));
        }
        let len = r
            .headers()
            .get("content-length")
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.parse::<u64>().ok());
        if len != Some(expect_len) {
            return Err(GetError::Failed(format!(
                "GET {key}: {len:?} bytes, expected {expect_len}"
            )));
        }
        Ok(r.into_body())
    }

    /// A whole small object, at most `max` bytes.
    pub async fn get_all(&self, key: &str, max: usize) -> Result<Vec<u8>, GetError> {
        let path = self.object(key);
        let r = self
            .send("GET", &path, &[], EMPTY_SHA256, empty(), HEAD_TIMEOUT)
            .await
            .map_err(GetError::Failed)?;
        match r.status().as_u16() {
            200 => {}
            404 => return Err(GetError::NotFound),
            _ => return Err(GetError::Failed(describe(r, "GET").await)),
        }
        let body = http_body_util::Limited::new(r.into_body(), max)
            .collect()
            .await
            .map_err(|_| GetError::Failed(format!("GET {key}: too large or cut off")))?;
        Ok(body.to_bytes().to_vec())
    }

    pub async fn delete(&self, key: &str) -> Result<(), String> {
        let path = self.object(key);
        self.delete_path(&path).await
    }

    async fn delete_path(&self, path: &str) -> Result<(), String> {
        let r = self
            .send("DELETE", path, &[], EMPTY_SHA256, empty(), HEAD_TIMEOUT)
            .await?;
        // 404: gone already, which is what was wanted.
        if r.status().as_u16() == 404 {
            return Ok(());
        }
        expect_ok(r, "DELETE").await
    }

    /// At start: writes, reads back and deletes a small object, so wrong
    /// credentials or a missing bucket stop the server instead of the first
    /// upload.
    pub async fn check(&self) -> Result<(), String> {
        let path = format!("{}/.tebektalk-check", self.base);
        let data = Bytes::from_static(b"ok");
        let sha = hex(&Sha256::digest(&data));
        let body = http_body_util::Full::new(data.clone())
            .map_err(|never| match never {})
            .boxed();
        let r = self
            .send(
                "PUT",
                &path,
                &[("content-length", data.len().to_string())],
                &sha,
                body,
                HEAD_TIMEOUT,
            )
            .await?;
        expect_ok(r, "PUT").await?;
        let r = self
            .send("GET", &path, &[], EMPTY_SHA256, empty(), HEAD_TIMEOUT)
            .await?;
        if r.status().as_u16() != 200 {
            return Err(describe(r, "GET").await);
        }
        let got = http_body_util::Limited::new(r.into_body(), 64)
            .collect()
            .await
            .map_err(|_| "GET: cut off".to_string())?
            .to_bytes();
        if got != data {
            return Err("GET returned other bytes than were put".into());
        }
        self.delete_path(&path).await
    }
}

fn empty() -> Body {
    Empty::new().map_err(|never| match never {}).boxed()
}

fn file_body(f: tokio::fs::File, size: u64) -> Body {
    let f = tokio::io::AsyncReadExt::take(f, size);
    let stream = futures_util::stream::unfold(f, |mut f| async move {
        use tokio::io::AsyncReadExt;
        let mut buf = vec![0u8; 64 * 1024];
        match f.read(&mut buf).await {
            Ok(0) => None,
            Ok(n) => {
                buf.truncate(n);
                Some((Ok(hyper::body::Frame::data(Bytes::from(buf))), f))
            }
            Err(e) => Some((Err(e), f)),
        }
    });
    BodyExt::boxed(http_body_util::StreamBody::new(stream))
}

async fn exchange<S>(
    io: TokioIo<S>,
    req: hyper::Request<Body>,
) -> Result<hyper::Response<Incoming>, String>
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send + 'static,
{
    let (mut sender, conn) = hyper::client::conn::http1::handshake(io)
        .await
        .map_err(|e| e.to_string())?;
    tokio::spawn(async move {
        let _ = conn.await;
    });
    sender.send_request(req).await.map_err(|e| e.to_string())
}

async fn expect_ok(r: hyper::Response<Incoming>, what: &str) -> Result<(), String> {
    if r.status().is_success() {
        // Read to the end so the connection closes cleanly.
        let _ = http_body_util::Limited::new(r.into_body(), 64 * 1024)
            .collect()
            .await;
        Ok(())
    } else {
        Err(describe(r, what).await)
    }
}

/// The status and the start of an error answer (S3 sends an XML `Code`).
async fn describe(r: hyper::Response<Incoming>, what: &str) -> String {
    let status = r.status().as_u16();
    let body = http_body_util::Limited::new(r.into_body(), 4096)
        .collect()
        .await
        .map(|b| b.to_bytes().to_vec())
        .unwrap_or_default();
    let text = String::from_utf8_lossy(&body);
    let code = text
        .split_once("<Code>")
        .and_then(|(_, rest)| rest.split_once("</Code>"))
        .map(|(c, _)| c.to_string());
    match code {
        Some(c) => format!("{what}: {status} {c}"),
        None => format!("{what}: {status}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The "GET Object" example of the S3 Signature Version 4 documentation
    /// ("Examples of how to derive a signing key / Example: GET Object").
    #[test]
    fn aws_example_signature() {
        let signer = Signer {
            region: "us-east-1".into(),
            access_key: "AKIAIOSFODNN7EXAMPLE".into(),
            secret_key: "wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY".into(),
        };
        let auth = signer.authorization(
            "GET",
            "/test.txt",
            &[
                ("Host", "examplebucket.s3.amazonaws.com".into()),
                ("Range", "bytes=0-9".into()),
                ("x-amz-content-sha256", EMPTY_SHA256.into()),
                ("x-amz-date", "20130524T000000Z".into()),
            ],
            EMPTY_SHA256,
            "20130524T000000Z",
        );
        assert_eq!(
            auth,
            "AWS4-HMAC-SHA256 Credential=AKIAIOSFODNN7EXAMPLE/20130524/us-east-1/s3/aws4_request, \
             SignedHeaders=host;range;x-amz-content-sha256;x-amz-date, \
             Signature=f0e8bdb87c964420e857bd35b5d6ed310bd44f0170aba48dd91039c6036bdb41"
        );
    }

    #[test]
    fn dates_and_paths() {
        assert_eq!(amz_date(1_369_353_600), "20130524T000000Z");
        assert_eq!(amz_date(951_825_599), "20000229T115959Z");
        let b = Bucket::new("https://s3.example.com/chat/files+x", "us-east-1", "a", "s").unwrap();
        assert_eq!(
            b.object("abcdefghijklmnop"),
            "/chat/files%2Bx/ab/abcdefghijklmnop"
        );
        assert_eq!(b.display(), "https://s3.example.com/chat/files%2Bx");
        let b = Bucket::new("http://127.0.0.1:9000/b/", "r", "a", "s").unwrap();
        assert_eq!(b.host_header(), "127.0.0.1:9000");
        assert_eq!(b.object("0123456789abcdef"), "/b/01/0123456789abcdef");
        let b = Bucket::new("http://[::1]:9000/b", "r", "a", "s").unwrap();
        assert_eq!(b.host_header(), "[::1]:9000");
        for bad in [
            "https://s3.example.com",
            "https://s3.example.com/",
            "http://s3.example.com/b",
            "https://s3.example.com/b/../c",
            "https://s3.example.com/b?x=1",
        ] {
            assert!(Bucket::new(bad, "r", "a", "s").is_err(), "{bad}");
        }
        assert!(Bucket::new("https://s3.example.com/b", "r", "", "s").is_err());
        let b = Bucket::new("https://s3.example.com/b", "r", "KEYID", "SECRETVALUE").unwrap();
        assert!(!format!("{b:?}").contains("SECRETVALUE"));
    }
}
