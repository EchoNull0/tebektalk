//! End-to-end tests over real sockets: HTTP commands + WebSocket event stream.
//! Focus: ordering, resuming after a disconnect, duplicate sends, and who
//! may see what.

use futures_util::StreamExt;
use serde_json::{Value, json};
use std::sync::Arc;
use std::time::Duration;
use tebektalk::store::{Role, Store};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;

struct Server {
    addr: String,
    store: Arc<Store>,
}

async fn start() -> Server {
    let store = Arc::new(Store::open_in_memory().unwrap());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap().to_string();
    tokio::spawn(tebektalk::server::serve(
        listener,
        tebektalk::server::App::new(store.clone()),
    ));
    Server { addr, store }
}

/// Minimal HTTP/1.1 client: one request per connection.
async fn http(
    addr: &str,
    method: &str,
    path: &str,
    token: Option<&str>,
    body: Option<&Value>,
    extra: &[(&str, &str)],
) -> (u16, Value, String) {
    let mut s = TcpStream::connect(addr).await.unwrap();
    let body = body.map(|b| b.to_string()).unwrap_or_default();
    let mut req = format!("{method} {path} HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n");
    if let Some(t) = token {
        req += &format!("Authorization: Bearer {t}\r\n");
    }
    if method != "GET" {
        req += "Content-Type: application/json\r\n";
    }
    for (k, v) in extra {
        req += &format!("{k}: {v}\r\n");
    }
    req += &format!("Content-Length: {}\r\n\r\n{body}", body.len());
    s.write_all(req.as_bytes()).await.unwrap();
    let mut out = Vec::new();
    s.read_to_end(&mut out).await.unwrap();
    let text = String::from_utf8_lossy(&out).to_string();
    let status: u16 = text[9..12].parse().unwrap();
    let (head, body) = text.split_once("\r\n\r\n").unwrap_or((&text, ""));
    (
        status,
        serde_json::from_str(body).unwrap_or(Value::Null),
        head.to_string(),
    )
}

fn add_user(store: &Store, name: &str, role: Role) {
    let hash = tebektalk::auth::hash_password("password-123").unwrap();
    store.create_user(name, "", &hash, role).unwrap();
}

async fn login(addr: &str, name: &str) -> (String, i64) {
    let (st, v, _) = http(
        addr,
        "POST",
        "/api/login",
        None,
        Some(&json!({"name": name, "password": "password-123"})),
        &[],
    )
    .await;
    assert_eq!(st, 200, "{v}");
    (
        v["token"].as_str().unwrap().to_string(),
        v["user"]["id"].as_i64().unwrap(),
    )
}

type Ws = tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<TcpStream>>;

async fn connect(addr: &str, token: &str, since: Option<i64>) -> Ws {
    let url = match since {
        Some(s) => format!("ws://{addr}/api/ws?since={s}"),
        None => format!("ws://{addr}/api/ws"),
    };
    let mut req = url.into_client_request().unwrap();
    req.headers_mut()
        .insert("authorization", format!("Bearer {token}").parse().unwrap());
    let (ws, _) = tokio_tungstenite::connect_async(req).await.unwrap();
    ws
}

async fn next_json(ws: &mut Ws) -> Option<Value> {
    loop {
        match tokio::time::timeout(Duration::from_secs(3), ws.next()).await {
            Ok(Some(Ok(Message::Text(t)))) => return Some(serde_json::from_str(&t).unwrap()),
            Ok(Some(Ok(Message::Ping(_) | Message::Pong(_)))) => continue,
            _ => return None,
        }
    }
}

/// Reads events until one of `kind` arrives (skipping others), or none within the timeout.
async fn next_kind(ws: &mut Ws, kind: &str) -> Option<Value> {
    loop {
        let v = next_json(ws).await?;
        if v["kind"] == kind {
            return Some(v);
        }
    }
}

/// Returns whatever arrives within a short window.
async fn drain(ws: &mut Ws, wait_ms: u64) -> Vec<Value> {
    let mut out = Vec::new();
    while let Ok(Some(Ok(m))) =
        tokio::time::timeout(Duration::from_millis(wait_ms), ws.next()).await
    {
        if let Message::Text(t) = m {
            out.push(serde_json::from_str(&t).unwrap());
        }
    }
    out
}

