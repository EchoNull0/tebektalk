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
async fn sign_in_limit_follows_the_client_behind_a_trusted_proxy() {
    let store = Arc::new(Store::open_in_memory().unwrap());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap().to_string();
    let app = tebektalk::server::App::new(store.clone());
    let _ = app
        .trusted_proxies
        .set(tebektalk::proxy::TrustedProxies::parse("127.0.0.1").unwrap());
    tokio::spawn(tebektalk::server::serve(listener, app));
    add_user(&store, "ana", Role::Member);
    let bad = json!({"name": "ana", "password": "wrong-wrong"});
    // One client behind the proxy uses up its address limit...
    let from_a = [("X-Forwarded-For", "203.0.113.7")];
    for _ in 0..tebektalk::limit::IP_FAILURES {
        let (st, _, _) = http(&addr, "POST", "/api/login", None, Some(&bad), &from_a).await;
        assert_eq!(st, 401);
    }
    let (st, _, _) = http(&addr, "POST", "/api/login", None, Some(&bad), &from_a).await;
    assert_eq!(st, 429);
    // ...and cannot dodge it by writing its own entry on the left.
    let spoof = [("X-Forwarded-For", "198.51.100.1, 203.0.113.7")];
    let (st, _, _) = http(&addr, "POST", "/api/login", None, Some(&bad), &spoof).await;
    assert_eq!(st, 429);
    // Another client behind the same proxy still signs in.
    let good = json!({"name": "ana", "password": "password-123"});
    let from_b = [("X-Forwarded-For", "203.0.113.8")];
    let (st, _, _) = http(&addr, "POST", "/api/login", None, Some(&good), &from_b).await;
    assert_eq!(st, 200);
}

