//! Web Push: notifications to browsers that are not connected.
//!
//! Delivery is RFC 8030 (one POST to the browser's push service), the
//! payload is encrypted for the browser alone (RFC 8291, `aes128gcm` of
//! RFC 8188), and the server identifies itself with VAPID (RFC 8292). The
//! push service (Google, Mozilla, Apple, ...) sees only ciphertext.

use crate::http_client;
use crate::oidc::b64url;
use crate::signal::Hub;
use crate::store::Store;
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use p256::elliptic_curve::sec1::ToSec1Point;
use ring::{aead, hmac};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

/// Record size written in the header. One record holds the whole payload.
const RECORD_SIZE: u32 = 4096;
/// Largest plaintext: push services accept 4096 bytes of body; the header
/// takes 86, the tag 16, the delimiter 1.
pub const MAX_PLAINTEXT: usize = 4096 - 86 - 16 - 1;
/// How long a push service keeps a notification for an offline browser.
const TTL_SECS: u32 = 24 * 3600;
/// Waits before each new try after a temporary failure (network error,
/// 429, 5xx). After the last one the notification is given up.
pub const RETRY_DELAYS: [Duration; 5] = [
    Duration::from_secs(5),
    Duration::from_secs(30),
    Duration::from_secs(120),
    Duration::from_secs(600),
    Duration::from_secs(1800),
];
/// A push service's `Retry-After` is followed up to this long.
const MAX_RETRY_AFTER: Duration = Duration::from_secs(3600);
/// Notifications waiting for a retry, at most; more are given up.
const MAX_PENDING_RETRIES: usize = 10_000;
/// Push services every browser uses. A subscription naming another host is
/// refused, so users cannot make the server POST to arbitrary addresses.
pub const KNOWN_PUSH_HOSTS: &[&str] = &[
    "fcm.googleapis.com",
    "updates.push.services.mozilla.com",
    ".push.apple.com",
    ".notify.windows.com",
];

fn unb64(s: &str) -> Result<Vec<u8>, String> {
    URL_SAFE_NO_PAD
        .decode(s.trim_end_matches('='))
        .map_err(|_| "bad base64url".to_string())
}

fn hmac256(key: &[u8], parts: &[&[u8]]) -> [u8; 32] {
    let k = hmac::Key::new(hmac::HMAC_SHA256, key);
    let mut ctx = hmac::Context::with_key(&k);
    for p in parts {
        ctx.update(p);
    }
    let mut out = [0u8; 32];
    out.copy_from_slice(ctx.sign().as_ref());
    out
}

fn uncompressed(pk: &p256::PublicKey) -> Vec<u8> {
    pk.to_sec1_point(false).as_bytes().to_vec()
}

/// Content key, nonce, and the sender's public key.
type Derived = ([u8; 16], [u8; 12], Vec<u8>);

/// Content key and nonce for one message (RFC 8291 section 3.4).
fn derive(
    as_secret: &p256::SecretKey,
    ua_public: &[u8],
    auth: &[u8],
    salt: &[u8; 16],
) -> Result<Derived, String> {
    let ua = p256::PublicKey::from_sec1_bytes(ua_public).map_err(|_| "bad p256dh key")?;
    if ua_public.len() != 65 {
        return Err("p256dh: an uncompressed P-256 point".into());
    }
    let as_public = uncompressed(&as_secret.public_key());
    let shared = as_secret.diffie_hellman(&ua);
    let prk_key = hmac256(auth, &[shared.raw_secret_bytes().as_slice()]);
    let ikm = hmac256(&prk_key, &[b"WebPush: info\0", ua_public, &as_public, &[1]]);
    let prk = hmac256(salt, &[&ikm]);
    let cek = hmac256(&prk, &[b"Content-Encoding: aes128gcm\0", &[1]]);
    let nonce = hmac256(&prk, &[b"Content-Encoding: nonce\0", &[1]]);
    Ok((
        cek[..16].try_into().unwrap(),
        nonce[..12].try_into().unwrap(),
        as_public,
    ))
}