async fn post(
    addr: &str,
    token: &str,
    channel: i64,
    body: &str,
    nonce: Option<&str>,
) -> (u16, Value) {
    let mut b = json!({"channel_id": channel, "body": body});
    if let Some(n) = nonce {
        b["nonce"] = json!(n);
    }
    let (st, v, _) = http(addr, "POST", "/api/messages", Some(token), Some(&b), &[]).await;
    (st, v)
}

async fn new_channel(addr: &str, token: &str, name: &str, private: bool) -> i64 {
    let (st, v, _) = http(
        addr,
        "POST",
        "/api/channels",
        Some(token),
        Some(&json!({"name": name, "private": private})),
        &[],
    )
    .await;
    assert_eq!(st, 201, "{v}");
    v["id"].as_i64().unwrap()
}

#[tokio::test]
async fn messages_arrive_in_seq_order_and_resume_after_disconnect() {
    let s = start().await;
    add_user(&s.store, "ana", Role::Member);
    add_user(&s.store, "ben", Role::Member);
    let (ta, _) = login(&s.addr, "ana").await;
    let (tb, bid) = login(&s.addr, "ben").await;
    let ch = new_channel(&s.addr, &ta, "general", false).await;
    let (st, _, _) = http(
        &s.addr,
        "POST",
        &format!("/api/channels/{ch}/join"),
        Some(&tb),
        None,
        &[],
    )
    .await;
    assert_eq!(st, 200);

    let (_, state, _) = http(&s.addr, "GET", "/api/state", Some(&tb), None, &[]).await;
    let start_seq = state["seq"].as_i64().unwrap();
    let mut ws = connect(&s.addr, &tb, Some(start_seq)).await;
    assert_eq!(next_json(&mut ws).await.unwrap()["type"], "hello");

    for i in 0..20 {
        let (st, _) = post(&s.addr, &ta, ch, &format!("m{i}"), None).await;
        assert_eq!(st, 201);
    }
    let mut last = start_seq;
    for i in 0..10 {
        let ev = next_kind(&mut ws, "message_posted").await.unwrap();
        assert_eq!(ev["data"]["body"], format!("m{i}"));
        let seq = ev["seq"].as_i64().unwrap();
        assert!(seq > last, "seq must increase");
        assert_eq!(ev["data"]["seq"], seq, "message carries its event seq");
        last = seq;
    }
    // Drop the connection mid-stream, then more messages arrive while away.
    drop(ws);
    for i in 20..25 {
        post(&s.addr, &ta, ch, &format!("m{i}"), None).await;
    }
    let mut ws = connect(&s.addr, &tb, Some(last)).await;
    assert_eq!(next_json(&mut ws).await.unwrap()["type"], "hello");
    let mut got = Vec::new();
    while let Some(ev) = next_kind(&mut ws, "message_posted").await {
        got.push(ev["data"]["body"].as_str().unwrap().to_string());
        if got.len() == 15 {
            break;
        }
    }
    let want: Vec<String> = (10..25).map(|i| format!("m{i}")).collect();
    assert_eq!(
        got, want,
        "resume gives exactly the missed messages, in order, once"
    );
    assert!(drain(&mut ws, 200).await.is_empty(), "nothing extra");
    let _ = bid;
}

#[tokio::test]
async fn retried_send_with_same_nonce_creates_one_message() {
    let s = start().await;
    add_user(&s.store, "ana", Role::Member);
    let (ta, _) = login(&s.addr, "ana").await;
    let ch = new_channel(&s.addr, &ta, "general", false).await;
    let (st1, m1) = post(&s.addr, &ta, ch, "hello", Some("n-1")).await;
    let (st2, m2) = post(&s.addr, &ta, ch, "hello", Some("n-1")).await;
    assert_eq!((st1, st2), (201, 200));
    assert_eq!(m1["id"], m2["id"]);
    let (_, list, _) = http(
        &s.addr,
        "GET",
        &format!("/api/channels/{ch}/messages"),
        Some(&ta),
        None,
        &[],
    )
    .await;
    assert_eq!(list["messages"].as_array().unwrap().len(), 1);
    // The same nonce cannot be reused for another channel.
    let ch2 = new_channel(&s.addr, &ta, "other", false).await;
    let (st3, _) = post(&s.addr, &ta, ch2, "hello", Some("n-1")).await;
    assert_eq!(st3, 409);
    // Concurrent retries (e.g. a flaky network sending twice at once).
    let mut tasks = Vec::new();
    for _ in 0..8 {
        let (a, t) = (s.addr.clone(), ta.clone());
        tasks.push(tokio::spawn(async move {
            post(&a, &t, ch, "burst", Some("n-2")).await
        }));
    }
    let mut ids = std::collections::HashSet::new();
    for t in tasks {
        ids.insert(t.await.unwrap().1["id"].as_i64().unwrap());
    }
    assert_eq!(ids.len(), 1);
}

