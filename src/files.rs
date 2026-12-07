//! Uploaded files on local disk.
//!
//! Each file is stored once under a random key (`DIR/ab/abcdef…`), written to
//! `DIR/tmp` first and renamed into place when complete, so a half-written
//! upload is never visible. The database maps message attachments to keys.

use crate::util::random_token;
use futures_util::StreamExt;
use http_body_util::BodyStream;
use hyper::body::Incoming;
use std::path::{Path, PathBuf};
use tokio::io::AsyncWriteExt;

pub const DEFAULT_MAX_UPLOAD: u64 = 25 * 1024 * 1024;

#[derive(Debug)]
pub struct Files {
    dir: PathBuf,
    pub max_upload: u64,
}

#[derive(Debug, PartialEq)]
pub enum UploadError {
    TooLarge,
    Empty,
    Io(String),
}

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
            max_upload,
        })
    }

    pub fn path(&self, key: &str) -> Option<PathBuf> {
        valid_key(key).then(|| self.dir.join(&key[..2]).join(key))
    }

    pub fn remove(&self, key: &str) {
        if let Some(p) = self.path(key) {
            let _ = std::fs::remove_file(p);
        }
    }

    /// Streams a request body to disk. Returns the new key and the size.
    pub async fn receive(&self, body: Incoming) -> Result<(String, u64), UploadError> {
        let key = random_token();
        let tmp = self.dir.join("tmp").join(&key);
        let r = self.write(body, &tmp).await;
        let size = match r {
            Ok(n) => n,
            Err(e) => {
                let _ = tokio::fs::remove_file(&tmp).await;
                return Err(e);
            }
        };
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

    async fn write(&self, body: Incoming, tmp: &Path) -> Result<u64, UploadError> {
        let io = |e: std::io::Error| UploadError::Io(e.to_string());
        let mut f = tokio::fs::File::create(tmp).await.map_err(io)?;
        let mut stream = BodyStream::new(body);
        let mut size: u64 = 0;
        while let Some(frame) = stream.next().await {
            let frame = frame.map_err(|e| UploadError::Io(e.to_string()))?;
            let Ok(data) = frame.into_data() else {
                continue;
            };
            size += data.len() as u64;
            if size > self.max_upload {
                return Err(UploadError::TooLarge);
            }
            f.write_all(&data).await.map_err(io)?;
        }
        if size == 0 {
            return Err(UploadError::Empty);
        }
        // Acknowledged only once durable, like messages.
        f.sync_all().await.map_err(io)?;
        Ok(size)
    }
}

/// Types shown inline in the browser. Everything else is downloaded, never
/// rendered: an uploaded HTML or SVG file could otherwise run script on this
/// origin.
pub fn inline_type(mime: &str) -> bool {
    matches!(
        mime,
        "image/png" | "image/jpeg" | "image/gif" | "image/webp"
    )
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
    fn names_and_types() {
        assert_eq!(clean_mime(Some("Image/PNG; charset=x")), "image/png");
        assert_eq!(
            clean_mime(Some("text/html\r\nx: y")),
            "application/octet-stream"
        );
        assert_eq!(clean_mime(None), "application/octet-stream");
        assert!(!inline_type("image/svg+xml"));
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