#[tokio::test]
async fn forwarded_for_is_ignored_without_trusted_proxies() {
    let s = start().await;
    add_user(&s.store, "ana", Role::Member);
    let bad = json!({"name": "ana", "password": "wrong-wrong"});
    for i in 0..tebektalk::limit::IP_FAILURES {
        let xff = format!("203.0.113.{i}");
        let h = [("X-Forwarded-For", xff.as_str())];
        let (st, _, _) = http(&s.addr, "POST", "/api/login", None, Some(&bad), &h).await;
        assert_eq!(st, 401);
    }
    let h = [("X-Forwarded-For", "203.0.113.200")];
    let (st, _, _) = http(&s.addr, "POST", "/api/login", None, Some(&bad), &h).await;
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

// ---- stage 3: threads, edits, reactions, mentions, read positions ----

async fn call(addr: &str, token: &str, method: &str, path: &str, body: Value) -> (u16, Value) {
    let b = (method != "GET").then_some(&body);
    let (st, v, _) = http(addr, method, path, Some(token), b, &[]).await;
    (st, v)
}

async fn reply(addr: &str, token: &str, channel: i64, root: i64, body: &str) -> (u16, Value) {
    call(
        addr,
        token,
        "POST",
        "/api/messages",
        json!({"channel_id": channel, "thread_root": root, "body": body}),
    )
    .await
}

/// Two members of a public channel, plus an outsider; returns tokens and ids.
async fn three(s: &Server, private: bool) -> (String, String, String, i64, i64) {
    add_user(&s.store, "ana", Role::Member);
    add_user(&s.store, "ben", Role::Member);
    add_user(&s.store, "cat", Role::Member);
    let (ta, _) = login(&s.addr, "ana").await;
    let (tb, bid) = login(&s.addr, "ben").await;
    let (tc, _) = login(&s.addr, "cat").await;
    let ch = new_channel(&s.addr, &ta, "general", private).await;
    let (st, _) = call(
        &s.addr,
        &ta,
        "POST",
        &format!("/api/channels/{ch}/members"),
        json!({"user_id": bid}),
    )
    .await;
    assert_eq!(st, 200);
    (ta, tb, tc, ch, bid)
}

#[tokio::test]
async fn thread_replies_stay_out_of_the_channel_and_update_the_root() {
    let s = start().await;
    let (ta, tb, tc, ch, _) = three(&s, true).await;
    let mut ws = connect(&s.addr, &tb, None).await;
    next_json(&mut ws).await.unwrap();

    let (_, root) = post(&s.addr, &ta, ch, "question", None).await;
    let rid = root["id"].as_i64().unwrap();
    assert_eq!(root["reply_count"], 0);
    let (st, r1) = reply(&s.addr, &tb, ch, rid, "answer").await;
    assert_eq!(st, 201, "{r1}");
    assert_eq!(r1["thread_root"], rid);

    let posted = next_kind(&mut ws, "message_posted").await.unwrap(); // the root
    assert_eq!(posted["data"]["body"], "question");
    let posted = next_kind(&mut ws, "message_posted").await.unwrap();
    assert_eq!(posted["data"]["thread_root"], rid);
    let upd = next_kind(&mut ws, "message_updated").await.unwrap();
    assert_eq!(upd["data"]["id"], rid);
    assert_eq!(upd["data"]["reply_count"], 1);
    assert!(upd["seq"].as_i64() > posted["seq"].as_i64());

    // The channel lists top-level messages only; the thread has both.
    let (_, list) = call(
        &s.addr,
        &ta,
        "GET",
        &format!("/api/channels/{ch}/messages"),
        json!({}),
    )
    .await;
    let bodies: Vec<&str> = list["messages"]
        .as_array()
        .unwrap()
        .iter()
        .map(|m| m["body"].as_str().unwrap())
        .collect();
    assert_eq!(bodies, ["question"]);
    assert_eq!(list["messages"][0]["reply_count"], 1);
    let rr = r1["id"].as_i64().unwrap();
    for id in [rid, rr] {
        let (st, t) = call(
            &s.addr,
            &ta,
            "GET",
            &format!("/api/messages/{id}/thread"),
            json!({}),
        )
        .await;
        assert_eq!(st, 200);
        assert_eq!(t["root"]["id"], rid);
        assert_eq!(t["replies"][0]["body"], "answer");
    }

    // One level only; the root must be in the same channel.
    let (st, _) = reply(&s.addr, &ta, ch, rr, "nested").await;
    assert_eq!(st, 400);
    let other = new_channel(&s.addr, &ta, "other", false).await;
    let (st, _) = reply(&s.addr, &ta, other, rid, "elsewhere").await;
    assert_eq!(st, 404);
    let (st, _) = reply(&s.addr, &ta, ch, 999_999, "nowhere").await;
    assert_eq!(st, 404);
    // An outsider cannot read or reply to a private thread.
    let (st, _) = call(
        &s.addr,
        &tc,
        "GET",
        &format!("/api/messages/{rid}/thread"),
        json!({}),
    )
    .await;
    assert_eq!(st, 404);
    let (st, _) = reply(&s.addr, &tc, ch, rid, "hi").await;
    assert_eq!(st, 404);
    // A deleted root takes no new replies, but its thread is kept.
    let (st, _) = call(
        &s.addr,
        &ta,
        "POST",
        &format!("/api/messages/{rid}/delete"),
        json!({}),
    )
    .await;
    assert_eq!(st, 200);
    let (st, _) = reply(&s.addr, &tb, ch, rid, "late").await;
    assert_eq!(st, 400);
    let (_, t) = call(
        &s.addr,
        &ta,
        "GET",
        &format!("/api/messages/{rid}/thread"),
        json!({}),
    )
    .await;
    assert_eq!(t["root"]["deleted"], true);
    assert_eq!(t["replies"].as_array().unwrap().len(), 1);
}

#[tokio::test]
async fn only_the_author_edits_and_deletion_leaves_a_trace() {
    let s = start().await;
    let (ta, tb, tc, ch, _) = three(&s, false).await;
    add_user(&s.store, "root", Role::Admin);
    let (tr, _) = login(&s.addr, "root").await;
    call(
        &s.addr,
        &tr,
        "POST",
        &format!("/api/channels/{ch}/join"),
        json!({}),
    )
    .await;
    let mut ws = connect(&s.addr, &tb, None).await;
    next_json(&mut ws).await.unwrap();

    let (_, m) = post(&s.addr, &ta, ch, "teh typo", None).await;
    let id = m["id"].as_i64().unwrap();
    let edit = |t: String, body: &'static str| {
        let addr = s.addr.clone();
        async move {
            call(
                &addr,
                &t,
                "POST",
                &format!("/api/messages/{id}/edit"),
                json!({"body": body}),
            )
            .await
        }
    };
    assert_eq!(edit(tb.clone(), "hijack").await.0, 403);
    assert_eq!(
        edit(tr.clone(), "admin edit").await.0,
        403,
        "admins delete, they do not rewrite"
    );
    assert_eq!(edit(tc.clone(), "outsider").await.0, 404, "not a member");
    assert_eq!(edit(ta.clone(), "   ").await.0, 400);
    let (st, e) = edit(ta.clone(), "the typo").await;
    assert_eq!(st, 200);
    assert_eq!(e["body"], "the typo");
    assert!(e["edited_at"].is_i64());
    let upd = next_kind(&mut ws, "message_updated").await.unwrap();
    assert_eq!(upd["data"]["body"], "the typo");

    // Another member cannot delete; an admin can.
    let del = |t: String| {
        let addr = s.addr.clone();
        async move {
            call(
                &addr,
                &t,
                "POST",
                &format!("/api/messages/{id}/delete"),
                json!({}),
            )
            .await
        }
    };
    call(
        &s.addr,
        &tb,
        "POST",
        &format!("/api/messages/{id}/reactions"),
        json!({"emoji": "👍"}),
    )
    .await;
    assert_eq!(del(tb.clone()).await.0, 403);
    let (st, d) = del(tr.clone()).await;
    assert_eq!(st, 200);
    assert_eq!(d["deleted"], true);
    assert_eq!(d["body"], "");
    assert_eq!(d["reactions"], json!([]));
    let upd = next_kind(&mut ws, "message_updated").await.unwrap(); // the reaction
    assert_eq!(upd["data"]["reactions"][0]["emoji"], "👍");
    let upd = next_kind(&mut ws, "message_updated").await.unwrap();
    assert_eq!(upd["data"]["deleted"], true);
    assert_eq!(
        upd["data"]["body"], "",
        "the old text does not travel in the event"
    );
    assert_eq!(del(ta.clone()).await.0, 200, "deleting twice is harmless");
    assert_eq!(edit(ta.clone(), "revive").await.0, 409);
    // The trace stays in history, in place.
    let (_, list) = call(
        &s.addr,
        &tb,
        "GET",
        &format!("/api/channels/{ch}/messages"),
        json!({}),
    )
    .await;
    assert_eq!(list["messages"][0]["deleted"], true);
    // Neither the old nor the edited text lives on in the event log, which
    // a resuming client would replay.
    let log = s
        .store
        .events_since(&s.store.user(1).unwrap(), 0, 10_000)
        .unwrap();
    let text = serde_json::to_string(&log).unwrap();
    assert!(!text.contains("typo"), "{text}");
    let mut ws = connect(&s.addr, &tb, Some(0)).await;
    next_json(&mut ws).await.unwrap();
    let replay = next_kind(&mut ws, "message_posted").await.unwrap();
    assert_eq!(replay["data"]["deleted"], true);
}