#[tokio::test]
async fn member_who_leaves_stops_receiving_and_cannot_read() {
    let s = start().await;
    add_user(&s.store, "ana", Role::Member);
    add_user(&s.store, "ben", Role::Member);
    let (ta, _) = login(&s.addr, "ana").await;
    let (tb, bid) = login(&s.addr, "ben").await;
    let ch = new_channel(&s.addr, &ta, "secret", true).await;
    let (st, _, _) = http(
        &s.addr,
        "POST",
        &format!("/api/channels/{ch}/members"),
        Some(&ta),
        Some(&json!({"user_id": bid})),
        &[],
    )
    .await;
    assert_eq!(st, 200);

    let mut ws = connect(&s.addr, &tb, None).await;
    next_json(&mut ws).await.unwrap();
    post(&s.addr, &ta, ch, "before", None).await;
    assert_eq!(
        next_kind(&mut ws, "message_posted").await.unwrap()["data"]["body"],
        "before"
    );

    // An admin-less member cannot remove another member.
    let (st, _, _) = http(
        &s.addr,
        "POST",
        &format!("/api/channels/{ch}/members/{bid}/remove"),
        Some(&ta),
        None,
        &[],
    )
    .await;
    assert_eq!(st, 403);
    let (st, _, _) = http(
        &s.addr,
        "POST",
        &format!("/api/channels/{ch}/leave"),
        Some(&tb),
        None,
        &[],
    )
    .await;
    assert_eq!(st, 200);
    let left = next_kind(&mut ws, "member_left").await.unwrap();
    assert_eq!(left["data"]["user_id"], bid);

    post(&s.addr, &ta, ch, "after", None).await;
    let rest = drain(&mut ws, 300).await;
    assert!(
        rest.iter().all(|e| e["data"]["body"] != "after"),
        "left member received a later message: {rest:?}"
    );
    // Not by reconnecting from an old position either.
    let mut ws2 = connect(&s.addr, &tb, Some(0)).await;
    let all = drain(&mut ws2, 300).await;
    assert!(all.iter().all(|e| e["data"]["body"] != "after"));
    // And not through the API.
    let (st, _, _) = http(
        &s.addr,
        "GET",
        &format!("/api/channels/{ch}/messages"),
        Some(&tb),
        None,
        &[],
    )
    .await;
    assert_eq!(st, 404);
    let (st, _) = post(&s.addr, &tb, ch, "sneak", None).await;
    assert_eq!(st, 404);
    // A private channel cannot be joined, and does not reveal itself.
    let (st, _, _) = http(
        &s.addr,
        "POST",
        &format!("/api/channels/{ch}/join"),
        Some(&tb),
        None,
        &[],
    )
    .await;
    assert_eq!(st, 404);
}

