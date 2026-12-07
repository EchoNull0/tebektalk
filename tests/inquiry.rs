//! Website inquiries: checked, queued, and mailed through SMTP; nothing kept
//! once mailed. A small SMTP server stands in for the mail provider.

use base64::Engine;
use serde_json::{Value, json};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tebektalk::mail::SmtpUrl;
use tebektalk::store::Store;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};

/// A minimal SMTP server: records each message; `reject_rcpt` refuses
/// recipients; `starttls` advertises STARTTLS (but cannot do it).
async fn smtp_server(reject_rcpt: bool, starttls: bool) -> (u16, Arc<Mutex<Vec<String>>>) {
    let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = l.local_addr().unwrap().port();
    let got = Arc::new(Mutex::new(Vec::new()));
    let g = got.clone();
    tokio::spawn(async move {
        loop {
            let Ok((s, _)) = l.accept().await else { return };
            let g = g.clone();
            tokio::spawn(async move {
                let (r, mut w) = s.into_split();
                let mut r = BufReader::new(r);
                w.write_all(b"220 test ESMTP\r\n").await.unwrap();
                let mut line = String::new();
                let mut log = String::new();
                loop {
                    line.clear();
                    if r.read_line(&mut line).await.unwrap_or(0) == 0 {
                        break;
                    }
                    log += &line;
                    let up = line.to_ascii_uppercase();
                    let reply: &[u8] = if up.starts_with("EHLO") {
                        if starttls {
                            b"250-test\r\n250 STARTTLS\r\n"
                        } else {
                            b"250-test\r\n250 8BITMIME\r\n"
                        }
                    } else if up.starts_with("RCPT") && reject_rcpt {
                        b"550 no such user\r\n"
                    } else if up.starts_with("DATA") {
                        w.write_all(b"354 go ahead\r\n").await.unwrap();
                        let mut data = String::new();
                        loop {
                            let mut l2 = String::new();
                            r.read_line(&mut l2).await.unwrap();
                            if l2 == ".\r\n" {
                                break;
                            }
                            data += &l2;
                        }
                        g.lock().unwrap().push(format!("{log}\n--DATA--\n{data}"));
                        b"250 queued\r\n"
                    } else if up.starts_with("QUIT") {
                        w.write_all(b"221 bye\r\n").await.unwrap();
                        break;
                    } else {
                        b"250 ok\r\n"
                    };
                    w.write_all(reply).await.unwrap();
                }
            });
        }
    });
    (port, got)
}

struct Server {
    addr: String,
    store: Arc<Store>,
}

async fn start(smtp_port: Option<u16>) -> Server {
    let store = Arc::new(Store::open_in_memory().unwrap());
    let app = tebektalk::server::App::new(store.clone());
    if let Some(port) = smtp_port {
        let wake = Arc::new(tokio::sync::Notify::new());
        let _ = app.api.inquiry.set(tebektalk::api::Inquiry {
            scenario: Arc::new(tebektalk::inquiry::Scenario::default_korean()),
            widget_origins: vec!["https://www.example.com".into()],
            wake: wake.clone(),
        });
        let url = SmtpUrl::parse(&format!("smtp://127.0.0.1:{port}")).unwrap();
        tokio::spawn(tebektalk::mail::run_inquiries(
            store.clone(),
            url,
            "noreply@example.com".into(),
            "sales@example.com".into(),
            wake,
        ));
    }
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap().to_string();
    tokio::spawn(tebektalk::server::serve(listener, app));
    Server { addr, store }
}