#[tokio::test]
async fn reactions_toggle_per_person_and_are_limited() {
    let s = start().await;
    let (ta, tb, tc, ch, bid) = three(&s, true).await;
    let (_, m) = post(&s.addr, &ta, ch, "lunch?", None).await;
    let id = m["id"].as_i64().unwrap();
    let react = |t: String, emoji: String, add: bool| {
        let addr = s.addr.clone();
        async move {
            call(
                &addr,
                &t,
                "POST",
                &format!("/api/messages/{id}/reactions"),
                json!({"emoji": emoji, "add": add}),
            )
            .await
        }
    };
    react(ta.clone(), "👍".into(), true).await;
    react(tb.clone(), "👍".into(), true).await;
    let (st, v) = react(tb.clone(), "👍".into(), true).await;
    assert_eq!(st, 200);
    assert_eq!(
        v["reactions"],
        json!([{"emoji": "👍", "users": [1, bid]}]),
        "adding twice counts once"
    );
    let (_, v) = react(tb.clone(), ":tada:".into(), true).await;
    assert_eq!(
        v["reactions"][1],
        json!({"emoji": ":tada:", "users": [bid]})
    );
    let (_, v) = react(tb.clone(), "👍".into(), false).await;
    assert_eq!(v["reactions"][0], json!({"emoji": "👍", "users": [1]}));
    let (_, v) = react(ta.clone(), "👍".into(), false).await;
    assert_eq!(v["reactions"], json!([{"emoji": ":tada:", "users": [bid]}]));
    assert_eq!(
        react(tc.clone(), "👍".into(), true).await.0,
        404,
        "outsider"
    );
    for bad in ["", "two words", "x\n", &"a".repeat(65)] {
        assert_eq!(
            react(ta.clone(), bad.to_string(), true).await.0,
            400,
            "{bad:?}"
        );
    }
    for i in 0..23 {
        assert_eq!(react(ta.clone(), format!(":e{i}:"), true).await.0, 200);
    }
    assert_eq!(
        react(ta.clone(), ":one-too-many:".into(), true).await.0,
        400
    );
    assert_eq!(
        react(tb.clone(), ":e0:".into(), true).await.0,
        200,
        "joining an existing one is fine"
    );
}

