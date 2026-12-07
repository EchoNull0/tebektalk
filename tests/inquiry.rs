//! Website inquiries: a visitor without an account, the scenario bot, and
//! staff taking over.

use futures_util::StreamExt;
use serde_json::{Value, json};
use std::sync::Arc;
use std::time::Duration;
use tebektalk::store::{Role, Store};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio_tungstenite::tungstenite::Message;

struct Server {
    addr: String,
    store: Arc<Store>,
}

async fn start(enabled: bool) -> Server {
    let store = Arc::new(Store::open_in_memory().unwrap());
    let app = tebektalk::server::App::new(store.clone());
    if enabled {
        let bot = tebektalk::bot::bot_user(&store).unwrap();
        let sc = Arc::new(tebektalk::bot::Scenario::default_korean());
        let _ = app.api.inquiry.set(tebektalk::api::Inquiry {
            staff_channel: "sales".into(),
            bot_id: Some(bot.id),
            scenario: sc.clone(),
            widget_origins: vec!["https://www.example.com".into()],
        });
        tokio::spawn(tebektalk::bot::run(store.clone(), bot, sc));
    }
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap().to_string();
    tokio::spawn(tebektalk::server::serve(listener, app));
    Server { addr, store }
}

async fn http(
    addr: &str,
    method: &str,
    path: &str,
    token: Option<&str>,
    body: Option<Value>,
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
    req += &format!("Content-Length: {}\r\n\r\n{body}", body.len());
    s.write_all(req.as_bytes()).await.unwrap();
    let mut out = Vec::new();
    s.read_to_end(&mut out).await.unwrap();
    let text = String::from_utf8_lossy(&out).to_string();
    let (head, b) = text.split_once("\r\n\r\n").unwrap_or((&text, ""));
    (
        text[9..12].parse().unwrap(),
        serde_json::from_str(b).unwrap_or(Value::Null),
        head.to_string(),
    )
}

async fn login(s: &Server, name: &str, role: Role) -> (String, i64) {
    let hash = tebektalk::auth::hash_password("password-123").unwrap();
    s.store.create_user(name, "", &hash, role).unwrap();
    let (_, v, _) = http(
        &s.addr,
        "POST",
        "/api/login",
        None,
        Some(json!({"name": name, "password": "password-123"})),
    )
    .await;
    (
        v["token"].as_str().unwrap().to_string(),
        v["user"]["id"].as_i64().unwrap(),
    )
}

type Ws = tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<TcpStream>>;

/// Connects the way the widget does: token in the query, no header.
async fn ws(addr: &str, token: &str) -> Ws {
    let (w, _) =
        tokio_tungstenite::connect_async(format!("ws://{addr}/api/ws?access_token={token}"))
            .await
            .unwrap();
    w
}

async fn next_posted(w: &mut Ws, channel: i64) -> Option<Value> {
    loop {
        match tokio::time::timeout(Duration::from_secs(3), w.next()).await {
            Ok(Some(Ok(Message::Text(t)))) => {
                let v: Value = serde_json::from_str(&t).unwrap();
                if v["kind"] == "message_posted" && v["data"]["channel_id"] == channel {
                    return Some(v["data"].clone());
                }
            }
            Ok(Some(Ok(_))) => continue,
            _ => return None,
        }
    }
}

/// The next message in `channel` written by `author`, skipping others.
async fn next_by(w: &mut Ws, channel: i64, author: i64) -> Option<Value> {
    loop {
        let m = next_posted(w, channel).await?;
        if m["user_id"] == author {
            return Some(m);
        }
    }
}

async fn quiet(w: &mut Ws, channel: i64) -> bool {
    loop {
        match tokio::time::timeout(Duration::from_millis(600), w.next()).await {
            Ok(Some(Ok(Message::Text(t)))) => {
                let v: Value = serde_json::from_str(&t).unwrap();
                if v["kind"] == "message_posted" && v["data"]["channel_id"] == channel {
                    return false;
                }
            }
            Ok(Some(Ok(_))) => continue,
            _ => return true,
        }
    }
}

async fn say(s: &Server, token: &str, ch: i64, body: &str) -> u16 {
    http(
        &s.addr,
        "POST",
        "/api/messages",
        Some(token),
        Some(json!({"channel_id": ch, "body": body})),
    )
    .await
    .0
}