async fn http(addr: &str, method: &str, path: &str, body: Option<Value>) -> (u16, Value, String) {
    let mut s = TcpStream::connect(addr).await.unwrap();
    let body = body.map(|b| b.to_string()).unwrap_or_default();
    let mut req = format!("{method} {path} HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n");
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

fn good() -> Value {
    json!({"company": "테스트 주식회사", "name": "김담당", "contact": "kim@test.example.com",
           "users": "50명", "message": "도입 견적을 받고 싶습니다.\n내부망에서 쓸 수 있나요?"})
}

async fn wait_for<T>(mut f: impl FnMut() -> Option<T>) -> T {
    for _ in 0..60 {
        if let Some(v) = f() {
            return v;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("timed out");
}

fn decode_body(data: &str) -> String {
    let (_, b64) = data.split_once("\r\n\r\n").unwrap();
    let raw: String = b64.split_whitespace().collect();
    String::from_utf8(
        base64::engine::general_purpose::STANDARD
            .decode(raw)
            .unwrap(),
    )
    .unwrap()
}

#[tokio::test]
async fn an_inquiry_is_mailed_and_then_forgotten() {
    let (port, got) = smtp_server(false, false).await;
    let s = start(Some(port)).await;
    let (st, cfg, _) = http(&s.addr, "GET", "/api/widget/config", None).await;
    assert_eq!(st, 200);
    assert_eq!(cfg["scenario"]["fields"][0]["key"], "company");

    let (st, v, _) = http(
        &s.addr,
        "POST",
        "/api/inquiry",
        Some(json!({"fields": good()})),
    )
    .await;
    assert_eq!(st, 201, "{v}");
    let mail = wait_for(|| got.lock().unwrap().first().cloned()).await;
    assert!(mail.contains("MAIL FROM:<noreply@example.com>"), "{mail}");
    assert!(mail.contains("RCPT TO:<sales@example.com>"));
    let data = mail.split("--DATA--\n").nth(1).unwrap();
    assert!(
        data.contains("Reply-To: <kim@test.example.com>"),
        "replying goes to the visitor"
    );
    assert!(data.contains("Subject: =?UTF-8?B?"));
    let body = decode_body(data);
    for want in [
        "회사·기관명: 테스트 주식회사",
        "담당자: 김담당",
        "연락처: kim@test.example.com",
        "예상 인원: 50명",
        "문의 내용:\r\n도입 견적을 받고 싶습니다.\r\n내부망에서 쓸 수 있나요?",
    ] {
        assert!(body.contains(want), "{want:?} not in {body}");
    }
    wait_for(|| (s.store.pending_inquiries().unwrap() == 0).then_some(())).await;

    // A phone number is fine as a contact (no Reply-To then); optional
    // fields may be left out.
    let mut f = good();
    f["contact"] = json!("010-1234-5678");
    f.as_object_mut().unwrap().remove("users");
    assert_eq!(
        http(&s.addr, "POST", "/api/inquiry", Some(json!({"fields": f})))
            .await
            .0,
        201
    );
    let mail = wait_for(|| got.lock().unwrap().get(1).cloned()).await;
    assert!(!mail.contains("Reply-To"));
}

#[tokio::test]
async fn bad_inquiries_are_refused_and_senders_limited() {
    let (port, _got) = smtp_server(false, false).await;
    let s = start(Some(port)).await;
    let bad = |f: Value| {
        let a = s.addr.clone();
        async move { http(&a, "POST", "/api/inquiry", Some(json!({"fields": f}))).await }
    };
    let mut f = good();
    f.as_object_mut().unwrap().remove("contact");
    let (st, v, _) = bad(f).await;
    assert_eq!((st, v["error"].as_str()), (400, Some("연락처: required")));
    let mut f = good();
    f["contact"] = json!("내일 전화 주세요");
    assert_eq!(bad(f).await.0, 400);
    let mut f = good();
    f["contact"] = json!("a@b.com\r\nBcc: x@y.com");
    assert_eq!(
        bad(f).await.0,
        400,
        "no header injection through the contact"
    );
    let mut f = good();
    f["message"] = json!("가".repeat(2001));
    assert_eq!(bad(f).await.0, 400);
    let mut f = good();
    f["extra"] = json!("x");
    assert_eq!(bad(f).await.0, 400);
    assert_eq!(bad(json!("not an object")).await.0, 400);
    assert_eq!(s.store.pending_inquiries().unwrap(), 0);
    // Refusals do not count; five accepted inquiries do.
    for _ in 0..5 {
        assert_eq!(bad(good()).await.0, 201);
    }
    assert_eq!(bad(good()).await.0, 429);

    let off = start(None).await;
    assert_eq!(
        http(
            &off.addr,
            "POST",
            "/api/inquiry",
            Some(json!({"fields": good()}))
        )
        .await
        .0,
        404
    );
    assert_eq!(
        http(&off.addr, "GET", "/api/widget/config", None).await.1["enabled"],
        false
    );
    assert_eq!(http(&off.addr, "GET", "/widget", None).await.0, 404);
}

#[tokio::test]
async fn a_refused_mail_waits_for_a_retry() {
    let (port, got) = smtp_server(true, false).await;
    let s = start(Some(port)).await;
    assert_eq!(
        http(
            &s.addr,
            "POST",
            "/api/inquiry",
            Some(json!({"fields": good()}))
        )
        .await
        .0,
        201
    );
    // Tried once, refused at RCPT, kept for later (next try in a minute).
    wait_for(|| {
        let due = s.store.due_inquiries().unwrap();
        (due.is_empty() && s.store.pending_inquiries().unwrap() == 1).then_some(())
    })
    .await;
    assert!(got.lock().unwrap().is_empty());
}

#[tokio::test]
async fn starttls_is_required_when_asked_for() {
    // The server offers STARTTLS but cannot do TLS; and one that does not
    // offer it at all. Neither may receive the mail in the clear.
    for offer in [false, true] {
        let (port, got) = smtp_server(false, offer).await;
        let url = SmtpUrl::parse(&format!("smtp+starttls://u:p@127.0.0.1:{port}")).unwrap();
        let mail = tebektalk::mail::Mail {
            from: "a@example.com".into(),
            to: "b@example.com".into(),
            reply_to: None,
            subject: "s".into(),
            body: "secret".into(),
        };
        let r = tebektalk::mail::send(&url, &mail).await;
        assert!(r.is_err(), "offer={offer}");
        assert!(got.lock().unwrap().is_empty());
    }
}

#[tokio::test]
async fn widget_pages_follow_the_settings() {
    let (port, _) = smtp_server(false, false).await;
    let s = start(Some(port)).await;
    let (st, _, head) = http(&s.addr, "GET", "/widget", None).await;
    assert_eq!(st, 200);
    assert!(
        head.contains("frame-ancestors https://www.example.com"),
        "{head}"
    );
    assert!(!head.to_lowercase().contains("x-frame-options"));
    let (st, _, head) = http(&s.addr, "GET", "/embed.js", None).await;
    assert_eq!(st, 200);
    assert!(head.contains("text/javascript"));
    let (_, _, head) = http(&s.addr, "GET", "/", None).await;
    assert!(
        head.contains("frame-ancestors 'none'"),
        "the app itself is never framed"
    );
}
