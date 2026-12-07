//! Short-lived TURN credentials: the "TURN REST API" scheme that coturn
//! implements as `use-auth-secret` / `static-auth-secret`. The server and the
//! TURN relay share a secret; each signed-in person gets a user name
//! `EXPIRES:USER-ID` and the password base64(HMAC-SHA1(secret, user name)).
//! The relay checks the signature and the time itself, so a credential copied
//! out of a browser stops working when it expires and names who it was for —
//! unlike one fixed password handed to everyone.

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use ring::hmac;
use serde_json::{Value, json};

pub const DEFAULT_TTL: i64 = 12 * 3600;
const MIN_TTL: i64 = 10 * 60;
const MAX_TTL: i64 = 7 * 24 * 3600;

pub struct Turn {
    urls: Vec<String>,
    key: hmac::Key,
    ttl: i64,
}

impl Turn {
    /// `urls`: comma-separated `turn:` / `turns:` addresses.
    pub fn new(urls: &str, secret: &str, ttl: i64) -> Result<Turn, String> {
        let urls: Vec<String> = urls
            .split(',')
            .map(|u| u.trim().to_string())
            .filter(|u| !u.is_empty())
            .collect();
        if urls.is_empty()
            || !urls
                .iter()
                .all(|u| u.starts_with("turn:") || u.starts_with("turns:"))
        {
            return Err("--turn: turn: or turns: addresses, separated by commas".into());
        }
        if secret.len() < 16 {
            return Err("TEBEKTALK_TURN_SECRET: at least 16 characters".into());
        }
        if !(MIN_TTL..=MAX_TTL).contains(&ttl) {
            return Err(format!("--turn-ttl: {MIN_TTL} to {MAX_TTL} seconds"));
        }
        // SHA-1 is what the relays expect here; as an HMAC it is not broken.
        let key = hmac::Key::new(hmac::HMAC_SHA1_FOR_LEGACY_USE_ONLY, secret.as_bytes());
        Ok(Turn { urls, key, ttl })
    }

    /// An RTCIceServer entry for `user_id`, valid until the returned time.
    pub fn credentials(&self, user_id: i64, now: i64) -> (Value, i64) {
        let expires = now + self.ttl;
        let username = format!("{expires}:{user_id}");
        let credential = STANDARD.encode(hmac::sign(&self.key, username.as_bytes()));
        (
            json!({"urls": self.urls, "username": username, "credential": credential}),
            expires,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn matches_the_relay_side_computation() {
        // Expected value from an independent HMAC-SHA1 (Python's hmac module):
        // base64(hmac.new(b"0123456789abcdef", b"1700043200:7", sha1).digest())
        let t = Turn::new("turn:relay.example:3478", "0123456789abcdef", 43200).unwrap();
        let (v, exp) = t.credentials(7, 1_700_000_000);
        assert_eq!(exp, 1_700_043_200);
        assert_eq!(v["username"], "1700043200:7");
        assert_eq!(v["credential"], "ALLwYiPtJfte1CknwfZRSrP7IGs=");
        assert_eq!(v["urls"], json!(["turn:relay.example:3478"]));
    }

    #[test]
    fn refuses_bad_settings() {
        assert!(Turn::new("stun:x:3478", "0123456789abcdef", DEFAULT_TTL).is_err());
        assert!(Turn::new("turn:x, https://y", "0123456789abcdef", DEFAULT_TTL).is_err());
        assert!(Turn::new("", "0123456789abcdef", DEFAULT_TTL).is_err());
        assert!(Turn::new("turn:x", "short", DEFAULT_TTL).is_err());
        assert!(Turn::new("turn:x", "0123456789abcdef", 5).is_err());
        assert!(Turn::new("turn:x", "0123456789abcdef", MAX_TTL + 1).is_err());
        let t = Turn::new(
            " turn:a:3478 , turns:a:5349 ",
            "0123456789abcdef",
            DEFAULT_TTL,
        )
        .unwrap();
        assert_eq!(
            t.credentials(1, 0).0["urls"],
            json!(["turn:a:3478", "turns:a:5349"])
        );
    }
}