/// The `aes128gcm` body for one browser: header, then a single record.
/// `as_secret` and `salt` are fresh for every message, except in tests.
pub fn encrypt_with(
    as_secret: &p256::SecretKey,
    salt: &[u8; 16],
    ua_public: &[u8],
    auth: &[u8],
    plaintext: &[u8],
) -> Result<Vec<u8>, String> {
    if auth.len() != 16 {
        return Err("auth: 16 bytes".into());
    }
    if plaintext.len() > MAX_PLAINTEXT {
        return Err("payload too large".into());
    }
    let (cek, nonce, as_public) = derive(as_secret, ua_public, auth, salt)?;
    let key = aead::LessSafeKey::new(
        aead::UnboundKey::new(&aead::AES_128_GCM, &cek).map_err(|_| "aes key")?,
    );
    let mut record = plaintext.to_vec();
    record.push(2); // last (and only) record, no padding
    key.seal_in_place_append_tag(
        aead::Nonce::assume_unique_for_key(nonce),
        aead::Aad::empty(),
        &mut record,
    )
    .map_err(|_| "encryption failed")?;
    let mut out = Vec::with_capacity(86 + record.len());
    out.extend_from_slice(salt);
    out.extend_from_slice(&RECORD_SIZE.to_be_bytes());
    out.push(as_public.len() as u8);
    out.extend_from_slice(&as_public);
    out.extend_from_slice(&record);
    Ok(out)
}

pub fn encrypt(ua_public: &[u8], auth: &[u8], plaintext: &[u8]) -> Result<Vec<u8>, String> {
    let secret = loop {
        if let Ok(k) = p256::SecretKey::from_slice(&crate::util::random_bytes::<32>()) {
            break k;
        }
    };
    encrypt_with(
        &secret,
        &crate::util::random_bytes::<16>(),
        ua_public,
        auth,
        plaintext,
    )
}

/// What the browser does with a body (RFC 8291 from the receiving side).
/// The server never needs this; tests use it to read what was sent.
pub fn decrypt(ua_secret: &p256::SecretKey, auth: &[u8], body: &[u8]) -> Result<Vec<u8>, String> {
    if body.len() < 21 {
        return Err("short body".into());
    }
    let salt: [u8; 16] = body[..16].try_into().unwrap();
    let idlen = body[20] as usize;
    let as_public = body.get(21..21 + idlen).ok_or("short body")?;
    let as_pk = p256::PublicKey::from_sec1_bytes(as_public).map_err(|_| "bad sender key")?;
    let ua_public = uncompressed(&ua_secret.public_key());
    let shared = ua_secret.diffie_hellman(&as_pk);
    let prk_key = hmac256(auth, &[shared.raw_secret_bytes().as_slice()]);
    let ikm = hmac256(&prk_key, &[b"WebPush: info\0", &ua_public, as_public, &[1]]);
    let prk = hmac256(&salt, &[&ikm]);
    let cek = hmac256(&prk, &[b"Content-Encoding: aes128gcm\0", &[1]]);
    let nonce = hmac256(&prk, &[b"Content-Encoding: nonce\0", &[1]]);
    let key = aead::LessSafeKey::new(
        aead::UnboundKey::new(&aead::AES_128_GCM, &cek[..16]).map_err(|_| "aes key")?,
    );
    let mut record = body[21 + idlen..].to_vec();
    let plain = key
        .open_in_place(
            aead::Nonce::assume_unique_for_key(nonce[..12].try_into().unwrap()),
            aead::Aad::empty(),
            &mut record,
        )
        .map_err(|_| "decryption failed")?;
    let end = plain.iter().rposition(|&b| b != 0).ok_or("no delimiter")?;
    if plain[end] != 2 {
        return Err("not a last record".into());
    }
    Ok(plain[..end].to_vec())
}

/// The server's VAPID key pair (P-256), kept in the database.
pub struct Vapid {
    key: p256::ecdsa::SigningKey,
    /// Public key for `applicationServerKey`, base64url (uncompressed point).
    pub public: String,
    /// `sub` claim: how a push service reaches the operator
    /// (`mailto:` or `https:`). Some services (Apple) require it.
    pub subject: Option<String>,
}