#[tokio::test]
async fn outsiders_and_guests_see_only_their_channels() {
    let s = start().await;
    add_user(&s.store, "root", Role::Admin);
    add_user(&s.store, "ana", Role::Member);
    add_user(&s.store, "carl", Role::Member);
    add_user(&s.store, "gus", Role::Guest);
    let (tr, _) = login(&s.addr, "root").await;
    let (ta, aid) = login(&s.addr, "ana").await;
    let (tc, _) = login(&s.addr, "carl").await;
    let (tg, gid) = login(&s.addr, "gus").await;

    let mut wc = connect(&s.addr, &tc, None).await;
    let mut wg = connect(&s.addr, &tg, None).await;
    next_json(&mut wc).await.unwrap();
    next_json(&mut wg).await.unwrap();

    let private = new_channel(&s.addr, &ta, "plans", true).await;
    let public = new_channel(&s.addr, &ta, "lobby", false).await;
    let (st, dm, _) = http(
        &s.addr,
        "POST",
        "/api/dms",
        Some(&ta),
        Some(&json!({"user_ids": [1]})),
        &[],
    )
    .await;
    assert_eq!(st, 200);
    let dm = dm["id"].as_i64().unwrap();
    post(&s.addr, &ta, private, "p-msg", None).await;
    post(&s.addr, &ta, public, "pub-msg", None).await;
    post(&s.addr, &ta, dm, "dm-msg", None).await;

    // carl (member, not in any) sees the public channel announced, no messages.
    let c_events = drain(&mut wc, 400).await;
    let bodies: Vec<&Value> = c_events.iter().map(|e| &e["data"]["body"]).collect();
    assert!(
        bodies.iter().all(|b| b.is_null()),
        "carl got messages: {c_events:?}"
    );
    assert!(
        c_events
            .iter()
            .any(|e| e["kind"] == "channel_created" && e["channel_id"] == public)
    );
    assert!(
        !c_events
            .iter()
            .any(|e| e["channel_id"] == private || e["channel_id"] == dm)
    );

    // gus (guest) sees nothing at all.
    assert!(drain(&mut wg, 200).await.is_empty());
    let (_, state, _) = http(&s.addr, "GET", "/api/state", Some(&tg), None, &[]).await;
    assert!(state["channels"].as_array().unwrap().is_empty());
    assert_eq!(
        state["users"].as_array().unwrap().len(),
        1,
        "guest sees only itself"
    );
    // A guest cannot join public channels, create channels, or open DMs.
    let (st, _, _) = http(
        &s.addr,
        "POST",
        &format!("/api/channels/{public}/join"),
        Some(&tg),
        None,
        &[],
    )
    .await;
    assert_eq!(st, 403);
    let (st, _, _) = http(
        &s.addr,
        "POST",
        "/api/channels",
        Some(&tg),
        Some(&json!({"name": "g"})),
        &[],
    )
    .await;
    assert_eq!(st, 403);
    let (st, _, _) = http(
        &s.addr,
        "POST",
        "/api/dms",
        Some(&tg),
        Some(&json!({"user_ids": [aid]})),
        &[],
    )
    .await;
    assert_eq!(st, 403);
    let (st, _, _) = http(
        &s.addr,
        "GET",
        &format!("/api/channels/{public}/messages"),
        Some(&tg),
        None,
        &[],
    )
    .await;
    assert_eq!(st, 404);
    // Only an admin may bring a guest into a channel.
    let (st, _, _) = http(
        &s.addr,
        "POST",
        &format!("/api/channels/{public}/members"),
        Some(&ta),
        Some(&json!({"user_id": gid})),
        &[],
    )
    .await;
    assert_eq!(st, 403);
    let (st, _, _) = http(
        &s.addr,
        "POST",
        &format!("/api/channels/{public}/join"),
        Some(&tr),
        None,
        &[],
    )
    .await;
    assert_eq!(st, 200);
    let (st, _, _) = http(
        &s.addr,
        "POST",
        &format!("/api/channels/{public}/members"),
        Some(&tr),
        Some(&json!({"user_id": gid})),
        &[],
    )
    .await;
    assert_eq!(st, 200);
    let joined = next_kind(&mut wg, "member_joined").await.unwrap();
    assert_eq!(joined["data"]["channel"]["name"], "lobby");
    post(&s.addr, &ta, public, "hello guest", None).await;
    assert_eq!(
        next_kind(&mut wg, "message_posted").await.unwrap()["data"]["body"],
        "hello guest"
    );
    // carl can read the public channel's history without joining.
    let (st, list, _) = http(
        &s.addr,
        "GET",
        &format!("/api/channels/{public}/messages"),
        Some(&tc),
        None,
        &[],
    )
    .await;
    assert_eq!(st, 200);
    assert_eq!(list["messages"].as_array().unwrap().len(), 2);
}

#[tokio::test]
async fn dm_is_found_again_for_the_same_people() {
    let s = start().await;
    add_user(&s.store, "ana", Role::Member);
    add_user(&s.store, "ben", Role::Member);
    let (ta, aid) = login(&s.addr, "ana").await;
    let (tb, bid) = login(&s.addr, "ben").await;
    let (_, a, _) = http(
        &s.addr,
        "POST",
        "/api/dms",
        Some(&ta),
        Some(&json!({"user_ids": [bid]})),
        &[],
    )
    .await;
    let (_, b, _) = http(
        &s.addr,
        "POST",
        "/api/dms",
        Some(&tb),
        Some(&json!({"user_ids": [aid, bid]})),
        &[],
    )
    .await;
    assert_eq!(a["id"], b["id"]);
    assert_eq!(a["members"], json!([aid, bid]));
    let (st, _, _) = http(
        &s.addr,
        "POST",
        "/api/dms",
        Some(&ta),
        Some(&json!({"user_ids": [999]})),
        &[],
    )
    .await;
    assert_eq!(st, 404);
    let (st, _, _) = http(
        &s.addr,
        "POST",
        &format!("/api/channels/{}/leave", a["id"]),
        Some(&ta),
        None,
        &[],
    )
    .await;
    assert_eq!(st, 403, "cannot leave a DM");
}

