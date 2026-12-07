//! Sending mail over SMTP (RFC 5321): enough for website inquiries.
//!
//! `smtps://user:pass@host:465` (TLS from the start), `smtp+starttls://…:587`
//! (STARTTLS, required), or `smtp://host:25` (no TLS: only for a relay on the
//! same machine or network). Authentication is AUTH PLAIN, over TLS only.

use crate::api::url_decode;
use crate::util::random_token;
use base64::Engine;
use base64::engine::general_purpose::STANDARD as B64;
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::TcpStream;

const TIMEOUT: Duration = Duration::from_secs(30);

#[derive(Debug, Clone, PartialEq)]
pub enum Security {
    Tls,
    StartTls,
    None,
}

#[derive(Debug, Clone, PartialEq)]
pub struct SmtpUrl {
    pub security: Security,
    pub host: String,
    pub port: u16,
    pub user: Option<String>,
    pub password: Option<String>,
}

impl SmtpUrl {
    pub fn parse(url: &str) -> Result<SmtpUrl, String> {
        let (scheme, rest) = url
            .split_once("://")
            .ok_or("an smtp URL like smtps://user:pass@host:465")?;
        let (security, default_port) = match scheme {
            "smtps" => (Security::Tls, 465),
            "smtp+starttls" => (Security::StartTls, 587),
            "smtp" => (Security::None, 25),
            _ => return Err(format!("scheme {scheme}: smtps, smtp+starttls or smtp")),
        };
        let rest = rest.trim_end_matches('/');
        let (auth, hostport) = match rest.rsplit_once('@') {
            Some((a, h)) => (Some(a), h),
            None => (None, rest),
        };
        let (host, port) = match hostport.rsplit_once(':') {
            Some((h, p)) => (h, p.parse().map_err(|_| format!("port {p}"))?),
            None => (hostport, default_port),
        };
        if host.is_empty() {
            return Err("host missing".into());
        }
        let (user, password) = match auth {
            Some(a) => {
                let (u, p) = a.split_once(':').unwrap_or((a, ""));
                (Some(url_decode(u)), Some(url_decode(p)))
            }
            None => (None, None),
        };
        if user.is_some() && security == Security::None {
            return Err("a password is sent only over TLS: use smtps or smtp+starttls".into());
        }
        Ok(SmtpUrl {
            security,
            host: host.trim_matches(['[', ']']).to_string(),
            port,
            user,
            password,
        })
    }
}

pub struct Mail {
    pub from: String,
    pub to: String,
    pub reply_to: Option<String>,
    pub subject: String,
    pub body: String,
}

/// RFC 2047 encoded-word (UTF-8, base64) when the text is not plain ASCII.
pub fn encode_header(text: &str) -> String {
    let clean: String = text.chars().filter(|c| !c.is_control()).collect();
    if clean.is_ascii() {
        return clean;
    }
    // Encoded words are at most 75 characters: split on characters.
    let mut words = Vec::new();
    let mut chunk = String::new();
    for c in clean.chars() {
        if chunk.len() + c.len_utf8() > 42 {
            words.push(format!("=?UTF-8?B?{}?=", B64.encode(&chunk)));
            chunk.clear();
        }
        chunk.push(c);
    }
    if !chunk.is_empty() {
        words.push(format!("=?UTF-8?B?{}?=", B64.encode(&chunk)));
    }
    words.join("\r\n ")
}

/// RFC 5322 date, in UTC.
pub fn rfc5322_date(unix: i64) -> String {
    let days = unix.div_euclid(86400);
    let secs = unix.rem_euclid(86400);
    // Civil date from days since 1970-01-01 (Howard Hinnant's algorithm).
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + i64::from(m <= 2);
    let wd = (days + 4).rem_euclid(7) as usize; // 1970-01-01 was a Thursday
    const W: [&str; 7] = ["Sun", "Mon", "Tue", "Wed", "Thu", "Fri", "Sat"];
    const M: [&str; 12] = [
        "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
    ];
    format!(
        "{}, {:02} {} {} {:02}:{:02}:{:02} +0000",
        W[wd],
        d,
        M[(m - 1) as usize],
        y,
        secs / 3600,
        secs % 3600 / 60,
        secs % 60
    )
}

