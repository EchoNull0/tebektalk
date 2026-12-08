//! Uploaded files, on local disk or in an S3-compatible bucket.
//!
//! Each file is stored once under a random key (`DIR/ab/abcdef…`, or
//! `PREFIX/ab/abcdef…` in a bucket). An upload is written to `DIR/tmp` first
//! and moved into place (renamed, or sent to the bucket) only when complete,
//! so a half-written upload is never visible. The database maps message
//! attachments to keys.

use crate::util::random_token;
use futures_util::StreamExt;
use http_body_util::BodyExt;
use http_body_util::BodyStream;
use hyper::body::{Bytes, Incoming};
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};
use tokio::io::AsyncWriteExt;

pub const DEFAULT_MAX_UPLOAD: u64 = 25 * 1024 * 1024;

/// Largest preview image a browser may store next to an uploaded picture.
/// Previews are made by the uploader's browser (at most 640×480), so the
/// server never decodes an image itself.
pub const MAX_THUMB: u64 = 128 * 1024;

/// Pictures that get a preview, which is itself one of these types. GIFs
/// keep their animation by being shown whole.
pub fn thumb_type(mime: &str) -> bool {
    matches!(mime, "image/png" | "image/jpeg" | "image/webp")
}

#[derive(Debug)]
pub struct Files {
    dir: PathBuf,
    /// Where finished files go instead of `dir`.
    bucket: Option<crate::s3::Bucket>,
    pub max_upload: u64,
}

#[derive(Debug, PartialEq)]
pub enum UploadError {
    TooLarge,
    Empty,
    Io(String),
}

/// Why stored bytes could not be read.
#[derive(Debug, PartialEq)]
pub enum ReadError {
    /// Not there (deleted meanwhile, or lost).
    Missing(String),
    /// The bucket did not answer as it should.
    Failed(String),
}

pub type Body = http_body_util::combinators::BoxBody<Bytes, std::io::Error>;