#[tokio::test]
async fn pruned_or_unknown_positions_get_resync() {
    let s = start().await;
    add_user(&s.store, "ana", Role::Member);
    let (ta, _) = login(&s.addr, "ana").await;
    let ch = new_channel(&s.addr, &ta, "general", false).await;
    for i in 0..5 {
        post(&s.addr, &ta, ch, &format!("m{i}"), None).await;
    }
    let latest = s.store.latest_seq();
    // From the future (e.g. server restored from an older backup).
    let mut ws = connect(&s.addr, &ta, Some(latest + 100)).await;
    next_json(&mut ws).await.unwrap();
    assert_eq!(next_json(&mut ws).await.unwrap()["type"], "resync");
    // From before the pruned range.
    s.store.prune_events(latest - 2).unwrap();
    let mut ws = connect(&s.addr, &ta, Some(1)).await;
    next_json(&mut ws).await.unwrap();
    assert_eq!(next_json(&mut ws).await.unwrap()["type"], "resync");
    // At the floor exactly: fine, gets the two retained events.
    let mut ws = connect(&s.addr, &ta, Some(latest - 2)).await;
    next_json(&mut ws).await.unwrap();
    let evs = drain(&mut ws, 300).await;
    assert_eq!(evs.len(), 2, "{evs:?}");
    // State after pruning still reports a usable position.
    let (_, state, _) = http(&s.addr, "GET", "/api/state", Some(&ta), None, &[]).await;
    assert_eq!(state["seq"], latest);
}

#[tokio::test]
async fn cross_site_requests_and_bad_sessions_are_refused() {
    let s = start().await;
    add_user(&s.store, "ana", Role::Member);
    let (ta, _) = login(&s.addr, "ana").await;
    let cookie = format!("tebektalk_session={ta}");
    // Cookie-authenticated POST from another site.
    let (st, _, _) = http(
        &s.addr,
        "POST",
        "/api/channels",
        None,
        Some(&json!({"name": "x"})),
        &[("Cookie", &cookie), ("Origin", "https://evil.example")],
    )
    .await;
    assert_eq!(st, 403);
    // Same origin works with the cookie.
    let origin = format!("http://{}", s.addr);
    let (st, _, _) = http(
        &s.addr,
        "POST",
        "/api/channels",
        None,
        Some(&json!({"name": "x"})),
        &[("Cookie", &cookie), ("Origin", &origin)],
    )
    .await;
    assert_eq!(st, 201);
    // WebSocket handshake from another site.
    let mut req = format!("ws://{}/api/ws", s.addr)
        .into_client_request()
        .unwrap();
    req.headers_mut().insert("cookie", cookie.parse().unwrap());
    req.headers_mut()
        .insert("origin", "https://evil.example".parse().unwrap());
    assert!(tokio_tungstenite::connect_async(req).await.is_err());
    // Unknown token.
    let mut req = format!("ws://{}/api/ws", s.addr)
        .into_client_request()
        .unwrap();
    req.headers_mut()
        .insert("authorization", "Bearer nope".parse().unwrap());
    assert!(tokio_tungstenite::connect_async(req).await.is_err());
    // Logout ends the session.
    let (st, _, _) = http(&s.addr, "POST", "/api/logout", Some(&ta), None, &[]).await;
    assert_eq!(st, 200);
    let (st, _, _) = http(&s.addr, "GET", "/api/state", Some(&ta), None, &[]).await;
    assert_eq!(st, 401);
    // Wrong password, unknown user: same answer.
    let (st1, _, _) = http(
        &s.addr,
        "POST",
        "/api/login",
        None,
        Some(&json!({"name": "ana", "password": "nope-nope"})),
        &[],
    )
    .await;
    let (st2, _, _) = http(
        &s.addr,
        "POST",
        "/api/login",
        None,
        Some(&json!({"name": "zed", "password": "nope-nope"})),
        &[],
    )
    .await;
    assert_eq!((st1, st2), (401, 401));
}

