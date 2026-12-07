//! Company-account sign-in against a small identity provider run here: the
//! happy path, and the forgeries and mix-ups that must be refused.

use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD as B64;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use tebektalk::store::{Role, Store};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

const CLIENT: &str = "tebektalk";
const SECRET: &str = "s3cret value";

enum Signer {
    Rsa(rsa::PrivateKey),
    P256(p256::ecdsa::SigningKey),
}

impl Signer {
    fn jwk(&self, kid: &str) -> Value {
        match self {
            Signer::Rsa(k) => {
                use rsa::traits::PublicKeyParts;
                let p = k.to_public_key();
                json!({"kty": "RSA", "kid": kid, "use": "sig", "alg": "RS256",
                       "n": B64.encode(p.n().to_be_bytes_trimmed_vartime()),
                       "e": B64.encode(p.e().to_be_bytes_trimmed_vartime())})
            }
            Signer::P256(k) => {
                let pt = k.verifying_key().to_sec1_bytes();
                json!({"kty": "EC", "crv": "P-256", "kid": kid, "x": B64.encode(&pt[1..33]), "y": B64.encode(&pt[33..65])})
            }
        }
    }
    fn alg(&self) -> &'static str {
        match self {
            Signer::Rsa(_) => "RS256",
            Signer::P256(_) => "ES256",
        }
    }
    fn sign(&self, data: &[u8]) -> Vec<u8> {
        match self {
            Signer::Rsa(k) => {
                use rsa::signature::{RandomizedSigner, SignatureEncoding};
                let s = rsa::pkcs1v15::SigningKey::<rsa::sha2::Sha256>::new(k.clone());
                s.sign_with_rng(&mut rsa::rand_core::UnwrapErr(getrandom::SysRng), data)
                    .to_vec()
            }
            Signer::P256(k) => {
                use p256::ecdsa::signature::Signer as _;
                let s: p256::ecdsa::Signature = k.sign(data);
                s.to_bytes().to_vec()
            }
        }
    }
}

fn rsa_key() -> rsa::PrivateKey {
    use rsa::Generate;
    rsa::PrivateKey::generate()
}

/// What the identity provider does on the next token request.
struct Idp {
    issuer: String,
    keys: Vec<(String, Signer)>,
    /// Which key signs: (kid as put in the header, key index); kid None = no kid.
    sign_with: (Option<String>, usize),
    alg_override: Option<String>,
    /// Changes made to the claims of the next token.
    tweak: Box<dyn Fn(&mut Value) + Send>,
    /// code -> (nonce, code_challenge)
    codes: HashMap<String, (String, String)>,
    jwks_fetches: usize,
}

type Shared = Arc<Mutex<Idp>>;

fn token_for(idp: &Idp, nonce: &str, sub: &str, extra: &Value) -> String {
    let now = tebektalk::util::now();
    let mut claims = json!({"iss": idp.issuer, "aud": CLIENT, "sub": sub, "nonce": nonce,
                            "iat": now, "exp": now + 300});
    for (k, v) in extra.as_object().unwrap() {
        claims[k] = v.clone();
    }
    (idp.tweak)(&mut claims);
    let (kid, i) = &idp.sign_with;
    let key = &idp.keys[*i].1;
    let mut header =
        json!({"alg": idp.alg_override.clone().unwrap_or(key.alg().into()), "typ": "JWT"});
    if let Some(k) = kid {
        header["kid"] = json!(k);
    }
    let input = format!(
        "{}.{}",
        B64.encode(header.to_string()),
        B64.encode(claims.to_string())
    );
    let sig = if idp.alg_override.as_deref() == Some("none") {
        vec![]
    } else {
        key.sign(input.as_bytes())
    };
    format!("{input}.{}", B64.encode(sig))
}