#[tokio::test]
async fn visitor_bot_and_staff() {
    let s = start(true).await;
    let (ta, _) = login(&s, "ana", Role::Admin).await;
    let (tb, bid) = login(&s, "ben", Role::Member).await;
    let (tc, _) = login(&s, "cat", Role::Member).await;
    // Before the staff channel exists, inquiries cannot start.
    let (st, _, _) = http(&s.addr, "POST", "/api/visitor/start", None, Some(json!({}))).await;
    assert_eq!(st, 400);
    let (_, sales, _) = http(
        &s.addr,
        "POST",
        "/api/channels",
        Some(&ta),
        Some(json!({"name": "sales", "private": true})),
    )
    .await;
    let sales = sales["id"].as_i64().unwrap();
    http(
        &s.addr,
        "POST",
        &format!("/api/channels/{sales}/members"),
        Some(&ta),
        Some(json!({"user_id": bid})),
    )
    .await;

    let mut staff = ws(&s.addr, &tb).await;
    let (st, v, _) = http(
        &s.addr,
        "POST",
        "/api/visitor/start",
        None,
        Some(json!({"name": "테스트 회사"})),
    )
    .await;
    assert_eq!(st, 201, "{v}");
    let tv = v["token"].as_str().unwrap().to_string();
    let ch = v["channel"]["id"].as_i64().unwrap();
    let mut visitor = ws(&s.addr, &tv).await;
    let bot = s.store.user_by_name("inquiry-bot").unwrap().unwrap().id;

    // The bot greets; staff see it too.
    let greet = next_by(&mut staff, ch, bot).await.expect("greeting");
    assert!(greet["body"].as_str().unwrap().contains("안내봇"));

    // What the visitor can see: only their own conversation.
    let (_, state, _) = http(&s.addr, "GET", "/api/state", Some(&tv), None).await;
    assert_eq!(state["me"]["display_name"], "테스트 회사");
    assert_eq!(state["me"]["role"], "guest");
    let chans: Vec<i64> = state["channels"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| c["id"].as_i64().unwrap())
        .collect();
    assert_eq!(chans, [ch]);
    assert!(
        state["users"]
            .as_array()
            .unwrap()
            .iter()
            .all(|u| u["name"] != "cat")
    );
    assert_eq!(
        http(
            &s.addr,
            "GET",
            &format!("/api/channels/{sales}/messages"),
            Some(&tv),
            None
        )
        .await
        .0,
        404
    );
    assert_eq!(
        http(
            &s.addr,
            "POST",
            "/api/channels",
            Some(&tv),
            Some(json!({"name": "x"}))
        )
        .await
        .0,
        403
    );
    assert_eq!(
        http(
            &s.addr,
            "POST",
            "/api/dms",
            Some(&tv),
            Some(json!({"user_ids": [bid]}))
        )
        .await
        .0,
        403
    );
    assert_eq!(
        http(
            &s.addr,
            "POST",
            "/api/files/offer",
            Some(&tv),
            Some(json!({"channel_id": ch, "name": "a", "size": 1}))
        )
        .await
        .0,
        403,
        "visitors cannot put files here"
    );
    // Someone outside the staff channel does not see inquiries.
    assert_eq!(
        http(
            &s.addr,
            "GET",
            &format!("/api/channels/{ch}/messages"),
            Some(&tc),
            None
        )
        .await
        .0,
        404
    );

    // Scenario answers.
    // Whether the greeting reached this stream depends on timing; skip it.
    assert_eq!(say(&s, &tv, ch, "가격이 궁금합니다").await, 201);
    let reply = loop {
        let m = next_by(&mut visitor, ch, bot).await.expect("bot reply");
        if !m["body"].as_str().unwrap().contains("안내봇입니다") {
            break m;
        }
    };
    assert!(reply["body"].as_str().unwrap().contains("AGPL"), "{reply}");
    say(&s, &tv, ch, "모르는 말").await;
    next_posted(&mut visitor, ch).await.unwrap();
    assert!(
        next_posted(&mut visitor, ch).await.unwrap()["body"]
            .as_str()
            .unwrap()
            .contains("알아듣지 못했어요")
    );
    // Asking for a person: the bot calls staff (a channel mention) and stops.
    say(&s, &tv, ch, "0").await;
    let h = next_by(&mut visitor, ch, bot).await.unwrap();
    assert!(h["body"].as_str().unwrap().contains("담당자를 불렀습니다"));
    assert_eq!(h["mention_channel"], true);
    say(&s, &tv, ch, "1").await;
    next_posted(&mut visitor, ch).await.unwrap();
    assert!(
        quiet(&mut visitor, ch).await,
        "bot is silent after handing off"
    );
    // Staff answer in the same channel; the visitor gets it live.
    assert_eq!(say(&s, &tb, ch, "안녕하세요, 담당자 벤입니다").await, 201);
    assert_eq!(
        next_posted(&mut visitor, ch).await.unwrap()["body"],
        "안녕하세요, 담당자 벤입니다"
    );

    // Another inquiry: a person answering first also silences the bot.
    let (_, v2, _) = http(&s.addr, "POST", "/api/visitor/start", None, Some(json!({}))).await;
    let (tv2, ch2) = (
        v2["token"].as_str().unwrap().to_string(),
        v2["channel"]["id"].as_i64().unwrap(),
    );
    // The greeting may come before the visitor's stream opens (the widget
    // loads history first, as here).
    tokio::time::sleep(Duration::from_millis(300)).await;
    let (_, hist, _) = http(
        &s.addr,
        "GET",
        &format!("/api/channels/{ch2}/messages"),
        Some(&tv2),
        None,
    )
    .await;
    assert!(
        hist["messages"][0]["body"]
            .as_str()
            .unwrap()
            .contains("안내봇")
    );
    let mut w2 = ws(&s.addr, &tv2).await;
    assert_eq!(
        v2["channel"]["members"].as_array().unwrap().len(),
        4,
        "ana, ben, the bot, the visitor"
    );
    say(&s, &ta, ch2, "제가 도와드릴게요").await;
    next_posted(&mut w2, ch2).await.unwrap();
    say(&s, &tv2, ch2, "1").await;
    next_posted(&mut w2, ch2).await.unwrap();
    assert!(quiet(&mut w2, ch2).await);
    // Default name.
    let (_, st2, _) = http(&s.addr, "GET", "/api/state", Some(&tv2), None).await;
    assert_eq!(st2["me"]["display_name"], "방문자");

    // Anyone can start one, so starts are limited per address.
    let mut last = 0;
    for _ in 0..12 {
        last = http(&s.addr, "POST", "/api/visitor/start", None, Some(json!({})))
            .await
            .0;
    }
    assert_eq!(last, 429);
}