fn valid_key(key: &str) -> bool {
    key.len() >= 16
        && key
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

impl Files {
    pub fn new(dir: &Path, max_upload: u64) -> std::io::Result<Files> {
        std::fs::create_dir_all(dir.join("tmp"))?;
        // Leftovers of uploads cut off by a crash.
        if let Ok(rd) = std::fs::read_dir(dir.join("tmp")) {
            for e in rd.flatten() {
                let _ = std::fs::remove_file(e.path());
            }
        }
        Ok(Files {
            dir: dir.to_path_buf(),
            bucket: None,
            max_upload,
        })
    }

    /// Finished files go to `bucket`; `dir` holds only uploads in progress.
    pub fn with_bucket(
        dir: &Path,
        max_upload: u64,
        bucket: crate::s3::Bucket,
    ) -> std::io::Result<Files> {
        let mut f = Files::new(dir, max_upload)?;
        f.bucket = Some(bucket);
        Ok(f)
    }

    pub fn bucket(&self) -> Option<&crate::s3::Bucket> {
        self.bucket.as_ref()
    }

    /// The file on local disk (none for a bad key).
    pub fn path(&self, key: &str) -> Option<PathBuf> {
        valid_key(key).then(|| self.dir.join(&key[..2]).join(key))
    }

    /// Deletes a stored file. From a bucket in the background: callers hold
    /// the database and must not wait on the network.
    pub fn remove(&self, key: &str) {
        if !valid_key(key) {
            return;
        }
        let Some(bucket) = &self.bucket else {
            if let Some(p) = self.path(key) {
                let _ = std::fs::remove_file(p);
            }
            return;
        };
        let Ok(rt) = tokio::runtime::Handle::try_current() else {
            eprintln!("file {key} left in the bucket: no runtime to delete it");
            return;
        };
        let (bucket, key) = (bucket.clone(), key.to_string());
        rt.spawn(async move {
            if let Err(e) = bucket.delete(&key).await {
                eprintln!("file {key} left in the bucket: {e}");
            }
        });
    }

    /// Streams a request body to storage. Returns the new key and the size.
    pub async fn receive(&self, body: Incoming) -> Result<(String, u64), UploadError> {
        self.receive_max(body, self.max_upload).await
    }

    /// Like `receive`, with a smaller limit (previews).
    pub async fn receive_max(
        &self,
        body: Incoming,
        max: u64,
    ) -> Result<(String, u64), UploadError> {
        let key = random_token();
        let tmp = self.dir.join("tmp").join(&key);
        let r = self.write(body, &tmp, max).await;
        let (size, sha256) = match r {
            Ok(x) => x,
            Err(e) => {
                let _ = tokio::fs::remove_file(&tmp).await;
                return Err(e);
            }
        };
        if let Some(bucket) = &self.bucket {
            let put = bucket.put_file(&key, &tmp, size, &sha256).await;
            let _ = tokio::fs::remove_file(&tmp).await;
            return put.map(|()| (key, size)).map_err(UploadError::Io);
        }
        let dest = self.path(&key).ok_or(UploadError::Io("bad key".into()))?;
        let io = |e: std::io::Error| UploadError::Io(e.to_string());
        let moved = async {
            tokio::fs::create_dir_all(dest.parent().unwrap_or(&self.dir)).await?;
            tokio::fs::rename(&tmp, &dest).await
        }
        .await;
        if let Err(e) = moved {
            let _ = tokio::fs::remove_file(&tmp).await;
            return Err(io(e));
        }
        Ok((key, size))
    }

    /// The size and hex SHA-256 of what was written.
    async fn write(
        &self,
        body: Incoming,
        tmp: &Path,
        max: u64,
    ) -> Result<(u64, String), UploadError> {
        let io = |e: std::io::Error| UploadError::Io(e.to_string());
        let mut f = tokio::fs::File::create(tmp).await.map_err(io)?;
        let mut stream = BodyStream::new(body);
        let mut size: u64 = 0;
        let mut hash = Sha256::new();
        while let Some(frame) = stream.next().await {
            let frame = frame.map_err(|e| UploadError::Io(e.to_string()))?;
            let Ok(data) = frame.into_data() else {
                continue;
            };
            size += data.len() as u64;
            if size > max {
                return Err(UploadError::TooLarge);
            }
            hash.update(&data);
            f.write_all(&data).await.map_err(io)?;
        }
        if size == 0 {
            return Err(UploadError::Empty);
        }
        if self.bucket.is_none() {
            // Acknowledged only once durable, like messages. (A bucket
            // answers the upload only once it has the object.)
            f.sync_all().await.map_err(io)?;
        } else {
            f.flush().await.map_err(io)?;
        }
        let sha: String = hash.finalize().iter().map(|b| format!("{b:02x}")).collect();
        Ok((size, sha))
    }

    /// `len` bytes of a stored file of `size` bytes, from `start`.
    pub async fn read(
        &self,
        key: &str,
        size: u64,
        start: u64,
        len: u64,
    ) -> Result<Body, ReadError> {
        if !valid_key(key) {
            return Err(ReadError::Missing("bad key".into()));
        }
        if let Some(bucket) = &self.bucket {
            let range = (start > 0 || len < size).then(|| (start, start + len - 1));
            return match bucket.get(key, range, len).await {
                Ok(body) => Ok(body.map_err(std::io::Error::other).boxed()),
                Err(crate::s3::GetError::NotFound) => {
                    Err(ReadError::Missing("not in the bucket".into()))
                }
                Err(crate::s3::GetError::Failed(e)) => Err(ReadError::Failed(e)),
            };
        }
        let path = self.path(key).ok_or(ReadError::Missing("bad key".into()))?;
        let mut file = tokio::fs::File::open(&path)
            .await
            .map_err(|e| ReadError::Missing(e.to_string()))?;
        if start > 0 {
            use tokio::io::AsyncSeekExt;
            file.seek(std::io::SeekFrom::Start(start))
                .await
                .map_err(|e| ReadError::Failed(e.to_string()))?;
        }
        let body = tokio::io::AsyncReadExt::take(file, len);
        let stream = futures_util::stream::unfold(body, |mut f| async move {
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
        Ok(BodyExt::boxed(http_body_util::StreamBody::new(stream)))
    }

    /// A whole small stored file (previews), at most `max` bytes.
    pub async fn read_small(&self, key: &str, max: u64) -> Result<Vec<u8>, ReadError> {
        if !valid_key(key) {
            return Err(ReadError::Missing("bad key".into()));
        }
        if let Some(bucket) = &self.bucket {
            return bucket
                .get_all(key, usize::try_from(max).unwrap_or(usize::MAX))
                .await
                .map_err(|e| match e {
                    crate::s3::GetError::NotFound => ReadError::Missing("not in the bucket".into()),
                    crate::s3::GetError::Failed(e) => ReadError::Failed(e),
                });
        }
        let path = self.path(key).ok_or(ReadError::Missing("bad key".into()))?;
        tokio::fs::read(path)
            .await
            .map_err(|e| ReadError::Missing(e.to_string()))
    }
}

/// Types shown inline in the browser. Everything else is downloaded, never
/// rendered: an uploaded HTML or SVG file could otherwise run script on this
/// origin. Videos and audio are played by the browser's media element only;
/// with `nosniff` and the sandbox policy a file labelled `video/mp4` that is
/// really HTML is never parsed as a page.
pub fn inline_type(mime: &str) -> bool {
    matches!(
        mime,
        "image/png"
            | "image/jpeg"
            | "image/gif"
            | "image/webp"
            | "video/mp4"
            | "video/webm"
            | "audio/mpeg"
            | "audio/mp4"
            | "audio/x-m4a"
            | "audio/ogg"
            | "audio/webm"
            | "audio/wav"
    )
}

/// What to send for a `Range` request header (RFC 9110 §14).
#[derive(Debug, PartialEq, Eq)]
pub enum Range {
    /// The whole file (no header, a form we do not serve, or a stale `If-Range`).
    Full,
    /// Bytes `start..=end`.
    Part(u64, u64),
    /// 416: the one range asked for lies past the end.
    Unsatisfiable,
}

/// One `bytes=` range. Several ranges, other units and bad syntax are
/// ignored (a server may always answer with the whole file); only a
/// well-formed range past the end is refused.
pub fn parse_range(header: Option<&str>, size: u64) -> Range {
    let Some(h) = header else {
        return Range::Full;
    };
    let Some((unit, spec)) = h.trim().split_once('=') else {
        return Range::Full;
    };
    if !unit.trim().eq_ignore_ascii_case("bytes") || spec.contains(',') {
        return Range::Full;
    }
    let Some((a, b)) = spec.trim().split_once('-') else {
        return Range::Full;
    };
    let num = |s: &str| {
        (!s.is_empty() && s.bytes().all(|c| c.is_ascii_digit()))
            .then(|| s.parse::<u64>().ok())
            .flatten()
    };
    match (a.is_empty(), num(a), num(b)) {
        // bytes=-N: the last N bytes.
        (true, _, Some(n)) => {
            if n == 0 || size == 0 {
                Range::Unsatisfiable
            } else {
                Range::Part(size - n.min(size), size - 1)
            }
        }
        (false, Some(start), end) if b.is_empty() || end.is_some() => {
            if end.is_some_and(|e| e < start) {
                Range::Full
            } else if start >= size {
                Range::Unsatisfiable
            } else {
                Range::Part(start, end.map_or(size - 1, |e| e.min(size - 1)))
            }
        }
        _ => Range::Full,
    }
}

/// A declared content type, if it is a plain `type/subtype`.
pub fn clean_mime(ct: Option<&str>) -> String {
    let m = ct
        .unwrap_or("")
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    let ok = m.len() <= 100
        && m.split_once('/').is_some_and(|(a, b)| {
            !a.is_empty()
                && !b.is_empty()
                && m.bytes()
                    .all(|c| c.is_ascii_alphanumeric() || b"/.+-_".contains(&c))
        });
    if ok {
        m
    } else {
        "application/octet-stream".to_string()
    }
}

/// `Content-Disposition` with an ASCII fallback and the UTF-8 name (RFC 6266).
pub fn disposition(inline: bool, name: &str) -> String {
    let ascii: String = name
        .chars()
        .map(|c| {
            if c.is_ascii_graphic() && c != '"' && c != '\\' || c == ' ' {
                c
            } else {
                '_'
            }
        })
        .collect();
    let mut enc = String::new();
    for b in name.bytes() {
        if b.is_ascii_alphanumeric() || b"-._~".contains(&b) {
            enc.push(b as char);
        } else {
            enc.push_str(&format!("%{b:02X}"));
        }
    }
    let kind = if inline { "inline" } else { "attachment" };
    format!("{kind}; filename=\"{ascii}\"; filename*=UTF-8''{enc}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ranges() {
        use Range::*;
        let r = |h: &str, size| parse_range(Some(h), size);
        assert_eq!(parse_range(None, 10), Full);
        assert_eq!(r("bytes=0-0", 10), Part(0, 0));
        assert_eq!(r("bytes=2-5", 10), Part(2, 5));
        assert_eq!(r("Bytes = 2-", 10), Part(2, 9));
        assert_eq!(r("bytes=2-99", 10), Part(2, 9));
        assert_eq!(r("bytes=-3", 10), Part(7, 9));
        assert_eq!(r("bytes=-30", 10), Part(0, 9));
        assert_eq!(r("bytes=9-9", 10), Part(9, 9));
        assert_eq!(r("bytes=10-", 10), Unsatisfiable);
        assert_eq!(r("bytes=10-20", 10), Unsatisfiable);
        assert_eq!(r("bytes=-0", 10), Unsatisfiable);
        assert_eq!(r("bytes=0-", 0), Unsatisfiable);
        assert_eq!(r("bytes=-1", 0), Unsatisfiable);
        // Ignored: served whole.
        for h in [
            "bytes=5-2",
            "bytes=0-1,4-5",
            "items=0-1",
            "bytes=",
            "bytes=-",
            "bytes=a-b",
            "bytes=+1-2",
            "bytes=1",
            "bytes=99999999999999999999-",
        ] {
            assert_eq!(r(h, 10), Full, "{h}");
        }
    }

    #[test]
    fn names_and_types() {
        assert_eq!(clean_mime(Some("Image/PNG; charset=x")), "image/png");
        assert_eq!(
            clean_mime(Some("text/html\r\nx: y")),
            "application/octet-stream"
        );
        assert_eq!(clean_mime(None), "application/octet-stream");
        assert!(!inline_type("image/svg+xml"));
        assert!(thumb_type("image/jpeg") && thumb_type("image/webp"));
        assert!(!thumb_type("image/gif") && !thumb_type("image/svg+xml"));
        assert!(inline_type("video/mp4") && inline_type("video/webm"));
        assert!(!inline_type("video/quicktime") && !inline_type("video/x-msvideo"));
        assert!(
            inline_type("audio/mpeg") && inline_type("audio/ogg") && inline_type("audio/x-m4a")
        );
        assert!(!inline_type("audio/x-ms-wma") && !inline_type("audio/midi"));
        assert_eq!(
            disposition(false, "보고서 \"최종\".pdf"),
            "attachment; filename=\"___ ____.pdf\"; filename*=UTF-8''%EB%B3%B4%EA%B3%A0%EC%84%9C%20%22%EC%B5%9C%EC%A2%85%22.pdf"
        );
        assert!(
            Files::new(&std::env::temp_dir().join("tebektalk-files-unit"), 1)
                .unwrap()
                .path("../../etc/passwd")
                .is_none()
        );
    }
}
