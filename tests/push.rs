//! Web Push end to end: browsers subscribe over the API, the server encrypts
//! for each browser and POSTs to its push service. A local stand-in push
//! service decrypts with the browser's keys, as a browser would, and checks
//! the VAPID signature.

use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use p256::elliptic_curve::sec1::ToSec1Point;
use serde_json::{Value, json};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tebektalk::store::{Role, Store};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};
use tokio_tungstenite::tungstenite::client::IntoClientRequest;

struct Delivery {
    at: Instant,
    path: String,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}

impl Delivery {
    fn header(&self, name: &str) -> &str {
        self.headers
            .iter()
            .find(|(k, _)| k == name)
            .map(|(_, v)| v.as_str())
            .unwrap_or("")
    }
}

type Inbox = Arc<Mutex<Vec<Delivery>>>;

/// Waits between tries in these tests.
const RETRY: [Duration; 3] = [
    Duration::from_millis(50),
    Duration::from_millis(100),
    Duration::from_millis(150),
];

/// Answers 201, or by the path's first part: /gone 410 (subscription
/// expired), /bad 400, /down always 503, /fail2 503 the first two times,
/// /once and /later 503 with Retry-After: 1 the first time, /wait always that.
async fn push_service() -> (u16, Inbox) {
    let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = l.local_addr().unwrap().port();
    let inbox: Inbox = Arc::default();
    let ib = inbox.clone();
    tokio::spawn(async move {
        loop {
            let Ok((s, _)) = l.accept().await else { return };
            let ib = ib.clone();
            tokio::spawn(async move {
                let (r, mut w) = s.into_split();
                let mut r = BufReader::new(r);
                let mut line = String::new();
                r.read_line(&mut line).await.unwrap();
                let path = line.split(' ').nth(1).unwrap_or("").to_string();
                let mut headers = Vec::new();
                loop {
                    line.clear();
                    r.read_line(&mut line).await.unwrap();
                    let l = line.trim_end();
                    if l.is_empty() {
                        break;
                    }
                    let (k, v) = l.split_once(':').unwrap();
                    headers.push((k.trim().to_ascii_lowercase(), v.trim().to_string()));
                }
                let len: usize = headers
                    .iter()
                    .find(|(k, _)| k == "content-length")
                    .map(|(_, v)| v.parse().unwrap())
                    .unwrap_or(0);
                let mut body = vec![0u8; len];
                r.read_exact(&mut body).await.unwrap();
                let before = ib.lock().unwrap().iter().filter(|d| d.path == path).count();
                let first = path.split('/').nth(1).unwrap_or("");
                let (status, extra) = match (first, before) {
                    ("gone", _) => ("410 Gone", ""),
                    ("bad", _) => ("400 Bad Request", ""),
                    ("down", _) => ("503 Service Unavailable", ""),
                    ("fail2", 0 | 1) => ("503 Service Unavailable", ""),
                    ("once" | "later", 0) | ("wait", _) => {
                        ("503 Service Unavailable", "Retry-After: 1\r\n")
                    }
                    _ => ("201 Created", ""),
                };
                ib.lock().unwrap().push(Delivery {
                    at: Instant::now(),
                    path,
                    headers,
                    body,
                });
                let _ = w
                    .write_all(
                        format!(
                            "HTTP/1.1 {status}\r\n{extra}Content-Length: 0\r\nConnection: close\r\n\r\n"
                        )
                        .as_bytes(),
                    )
                    .await;
            });
        }
    });
    (port, inbox)
}

struct Server {
    addr: String,
    store: Arc<Store>,
}

async fn start(preview: bool) -> Server {
    let store = Arc::new(Store::open_in_memory().unwrap());
    let app = tebektalk::server::App::new(store.clone());
    let push = Arc::new(tebektalk::webpush::Push {
        vapid: tebektalk::webpush::Vapid::from_secret(
            &store.vapid_secret().unwrap(),
            Some("mailto:ops@example.com".into()),
        )
        .unwrap(),
        extra_hosts: vec!["127.0.0.1".into()],
        preview,
        retry_delays: RETRY.to_vec(),
        wake: Default::default(),
    });
    let _ = app.api.push.set(push.clone());
    tokio::spawn(tebektalk::webpush::run(
        store.clone(),
        app.api.hub.clone(),
        push,
    ));
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap().to_string();
    tokio::spawn(tebektalk::server::serve(listener, app));
    Server { addr, store }
}