/// The provider's HTTP side: discovery, keys, token endpoint.
async fn start_idp(shared: Shared, subjects: Arc<Mutex<HashMap<String, (String, Value)>>>) -> u16 {
    let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = l.local_addr().unwrap().port();
    shared.lock().unwrap().issuer = format!("http://127.0.0.1:{port}");
    tokio::spawn(async move {
        loop {
            let (mut s, _) = l.accept().await.unwrap();
            let (shared, subjects) = (shared.clone(), subjects.clone());
            tokio::spawn(async move {
                let mut buf = Vec::new();
                let mut b = [0u8; 8192];
                let (head, body) = loop {
                    let n = s.read(&mut b).await.unwrap();
                    buf.extend_from_slice(&b[..n]);
                    if let Some(i) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                        let head = String::from_utf8_lossy(&buf[..i]).to_string();
                        let len: usize = head
                            .lines()
                            .find_map(|l| {
                                l.to_ascii_lowercase()
                                    .strip_prefix("content-length:")
                                    .map(|v| v.trim().parse().unwrap())
                            })
                            .unwrap_or(0);
                        while buf.len() < i + 4 + len {
                            let n = s.read(&mut b).await.unwrap();
                            buf.extend_from_slice(&b[..n]);
                        }
                        break (
                            head,
                            String::from_utf8_lossy(&buf[i + 4..i + 4 + len]).to_string(),
                        );
                    }
                };
                let path = head.split_whitespace().nth(1).unwrap().to_string();
                let (status, out) = {
                    let mut idp = shared.lock().unwrap();
                    let iss = idp.issuer.clone();
                    match path.as_str() {
                        "/.well-known/openid-configuration" => (
                            200,
                            json!({
                            "issuer": iss, "authorization_endpoint": format!("{iss}/authorize"),
                            "token_endpoint": format!("{iss}/token"), "jwks_uri": format!("{iss}/jwks")}),
                        ),
                        "/jwks" => {
                            idp.jwks_fetches += 1;
                            (
                                200,
                                json!({"keys": idp.keys.iter().map(|(kid, k)| k.jwk(kid)).collect::<Vec<_>>()}),
                            )
                        }
                        "/token" => {
                            let form: HashMap<String, String> = body
                                .split('&')
                                .filter_map(|kv| {
                                    let (k, v) = kv.split_once('=')?;
                                    Some((k.to_string(), tebektalk::api::url_decode(v)))
                                })
                                .collect();
                            let basic = base64::engine::general_purpose::STANDARD.encode(format!(
                                "{}:{}",
                                tebektalk::oidc::pct(CLIENT),
                                tebektalk::oidc::pct(SECRET)
                            ));
                            let auth_ok = head.lines().any(|l| {
                                l.eq_ignore_ascii_case(&format!("authorization: Basic {basic}"))
                            });
                            let code = form.get("code").cloned().unwrap_or_default();
                            match idp.codes.remove(&code) {
                                Some((nonce, challenge)) if auth_ok => {
                                    let verifier =
                                        form.get("code_verifier").cloned().unwrap_or_default();
                                    if B64.encode(Sha256::digest(verifier.as_bytes())) != challenge
                                    {
                                        (400, json!({"error": "invalid_grant", "why": "pkce"}))
                                    } else {
                                        let (sub, extra) =
                                            subjects.lock().unwrap().get(&code).cloned().unwrap();
                                        (
                                            200,
                                            json!({"access_token": "x", "token_type": "Bearer",
                                                     "id_token": token_for(&idp, &nonce, &sub, &extra)}),
                                        )
                                    }
                                }
                                _ => (400, json!({"error": "invalid_grant"})),
                            }
                        }
                        _ => (404, json!({})),
                    }
                };
                let body = out.to_string();
                let resp = format!(
                    "HTTP/1.1 {status} X\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = s.write_all(resp.as_bytes()).await;
            });
        }
    });
    port
}

struct World {
    addr: String,
    store: Arc<Store>,
    idp: Shared,
    subjects: Arc<Mutex<HashMap<String, (String, Value)>>>,
}

