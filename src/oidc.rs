//! Signing in with a company account (OpenID Connect, authorization code
//! flow with PKCE), e.g. through Tebekey.
//!
//! The ID token is checked fully: signature (RS256 or ES256, with the
//! provider's published keys; never `none` or a shared secret), issuer,
//! audience, expiry and the nonce of this login. The state is bound to the
//! browser that started the login by a cookie, so someone else's login
//! cannot be finished in this browser.

use crate::http_client;
use base64::Engine;
use base64::engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::sync::Mutex;
use std::time::{Duration, Instant};

pub const STATE_COOKIE: &str = "tebektalk_oidc";
const PENDING_FOR: Duration = Duration::from_secs(600);
const MAX_PENDING: usize = 10_000;
const META_FOR: Duration = Duration::from_secs(3600);
/// Clock difference tolerated with the provider.
const LEEWAY: i64 = 60;

pub struct Config {
    pub issuer: String,
    pub client_id: String,
    pub client_secret: String,
    /// This server's callback, `PUBLIC-URL/api/oidc/callback`.
    pub redirect_uri: String,
    /// Shown on the sign-in button.
    pub label: String,
}

#[derive(Clone)]
struct Meta {
    authorization: String,
    token: String,
    jwks: String,
}

struct Pending {
    nonce: String,
    verifier: String,
    at: Instant,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Key {
    /// DER SubjectPublicKeyInfo.
    Rsa(Vec<u8>),
    /// SEC1 uncompressed point.
    P256(Vec<u8>),
}

pub struct Oidc {
    pub cfg: Config,
    meta: Mutex<Option<(Instant, Meta)>>,
    keys: Mutex<HashMap<String, Key>>,
    pending: Mutex<HashMap<String, Pending>>,
}

pub fn b64url(b: &[u8]) -> String {
    URL_SAFE_NO_PAD.encode(b)
}

fn unb64url(s: &str) -> Result<Vec<u8>, String> {
    URL_SAFE_NO_PAD
        .decode(s.trim_end_matches('='))
        .map_err(|_| "bad base64url".to_string())
}

/// Percent-encoding for query strings and form bodies (RFC 3986 unreserved
/// characters kept).
pub fn pct(s: &str) -> String {
    let mut o = String::new();
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || b"-._~".contains(&b) {
            o.push(b as char);
        } else {
            o.push_str(&format!("%{b:02X}"));
        }
    }
    o
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|p| p.into_inner())
}

impl Oidc {
    pub fn new(cfg: Config) -> Oidc {
        Oidc {
            cfg,
            meta: Mutex::new(None),
            keys: Mutex::new(HashMap::new()),
            pending: Mutex::new(HashMap::new()),
        }
    }

    async fn get_json(url: &str) -> Result<Value, String> {
        let r = http_client::request("GET", url, &[], None).await?;
        if r.status != 200 {
            return Err(format!("{url}: HTTP {}", r.status));
        }
        serde_json::from_slice(&r.body).map_err(|_| format!("{url}: not JSON"))
    }

    async fn meta(&self) -> Result<Meta, String> {
        if let Some((at, m)) = lock(&self.meta).clone()
            && at.elapsed() < META_FOR
        {
            return Ok(m);
        }
        let url = format!(
            "{}/.well-known/openid-configuration",
            self.cfg.issuer.trim_end_matches('/')
        );
        let d = Self::get_json(&url).await?;
        // The document must speak for the issuer we were configured with.
        if d["issuer"].as_str() != Some(self.cfg.issuer.as_str()) {
            return Err(format!(
                "discovery issuer {} is not {}",
                d["issuer"], self.cfg.issuer
            ));
        }
        let field = |k: &str| -> Result<String, String> {
            let u = d[k].as_str().ok_or(format!("discovery: {k} missing"))?;
            http_client::split_url(u)?;
            Ok(u.to_string())
        };
        let m = Meta {
            authorization: field("authorization_endpoint")?,
            token: field("token_endpoint")?,
            jwks: field("jwks_uri")?,
        };
        *lock(&self.meta) = Some((Instant::now(), m.clone()));
        Ok(m)
    }

    async fn load_keys(&self, jwks_url: &str) -> Result<(), String> {
        let set = Self::get_json(jwks_url).await?;
        let mut keys = HashMap::new();
        for k in set["keys"].as_array().ok_or("jwks: keys missing")? {
            if let (Some(kid), Ok(key)) = (k["kid"].as_str(), jwk_to_key(k)) {
                keys.insert(kid.to_string(), key);
            }
        }
        *lock(&self.keys) = keys;
        Ok(())
    }