/// The message as sent after DATA: headers, then the body in base64 (so no
/// line in it can be "." or overlong).
pub fn message(m: &Mail, unix: i64) -> String {
    let addr = |a: &str| -> String {
        a.chars()
            .filter(|c| !c.is_control() && *c != '<' && *c != '>')
            .collect()
    };
    let mut h = format!(
        "From: <{}>\r\nTo: <{}>\r\nSubject: {}\r\nDate: {}\r\nMessage-ID: <{}@tebektalk>\r\nMIME-Version: 1.0\r\n\
         Content-Type: text/plain; charset=utf-8\r\nContent-Transfer-Encoding: base64\r\n",
        addr(&m.from),
        addr(&m.to),
        encode_header(&m.subject),
        rfc5322_date(unix),
        random_token()
    );
    if let Some(r) = &m.reply_to {
        h += &format!("Reply-To: <{}>\r\n", addr(r));
    }
    let body = B64.encode(m.body.replace("\r\n", "\n").replace('\n', "\r\n"));
    let lines: Vec<&str> = body
        .as_bytes()
        .chunks(76)
        .map(|c| std::str::from_utf8(c).unwrap_or(""))
        .collect();
    format!("{h}\r\n{}\r\n", lines.join("\r\n"))
}

struct Conn<S> {
    io: S,
    buf: Vec<u8>,
}

impl<S: AsyncRead + AsyncWrite + Unpin> Conn<S> {
    /// One reply (possibly multi-line); returns the code and the text.
    async fn reply(&mut self) -> Result<(u16, String), String> {
        let mut text = String::new();
        loop {
            let line = loop {
                if let Some(i) = self.buf.windows(2).position(|w| w == b"\r\n") {
                    let l = String::from_utf8_lossy(&self.buf[..i]).to_string();
                    self.buf.drain(..i + 2);
                    break l;
                }
                if self.buf.len() > 64 * 1024 {
                    return Err("reply too long".into());
                }
                let mut b = [0u8; 4096];
                let n = tokio::time::timeout(TIMEOUT, self.io.read(&mut b))
                    .await
                    .map_err(|_| "timed out")?
                    .map_err(|e| e.to_string())?;
                if n == 0 {
                    return Err("connection closed".into());
                }
                self.buf.extend_from_slice(&b[..n]);
            };
            let code: u16 = line
                .get(..3)
                .and_then(|c| c.parse().ok())
                .ok_or(format!("bad reply: {line}"))?;
            text += line.get(4..).unwrap_or("");
            text.push('\n');
            if line.as_bytes().get(3) != Some(&b'-') {
                return Ok((code, text));
            }
        }
    }

    async fn send(&mut self, data: &str) -> Result<(), String> {
        tokio::time::timeout(TIMEOUT, self.io.write_all(data.as_bytes()))
            .await
            .map_err(|_| "timed out")?
            .map_err(|e| e.to_string())
    }

    async fn cmd(&mut self, line: &str, want: u16) -> Result<String, String> {
        self.send(&format!("{line}\r\n")).await?;
        let (code, text) = self.reply().await?;
        if code != want {
            let shown = if line.starts_with("AUTH") {
                "AUTH"
            } else {
                line
            };
            return Err(format!("{shown}: {code} {}", text.trim()));
        }
        Ok(text)
    }

    async fn greeting(&mut self) -> Result<(), String> {
        let (code, text) = self.reply().await?;
        if code != 220 {
            return Err(format!("greeting: {code} {}", text.trim()));
        }
        Ok(())
    }