async fn http(addr: &str, method: &str, path: &str, token: &str, body: Value) -> (u16, Value) {
    let mut s = TcpStream::connect(addr).await.unwrap();
    let body = if method == "GET" {
        String::new()
    } else {
        body.to_string()
    };
    let mut req = format!(
        "{method} {path} HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\nAuthorization: Bearer {token}\r\n"
    );
    if method != "GET" {
        req += "Content-Type: application/json\r\n";
    }
    req += &format!("Content-Length: {}\r\n\r\n{body}", body.len());
    s.write_all(req.as_bytes()).await.unwrap();
    let mut out = Vec::new();
    s.read_to_end(&mut out).await.unwrap();
    let text = String::from_utf8_lossy(&out).to_string();
    let (_, b) = text.split_once("\r\n\r\n").unwrap_or((&text, ""));
    (
        text[9..12].parse().unwrap(),
        serde_json::from_str(b).unwrap_or(Value::Null),
    )
}

fn user(store: &Store, name: &str, display: &str) -> (String, i64) {
    let u = store.create_user(name, display, "", Role::Member).unwrap();
    (store.create_session(u.id).unwrap(), u.id)
}

/// A browser's push keys.
struct Browser {
    secret: p256::SecretKey,
    auth: [u8; 16],
    endpoint: String,
}

impl Browser {
    fn new(seed: u8, endpoint: String) -> Browser {
        Browser {
            secret: p256::SecretKey::from_slice(&[seed; 32]).unwrap(),
            auth: [seed.wrapping_add(1); 16],
            endpoint,
        }
    }
    /// What `PushSubscription.toJSON()` gives.
    fn json(&self) -> Value {
        let p = self.secret.public_key().to_sec1_point(false);
        json!({"endpoint": self.endpoint, "expirationTime": null, "keys": {
            "p256dh": URL_SAFE_NO_PAD.encode(p.as_bytes()),
            "auth": URL_SAFE_NO_PAD.encode(self.auth),
        }})
    }
    fn read(&self, d: &Delivery) -> Value {
        let plain = tebektalk::webpush::decrypt(&self.secret, &self.auth, &d.body).unwrap();
        serde_json::from_slice(&plain).unwrap()
    }
}