impl Vapid {
    pub fn from_secret(secret: &[u8], subject: Option<String>) -> Result<Vapid, String> {
        let key = p256::ecdsa::SigningKey::from_slice(secret).map_err(|_| "bad VAPID key")?;
        let pk = p256::PublicKey::from_secret_scalar(key.as_nonzero_scalar());
        Ok(Vapid {
            key,
            public: b64url(&uncompressed(&pk)),
            subject,
        })
    }

    /// `Authorization` header value for a push service origin.
    pub fn authorization(&self, audience: &str, now: i64) -> String {
        use p256::ecdsa::signature::Signer;
        let header = b64url(br#"{"typ":"JWT","alg":"ES256"}"#);
        let mut claims = json!({"aud": audience, "exp": now + 12 * 3600});
        if let Some(s) = &self.subject {
            claims["sub"] = json!(s);
        }
        let input = format!("{header}.{}", b64url(claims.to_string().as_bytes()));
        let sig: p256::ecdsa::Signature = self.key.sign(input.as_bytes());
        format!(
            "vapid t={input}.{}, k={}",
            b64url(&sig.to_bytes()),
            self.public
        )
    }
}

/// Web Push settings and the worker's wake-up.
pub struct Push {
    pub vapid: Vapid,
    /// Hosts allowed besides [`KNOWN_PUSH_HOSTS`] (`--push-hosts`).
    pub extra_hosts: Vec<String>,
    /// Put the sender and text in notifications. Off: only "new message",
    /// so nothing of the conversation passes through the push service.
    pub preview: bool,
    /// Normally [`RETRY_DELAYS`]; tests use shorter ones.
    pub retry_delays: Vec<Duration>,
    pub wake: tokio::sync::Notify,
}

impl Push {
    /// Whether the server may send to this endpoint.
    pub fn endpoint_ok(&self, endpoint: &str) -> Result<(), String> {
        if endpoint.len() > 2048 {
            return Err("endpoint: too long".into());
        }
        let (tls, host, _, _) = http_client::split_url(endpoint)?;
        let host = host.to_ascii_lowercase();
        let known = KNOWN_PUSH_HOSTS.iter().any(|k| match k.strip_prefix('.') {
            Some(suffix) => host.ends_with(&format!(".{suffix}")),
            None => host == *k,
        });
        let extra = self
            .extra_hosts
            .iter()
            .any(|h| h.eq_ignore_ascii_case(&host));
        if extra || (known && tls) {
            Ok(())
        } else {
            Err(format!("endpoint: {host} is not a known push service"))
        }
    }
}

/// Checks a browser's `PushSubscription.toJSON()` and returns
/// (endpoint, p256dh, auth) as given.
pub fn check_subscription(push: &Push, v: &Value) -> Result<(String, String, String), String> {
    let endpoint = v["endpoint"].as_str().ok_or("endpoint: string required")?;
    push.endpoint_ok(endpoint)?;
    let p256dh = v["keys"]["p256dh"].as_str().ok_or("keys.p256dh required")?;
    let auth = v["keys"]["auth"].as_str().ok_or("keys.auth required")?;
    let key = unb64(p256dh)?;
    if key.len() != 65 || p256::PublicKey::from_sec1_bytes(&key).is_err() {
        return Err("keys.p256dh: not a P-256 public key".into());
    }
    if unb64(auth)?.len() != 16 {
        return Err("keys.auth: 16 bytes".into());
    }
    Ok((endpoint.to_string(), p256dh.to_string(), auth.to_string()))
}

/// The scheme and authority of a URL: the VAPID audience.
fn origin_of(endpoint: &str) -> Result<String, String> {
    let (scheme, rest) = endpoint.split_once("://").ok_or("bad endpoint")?;
    let authority = rest.split('/').next().unwrap_or(rest);
    Ok(format!("{scheme}://{authority}"))
}

pub enum Sent {
    Ok,
    /// The subscription is gone (404/410): forget it.
    Gone,
    /// Temporary: try again later, not sooner than `after` if given.
    Retry {
        after: Option<Duration>,
        why: String,
    },
    Failed(String),
}

/// What a push service's answer means for this notification.
pub fn outcome(status: u16, retry_after: Option<u64>, body: &[u8]) -> Sent {
    let why = || {
        format!(
            "status {status}: {}",
            String::from_utf8_lossy(&body[..body.len().min(200)])
        )
    };
    match status {
        200..=299 => Sent::Ok,
        404 | 410 => Sent::Gone,
        429 | 500..=599 => Sent::Retry {
            after: retry_after.map(Duration::from_secs),
            why: why(),
        },
        _ => Sent::Failed(why()),
    }
}

pub async fn send(push: &Push, sub: &crate::store::PushSub, payload: &[u8]) -> Sent {
    let (key, auth) = match (unb64(&sub.p256dh), unb64(&sub.auth)) {
        (Ok(k), Ok(a)) => (k, a),
        _ => return Sent::Gone,
    };
    let body = match encrypt(&key, &auth, payload) {
        Ok(b) => b,
        Err(e) => return Sent::Failed(e),
    };
    let audience = match origin_of(&sub.endpoint) {
        Ok(a) => a,
        Err(e) => return Sent::Failed(e),
    };
    let headers = [
        (
            "authorization",
            push.vapid.authorization(&audience, crate::util::now()),
        ),
        ("ttl", TTL_SECS.to_string()),
        ("urgency", "high".to_string()),
        ("content-encoding", "aes128gcm".to_string()),
        ("content-type", "application/octet-stream".to_string()),
    ];
    match http_client::request("POST", &sub.endpoint, &headers, Some(body)).await {
        Ok(r) => outcome(r.status, r.retry_after, &r.body),
        // Could not reach the push service, or it did not answer in time.
        Err(e) => Sent::Retry {
            after: None,
            why: e,
        },
    }
}

/// Cuts text to at most `max` characters, with an ellipsis if cut.
fn shorten(s: &str, max: usize) -> String {
    let mut it = s.chars();
    let head: String = it.by_ref().take(max).collect();
    if it.next().is_some() {
        format!("{head}…")
    } else {
        head
    }
}

/// The notification's tag: a newer one with the same tag replaces it.
fn tag(note: &crate::store::PushNote) -> String {
    match note {
        crate::store::PushNote::Test => "test".to_string(),
        crate::store::PushNote::Call { channel_id, .. } => format!("call{channel_id}"),
        crate::store::PushNote::Secret { chat_id } => format!("s{chat_id}"),
        crate::store::PushNote::Message { channel_id, .. } => format!("c{channel_id}"),
    }
}

/// The notification a browser shows (read by `sw.js`).
pub fn payload(push: &Push, note: &crate::store::PushNote) -> Vec<u8> {
    let v = match note {
        crate::store::PushNote::Test => {
            json!({"title": "Tebektalk", "body": "알림이 켜졌습니다.", "tag": tag(note)})
        }
        crate::store::PushNote::Call {
            channel_id,
            caller,
            video,
        } => {
            let what = if *video {
                "영상 통화"
            } else {
                "음성 통화"
            };
            let body = if push.preview {
                format!("{caller} 님의 {what}")
            } else {
                format!("{what}가 왔습니다.")
            };
            json!({"title": "Tebektalk", "body": body, "tag": tag(note),
                   "channel_id": channel_id})
        }
        crate::store::PushNote::Secret { chat_id } => {
            json!({"title": "Tebektalk", "body": "새 비밀 메시지가 있습니다.",
                   "tag": tag(note), "secret_chat": chat_id})
        }
        crate::store::PushNote::Message {
            channel_id,
            message_id,
            channel,
            sender,
            text,
        } => {
            let (title, body) = if push.preview {
                let title = match channel {
                    Some(c) => format!("{sender} · #{c}"),
                    None => sender.clone(),
                };
                let body = if text.is_empty() {
                    "(파일)".to_string()
                } else {
                    shorten(text, 200)
                };
                (title, body)
            } else {
                ("Tebektalk".to_string(), "새 메시지가 있습니다.".to_string())
            };
            json!({"title": title, "body": body, "tag": tag(note),
                   "channel_id": channel_id, "message_id": message_id})
        }
    };
    let mut b = v.to_string().into_bytes();
    if b.len() > MAX_PLAINTEXT {
        // Only reachable with very long names; drop the text.
        b = json!({"title": "Tebektalk", "body": "새 메시지가 있습니다."})
            .to_string()
            .into_bytes();
    }
    b
}

/// A notification to one browser, sent or waiting to be sent again.
struct Attempt {
    /// Order of first sending; a later one with the same tag that got
    /// through makes this one stale.
    seq: u64,
    tries: usize,
    due: Instant,
    user_id: i64,
    always: bool,
    tag: String,
    sub: crate::store::PushSub,
    body: Arc<Vec<u8>>,
}

struct Sender {
    store: Arc<Store>,
    push: Arc<Push>,
    retries: Vec<Attempt>,
    /// (subscription, tag) → newest seq delivered. Kept only while
    /// retries wait, to drop the ones overtaken.
    delivered: HashMap<(i64, String), u64>,
}

impl Sender {
    async fn attempt(&mut self, mut a: Attempt) {
        match send(&self.push, &a.sub, &a.body).await {
            Sent::Ok => {
                let e = self.delivered.entry((a.sub.id, a.tag)).or_insert(0);
                *e = (*e).max(a.seq);
            }
            Sent::Gone => {
                let s = self.store.clone();
                let id = a.sub.id;
                let _ = tokio::task::spawn_blocking(move || s.drop_push_sub(id)).await;
            }
            Sent::Failed(e) => eprintln!("push to subscription {}: {e}", a.sub.id),
            Sent::Retry { after, why } => {
                let Some(&wait) = self.push.retry_delays.get(a.tries) else {
                    eprintln!(
                        "push to subscription {}: {why}; gave up after {} tries",
                        a.sub.id,
                        a.tries + 1
                    );
                    return;
                };
                if self.retries.len() >= MAX_PENDING_RETRIES {
                    eprintln!(
                        "push to subscription {}: {why}; too many waiting, gave up",
                        a.sub.id
                    );
                    return;
                }
                let wait = wait.max(after.unwrap_or_default().min(MAX_RETRY_AFTER));
                eprintln!(
                    "push to subscription {}: {why}; trying again in {}s",
                    a.sub.id,
                    wait.as_secs()
                );
                a.tries += 1;
                a.due = Instant::now() + wait;
                self.retries.push(a);
            }
        }
    }