    /// Starts a login: the provider URL to send the browser to, and the state
    /// to keep in the browser's cookie.
    pub async fn begin(&self) -> Result<(String, String), String> {
        let m = self.meta().await?;
        let state = crate::util::random_token();
        let nonce = crate::util::random_token();
        let verifier = crate::util::random_token();
        let challenge = b64url(&Sha256::digest(verifier.as_bytes()));
        {
            let mut p = lock(&self.pending);
            p.retain(|_, v| v.at.elapsed() < PENDING_FOR);
            if p.len() >= MAX_PENDING {
                return Err("too many logins in progress".into());
            }
            p.insert(
                state.clone(),
                Pending {
                    nonce: nonce.clone(),
                    verifier,
                    at: Instant::now(),
                },
            );
        }
        let sep = if m.authorization.contains('?') {
            '&'
        } else {
            '?'
        };
        let url = format!(
            "{}{sep}response_type=code&client_id={}&redirect_uri={}&scope={}&state={}&nonce={}&code_challenge={}&code_challenge_method=S256",
            m.authorization,
            pct(&self.cfg.client_id),
            pct(&self.cfg.redirect_uri),
            pct("openid profile email"),
            state,
            nonce,
            challenge
        );
        Ok((url, state))
    }

    /// Finishes a login: exchanges the code and returns the checked claims.
    pub async fn finish(
        &self,
        state: &str,
        code: &str,
        cookie_state: Option<&str>,
    ) -> Result<Value, String> {
        if cookie_state != Some(state) {
            return Err("this login was not started in this browser".into());
        }
        let p = lock(&self.pending)
            .remove(state)
            .filter(|p| p.at.elapsed() < PENDING_FOR)
            .ok_or("unknown or expired login")?;
        let m = self.meta().await?;
        let form = format!(
            "grant_type=authorization_code&code={}&redirect_uri={}&code_verifier={}",
            pct(code),
            pct(&self.cfg.redirect_uri),
            pct(&p.verifier)
        );
        let basic = STANDARD.encode(format!(
            "{}:{}",
            pct(&self.cfg.client_id),
            pct(&self.cfg.client_secret)
        ));
        let r = http_client::request(
            "POST",
            &m.token,
            &[
                ("content-type", "application/x-www-form-urlencoded".into()),
                ("authorization", format!("Basic {basic}")),
            ],
            Some(form.into_bytes()),
        )
        .await?;
        if r.status != 200 {
            return Err(format!("token endpoint: HTTP {}", r.status));
        }
        let t: Value = serde_json::from_slice(&r.body).map_err(|_| "token response is not JSON")?;
        let id_token = t["id_token"]
            .as_str()
            .ok_or("no id_token in the token response")?;
        let kid = header_kid(id_token)?;
        let have = |k: &Option<String>| match k {
            Some(k) => lock(&self.keys).contains_key(k),
            None => !lock(&self.keys).is_empty(),
        };
        if !have(&kid) {
            // New or rotated key: fetch the set again (once per login).
            self.load_keys(&m.jwks).await?;
        }
        let keys = lock(&self.keys).clone();
        verify_id_token(
            id_token,
            &keys,
            &self.cfg.issuer,
            &self.cfg.client_id,
            &p.nonce,
            crate::util::now(),
        )
    }
}

fn header_kid(jwt: &str) -> Result<Option<String>, String> {
    let h = jwt.split('.').next().ok_or("malformed token")?;
    let h: Value = serde_json::from_slice(&unb64url(h)?).map_err(|_| "malformed token header")?;
    Ok(h["kid"].as_str().map(str::to_string))
}

fn der(tag: u8, body: &[u8]) -> Vec<u8> {
    let mut out = vec![tag];
    match body.len() {
        n if n < 0x80 => out.push(n as u8),
        n if n < 0x100 => out.extend([0x81, n as u8]),
        n => out.extend([0x82, (n >> 8) as u8, n as u8]),
    }
    out.extend_from_slice(body);
    out
}

fn der_uint(v: &[u8]) -> Vec<u8> {
    let v = match v.iter().position(|b| *b != 0) {
        Some(i) => &v[i..],
        None => &[0][..],
    };
    let mut body = Vec::new();
    if v[0] & 0x80 != 0 {
        body.push(0);
    }
    body.extend_from_slice(v);
    der(0x02, &body)
}

/// RSA public key (n, e) as DER SubjectPublicKeyInfo (as in Tebekey).
fn rsa_spki(n: &[u8], e: &[u8]) -> Vec<u8> {
    let alg = der(
        0x30,
        &[
            der(
                0x06,
                &[0x2a, 0x86, 0x48, 0x86, 0xf7, 0x0d, 0x01, 0x01, 0x01],
            ),
            vec![0x05, 0x00],
        ]
        .concat(),
    );
    let key = der(0x30, &[der_uint(n), der_uint(e)].concat());
    let mut bits = vec![0u8];
    bits.extend(key);
    der(0x30, &[alg, der(0x03, &bits)].concat())
}