#[tokio::test]
async fn mentions_and_unread_counts_follow_the_read_position() {
    let s = start().await;
    let (ta, tb, _tc, ch, bid) = three(&s, false).await;
    let unread = |t: String| {
        let addr = s.addr.clone();
        async move {
            let (_, st) = call(&addr, &t, "GET", "/api/state", json!({})).await;
            let c = st["channels"]
                .as_array()
                .unwrap()
                .iter()
                .find(|c| c["id"] == ch)
                .unwrap()
                .clone();
            (
                c["unread"].as_i64().unwrap(),
                c["mentions"].as_i64().unwrap(),
                c["last_read"].as_i64().unwrap(),
            )
        }
    };
    let (_, m1) = post(&s.addr, &ta, ch, "hello all", None).await;
    let (_, m2) = post(
        &s.addr,
        &ta,
        ch,
        "@Ben, can you look? cc @cat. ana@example.com",
        None,
    )
    .await;
    assert_eq!(
        m2["mentions"],
        json!([bid]),
        "cat is not in the channel; an e-mail is not a mention"
    );
    let (_, m3) = post(&s.addr, &ta, ch, "deploy at 5, @here.", None).await;
    assert_eq!(m3["mention_channel"], true);
    let root = m1["id"].as_i64().unwrap();
    let (_, r) = reply(&s.addr, &ta, ch, root, "and you, @ben.").await;
    assert_eq!(
        r["mentions"],
        json!([bid]),
        "a trailing full stop is not part of the name"
    );
    post(&s.addr, &ta, ch, "@ana talking to myself", None).await;

    // ben: 4 top-level messages, 3 mentioning him (one is a reply).
    assert_eq!(unread(tb.clone()).await, (4, 3, 0));
    // ana's own posts are never unread for her, and moved her position.
    let (ua, ma, la) = unread(ta.clone()).await;
    assert_eq!((ua, ma), (0, 0));
    assert!(la > 0);

    let mut wa = connect(&s.addr, &ta, None).await;
    next_json(&mut wa).await.unwrap();
    let mut wb = connect(&s.addr, &tb, None).await;
    next_json(&mut wb).await.unwrap();
    let mid = m2["id"].as_i64().unwrap();
    let (st, p) = call(
        &s.addr,
        &tb,
        "POST",
        &format!("/api/channels/{ch}/read"),
        json!({"message_id": mid}),
    )
    .await;
    assert_eq!(st, 200);
    assert_eq!(
        (p["unread"].as_i64(), p["mentions"].as_i64()),
        (Some(2), Some(2))
    );
    let ev = next_kind(&mut wb, "read_updated").await.unwrap();
    assert_eq!(ev["data"]["last_read"], mid);
    assert!(
        drain(&mut wa, 300)
            .await
            .iter()
            .all(|e| e["kind"] != "read_updated"),
        "nobody else learns where ben has read to"
    );

    // Never backwards; never past the newest message.
    let (_, p) = call(
        &s.addr,
        &tb,
        "POST",
        &format!("/api/channels/{ch}/read"),
        json!({"message_id": 1}),
    )
    .await;
    assert_eq!(p["last_read"], mid);
    let (_, p) = call(
        &s.addr,
        &tb,
        "POST",
        &format!("/api/channels/{ch}/read"),
        json!({"message_id": i64::MAX}),
    )
    .await;
    assert_eq!(
        (p["unread"].as_i64(), p["mentions"].as_i64()),
        (Some(0), Some(0))
    );
    let newest = p["last_read"].as_i64().unwrap();
    let (_, m) = post(&s.addr, &ta, ch, "one more", None).await;
    assert_eq!(m["id"].as_i64().unwrap(), newest + 1);
    assert_eq!(unread(tb.clone()).await, (1, 0, newest));

    // Editing a mention in or out changes the count; deleting removes it.
    let mid = m["id"].as_i64().unwrap();
    call(
        &s.addr,
        &ta,
        "POST",
        &format!("/api/messages/{mid}/edit"),
        json!({"body": "one more, @ben"}),
    )
    .await;
    assert_eq!(unread(tb.clone()).await.1, 1);
    call(
        &s.addr,
        &ta,
        "POST",
        &format!("/api/messages/{mid}/delete"),
        json!({}),
    )
    .await;
    assert_eq!(unread(tb.clone()).await, (0, 0, newest));

    // Not a member: no read position to move.
    let (tc2, _) = login(&s.addr, "cat").await;
    let (st, _) = call(
        &s.addr,
        &tc2,
        "POST",
        &format!("/api/channels/{ch}/read"),
        json!({"message_id": 1}),
    )
    .await;
    assert_eq!(st, 404);
}