    /// Whether a waiting retry should still go out.
    async fn still_wanted(&self, a: &Attempt, hub: &Hub) -> bool {
        if !a.always && hub.online(a.user_id) {
            return false;
        }
        if self
            .delivered
            .get(&(a.sub.id, a.tag.clone()))
            .is_some_and(|&d| d > a.seq)
        {
            return false;
        }
        let s = self.store.clone();
        let id = a.sub.id;
        matches!(
            tokio::task::spawn_blocking(move || s.push_sub_exists(id)).await,
            Ok(Ok(true))
        )
    }
}

/// Sends queued notifications. Someone with the chat open (a live event
/// stream) sees the message there and is skipped. Temporary failures are
/// tried again (in memory: a restart forgets them).
pub async fn run(store: Arc<Store>, hub: Arc<Hub>, push: Arc<Push>) {
    let mut events = store.subscribe();
    let mut out = Sender {
        store: store.clone(),
        push: push.clone(),
        retries: Vec::new(),
        delivered: HashMap::new(),
    };
    let mut seq = 0u64;
    loop {
        loop {
            let s = store.clone();
            let batch = match tokio::task::spawn_blocking(move || s.take_push_batch(100)).await {
                Ok(Ok(b)) => b,
                Ok(Err(e)) => {
                    eprintln!("push queue: {e:?}");
                    break;
                }
                Err(_) => break,
            };
            if batch.is_empty() {
                break;
            }
            for job in batch {
                if !job.always && hub.online(job.user_id) {
                    continue;
                }
                let body = Arc::new(payload(&push, &job.note));
                let tag = tag(&job.note);
                for sub in job.subs {
                    seq += 1;
                    out.attempt(Attempt {
                        seq,
                        tries: 0,
                        due: Instant::now(),
                        user_id: job.user_id,
                        always: job.always,
                        tag: tag.clone(),
                        sub,
                        body: body.clone(),
                    })
                    .await;
                }
            }
        }
        let now = Instant::now();
        let (due, later): (Vec<_>, Vec<_>) = std::mem::take(&mut out.retries)
            .into_iter()
            .partition(|a| a.due <= now);
        out.retries = later;
        for a in due {
            if out.still_wanted(&a, &hub).await {
                out.attempt(a).await;
            }
        }
        if out.retries.is_empty() {
            out.delivered.clear();
        }
        let wait = out
            .retries
            .iter()
            .map(|a| a.due.saturating_duration_since(Instant::now()))
            .min()
            .unwrap_or(Duration::from_secs(60))
            .min(Duration::from_secs(60));
        tokio::select! {
            r = events.changed() => if r.is_err() { return },
            _ = push.wake.notified() => {}
            _ = tokio::time::sleep(wait) => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn b(s: &str) -> Vec<u8> {
        unb64(s).unwrap()
    }

    /// RFC 8291 Appendix A, all values from the RFC.
    #[test]
    fn rfc8291_example() {
        let plaintext = b("V2hlbiBJIGdyb3cgdXAsIEkgd2FudCB0byBiZSBhIHdhdGVybWVsb24");
        let as_private = b("yfWPiYE-n46HLnH0KqZOF1fJJU3MYrct3AELtAQ-oRw");
        let as_public = "BP4z9KsN6nGRTbVYI_c7VJSPQTBtkgcy27mlmlMoZIIgDll6e3vCYLocInmYWAmS6TlzAC8wEqKK6PBru3jl7A8";
        let ua_public = b(
            "BCVxsr7N_eNgVRqvHtD0zTZsEc6-VV-JvLexhqUzORcxaOzi6-AYWXvTBHm4bjyPjs7Vd8pZGH6SRpkNtoIAiw4",
        );
        let ua_private = b("q1dXpw3UpT5VOmu_cf_v6ih07Aems3njxI-JWgLcM94");
        let salt: [u8; 16] = b("DGv6ra1nlYgDCS1FRnbzlw").try_into().unwrap();
        let auth = b("BTBZMqHH6r4Tts7J_aSIgg");

        let as_secret = p256::SecretKey::from_slice(&as_private).unwrap();
        assert_eq!(b64url(&uncompressed(&as_secret.public_key())), as_public);
        let shared =
            as_secret.diffie_hellman(&p256::PublicKey::from_sec1_bytes(&ua_public).unwrap());
        assert_eq!(
            b64url(shared.raw_secret_bytes()),
            "kyrL1jIIOHEzg3sM2ZWRHDRB62YACZhhSlknJ672kSs"
        );
        let (cek, nonce, _) = derive(&as_secret, &ua_public, &auth, &salt).unwrap();
        assert_eq!(b64url(&cek), "oIhVW04MRdy2XN9CiKLxTg");
        assert_eq!(b64url(&nonce), "4h_95klXJ5E_qnoN");

        let body = encrypt_with(&as_secret, &salt, &ua_public, &auth, &plaintext).unwrap();
        let header = "DGv6ra1nlYgDCS1FRnbzlwAAEABBBP4z9KsN6nGRTbVYI_c7VJSPQTBtkgcy27mlmlMoZIIgDll6e3vCYLocInmYWAmS6TlzAC8wEqKK6PBru3jl7A8";
        let ciphertext =
            "8pfeW0KbunFT06SuDKoJH9Ql87S1QUrdirN6GcG7sFz1y1sqLgVi1VhjVkHsUoEsbI_0LpXMuGvnzQ";
        assert_eq!(b64url(&body[..86]), header);
        assert_eq!(b64url(&body[86..]), ciphertext);

        let ua_secret = p256::SecretKey::from_slice(&ua_private).unwrap();
        assert_eq!(decrypt(&ua_secret, &auth, &body).unwrap(), plaintext);
    }

    #[test]
    fn round_trip_with_fresh_keys() {
        let ua = p256::SecretKey::from_slice(&[7u8; 32]).unwrap();
        let auth = [9u8; 16];
        let msg = "한글 알림 ".repeat(100);
        let body = encrypt(&uncompressed(&ua.public_key()), &auth, msg.as_bytes()).unwrap();
        assert_eq!(decrypt(&ua, &auth, &body).unwrap(), msg.as_bytes());
        // Tampering is detected.
        let mut bad = body.clone();
        *bad.last_mut().unwrap() ^= 1;
        assert!(decrypt(&ua, &auth, &bad).is_err());
        assert!(
            encrypt(
                &uncompressed(&ua.public_key()),
                &auth,
                &[0u8; MAX_PLAINTEXT + 1]
            )
            .is_err()
        );
    }

    #[test]
    fn vapid_token_verifies() {
        use p256::ecdsa::signature::Verifier;
        let v = Vapid::from_secret(&[5u8; 32], Some("mailto:ops@example.com".into())).unwrap();
        let h = v.authorization("https://fcm.googleapis.com", 1000);
        let rest = h.strip_prefix("vapid t=").unwrap();
        let (jwt, k) = rest.split_once(", k=").unwrap();
        assert_eq!(k, v.public);
        let (input, sig) = jwt.rsplit_once('.').unwrap();
        let vk = p256::ecdsa::VerifyingKey::from_sec1_bytes(&b(k)).unwrap();
        let sig = p256::ecdsa::Signature::from_slice(&b(sig)).unwrap();
        vk.verify(input.as_bytes(), &sig).unwrap();
        let claims: Value = serde_json::from_slice(&b(input.split('.').nth(1).unwrap())).unwrap();
        assert_eq!(claims["aud"], "https://fcm.googleapis.com");
        assert_eq!(claims["exp"], 1000 + 12 * 3600);
        assert_eq!(claims["sub"], "mailto:ops@example.com");
    }

    #[test]
    fn which_failures_are_tried_again() {
        assert!(matches!(outcome(201, None, b""), Sent::Ok));
        assert!(matches!(outcome(410, None, b""), Sent::Gone));
        assert!(matches!(outcome(404, None, b""), Sent::Gone));
        for s in [429, 500, 502, 503] {
            assert!(matches!(outcome(s, None, b""), Sent::Retry { .. }), "{s}");
        }
        assert!(matches!(
            outcome(503, Some(7), b""),
            Sent::Retry { after: Some(d), .. } if d == Duration::from_secs(7)
        ));
        for s in [400, 401, 403, 413] {
            assert!(matches!(outcome(s, None, b""), Sent::Failed(_)), "{s}");
        }
    }

    #[test]
    fn only_known_push_services() {
        let push = Push {
            vapid: Vapid::from_secret(&[5u8; 32], None).unwrap(),
            extra_hosts: vec!["127.0.0.1".into()],
            preview: true,
            retry_delays: RETRY_DELAYS.to_vec(),
            wake: Default::default(),
        };
        for ok in [
            "https://fcm.googleapis.com/fcm/send/abc",
            "https://updates.push.services.mozilla.com/wpush/v2/x",
            "https://web.push.apple.com/QH",
            "https://wns2-par02p.notify.windows.com/w/?token=x",
            "http://127.0.0.1:9/p",
        ] {
            assert!(push.endpoint_ok(ok).is_ok(), "{ok}");
        }
        for bad in [
            "https://evil.example/p",
            "https://push.apple.com.evil.example/p",
            "https://xpush.apple.com/p",
            "http://fcm.googleapis.com/p",
            "https://localhost/p",
            "ftp://fcm.googleapis.com/p",
        ] {
            assert!(push.endpoint_ok(bad).is_err(), "{bad}");
        }
    }
}