#[tokio::test]
async fn widget_pages_follow_the_settings() {
    let s = start(true).await;
    let (st, cfg, _) = http(&s.addr, "GET", "/api/widget/config", None, None).await;
    assert_eq!(st, 200);
    assert_eq!(cfg["enabled"], true);
    assert_eq!(cfg["title"], "Tebektalk 문의");
    let (st, _, head) = http(&s.addr, "GET", "/widget", None, None).await;
    assert_eq!(st, 200);
    assert!(
        head.contains("frame-ancestors https://www.example.com"),
        "{head}"
    );
    assert!(!head.to_lowercase().contains("x-frame-options"));
    let (st, _, head) = http(&s.addr, "GET", "/embed.js", None, None).await;
    assert_eq!(st, 200);
    assert!(head.contains("text/javascript"));
    // The main app still refuses to be framed.
    let (_, _, head) = http(&s.addr, "GET", "/", None, None).await;
    assert!(head.contains("frame-ancestors 'none'"));

    let off = start(false).await;
    assert_eq!(http(&off.addr, "GET", "/widget", None, None).await.0, 404);
    assert_eq!(http(&off.addr, "GET", "/embed.js", None, None).await.0, 404);
    assert_eq!(
        http(
            &off.addr,
            "POST",
            "/api/visitor/start",
            None,
            Some(json!({}))
        )
        .await
        .0,
        404
    );
    assert_eq!(
        http(&off.addr, "GET", "/api/widget/config", None, None)
            .await
            .1["enabled"],
        false
    );
}