    /// EHLO, AUTH and the message itself.
    async fn deliver(&mut self, url: &SmtpUrl, mail: &Mail) -> Result<(), String> {
        self.cmd("EHLO tebektalk", 250).await?;
        if let (Some(u), Some(p)) = (&url.user, &url.password) {
            let token = B64.encode(format!("\0{u}\0{p}"));
            self.cmd(&format!("AUTH PLAIN {token}"), 235).await?;
        }
        let bare = |a: &str| -> String {
            a.chars()
                .filter(|c| !c.is_control() && !"<> ".contains(*c))
                .collect()
        };
        self.cmd(&format!("MAIL FROM:<{}>", bare(&mail.from)), 250)
            .await?;
        self.cmd(&format!("RCPT TO:<{}>", bare(&mail.to)), 250)
            .await?;
        self.cmd("DATA", 354).await?;
        self.send(&message(mail, crate::util::now())).await?;
        self.cmd(".", 250).await?;
        let _ = self.cmd("QUIT", 221).await;
        Ok(())
    }
}

// ring: no post-quantum key exchange, which mail servers do not need yet;
// the same provider Tebekey uses, so no second crypto library.
#[allow(deprecated)]
fn tls_connector() -> tokio_rustls::TlsConnector {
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

async fn tls(
    io: TcpStream,
    host: &str,
) -> Result<tokio_rustls::client::TlsStream<TcpStream>, String> {
    let name = tokio_rustls::rustls::pki_types::ServerName::try_from(host.to_string())
        .map_err(|_| format!("bad host name {host}"))?;
    tokio::time::timeout(TIMEOUT, tls_connector().connect(name, io))
        .await
        .map_err(|_| "TLS timed out")?
        .map_err(|e| format!("TLS: {e}"))
}

pub async fn send(url: &SmtpUrl, mail: &Mail) -> Result<(), String> {
    let tcp = tokio::time::timeout(TIMEOUT, TcpStream::connect((url.host.as_str(), url.port)))
        .await
        .map_err(|_| "connect timed out")?
        .map_err(|e| format!("connect {}:{}: {e}", url.host, url.port))?;
    match url.security {
        Security::Tls => {
            let mut c = Conn {
                io: tls(tcp, &url.host).await?,
                buf: Vec::new(),
            };
            c.greeting().await?;
            c.deliver(url, mail).await
        }
        Security::StartTls => {
            let mut plain = Conn {
                io: tcp,
                buf: Vec::new(),
            };
            plain.greeting().await?;
            let caps = plain.cmd("EHLO tebektalk", 250).await?;
            if !caps
                .lines()
                .any(|l| l.trim().eq_ignore_ascii_case("STARTTLS"))
            {
                return Err("server does not offer STARTTLS".into());
            }
            plain.cmd("STARTTLS", 220).await?;
            if !plain.buf.is_empty() {
                // Anything sent before the handshake could be injected.
                return Err("unexpected data after STARTTLS".into());
            }
            let mut c = Conn {
                io: tls(plain.io, &url.host).await?,
                buf: Vec::new(),
            };
            c.deliver(url, mail).await
        }
        Security::None => {
            let mut c = Conn {
                io: tcp,
                buf: Vec::new(),
            };
            c.greeting().await?;
            c.deliver(url, mail).await
        }
    }
}

/// Mails queued inquiries; wakes on `wake` or every minute, retries
/// failures with growing waits and gives up after about two days.
pub async fn run_inquiries(
    store: Arc<crate::store::Store>,
    url: SmtpUrl,
    from: String,
    to: String,
    wake: Arc<tokio::sync::Notify>,
) {
    loop {
        let s = store.clone();
        let due = tokio::task::spawn_blocking(move || s.due_inquiries())
            .await
            .ok()
            .and_then(Result::ok)
            .unwrap_or_default();
        for (id, data, attempts) in due {
            let mail = inquiry_mail(&data, &from, &to);
            let r = send(&url, &mail).await;
            let s = store.clone();
            let _ = tokio::task::spawn_blocking(move || match r {
                Ok(()) => s.drop_inquiry(id),
                Err(e) if attempts >= 40 => {
                    eprintln!("inquiry {id}: giving up after {attempts} tries: {e}");
                    s.drop_inquiry(id)
                }
                Err(e) => {
                    eprintln!("inquiry {id}: mail failed, will retry: {e}");
                    let wait = (60i64 << attempts.min(6)).min(3600);
                    s.retry_inquiry_later(id, wait, &e)
                }
            })
            .await;
        }
        let _ = tokio::time::timeout(Duration::from_secs(60), wake.notified()).await;
    }
}

/// The mail for a queued inquiry (see `inquiry::to_mail_data`).
pub fn inquiry_mail(data: &serde_json::Value, from: &str, to: &str) -> Mail {
    let fields: Vec<(String, String)> = data["fields"]
        .as_array()
        .map(|a| {
            a.iter()
                .map(|p| {
                    (
                        p[0].as_str().unwrap_or("").to_string(),
                        p[1].as_str().unwrap_or("").to_string(),
                    )
                })
                .collect()
        })
        .unwrap_or_default();
    let title = data["title"].as_str().unwrap_or("문의");
    let mut body = format!("{title}: 홈페이지로 새 문의가 들어왔습니다.\n\n");
    for (label, value) in &fields {
        if value.contains('\n') {
            body += &format!("{label}:\n{value}\n\n");
        } else {
            body += &format!("{label}: {value}\n");
        }
    }
    let at = data["at"].as_i64().unwrap_or(0);
    body += &format!("\n접수: {} (UTC)\n", rfc5322_date(at));
    let first = fields.first().map(|(_, v)| v.as_str()).unwrap_or("");
    let reply_to = fields
        .iter()
        .map(|(_, v)| v.trim())
        .find(|v| crate::inquiry::is_email(v))
        .map(str::to_string);
    Mail {
        from: from.to_string(),
        to: to.to_string(),
        reply_to,
        subject: format!("[{title}] {first}"),
        body,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn urls() {
        let u = SmtpUrl::parse("smtps://me%40x.com:p%3Ass@mail.x.com").unwrap();
        assert_eq!((u.security, u.port), (Security::Tls, 465));
        assert_eq!(
            (u.user.as_deref(), u.password.as_deref()),
            (Some("me@x.com"), Some("p:ss"))
        );
        assert_eq!(
            SmtpUrl::parse("smtp+starttls://a:b@h:2525").unwrap().port,
            2525
        );
        assert_eq!(
            SmtpUrl::parse("smtp://127.0.0.1:2525").unwrap().host,
            "127.0.0.1"
        );
        assert!(
            SmtpUrl::parse("smtp://a:b@h").is_err(),
            "no password in the clear"
        );
        assert!(SmtpUrl::parse("http://h").is_err());
    }

    #[test]
    fn dates_and_headers() {
        assert_eq!(rfc5322_date(0), "Thu, 01 Jan 1970 00:00:00 +0000");
        // 2026-12-07 01:02:03 UTC (a Monday)
        assert_eq!(
            rfc5322_date(1_796_605_323),
            "Mon, 07 Dec 2026 01:02:03 +0000"
        );
        assert_eq!(rfc5322_date(951_782_400), "Tue, 29 Feb 2000 00:00:00 +0000");
        assert_eq!(encode_header("Hello"), "Hello");
        assert_eq!(
            encode_header("a\r\nBcc: x"),
            "aBcc: x",
            "no header injection"
        );
        let e = encode_header("[Tebektalk 문의] 테스트 회사");
        assert!(e.starts_with("=?UTF-8?B?") && e.lines().all(|l| l.trim().len() <= 75));
    }

    #[test]
    fn message_shape() {
        let m = Mail {
            from: "noreply@x.com".into(),
            to: "sales@x.com>\r\nBcc: evil@y.com".into(),
            reply_to: None,
            subject: "s".into(),
            body: "첫 줄\n.\n끝".into(),
        };
        let text = message(&m, 0);
        assert!(text.contains("To: <sales@x.comBcc: evil@y.com>"), "{text}");
        assert!(!text.contains("\nBcc:"));
        assert!(text.lines().all(|l| l.len() <= 998 && l != "."));
        assert!(
            !text.replace("\r\n", "").contains('\n'),
            "CRLF line ends only"
        );
    }
}