async fn world() -> World {
    let idp: Shared = Arc::new(Mutex::new(Idp {
        issuer: String::new(),
        keys: vec![("k1".into(), Signer::Rsa(rsa_key()))],
        sign_with: (Some("k1".into()), 0),
        alg_override: None,
        tweak: Box::new(|_| {}),
        codes: HashMap::new(),
        jwks_fetches: 0,
    }));
    let subjects = Arc::new(Mutex::new(HashMap::new()));
    let port = start_idp(idp.clone(), subjects.clone()).await;
    let store = Arc::new(Store::open_in_memory().unwrap());
    let app = tebektalk::server::App::new(store.clone());
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap().to_string();
    let _ = app.api.oidc.set(Arc::new(tebektalk::oidc::Oidc::new(
        tebektalk::oidc::Config {
            issuer: format!("http://127.0.0.1:{port}"),
            client_id: CLIENT.into(),
            client_secret: SECRET.into(),
            redirect_uri: format!("http://{addr}/api/oidc/callback"),
            label: "회사 계정".into(),
        },
    )));
    tokio::spawn(tebektalk::server::serve(listener, app));
    World {
        addr,
        store,
        idp,
        subjects,
    }
}

async fn get(addr: &str, path: &str, cookie: Option<&str>) -> (u16, String, String) {
    let mut s = TcpStream::connect(addr).await.unwrap();
    let c = cookie
        .map(|c| format!("Cookie: {c}\r\n"))
        .unwrap_or_default();
    s.write_all(
        format!("GET {path} HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n{c}\r\n").as_bytes(),
    )
    .await
    .unwrap();
    let mut out = Vec::new();
    s.read_to_end(&mut out).await.unwrap();
    let t = String::from_utf8_lossy(&out).to_string();
    let (head, body) = t.split_once("\r\n\r\n").unwrap_or((&t, ""));
    (
        t[9..12].parse().unwrap(),
        head.to_string(),
        body.to_string(),
    )
}

fn header(head: &str, name: &str) -> Vec<String> {
    head.lines()
        .filter_map(|l| {
            let (k, v) = l.split_once(':')?;
            k.eq_ignore_ascii_case(name).then(|| v.trim().to_string())
        })
        .collect()
}

fn query(url: &str, k: &str) -> String {
    url.split_once('?')
        .unwrap()
        .1
        .split('&')
        .find_map(|kv| {
            let (a, b) = kv.split_once('=')?;
            (a == k).then(|| tebektalk::api::url_decode(b))
        })
        .unwrap_or_default()
}

/// Goes through a login as user `sub`; returns the callback's response head.
async fn login_as(w: &World, sub: &str, extra: Value) -> String {
    let (st, head, _) = get(&w.addr, "/api/oidc/login", None).await;
    assert_eq!(st, 302, "{head}");
    let loc = header(&head, "location")[0].clone();
    let state = query(&loc, "state");
    assert_eq!(query(&loc, "client_id"), CLIENT);
    assert_eq!(query(&loc, "code_challenge_method"), "S256");
    assert!(header(&head, "set-cookie")[0].starts_with(&format!("tebektalk_oidc={state};")));
    let code = format!("code-{}", tebektalk::util::random_token());
    w.idp.lock().unwrap().codes.insert(
        code.clone(),
        (query(&loc, "nonce"), query(&loc, "code_challenge")),
    );
    w.subjects
        .lock()
        .unwrap()
        .insert(code.clone(), (sub.to_string(), extra));
    let (st, head, _) = get(
        &w.addr,
        &format!("/api/oidc/callback?code={code}&state={state}"),
        Some(&format!("tebektalk_oidc={state}")),
    )
    .await;
    assert_eq!(st, 302);
    head
}

fn session_of(head: &str) -> Option<String> {
    header(head, "set-cookie").into_iter().find_map(|c| {
        c.strip_prefix("tebektalk_session=")
            .map(|v| v.split(';').next().unwrap().to_string())
            .filter(|v| !v.is_empty())
    })
}

async fn me(w: &World, head: &str) -> Value {
    let s = session_of(head).unwrap_or_else(|| panic!("not signed in: {head}"));
    let (_, _, body) = get(
        &w.addr,
        "/api/state",
        Some(&format!("tebektalk_session={s}")),
    )
    .await;
    serde_json::from_str::<Value>(&body).unwrap()["me"].clone()
}

fn refused(head: &str) -> String {
    assert!(session_of(head).is_none(), "should not sign in: {head}");
    let loc = header(head, "location")[0].clone();
    assert!(loc.starts_with("/?login_error="), "{loc}");
    tebektalk::api::url_decode(&loc["/?login_error=".len()..])
}