#[tokio::test]
async fn many_writers_one_total_order() {
    let s = start().await;
    let names = ["u0", "u1", "u2", "u3", "u4", "u5"];
    for n in names {
        add_user(&s.store, n, Role::Member);
    }
    let mut tokens = Vec::new();
    for n in names {
        tokens.push(login(&s.addr, n).await.0);
    }
    let ch = new_channel(&s.addr, &tokens[0], "busy", false).await;
    for t in &tokens[1..] {
        http(
            &s.addr,
            "POST",
            &format!("/api/channels/{ch}/join"),
            Some(t),
            None,
            &[],
        )
        .await;
    }
    let (_, state, _) = http(&s.addr, "GET", "/api/state", Some(&tokens[0]), None, &[]).await;
    let since = state["seq"].as_i64().unwrap();
    // Two readers must observe the same sequence.
    let mut r1 = connect(&s.addr, &tokens[0], Some(since)).await;
    let mut r2 = connect(&s.addr, &tokens[5], Some(since)).await;
    next_json(&mut r1).await;
    next_json(&mut r2).await;
    let mut tasks = Vec::new();
    for (i, t) in tokens.iter().enumerate() {
        let (a, t) = (s.addr.clone(), t.clone());
        tasks.push(tokio::spawn(async move {
            for j in 0..15 {
                let (st, _) =
                    post(&a, &t, ch, &format!("{i}-{j}"), Some(&format!("{i}-{j}"))).await;
                assert_eq!(st, 201);
            }
        }));
    }
    for t in tasks {
        t.await.unwrap();
    }
    let total = names.len() * 15;
    let mut seen = [Vec::new(), Vec::new()];
    for (k, ws) in [&mut r1, &mut r2].into_iter().enumerate() {
        while seen[k].len() < total {
            let ev = next_kind(ws, "message_posted")
                .await
                .expect("missing events");
            seen[k].push((
                ev["seq"].as_i64().unwrap(),
                ev["data"]["body"].as_str().unwrap().to_string(),
            ));
        }
    }
    assert_eq!(seen[0], seen[1], "both readers see one order");
    assert!(seen[0].windows(2).all(|w| w[0].0 < w[1].0));
    // Each writer's own messages stay in the order it sent them.
    for i in 0..names.len() {
        let mine: Vec<&String> = seen[0]
            .iter()
            .map(|x| &x.1)
            .filter(|b| b.starts_with(&format!("{i}-")))
            .collect();
        let want: Vec<String> = (0..15).map(|j| format!("{i}-{j}")).collect();
        assert_eq!(mine, want.iter().collect::<Vec<_>>());
    }
}

#[tokio::test]
async fn repeated_wrong_passwords_are_slowed_down() {
    let s = start().await;
    add_user(&s.store, "ana", Role::Member);
    let bad = json!({"name": "ana", "password": "wrong-wrong"});
    for _ in 0..tebektalk::limit::IP_FAILURES {
        let (st, _, _) = http(&s.addr, "POST", "/api/login", None, Some(&bad), &[]).await;
        assert_eq!(st, 401);
    }
    let (st, _, head) = http(&s.addr, "POST", "/api/login", None, Some(&bad), &[]).await;
    assert_eq!(st, 429);
    assert!(head.to_ascii_lowercase().contains("retry-after:"));
    // Even the right password waits: the limit is checked before verifying.
    let good = json!({"name": "ana", "password": "password-123"});
    let (st, _, _) = http(&s.addr, "POST", "/api/login", None, Some(&good), &[]).await;
    assert_eq!(st, 429);
}

#[tokio::test]
async fn web_client_is_served_with_a_strict_policy() {
    let s = start().await;
    let mut st = TcpStream::connect(&s.addr).await.unwrap();
    st.write_all(
        format!(
            "GET / HTTP/1.1\r\nHost: {}\r\nConnection: close\r\n\r\n",
            s.addr
        )
        .as_bytes(),
    )
    .await
    .unwrap();
    let mut out = String::new();
    st.read_to_string(&mut out).await.unwrap();
    let lower = out.to_ascii_lowercase();
    assert!(lower.starts_with("http/1.1 200"));
    assert!(lower.contains("content-security-policy: default-src 'self'; script-src 'self';"));
    assert!(lower.contains("frame-ancestors 'none'"));
    assert!(out.contains("<script src=\"/app.js\""));
    assert!(!out.contains("<script>"), "no inline scripts");
    let (code, _, _) = http(&s.addr, "GET", "/app.js", None, None, &[]).await;
    assert_eq!(code, 200);
    let (code, _, _) = http(&s.addr, "GET", "/nope.js", None, None, &[]).await;
    assert_eq!(code, 404);
}