#[test]
fn mention_parsing() {
    use tebektalk::store::parse_mentions;
    assert_eq!(
        parse_mentions("hi @ana and @Ben_2!"),
        (vec!["ana".to_string(), "ben_2".to_string()], false)
    );
    assert_eq!(parse_mentions("a@b.com @ end@"), (vec![], false));
    assert_eq!(
        parse_mentions("(@all) 안녕@ana"),
        (vec!["ana".to_string()], true)
    );
    assert_eq!(
        parse_mentions("@ana @ana."),
        (vec!["ana".to_string(), "ana.".to_string()], false)
    );
}

/// A stream that stops reading falls behind the shared live feed; it must
/// catch up from the log with nothing lost, repeated, or out of order, and
/// still see only its own channels.
#[tokio::test]
async fn a_stream_far_behind_the_live_feed_catches_up_from_the_log() {
    let s = start().await;
    add_user(&s.store, "ana", Role::Member);
    add_user(&s.store, "ben", Role::Member);
    let (ta, _) = login(&s.addr, "ana").await;
    let (tb, _) = login(&s.addr, "ben").await;
    let shared = new_channel(&s.addr, &ta, "shared", false).await;
    let hidden = new_channel(&s.addr, &ta, "hidden", true).await;
    let (st, _, _) = http(
        &s.addr,
        "POST",
        &format!("/api/channels/{shared}/join"),
        Some(&tb),
        None,
        &[],
    )
    .await;
    assert_eq!(st, 200);
    let ana = s.store.user_by_name("ana").unwrap().unwrap();

    let mut ws = connect(&s.addr, &tb, None).await;
    assert_eq!(next_json(&mut ws).await.unwrap()["type"], "hello");
    // Big messages fill the socket, so the server side of this stream stalls
    // while the feed moves on by one batch per message.
    let filler = "x".repeat(7000);
    let mut want = Vec::new();
    for i in 0..600 {
        let (ch, body) = if i % 3 == 2 {
            (hidden, format!("secret {i}"))
        } else {
            want.push(format!("m{i} {filler}"));
            (shared, format!("m{i} {filler}"))
        };
        s.store.post_message(&ana, ch, &body, None).unwrap();
        tokio::time::sleep(Duration::from_millis(1)).await;
    }
    let mut got = Vec::new();
    let mut last = 0;
    while got.len() < want.len() {
        let Some(ev) = next_json(&mut ws).await else {
            break;
        };
        if ev["kind"] != "message_posted" {
            continue;
        }
        let seq = ev["seq"].as_i64().unwrap();
        assert!(seq > last, "seq goes forward");
        last = seq;
        assert_eq!(ev["channel_id"], shared, "only channels ben is in");
        got.push(ev["data"]["body"].as_str().unwrap().to_string());
    }
    assert_eq!(got.len(), want.len());
    assert!(got == want, "every visible message once, in order");
    assert!(
        drain(&mut ws, 300)
            .await
            .iter()
            .all(|e| e["kind"] != "message_posted")
    );
}