#[tokio::test]
async fn sign_in_creates_and_reuses_the_account_without_taking_over_names() {
    let w = world().await;
    let (_, _, body) = get(&w.addr, "/api/auth/config", None).await;
    assert_eq!(
        serde_json::from_str::<Value>(&body).unwrap()["oidc"],
        "회사 계정"
    );

    let head = login_as(
        &w,
        "sub-1",
        json!({"preferred_username": "Kim.JiYoung", "name": "김지영"}),
    )
    .await;
    assert_eq!(header(&head, "location")[0], "/");
    let m = me(&w, &head).await;
    assert_eq!(
        (
            m["name"].as_str(),
            m["display_name"].as_str(),
            m["role"].as_str()
        ),
        (Some("kim.jiyoung"), Some("김지영"), Some("member"))
    );
    // Same person again: the same account.
    let head = login_as(&w, "sub-1", json!({"preferred_username": "renamed"})).await;
    assert_eq!(me(&w, &head).await["id"], m["id"]);

    // A local user "lee" exists; a company account calling itself lee gets
    // its own user, not lee's.
    w.store.create_user("lee", "", "x", Role::Admin).unwrap();
    let head = login_as(&w, "sub-2", json!({"preferred_username": "lee"})).await;
    let m2 = me(&w, &head).await;
    assert_eq!(m2["name"], "lee-2");
    assert_eq!(m2["role"], "member");
    // No usable name: from the e-mail, or "user"; reserved names avoided.
    let head = login_as(&w, "sub-3", json!({"email": "Park@corp.example"})).await;
    assert_eq!(me(&w, &head).await["name"], "park");
    let head = login_as(&w, "sub-4", json!({"preferred_username": "channel"})).await;
    assert_eq!(me(&w, &head).await["name"], "user");
}

#[tokio::test]
async fn forged_or_mismatched_tokens_are_refused() {
    let w = world().await;
    type Setup = Box<dyn Fn(&mut Idp) + Send>;
    let cases: Vec<(&str, Setup)> = vec![
        (
            "nonce",
            Box::new(|i| i.tweak = Box::new(|c| c["nonce"] = json!("other"))),
        ),
        (
            "another application",
            Box::new(|i| i.tweak = Box::new(|c| c["aud"] = json!("someone-else"))),
        ),
        (
            "another application",
            Box::new(|i| i.tweak = Box::new(|c| c["aud"] = json!([CLIENT, "x"]))),
        ),
        (
            "expired",
            Box::new(|i| i.tweak = Box::new(|c| c["exp"] = json!(tebektalk::util::now() - 3600))),
        ),
        (
            "issued by someone else",
            Box::new(|i| i.tweak = Box::new(|c| c["iss"] = json!("https://evil.example"))),
        ),
        (
            "not accepted",
            Box::new(|i| i.alg_override = Some("none".into())),
        ),
        (
            "not accepted",
            Box::new(|i| i.alg_override = Some("HS256".into())),
        ),
        (
            "does not verify",
            Box::new(|i| i.alg_override = Some("ES256".into())),
        ),
        // Signed by a key that is not the provider's, under the provider's kid.
        (
            "does not verify",
            Box::new(|i| {
                i.keys.push(("k1".into(), Signer::Rsa(rsa_key())));
                i.sign_with = (Some("k1".into()), 1);
            }),
        ),
        (
            "no subject",
            Box::new(|i| i.tweak = Box::new(|c| c["sub"] = json!(""))),
        ),
    ];
    for (want, setup) in cases {
        {
            let mut i = w.idp.lock().unwrap();
            i.tweak = Box::new(|_| {});
            i.alg_override = None;
            i.keys.truncate(1);
            i.sign_with = (Some("k1".into()), 0);
            setup(&mut i);
        }
        let head = login_as(&w, "sub-x", json!({})).await;
        let why = refused(&head);
        assert!(why.contains(want), "wanted {want:?}, got {why:?}");
    }
    // An aud list naming us, with azp = us, is fine.
    {
        let mut i = w.idp.lock().unwrap();
        i.keys.truncate(1);
        i.sign_with = (Some("k1".into()), 0);
        i.alg_override = None;
        i.tweak = Box::new(|c| {
            c["aud"] = json!([CLIENT, "x"]);
            c["azp"] = json!(CLIENT);
        });
    }
    assert!(session_of(&login_as(&w, "sub-ok", json!({})).await).is_some());
}