/// A signing key from a JWK: RSA (2048 to 4096 bits) or EC P-256.
pub fn jwk_to_key(k: &Value) -> Result<Key, String> {
    if k["use"].as_str().is_some_and(|u| u != "sig") {
        return Err("not a signing key".into());
    }
    match k["kty"].as_str() {
        Some("RSA") => {
            let n = unb64url(k["n"].as_str().ok_or("n")?)?;
            let e = unb64url(k["e"].as_str().ok_or("e")?)?;
            let bits = n.iter().skip_while(|b| **b == 0).count() * 8;
            if !(2048..=4096).contains(&bits) {
                return Err("RSA keys of 2048 to 4096 bits only".into());
            }
            let spki = rsa_spki(&n, &e);
            use rsa::pkcs8::DecodePublicKey;
            rsa::PublicKey::from_public_key_der(&spki).map_err(|_| "invalid RSA key")?;
            Ok(Key::Rsa(spki))
        }
        Some("EC") if k["crv"] == "P-256" => {
            let x = unb64url(k["x"].as_str().ok_or("x")?)?;
            let y = unb64url(k["y"].as_str().ok_or("y")?)?;
            if x.len() != 32 || y.len() != 32 {
                return Err("bad P-256 coordinates".into());
            }
            let mut sec1 = vec![4u8];
            sec1.extend(x);
            sec1.extend(y);
            p256::ecdsa::VerifyingKey::from_sec1_bytes(&sec1)
                .map_err(|_| "point not on the curve")?;
            Ok(Key::P256(sec1))
        }
        _ => Err("unsupported key type".into()),
    }
}

fn verify_sig(key: &Key, alg: &str, data: &[u8], sig: &[u8]) -> bool {
    match (key, alg) {
        (Key::Rsa(spki), "RS256") => {
            use rsa::pkcs1v15::{Signature, VerifyingKey};
            use rsa::pkcs8::DecodePublicKey;
            use rsa::signature::Verifier;
            let Ok(k) = rsa::PublicKey::from_public_key_der(spki) else {
                return false;
            };
            let Ok(s) = Signature::try_from(sig) else {
                return false;
            };
            VerifyingKey::<rsa::sha2::Sha256>::new(k)
                .verify(data, &s)
                .is_ok()
        }
        (Key::P256(sec1), "ES256") => {
            use p256::ecdsa::signature::Verifier;
            let Ok(k) = p256::ecdsa::VerifyingKey::from_sec1_bytes(sec1) else {
                return false;
            };
            // JWS carries r || s, not DER.
            let Ok(s) = p256::ecdsa::Signature::from_slice(sig) else {
                return false;
            };
            k.verify(data, &s).is_ok()
        }
        _ => false,
    }
}

/// Checks an ID token and returns its claims.
pub fn verify_id_token(
    jwt: &str,
    keys: &HashMap<String, Key>,
    issuer: &str,
    client_id: &str,
    nonce: &str,
    now: i64,
) -> Result<Value, String> {
    let parts: Vec<&str> = jwt.split('.').collect();
    if parts.len() != 3 {
        return Err("malformed token".into());
    }
    let header: Value =
        serde_json::from_slice(&unb64url(parts[0])?).map_err(|_| "malformed header")?;
    let alg = header["alg"].as_str().unwrap_or("");
    if alg != "RS256" && alg != "ES256" {
        return Err(format!("signature algorithm {alg:?} is not accepted"));
    }
    let sig = unb64url(parts[2])?;
    let data = format!("{}.{}", parts[0], parts[1]);
    let ok = match header["kid"].as_str() {
        Some(kid) => keys
            .get(kid)
            .is_some_and(|k| verify_sig(k, alg, data.as_bytes(), &sig)),
        // Without a key id, any of the provider's keys may have signed it.
        None => keys
            .values()
            .any(|k| verify_sig(k, alg, data.as_bytes(), &sig)),
    };
    if !ok {
        return Err("the signature does not verify with the provider's keys".into());
    }
    let c: Value = serde_json::from_slice(&unb64url(parts[1])?).map_err(|_| "malformed claims")?;
    if c["iss"].as_str() != Some(issuer) {
        return Err("issued by someone else".into());
    }
    let aud_ok = match &c["aud"] {
        Value::String(a) => a == client_id,
        Value::Array(a) => {
            a.iter().any(|x| x == client_id)
                && (a.len() == 1 || c["azp"].as_str() == Some(client_id))
        }
        _ => false,
    };
    if !aud_ok {
        return Err("issued for another application".into());
    }
    let exp = c["exp"].as_i64().ok_or("no expiry")?;
    if exp + LEEWAY < now {
        return Err("expired".into());
    }
    if c["iat"].as_i64().is_some_and(|iat| iat > now + LEEWAY) {
        return Err("issued in the future".into());
    }
    if c["nonce"].as_str() != Some(nonce) {
        return Err("not issued for this login (nonce)".into());
    }
    if c["sub"].as_str().is_none_or(str::is_empty) {
        return Err("no subject".into());
    }
    Ok(c)
}