#[tokio::test]
async fn typing_notes_reach_the_other_members_only_and_are_thinned() {
    let s = start().await;
    let (ta, tb, tc, ch, _) = three(&s, true).await;
    let mut wa = connect(&s.addr, &ta, None).await;
    let mut wb = connect(&s.addr, &tb, None).await;
    let mut wc = connect(&s.addr, &tc, None).await;
    for w in [&mut wa, &mut wb, &mut wc] {
        drain(w, 200).await;
    }
    let path = format!("/api/channels/{ch}/typing");
    let (st, _) = call(&s.addr, &ta, "POST", &path, json!({})).await;
    assert_eq!(st, 200);
    let got = drain(&mut wb, 300).await;
    let notes: Vec<_> = got.iter().filter(|v| v["type"] == "typing").collect();
    assert_eq!(notes.len(), 1, "{got:?}");
    assert_eq!(notes[0]["channel_id"], ch);
    assert!(notes[0]["user_id"].as_i64().is_some());
    // not to the writer's own streams, not to outsiders
    assert!(
        drain(&mut wa, 200)
            .await
            .iter()
            .all(|v| v["type"] != "typing")
    );
    assert!(
        drain(&mut wc, 200)
            .await
            .iter()
            .all(|v| v["type"] != "typing")
    );
    // an outsider may not announce typing there (nor learn the channel exists)
    let (st, _) = call(&s.addr, &tc, "POST", &path, json!({})).await;
    assert_eq!(st, 404);
    assert!(
        drain(&mut wb, 200)
            .await
            .iter()
            .all(|v| v["type"] != "typing")
    );
    // a second note right away is accepted but not passed on
    let (st, _) = call(&s.addr, &ta, "POST", &path, json!({})).await;
    assert_eq!(st, 200);
    assert!(
        drain(&mut wb, 300)
            .await
            .iter()
            .all(|v| v["type"] != "typing")
    );
    // nothing was stored: a fresh stream from the start sees no note
    let mut again = connect(&s.addr, &tb, Some(0)).await;
    assert!(
        drain(&mut again, 300)
            .await
            .iter()
            .all(|v| v["type"] != "typing")
    );
    // after the interval, the next one goes out again
    tokio::time::sleep(tebektalk::limit::TYPING_EVERY).await;
    call(&s.addr, &ta, "POST", &path, json!({})).await;
    assert!(
        drain(&mut wb, 300)
            .await
            .iter()
            .any(|v| v["type"] == "typing")
    );
}

#[test]
fn no_typing_notes_in_large_channels() {
    use tebektalk::store::TYPING_MAX_MEMBERS;
    let s = Store::open_in_memory().unwrap();
    let people: Vec<_> = (0..TYPING_MAX_MEMBERS)
        .map(|i| {
            s.create_user(&format!("p{i}"), "", "x", Role::Member)
                .unwrap()
        })
        .collect();
    let ch = s.create_channel(&people[0], "big", false).unwrap()["id"]
        .as_i64()
        .unwrap();
    for p in &people[1..TYPING_MAX_MEMBERS - 1] {
        s.add_member(&people[0], ch, p.id).unwrap();
    }
    // one short of the limit: everyone else hears
    assert_eq!(
        s.typing_peers(&people[0], ch).unwrap().len(),
        TYPING_MAX_MEMBERS - 2
    );
    s.add_member(&people[0], ch, people[TYPING_MAX_MEMBERS - 1].id)
        .unwrap();
    assert!(s.typing_peers(&people[0], ch).unwrap().is_empty());
    // still only for members
    let outsider = s.create_user("out", "", "x", Role::Member).unwrap();
    assert!(s.typing_peers(&outsider, ch).is_err());
}