#[tokio::test]
async fn state_is_bound_to_the_browser_and_used_once() {
    let w = world().await;
    let (_, head, _) = get(&w.addr, "/api/oidc/login", None).await;
    let loc = header(&head, "location")[0].clone();
    let state = query(&loc, "state");
    let code = "c-1".to_string();
    w.idp.lock().unwrap().codes.insert(
        code.clone(),
        (query(&loc, "nonce"), query(&loc, "code_challenge")),
    );
    w.subjects
        .lock()
        .unwrap()
        .insert(code.clone(), ("sub-1".into(), json!({})));
    // Finished in another browser (no cookie, or someone else's): refused.
    let (_, h, _) = get(
        &w.addr,
        &format!("/api/oidc/callback?code={code}&state={state}"),
        None,
    )
    .await;
    assert!(refused(&h).contains("not started in this browser"));
    let (_, h, _) = get(
        &w.addr,
        &format!("/api/oidc/callback?code={code}&state={state}"),
        Some("tebektalk_oidc=other"),
    )
    .await;
    assert!(refused(&h).contains("not started in this browser"));
    // The right browser: fine, once.
    let c = format!("tebektalk_oidc={state}");
    let (_, h, _) = get(
        &w.addr,
        &format!("/api/oidc/callback?code={code}&state={state}"),
        Some(&c),
    )
    .await;
    assert!(session_of(&h).is_some());
    assert!(
        header(&h, "set-cookie")
            .iter()
            .any(|c| c.starts_with("tebektalk_oidc=;")),
        "state cookie cleared"
    );
    let (_, h, _) = get(
        &w.addr,
        &format!("/api/oidc/callback?code={code}&state={state}"),
        Some(&c),
    )
    .await;
    assert!(refused(&h).contains("unknown or expired"));
    // The provider reporting an error.
    let (_, h, _) = get(
        &w.addr,
        "/api/oidc/callback?error=access_denied&state=x",
        None,
    )
    .await;
    assert!(refused(&h).contains("access_denied"));
}

#[tokio::test]
async fn rotated_and_ec_keys() {
    let w = world().await;
    assert!(session_of(&login_as(&w, "sub-1", json!({})).await).is_some());
    assert_eq!(w.idp.lock().unwrap().jwks_fetches, 1);
    // The provider rotates to a new P-256 key: fetched again, accepted.
    {
        let mut i = w.idp.lock().unwrap();
        i.keys = vec![(
            "k2".into(),
            Signer::P256(p256::ecdsa::SigningKey::from_slice(&[7u8; 32]).unwrap()),
        )];
        i.sign_with = (Some("k2".into()), 0);
    }
    assert!(session_of(&login_as(&w, "sub-1", json!({})).await).is_some());
    assert_eq!(w.idp.lock().unwrap().jwks_fetches, 2);
    // Known key: no fetch.
    assert!(session_of(&login_as(&w, "sub-1", json!({})).await).is_some());
    assert_eq!(w.idp.lock().unwrap().jwks_fetches, 2);
    // No kid at all: any of the provider's keys.
    w.idp.lock().unwrap().sign_with = (None, 0);
    assert!(session_of(&login_as(&w, "sub-1", json!({})).await).is_some());
}

#[tokio::test]
async fn without_settings_there_is_no_company_sign_in() {
    let store = Arc::new(Store::open_in_memory().unwrap());
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap().to_string();
    tokio::spawn(tebektalk::server::serve(
        listener,
        tebektalk::server::App::new(store),
    ));
    let (_, _, body) = get(&addr, "/api/auth/config", None).await;
    assert_eq!(
        serde_json::from_str::<Value>(&body).unwrap()["oidc"],
        Value::Null
    );
    assert_eq!(get(&addr, "/api/oidc/login", None).await.0, 404);
}