/// Waits for `n` deliveries in total, then a little longer to see that no
/// more come.
async fn wait_for(inbox: &Inbox, n: usize) {
    for _ in 0..100 {
        if inbox.lock().unwrap().len() >= n {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(inbox.lock().unwrap().len(), n, "deliveries");
}

fn check_vapid(d: &Delivery, key: &str, push_port: u16) {
    use p256::ecdsa::signature::Verifier;
    let h = d.header("authorization");
    let (jwt, k) = h
        .strip_prefix("vapid t=")
        .unwrap()
        .split_once(", k=")
        .unwrap();
    assert_eq!(k, key);
    let (input, sig) = jwt.rsplit_once('.').unwrap();
    let vk =
        p256::ecdsa::VerifyingKey::from_sec1_bytes(&URL_SAFE_NO_PAD.decode(k).unwrap()).unwrap();
    let sig = p256::ecdsa::Signature::from_slice(&URL_SAFE_NO_PAD.decode(sig).unwrap()).unwrap();
    vk.verify(input.as_bytes(), &sig).unwrap();
    let claims: Value = serde_json::from_slice(
        &URL_SAFE_NO_PAD
            .decode(input.split('.').nth(1).unwrap())
            .unwrap(),
    )
    .unwrap();
    assert_eq!(claims["aud"], format!("http://127.0.0.1:{push_port}"));
    assert_eq!(claims["sub"], "mailto:ops@example.com");
    assert!(claims["exp"].as_i64().unwrap() > tebektalk::util::now());
    assert_eq!(d.header("content-encoding"), "aes128gcm");
    assert!(d.header("ttl").parse::<u32>().unwrap() > 0);
}

#[tokio::test]
async fn notifications_reach_offline_browsers() {
    let (port, inbox) = push_service().await;
    let s = start(true).await;
    let (alice, _) = user(&s.store, "alice", "Alice");
    let (bob, bob_id) = user(&s.store, "bob", "");
    let (carol, _) = user(&s.store, "carol", "Carol");
    let a = &s.addr;

    let (st, cfg) = http(a, "GET", "/api/push", &bob, Value::Null).await;
    assert_eq!(st, 200);
    assert_eq!(cfg["enabled"], true);
    let key = cfg["key"].as_str().unwrap().to_string();

    // Subscriptions are checked before they are kept.
    let bob_browser = Browser::new(3, format!("http://127.0.0.1:{port}/bob"));
    let mut evil = bob_browser.json();
    evil["endpoint"] = json!("https://evil.example/collect");
    assert_eq!(
        http(a, "POST", "/api/push/subscribe", &bob, evil).await.0,
        400
    );
    let mut bad_key = bob_browser.json();
    bad_key["keys"]["p256dh"] = json!("AAAA");
    assert_eq!(
        http(a, "POST", "/api/push/subscribe", &bob, bad_key)
            .await
            .0,
        400
    );
    let (st, _) = http(a, "POST", "/api/push/subscribe", &bob, bob_browser.json()).await;
    assert_eq!(st, 201);
    let carol_browser = Browser::new(5, format!("http://127.0.0.1:{port}/gone/carol"));
    let (st, _) = http(
        a,
        "POST",
        "/api/push/subscribe",
        &carol,
        carol_browser.json(),
    )
    .await;
    assert_eq!(st, 201);

    let (_, ch) = http(
        a,
        "POST",
        "/api/channels",
        &alice,
        json!({"name": "general"}),
    )
    .await;
    let cid = ch["id"].as_i64().unwrap();
    for t in [&bob, &carol] {
        assert_eq!(
            http(
                a,
                "POST",
                &format!("/api/channels/{cid}/join"),
                t,
                Value::Null
            )
            .await
            .0,
            200
        );
    }
    let post = |token: &str, channel: i64, text: &str, root: Option<i64>| {
        let (a, token, text) = (a.clone(), token.to_string(), text.to_string());
        async move {
            let (st, m) = http(
                &a,
                "POST",
                "/api/messages",
                &token,
                json!({"channel_id": channel, "body": text, "thread_root": root}),
            )
            .await;
            assert_eq!(st, 201, "{m}");
            m["id"].as_i64().unwrap()
        }
    };

    // An ordinary message: nobody is notified.
    post(&alice, cid, "점심 뭐 먹지", None).await;
    wait_for(&inbox, 0).await;

    // A mention: Bob's browser gets it, readable only with its keys.
    let mid = post(&alice, cid, "@bob 배포 끝났어요", None).await;
    wait_for(&inbox, 1).await;
    {
        let got = inbox.lock().unwrap();
        let d = &got[0];
        assert_eq!(d.path, "/bob");
        check_vapid(d, &key, port);
        assert!(!String::from_utf8_lossy(&d.body).contains("배포"));
        let n = bob_browser.read(d);
        assert_eq!(n["title"], "Alice · #general");
        assert_eq!(n["body"], "@bob 배포 끝났어요");
        assert_eq!(n["channel_id"], cid);
        assert_eq!(n["message_id"], mid);
        assert!(
            tebektalk::webpush::decrypt(&carol_browser.secret, &carol_browser.auth, &d.body)
                .is_err()
        );
    }

    // With the chat open, Bob sees it there: no notification.
    let mut req = format!("ws://{a}/api/ws").into_client_request().unwrap();
    req.headers_mut()
        .insert("authorization", format!("Bearer {bob}").parse().unwrap());
    let (ws, _) = tokio_tungstenite::connect_async(req).await.unwrap();
    tokio::time::sleep(Duration::from_millis(100)).await;
    post(&alice, cid, "@bob 확인했어요?", None).await;
    wait_for(&inbox, 1).await;
    drop(ws);
    tokio::time::sleep(Duration::from_millis(200)).await;

    // A direct message, and a reply in a thread Bob started.
    let (_, dm) = http(a, "POST", "/api/dms", &alice, json!({"user_ids": [bob_id]})).await;
    post(&alice, dm["id"].as_i64().unwrap(), "잠깐 통화 가능?", None).await;
    wait_for(&inbox, 2).await;
    let n = bob_browser.read(&inbox.lock().unwrap()[1]);
    assert_eq!(n["title"], "Alice");
    let root = post(&bob, cid, "회의록 올렸습니다", None).await;
    wait_for(&inbox, 2).await; // his own message: nothing
    post(&carol, cid, "감사합니다", Some(root)).await;
    wait_for(&inbox, 3).await;
    assert_eq!(
        bob_browser.read(&inbox.lock().unwrap()[2])["title"],
        "Carol · #general"
    );

    // Carol's push service says her subscription is gone: it is forgotten.
    post(&alice, cid, "@carol 고마워요", None).await;
    wait_for(&inbox, 4).await;
    assert_eq!(inbox.lock().unwrap()[3].path, "/gone/carol");
    let (_, cfg) = http(a, "GET", "/api/push", &carol, Value::Null).await;
    assert_eq!(cfg["subscriptions"], 0);
    post(&alice, cid, "@carol 다시", None).await;
    wait_for(&inbox, 4).await;

    // @channel reaches everyone subscribed but the author.
    post(&carol, cid, "@channel 공지입니다", None).await;
    wait_for(&inbox, 5).await;

    // A test notification goes even with the chat open.
    assert_eq!(
        http(a, "POST", "/api/push/test", &bob, Value::Null).await.0,
        202
    );
    wait_for(&inbox, 6).await;
    assert_eq!(bob_browser.read(&inbox.lock().unwrap()[5])["tag"], "test");

    // Notifications off: nothing more.
    let (st, r) = http(
        a,
        "POST",
        "/api/push/unsubscribe",
        &bob,
        json!({"endpoint": bob_browser.endpoint}),
    )
    .await;
    assert_eq!((st, &r["removed"]), (200, &json!(true)));
    post(&alice, cid, "@bob 마지막", None).await;
    wait_for(&inbox, 6).await;
}

/// Deliveries to one path so far.
fn to(inbox: &Inbox, path: &str) -> Vec<(Instant, Vec<u8>)> {
    inbox
        .lock()
        .unwrap()
        .iter()
        .filter(|d| d.path == path)
        .map(|d| (d.at, d.body.clone()))
        .collect()
}

#[tokio::test]
async fn temporary_failures_are_tried_again() {
    let (port, inbox) = push_service().await;
    let s = start(true).await;
    let a = &s.addr;
    let (alice, _) = user(&s.store, "alice", "Alice");
    let mut people = Vec::new();
    for (i, path) in [
        "/fail2/x", "/down/x", "/bad/x", "/once/x", "/later/x", "/wait/x",
    ]
    .into_iter()
    .enumerate()
    {
        let (token, id) = user(&s.store, &format!("u{i}"), "");
        let b = Browser::new(20 + i as u8, format!("http://127.0.0.1:{port}{path}"));
        assert_eq!(
            http(a, "POST", "/api/push/subscribe", &token, b.json())
                .await
                .0,
            201
        );
        let (_, dm) = http(a, "POST", "/api/dms", &alice, json!({"user_ids": [id]})).await;
        people.push((token, b, dm["id"].as_i64().unwrap(), path));
    }
    let say = |dm: i64, text: &str| {
        let (a, alice, text) = (a.clone(), alice.clone(), text.to_string());
        async move {
            let (st, _) = http(
                &a,
                "POST",
                "/api/messages",
                &alice,
                json!({"channel_id": dm, "body": text}),
            )
            .await;
            assert_eq!(st, 201);
        }
    };
    // "/later" fails once (503 with Retry-After: 1), then works.
    let later = people.iter().find(|p| p.3 == "/later/x").unwrap();
    say(later.2, "나중에").await;
    for p in &people {
        if p.3 != "/later/x" {
            say(p.2, "안녕").await;
        }
    }
    tokio::time::sleep(Duration::from_millis(150)).await;
    // "/once": the first try fails; a newer notification with the same tag
    // gets through before the retry, which is then dropped as stale.
    let once = people.iter().find(|p| p.3 == "/once/x").unwrap();
    say(once.2, "새 소식").await;
    // "/wait": turned off while the retry waits; it is not sent.
    let wait = people.iter().find(|p| p.3 == "/wait/x").unwrap();
    let (st, _) = http(
        a,
        "POST",
        "/api/push/unsubscribe",
        &wait.0,
        json!({"endpoint": wait.1.endpoint}),
    )
    .await;
    assert_eq!(st, 200);
    tokio::time::sleep(Duration::from_millis(1600)).await;

    // 503 twice, then delivered on the third try.
    let got = to(&inbox, "/fail2/x");
    assert_eq!(got.len(), 3);
    let fail2 = &people[0].1;
    let plain = tebektalk::webpush::decrypt(&fail2.secret, &fail2.auth, &got[2].1).unwrap();
    assert!(String::from_utf8_lossy(&plain).contains("안녕"));
    assert!(got[1].0 - got[0].0 >= RETRY[0]);
    assert!(got[2].0 - got[1].0 >= RETRY[1]);
    // Always down: the first try and one per delay, then given up.
    assert_eq!(to(&inbox, "/down/x").len(), 1 + RETRY.len());
    // 400 is not temporary.
    assert_eq!(to(&inbox, "/bad/x").len(), 1);
    // Retry-After is longer than the delay and is followed.
    let got = to(&inbox, "/later/x");
    assert_eq!(got.len(), 2);
    assert!(got[1].0 - got[0].0 >= Duration::from_millis(950));
    let plain = tebektalk::webpush::decrypt(&later.1.secret, &later.1.auth, &got[1].1).unwrap();
    assert!(String::from_utf8_lossy(&plain).contains("나중에"));
    // The stale one is not sent after the newer.
    let got = to(&inbox, "/once/x");
    assert_eq!(got.len(), 2);
    let plain = tebektalk::webpush::decrypt(&once.1.secret, &once.1.auth, &got[1].1).unwrap();
    assert!(String::from_utf8_lossy(&plain).contains("새 소식"));
    assert_eq!(to(&inbox, "/wait/x").len(), 1);
}

#[tokio::test]
async fn without_preview_only_that_there_is_a_message() {
    let (port, inbox) = push_service().await;
    let s = start(false).await;
    let (alice, _) = user(&s.store, "alice", "Alice");
    let (bob, bob_id) = user(&s.store, "bob", "Bob");
    let b = Browser::new(7, format!("http://127.0.0.1:{port}/b"));
    http(&s.addr, "POST", "/api/push/subscribe", &bob, b.json()).await;
    let (_, dm) = http(
        &s.addr,
        "POST",
        "/api/dms",
        &alice,
        json!({"user_ids": [bob_id]}),
    )
    .await;
    http(
        &s.addr,
        "POST",
        "/api/messages",
        &alice,
        json!({"channel_id": dm["id"], "body": "비밀 이야기"}),
    )
    .await;
    wait_for(&inbox, 1).await;
    let n = b.read(&inbox.lock().unwrap()[0]);
    assert_eq!(n["title"], "Tebektalk");
    assert!(!n.to_string().contains("비밀") && !n.to_string().contains("Alice"));
}

#[test]
fn deleted_or_unreadable_messages_are_not_sent() {
    let store = Store::open_in_memory().unwrap();
    let (_, a) = user(&store, "alice", "");
    let (_, b) = user(&store, "bob", "");
    let alice = store.user(a).unwrap();
    let bob = store.user(b).unwrap();
    let sub = Browser::new(9, "https://fcm.googleapis.com/fcm/send/x".into()).json();
    store
        .add_push_sub(
            &bob,
            sub["endpoint"].as_str().unwrap(),
            sub["keys"]["p256dh"].as_str().unwrap(),
            sub["keys"]["auth"].as_str().unwrap(),
        )
        .unwrap();
    let ch = store.create_channel(&alice, "dev", false).unwrap();
    let cid = ch["id"].as_i64().unwrap();
    store.join_channel(&bob, cid).unwrap();
    let text_of = |jobs: Vec<tebektalk::store::PushJob>| -> Vec<String> {
        jobs.into_iter()
            .map(|j| match j.note {
                tebektalk::store::PushNote::Message { text, .. } => text,
                tebektalk::store::PushNote::Test => "test".into(),
                tebektalk::store::PushNote::Secret { .. } => "secret".into(),
                tebektalk::store::PushNote::Call { .. } => "call".into(),
            })
            .collect()
    };
    // Deleted before it was sent: dropped.
    let (m1, _) = store.post_message(&alice, cid, "@bob one", None).unwrap();
    store.post_message(&alice, cid, "@bob two", None).unwrap();
    store
        .delete_message(&alice, m1["id"].as_i64().unwrap())
        .unwrap();
    assert_eq!(text_of(store.take_push_batch(10).unwrap()), ["@bob two"]);
    assert!(store.take_push_batch(10).unwrap().is_empty());
    // Bob left the channel before it was sent: dropped.
    store.post_message(&alice, cid, "@bob three", None).unwrap();
    store.remove_member(&bob, cid, bob.id).unwrap();
    assert!(store.take_push_batch(10).unwrap().is_empty());

    // The same browser signed in as Alice moves to her.
    store
        .add_push_sub(
            &alice,
            sub["endpoint"].as_str().unwrap(),
            sub["keys"]["p256dh"].as_str().unwrap(),
            sub["keys"]["auth"].as_str().unwrap(),
        )
        .unwrap();
    assert_eq!(store.push_sub_count(&bob).unwrap(), 0);
    assert_eq!(store.push_sub_count(&alice).unwrap(), 1);
}

#[test]
fn notification_level_per_channel() {
    let store = Store::open_in_memory().unwrap();
    let (_, a) = user(&store, "alice", "");
    let (_, b) = user(&store, "bob", "");
    let alice = store.user(a).unwrap();
    let bob = store.user(b).unwrap();
    let sub = Browser::new(9, "https://fcm.googleapis.com/fcm/send/x".into()).json();
    store
        .add_push_sub(
            &bob,
            sub["endpoint"].as_str().unwrap(),
            sub["keys"]["p256dh"].as_str().unwrap(),
            sub["keys"]["auth"].as_str().unwrap(),
        )
        .unwrap();
    let texts = |store: &Store| -> Vec<String> {
        store
            .take_push_batch(50)
            .unwrap()
            .into_iter()
            .filter_map(|j| match j.note {
                tebektalk::store::PushNote::Message { text, .. } => Some(text),
                _ => None,
            })
            .collect()
    };
    let cid = store.create_channel(&alice, "dev", false).unwrap()["id"]
        .as_i64()
        .unwrap();
    store.join_channel(&bob, cid).unwrap();
    let (root, _) = store.post_message(&bob, cid, "bob's thread", None).unwrap();
    let root = root["id"].as_i64().unwrap();
    let dm = store.open_dm(&alice, &[b]).unwrap()["id"].as_i64().unwrap();
    let post_all = |store: &Store| {
        store.post_message(&alice, cid, "plain", None).unwrap();
        store.post_message(&alice, cid, "@bob named", None).unwrap();
        store
            .post_message(&alice, cid, "@channel all", None)
            .unwrap();
        store
            .post(&alice, cid, Some(root), "reply", None, &[])
            .unwrap();
        store.post_message(&alice, dm, "direct", None).unwrap();
    };

    // Default: everything but plain channel messages.
    let pos = store.state(&bob).unwrap();
    let ch = pos["channels"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["id"] == cid)
        .unwrap();
    assert_eq!(ch["notify"], "default");
    post_all(&store);
    assert_eq!(
        texts(&store),
        ["@bob named", "@channel all", "reply", "direct"]
    );

    // All in the channel; mute in the DM: only a mention by name gets through.
    assert_eq!(store.set_notify(&bob, cid, "all").unwrap()["notify"], "all");
    assert_eq!(
        store.set_notify(&bob, dm, "mute").unwrap()["notify"],
        "mute"
    );
    post_all(&store);
    assert_eq!(
        texts(&store),
        ["plain", "@bob named", "@channel all", "reply"]
    );
    store
        .post_message(&alice, dm, "@bob in the dm", None)
        .unwrap();
    assert_eq!(texts(&store), ["@bob in the dm"]);

    // Muted channel: @channel and thread replies are quiet, the name is not.
    store.set_notify(&bob, cid, "mute").unwrap();
    post_all(&store);
    assert_eq!(texts(&store), ["@bob named"]);

    // Only members, only known levels; the level stays with the member.
    let (_, c) = user(&store, "carol", "");
    let carol = store.user(c).unwrap();
    assert!(store.set_notify(&carol, cid, "all").is_err());
    assert!(store.set_notify(&bob, cid, "loud").is_err());
    let ch = store.state(&bob).unwrap()["channels"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["id"] == cid)
        .unwrap()
        .clone();
    assert_eq!(ch["notify"], "mute");
}
