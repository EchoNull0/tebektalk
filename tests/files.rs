//! File uploads end to end: who may upload and download, limits, and that
//! removed files leave the disk.

use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tebektalk::files::Files;
use tebektalk::store::{Role, Store};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

struct Server {
    addr: String,
    store: Arc<Store>,
    dir: PathBuf,
}

async fn start(tag: &str, with_files: bool) -> Server {
    let dir = std::env::temp_dir().join(format!("tebektalk-files-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let store = Arc::new(Store::open_in_memory().unwrap());
    if with_files {
        store.set_files(Files::new(&dir, 1024 * 1024).unwrap());
    }
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap().to_string();
    tokio::spawn(tebektalk::server::serve(
        listener,
        tebektalk::server::App::new(store.clone()),
    ));
    Server { addr, store, dir }
}

struct Reply {
    status: u16,
    head: String,
    body: Vec<u8>,
}

impl Reply {
    fn json(&self) -> Value {
        serde_json::from_slice(&self.body).unwrap_or(Value::Null)
    }
    fn header(&self, name: &str) -> Option<String> {
        self.head.lines().find_map(|l| {
            let (k, v) = l.split_once(':')?;
            k.eq_ignore_ascii_case(name).then(|| v.trim().to_string())
        })
    }
}

async fn raw(addr: &str, head: &str, body: &[u8]) -> Reply {
    let mut s = TcpStream::connect(addr).await.unwrap();
    s.write_all(head.as_bytes()).await.unwrap();
    // The server may answer early (e.g. too large) and close.
    let _ = s.write_all(body).await;
    let mut out = Vec::new();
    let _ = s.read_to_end(&mut out).await;
    let split = out.windows(4).position(|w| w == b"\r\n\r\n").unwrap();
    let head = String::from_utf8_lossy(&out[..split]).to_string();
    let mut body = out[split + 4..].to_vec();
    if head
        .to_ascii_lowercase()
        .contains("transfer-encoding: chunked")
    {
        body = dechunk(&body);
    }
    Reply {
        status: head[9..12].parse().unwrap(),
        head,
        body,
    }
}

fn dechunk(mut b: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    loop {
        let eol = b.windows(2).position(|w| w == b"\r\n").unwrap();
        let n = usize::from_str_radix(std::str::from_utf8(&b[..eol]).unwrap().trim(), 16).unwrap();
        if n == 0 {
            return out;
        }
        out.extend_from_slice(&b[eol + 2..eol + 2 + n]);
        b = &b[eol + 2 + n + 2..];
    }
}

async fn upload(
    addr: &str,
    token: &str,
    channel: i64,
    name: &str,
    ctype: &str,
    data: &[u8],
) -> Reply {
    let head = format!(
        "POST /api/files?channel={channel} HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n\
         Authorization: Bearer {token}\r\nContent-Type: {ctype}\r\nX-File-Name: {}\r\n\
         Content-Length: {}\r\n\r\n",
        tebektalk_encode(name),
        data.len()
    );
    raw(addr, &head, data).await
}

fn tebektalk_encode(s: &str) -> String {
    s.bytes()
        .map(|b| {
            if b.is_ascii_alphanumeric() || b".-_".contains(&b) {
                (b as char).to_string()
            } else {
                format!("%{b:02X}")
            }
        })
        .collect()
}

async fn get(addr: &str, token: &str, path: &str) -> Reply {
    let head = format!(
        "GET {path} HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\nAuthorization: Bearer {token}\r\n\r\n"
    );
    raw(addr, &head, b"").await
}

async fn post_json(addr: &str, token: &str, path: &str, body: &Value) -> Reply {
    let b = body.to_string();
    let head = format!(
        "POST {path} HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\nAuthorization: Bearer {token}\r\n\
         Content-Type: application/json\r\nContent-Length: {}\r\n\r\n",
        b.len()
    );
    raw(addr, &head, b.as_bytes()).await
}

async fn login(addr: &str, store: &Store, name: &str, role: Role) -> (String, i64) {
    let hash = tebektalk::auth::hash_password("password-123").unwrap();
    store.create_user(name, "", &hash, role).unwrap();
    let r = post_json(
        addr,
        "",
        "/api/login",
        &json!({"name": name, "password": "password-123"}),
    )
    .await;
    let v = r.json();
    (
        v["token"].as_str().unwrap().to_string(),
        v["user"]["id"].as_i64().unwrap(),
    )
}

fn stored_files(dir: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    for d in std::fs::read_dir(dir).unwrap().flatten() {
        if d.path().is_dir() {
            for f in std::fs::read_dir(d.path()).unwrap().flatten() {
                out.push(f.path());
            }
        }
    }
    out
}

#[tokio::test]
async fn upload_attach_download_and_delete() {
    let s = start("main", true).await;
    let (ta, _) = login(&s.addr, &s.store, "ana", Role::Member).await;
    let (tb, bid) = login(&s.addr, &s.store, "ben", Role::Member).await;
    let (tc, _) = login(&s.addr, &s.store, "cat", Role::Member).await;
    let ch = post_json(
        &s.addr,
        &ta,
        "/api/channels",
        &json!({"name": "team", "private": true}),
    )
    .await
    .json()["id"]
        .as_i64()
        .unwrap();
    post_json(
        &s.addr,
        &ta,
        &format!("/api/channels/{ch}/members"),
        &json!({"user_id": bid}),
    )
    .await;

    let data: Vec<u8> = (0..300_000u32).map(|i| (i * 7 % 251) as u8).collect();
    let r = upload(
        &s.addr,
        &ta,
        ch,
        "보고서 최종.bin",
        "application/x-thing",
        &data,
    )
    .await;
    assert_eq!(r.status, 201, "{}", String::from_utf8_lossy(&r.body));
    let f = r.json();
    let fid = f["id"].as_i64().unwrap();
    assert_eq!(f["name"], "보고서 최종.bin");
    assert_eq!(f["size"], 300_000);

    // Before it is posted, only the uploader can fetch it.
    assert_eq!(
        get(&s.addr, &ta, &format!("/api/files/{fid}")).await.status,
        200
    );
    assert_eq!(
        get(&s.addr, &tb, &format!("/api/files/{fid}")).await.status,
        404
    );
    // Someone else cannot attach it.
    let r = post_json(
        &s.addr,
        &tb,
        "/api/messages",
        &json!({"channel_id": ch, "body": "mine", "file_ids": [fid]}),
    )
    .await;
    assert_eq!(r.status, 400);

    let r = post_json(
        &s.addr,
        &ta,
        "/api/messages",
        &json!({"channel_id": ch, "body": "", "file_ids": [fid]}),
    )
    .await;
    assert_eq!(r.status, 201, "a message may be only files");
    let m = r.json();
    assert_eq!(m["files"][0]["id"], fid);
    let mid = m["id"].as_i64().unwrap();
    // Not twice.
    let r = post_json(
        &s.addr,
        &ta,
        "/api/messages",
        &json!({"channel_id": ch, "body": "again", "file_ids": [fid]}),
    )
    .await;
    assert_eq!(r.status, 400);
    // Text is still required without files.
    let r = post_json(
        &s.addr,
        &ta,
        "/api/messages",
        &json!({"channel_id": ch, "body": " "}),
    )
    .await;
    assert_eq!(r.status, 400);

    let r = get(&s.addr, &tb, &format!("/api/files/{fid}/whatever-name")).await;
    assert_eq!(r.status, 200);
    assert_eq!(r.body, data, "same bytes back");
    assert_eq!(
        r.header("content-type").as_deref(),
        Some("application/octet-stream")
    );
    assert!(
        r.header("content-disposition")
            .unwrap()
            .starts_with("attachment;")
    );
    assert_eq!(
        r.header("x-content-type-options").as_deref(),
        Some("nosniff")
    );
    assert!(
        r.header("content-security-policy")
            .unwrap()
            .contains("sandbox")
    );
    // Outsider: not found, as for the channel itself.
    assert_eq!(
        get(&s.addr, &tc, &format!("/api/files/{fid}")).await.status,
        404
    );
    assert_eq!(
        upload(&s.addr, &tc, ch, "x.txt", "text/plain", b"hi")
            .await
            .status,
        404
    );
    // Leaving ends access.
    post_json(
        &s.addr,
        &tb,
        &format!("/api/channels/{ch}/leave"),
        &json!({}),
    )
    .await;
    assert_eq!(
        get(&s.addr, &tb, &format!("/api/files/{fid}")).await.status,
        404
    );

    // Deleting the message removes the bytes from disk.
    assert_eq!(stored_files(&s.dir).len(), 1);
    let r = post_json(
        &s.addr,
        &ta,
        &format!("/api/messages/{mid}/delete"),
        &json!({}),
    )
    .await;
    assert_eq!(r.status, 200);
    assert_eq!(r.json()["files"], json!([]));
    assert_eq!(
        get(&s.addr, &ta, &format!("/api/files/{fid}")).await.status,
        404
    );
    assert!(stored_files(&s.dir).is_empty());
}

#[tokio::test]
async fn only_plain_images_and_media_are_shown_inline() {
    let s = start("types", true).await;
    let (ta, _) = login(&s.addr, &s.store, "ana", Role::Member).await;
    let ch = post_json(&s.addr, &ta, "/api/channels", &json!({"name": "team"}))
        .await
        .json()["id"]
        .as_i64()
        .unwrap();
    for (name, ctype, inline) in [
        ("a.png", "image/png", true),
        ("a.jpg", "image/jpeg", true),
        ("a.mp4", "video/mp4", true),
        ("a.webm", "video/webm", true),
        ("a.mov", "video/quicktime", false),
        ("a.mp3", "audio/mpeg", true),
        ("a.m4a", "audio/x-m4a", true),
        ("a.ogg", "audio/ogg", true),
        ("a.wma", "audio/x-ms-wma", false),
        ("a.svg", "image/svg+xml", false),
        ("a.html", "text/html", false),
        ("a.png", "text/html; charset=utf-8", false),
    ] {
        let f = upload(&s.addr, &ta, ch, name, ctype, b"<svg onload=alert(1)>")
            .await
            .json();
        let r = get(&s.addr, &ta, &format!("/api/files/{}", f["id"])).await;
        let disp = r.header("content-disposition").unwrap();
        assert_eq!(disp.starts_with("inline"), inline, "{name} {ctype}: {disp}");
        let ct = r.header("content-type").unwrap();
        if inline {
            assert_eq!(ct, ctype, "{name}");
        } else {
            assert_eq!(ct, "application/octet-stream", "{name} {ctype}");
        }
        assert_eq!(
            r.header("x-content-type-options").as_deref(),
            Some("nosniff")
        );
        assert!(
            r.header("content-security-policy")
                .is_some_and(|c| c.contains("sandbox"))
        );
    }
    // A name cannot carry a path or break the header.
    let f = upload(&s.addr, &ta, ch, "../../etc/pass\r\nwd", "text/plain", b"x")
        .await
        .json();
    assert_eq!(f["name"], "passwd");
}

async fn get_range(addr: &str, token: &str, path: &str, extra: &str) -> Reply {
    let head = format!(
        "GET {path} HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\nAuthorization: Bearer {token}\r\n{extra}\r\n"
    );
    raw(addr, &head, b"").await
}

#[tokio::test]
async fn byte_ranges_resume_and_seek() {
    let s = start("range", true).await;
    let (ta, _) = login(&s.addr, &s.store, "ana", Role::Member).await;
    let (tc, _) = login(&s.addr, &s.store, "cat", Role::Member).await;
    let ch = post_json(&s.addr, &ta, "/api/channels", &json!({"name": "team"}))
        .await
        .json()["id"]
        .as_i64()
        .unwrap();
    // Larger than one 64 KB read so a range crosses chunk boundaries.
    let data: Vec<u8> = (0..200_000u32).map(|i| (i * 7 % 251) as u8).collect();
    let f = upload(&s.addr, &ta, ch, "v.bin", "application/octet-stream", &data)
        .await
        .json();
    let id = f["id"].as_i64().unwrap();
    // Not yet posted: only ana may read it.
    let path = format!("/api/files/{id}");

    let whole = get(&s.addr, &ta, &path).await;
    assert_eq!(whole.status, 200);
    assert_eq!(whole.body, data);
    assert_eq!(whole.header("accept-ranges").as_deref(), Some("bytes"));
    let etag = whole.header("etag").unwrap();

    let n = data.len();
    for (h, a, b) in [
        ("bytes=0-0", 0, 0),
        ("bytes=65530-131080", 65530, 131080),
        ("bytes=150000-", 150000, n - 1),
        ("bytes=-1000", n - 1000, n - 1),
        ("bytes=199999-500000", n - 1, n - 1),
    ] {
        let r = get_range(&s.addr, &ta, &path, &format!("Range: {h}\r\n")).await;
        assert_eq!(r.status, 206, "{h}");
        assert_eq!(r.body, &data[a..=b], "{h}");
        assert_eq!(
            r.header("content-range").unwrap(),
            format!("bytes {a}-{b}/{n}"),
            "{h}"
        );
        assert_eq!(r.header("content-length").unwrap(), (b - a + 1).to_string());
        assert!(r.header("content-disposition").is_some());
    }

    // Past the end: 416 with the size.
    let r = get_range(&s.addr, &ta, &path, "Range: bytes=200000-\r\n").await;
    assert_eq!(r.status, 416);
    assert_eq!(r.header("content-range").unwrap(), format!("bytes */{n}"));

    // Several ranges, bad syntax: the whole file.
    for h in ["bytes=0-1,5-6", "bytes=9-2", "lines=1-2"] {
        let r = get_range(&s.addr, &ta, &path, &format!("Range: {h}\r\n")).await;
        assert_eq!(r.status, 200, "{h}");
        assert_eq!(r.body, data, "{h}");
    }

    // If-Range: our ETag keeps the range, anything else sends it all.
    let r = get_range(
        &s.addr,
        &ta,
        &path,
        &format!("Range: bytes=10-19\r\nIf-Range: {etag}\r\n"),
    )
    .await;
    assert_eq!((r.status, r.body.as_slice()), (206, &data[10..20]));
    for other in ["\"f1-1\"", "Wed, 21 Oct 2015 07:28:00 GMT"] {
        let r = get_range(
            &s.addr,
            &ta,
            &path,
            &format!("Range: bytes=10-19\r\nIf-Range: {other}\r\n"),
        )
        .await;
        assert_eq!(r.status, 200, "{other}");
        assert_eq!(r.body, data);
    }

    // A range does not open the door: no access, no bytes.
    let r = get_range(&s.addr, &tc, &path, "Range: bytes=0-9\r\n").await;
    assert_eq!(r.status, 404);
    assert!(!r.body.starts_with(&data[..10]));
}

#[tokio::test]
async fn limits_and_refusals() {
    let s = start("limits", true).await;
    let (ta, _) = login(&s.addr, &s.store, "ana", Role::Member).await;
    let ch = post_json(&s.addr, &ta, "/api/channels", &json!({"name": "team"}))
        .await
        .json()["id"]
        .as_i64()
        .unwrap();
    let big = vec![b'x'; 1024 * 1024 + 1];
    assert_eq!(
        upload(&s.addr, &ta, ch, "big", "text/plain", &big)
            .await
            .status,
        413
    );
    // Without a declared length (chunked), the limit holds while streaming.
    let mut body = Vec::new();
    for _ in 0..20 {
        body.extend_from_slice(format!("{:x}\r\n", 64 * 1024).as_bytes());
        body.extend_from_slice(&vec![b'y'; 64 * 1024]);
        body.extend_from_slice(b"\r\n");
    }
    body.extend_from_slice(b"0\r\n\r\n");
    let head = format!(
        "POST /api/files?channel={ch} HTTP/1.1\r\nHost: {}\r\nConnection: close\r\nAuthorization: Bearer {ta}\r\n\
         X-File-Name: big\r\nTransfer-Encoding: chunked\r\n\r\n",
        s.addr
    );
    assert_eq!(raw(&s.addr, &head, &body).await.status, 413);
    assert_eq!(
        upload(&s.addr, &ta, ch, "empty", "text/plain", b"")
            .await
            .status,
        400
    );
    assert!(stored_files(&s.dir).is_empty(), "nothing left behind");
    assert_eq!(std::fs::read_dir(s.dir.join("tmp")).unwrap().count(), 0);

    // Cross-site, or without the custom header (a plain HTML form): refused.
    let head = format!(
        "POST /api/files?channel={ch} HTTP/1.1\r\nHost: {}\r\nConnection: close\r\nAuthorization: Bearer {ta}\r\n\
         Origin: https://evil.example\r\nX-File-Name: x\r\nContent-Length: 1\r\n\r\n",
        s.addr
    );
    assert_eq!(raw(&s.addr, &head, b"x").await.status, 403);
    let head = format!(
        "POST /api/files?channel={ch} HTTP/1.1\r\nHost: {}\r\nConnection: close\r\nAuthorization: Bearer {ta}\r\n\
         Content-Length: 1\r\n\r\n",
        s.addr
    );
    assert_eq!(raw(&s.addr, &head, b"x").await.status, 400);
    assert_eq!(
        upload(&s.addr, "nope", ch, "x", "text/plain", b"x")
            .await
            .status,
        401
    );
    assert_eq!(
        upload(&s.addr, &ta, 999, "x", "text/plain", b"x")
            .await
            .status,
        404
    );
    // More than ten files on one message.
    let mut ids = Vec::new();
    for i in 0..11 {
        ids.push(
            upload(&s.addr, &ta, ch, &format!("f{i}"), "text/plain", b"x")
                .await
                .json()["id"]
                .clone(),
        );
    }
    let r = post_json(
        &s.addr,
        &ta,
        "/api/messages",
        &json!({"channel_id": ch, "body": "many", "file_ids": ids}),
    )
    .await;
    assert_eq!(r.status, 400);
    // A file uploaded for one channel cannot be posted in another.
    let other = post_json(&s.addr, &ta, "/api/channels", &json!({"name": "other"}))
        .await
        .json()["id"]
        .as_i64()
        .unwrap();
    let r = post_json(
        &s.addr,
        &ta,
        "/api/messages",
        &json!({"channel_id": other, "body": "x", "file_ids": [ids[0]]}),
    )
    .await;
    assert_eq!(r.status, 400);
    // Unattached uploads are pruned; attached ones stay.
    let r = post_json(
        &s.addr,
        &ta,
        "/api/messages",
        &json!({"channel_id": ch, "body": "one", "file_ids": [ids[0]]}),
    )
    .await;
    assert_eq!(r.status, 201);
    assert_eq!(stored_files(&s.dir).len(), 11);
    assert_eq!(s.store.prune_pending_files(-1).unwrap(), 10);
    assert_eq!(stored_files(&s.dir).len(), 1);
    assert_eq!(
        get(&s.addr, &ta, &format!("/api/files/{}", ids[0]))
            .await
            .status,
        200
    );
}

#[tokio::test]
async fn without_storage_uploads_are_refused() {
    let s = start("none", false).await;
    let (ta, _) = login(&s.addr, &s.store, "ana", Role::Member).await;
    let ch = post_json(&s.addr, &ta, "/api/channels", &json!({"name": "team"}))
        .await
        .json()["id"]
        .as_i64()
        .unwrap();
    assert_eq!(
        upload(&s.addr, &ta, ch, "x", "text/plain", b"x")
            .await
            .status,
        503
    );
}

// ---- peer to peer: the server only passes signals ----

type Ws = tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<TcpStream>>;

async fn ws(addr: &str, token: &str) -> Ws {
    use tokio_tungstenite::tungstenite::client::IntoClientRequest;
    let mut req = format!("ws://{addr}/api/ws").into_client_request().unwrap();
    req.headers_mut()
        .insert("authorization", format!("Bearer {token}").parse().unwrap());
    let (mut w, _) = tokio_tungstenite::connect_async(req).await.unwrap();
    assert_eq!(next_frame(&mut w, "hello").await.unwrap()["type"], "hello");
    w
}

/// The next text frame of `kind` ("type"), skipping others, within 2 s.
async fn next_frame(w: &mut Ws, kind: &str) -> Option<Value> {
    use futures_util::StreamExt;
    loop {
        match tokio::time::timeout(std::time::Duration::from_secs(2), w.next()).await {
            Ok(Some(Ok(tokio_tungstenite::tungstenite::Message::Text(t)))) => {
                let v: Value = serde_json::from_str(&t).unwrap();
                if v["type"] == kind {
                    return Some(v);
                }
            }
            Ok(Some(Ok(_))) => continue,
            _ => return None,
        }
    }
}

#[tokio::test]
async fn peer_to_peer_files_pass_signals_only_between_allowed_people() {
    // No file storage at all: direct files still work.
    let s = start("p2p", false).await;
    let (ta, aid) = login(&s.addr, &s.store, "ana", Role::Member).await;
    let (tb, bid) = login(&s.addr, &s.store, "ben", Role::Member).await;
    let (tc, cid) = login(&s.addr, &s.store, "cat", Role::Member).await;
    let ch = post_json(
        &s.addr,
        &ta,
        "/api/channels",
        &json!({"name": "team", "private": true}),
    )
    .await
    .json()["id"]
        .as_i64()
        .unwrap();
    post_json(
        &s.addr,
        &ta,
        &format!("/api/channels/{ch}/members"),
        &json!({"user_id": bid}),
    )
    .await;

    let offer = |size: i64| {
        let (a, t) = (s.addr.clone(), ta.clone());
        async move {
            post_json(
                &a,
                &t,
                "/api/files/offer",
                &json!({"channel_id": ch, "name": "영상.mp4", "size": size, "type": "video/mp4"}),
            )
            .await
        }
    };
    assert_eq!(offer(0).await.status, 400);
    assert_eq!(offer(5 * 1024 * 1024 * 1024).await.status, 400);
    let r = offer(3_000_000_000).await;
    assert_eq!(
        r.status, 201,
        "large files are fine: the bytes never come here"
    );
    let f = r.json();
    assert_eq!(f["storage"], "p2p");
    let fid = f["id"].as_i64().unwrap();
    let r = post_json(
        &s.addr,
        &ta,
        "/api/messages",
        &json!({"channel_id": ch, "body": "", "file_ids": [fid]}),
    )
    .await;
    assert_eq!(r.status, 201);
    assert_eq!(r.json()["files"][0]["uploader"], aid);
    // Nothing to download from the server.
    assert_eq!(
        get(&s.addr, &tb, &format!("/api/files/{fid}")).await.status,
        404
    );

    let signal = |t: String, to: i64, data: Value| {
        let a = s.addr.clone();
        async move {
            post_json(
                &a,
                &t,
                &format!("/api/files/{fid}/signal"),
                &json!({"to": to, "data": data}),
            )
            .await
        }
    };
    // Sender offline: nobody takes it.
    let r = signal(tb.clone(), aid, json!({"kind": "offer"})).await;
    assert_eq!((r.status, r.json()["delivered"].as_i64()), (200, Some(0)));

    let mut wa = ws(&s.addr, &ta).await;
    let mut wb = ws(&s.addr, &tb).await;
    let r = signal(tb.clone(), aid, json!({"kind": "offer", "sdp": "v=0..."})).await;
    assert_eq!(r.json()["delivered"], 1);
    let got = next_frame(&mut wa, "signal").await.unwrap();
    assert_eq!(
        got,
        json!({"type": "signal", "file_id": fid, "from": bid, "data": {"kind": "offer", "sdp": "v=0..."}})
    );
    let r = signal(ta.clone(), bid, json!({"kind": "answer"})).await;
    assert_eq!(r.json()["delivered"], 1);
    assert_eq!(
        next_frame(&mut wb, "signal").await.unwrap()["data"]["kind"],
        "answer"
    );

    // Who may signal whom.
    assert_eq!(
        signal(tc.clone(), aid, json!({})).await.status,
        404,
        "outsider cannot see the file"
    );
    assert_eq!(
        signal(tb.clone(), cid, json!({})).await.status,
        403,
        "a reader may only reach the sender"
    );
    assert_eq!(
        signal(ta.clone(), cid, json!({})).await.status,
        404,
        "the sender cannot reach a non-reader"
    );
    assert_eq!(signal(ta.clone(), aid, json!({})).await.status, 400);
    let big = "x".repeat(17 * 1024);
    let r = post_json(
        &s.addr,
        &tb,
        &format!("/api/files/{fid}/signal"),
        &json!({"to": aid, "data": big}),
    )
    .await;
    assert_eq!(r.status, 413);

    // Signals never enter the event log (they carry network addresses).
    let ana = s.store.user(aid).unwrap();
    let log = serde_json::to_string(&s.store.events_since(&ana, 0, 10_000).unwrap()).unwrap();
    assert!(!log.contains("v=0..."));

    // Once the message is deleted, the file is gone for signalling too.
    let mid = s.store.messages(&ana, ch, None, 10).unwrap()[0]["id"]
        .as_i64()
        .unwrap();
    post_json(
        &s.addr,
        &ta,
        &format!("/api/messages/{mid}/delete"),
        &json!({}),
    )
    .await;
    assert_eq!(signal(tb.clone(), aid, json!({})).await.status, 404);
}

async fn upload_thumb(addr: &str, token: &str, path: &str, ctype: &str, data: &[u8]) -> Reply {
    let head = format!(
        "POST {path} HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n\
         Authorization: Bearer {token}\r\nContent-Type: {ctype}\r\nContent-Length: {}\r\n\r\n",
        data.len()
    );
    raw(addr, &head, data).await
}

#[tokio::test]
async fn picture_previews_from_the_uploader_only() {
    let s = start("thumbs", true).await;
    let (ta, _) = login(&s.addr, &s.store, "ana", Role::Member).await;
    let (tb, bid) = login(&s.addr, &s.store, "ben", Role::Member).await;
    let (tc, _) = login(&s.addr, &s.store, "cat", Role::Member).await;
    let ch = post_json(
        &s.addr,
        &ta,
        "/api/channels",
        &json!({"name": "team", "private": true}),
    )
    .await
    .json()["id"]
        .as_i64()
        .unwrap();
    post_json(
        &s.addr,
        &ta,
        &format!("/api/channels/{ch}/members"),
        &json!({"user_id": bid}),
    )
    .await;
    let pic = upload(&s.addr, &ta, ch, "a.jpg", "image/jpeg", &[1u8; 5000])
        .await
        .json();
    let fid = pic["id"].as_i64().unwrap();
    assert!(pic.get("thumb").is_none());
    let path = format!("/api/thumbs/{fid}?w=4000&h=3000");
    let small = b"RIFF....WEBPVP8 tiny";

    // Refused: someone else, bad type, no size, too large, a non-picture.
    assert_eq!(
        upload_thumb(&s.addr, &tb, &path, "image/webp", small)
            .await
            .status,
        404
    );
    assert_eq!(
        upload_thumb(&s.addr, &ta, &path, "image/svg+xml", small)
            .await
            .status,
        400
    );
    assert_eq!(
        upload_thumb(&s.addr, &ta, &path, "image/gif", small)
            .await
            .status,
        400
    );
    let no_size = format!("/api/thumbs/{fid}?w=4000");
    assert_eq!(
        upload_thumb(&s.addr, &ta, &no_size, "image/webp", small)
            .await
            .status,
        400
    );
    let huge = format!("/api/thumbs/{fid}?w=0&h=3000");
    assert_eq!(
        upload_thumb(&s.addr, &ta, &huge, "image/webp", small)
            .await
            .status,
        400
    );
    let big = vec![0u8; tebektalk::files::MAX_THUMB as usize + 1];
    assert_eq!(
        upload_thumb(&s.addr, &ta, &path, "image/webp", &big)
            .await
            .status,
        413
    );
    let doc = upload(&s.addr, &ta, ch, "a.txt", "text/plain", b"hello")
        .await
        .json();
    let doc_path = format!("/api/thumbs/{}?w=10&h=10", doc["id"]);
    assert_eq!(
        upload_thumb(&s.addr, &ta, &doc_path, "image/webp", small)
            .await
            .status,
        400
    );
    let gif = upload(&s.addr, &ta, ch, "a.gif", "image/gif", b"GIF89a")
        .await
        .json();
    let gif_path = format!("/api/thumbs/{}?w=10&h=10", gif["id"]);
    assert_eq!(
        upload_thumb(&s.addr, &ta, &gif_path, "image/webp", small)
            .await
            .status,
        400
    );
    // Only the pictures and the text file are on disk: refused previews are gone.
    assert_eq!(stored_files(&s.dir).len(), 3);

    let r = upload_thumb(&s.addr, &ta, &path, "image/webp", small).await;
    assert_eq!(r.status, 201, "{}", String::from_utf8_lossy(&r.body));
    let f = r.json();
    assert_eq!(
        (f["thumb"].clone(), f["w"].clone(), f["h"].clone()),
        (json!(true), json!(4000), json!(3000))
    );
    // One per picture.
    assert_eq!(
        upload_thumb(&s.addr, &ta, &path, "image/webp", small)
            .await
            .status,
        409
    );
    assert_eq!(stored_files(&s.dir).len(), 4);

    // Before posting: only the uploader sees it.
    let r = get(&s.addr, &ta, &format!("/api/thumbs/{fid}")).await;
    assert_eq!(r.status, 200);
    assert_eq!(r.body, small);
    assert_eq!(
        get(&s.addr, &tb, &format!("/api/thumbs/{fid}"))
            .await
            .status,
        404
    );

    let m = post_json(
        &s.addr,
        &ta,
        "/api/messages",
        &json!({"channel_id": ch, "body": "", "file_ids": [fid]}),
    )
    .await
    .json();
    assert_eq!(m["files"][0]["thumb"], true);
    assert_eq!(m["files"][0]["w"], 4000);
    let mid = m["id"].as_i64().unwrap();
    // Posted: no more changes.
    assert_eq!(
        upload_thumb(&s.addr, &ta, &path, "image/webp", small)
            .await
            .status,
        404
    );

    let r = get(&s.addr, &tb, &format!("/api/thumbs/{fid}")).await;
    assert_eq!(r.status, 200);
    assert_eq!(r.body, small);
    assert_eq!(r.header("content-type").as_deref(), Some("image/webp"));
    let h = head(&s.addr, &tb, &format!("/api/thumbs/{fid}"), "").await;
    assert_eq!(h.status, 200);
    assert!(h.body.is_empty());
    assert_eq!(h.header("content-length"), Some(small.len().to_string()));
    assert_eq!(
        r.header("x-content-type-options").as_deref(),
        Some("nosniff")
    );
    assert!(
        r.header("content-security-policy")
            .unwrap()
            .contains("sandbox")
    );
    assert_eq!(
        get(&s.addr, &tc, &format!("/api/thumbs/{fid}"))
            .await
            .status,
        404
    );
    // Pictures without a preview have none to serve.
    assert_eq!(
        get(&s.addr, &ta, &format!("/api/thumbs/{}", gif["id"]))
            .await
            .status,
        404
    );

    // Deleting the message removes picture and preview.
    let r = post_json(
        &s.addr,
        &ta,
        &format!("/api/messages/{mid}/delete"),
        &json!({}),
    )
    .await;
    assert_eq!(r.status, 200);
    assert_eq!(
        get(&s.addr, &ta, &format!("/api/thumbs/{fid}"))
            .await
            .status,
        404
    );
    assert_eq!(stored_files(&s.dir).len(), 2);
    // Unposted uploads with previews are pruned with them.
    let p2 = upload(&s.addr, &ta, ch, "b.png", "image/png", &[2u8; 100])
        .await
        .json();
    let r = upload_thumb(
        &s.addr,
        &ta,
        &format!("/api/thumbs/{}?w=9&h=9", p2["id"]),
        "image/png",
        small,
    )
    .await;
    assert_eq!(r.status, 201);
    assert_eq!(stored_files(&s.dir).len(), 4);
    assert_eq!(s.store.prune_pending_files(-1).unwrap(), 3);
    assert!(stored_files(&s.dir).is_empty());
}

async fn head(addr: &str, token: &str, path: &str, extra: &str) -> Reply {
    let head = format!(
        "HEAD {path} HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\nAuthorization: Bearer {token}\r\n{extra}\r\n"
    );
    raw(addr, &head, b"").await
}

#[tokio::test]
async fn head_is_get_without_the_body() {
    let s = start("head", true).await;
    let (ta, _) = login(&s.addr, &s.store, "ana", Role::Member).await;
    let ch = post_json(&s.addr, &ta, "/api/channels", &json!({"name": "team"}))
        .await
        .json()["id"]
        .as_i64()
        .unwrap();
    let data = vec![7u8; 5000];
    let id = upload(&s.addr, &ta, ch, "a.bin", "application/octet-stream", &data)
        .await
        .json()["id"]
        .as_i64()
        .unwrap();
    let file = format!("/api/files/{id}");
    for path in ["/", "/app.js", "/icons/icon-192.png", file.as_str()] {
        let g = get(&s.addr, &ta, path).await;
        let h = head(&s.addr, &ta, path, "").await;
        assert_eq!(g.status, 200, "{path}");
        assert_eq!(h.status, 200, "{path}");
        assert!(h.body.is_empty(), "{path}");
        assert_eq!(
            h.header("content-length"),
            Some(g.body.len().to_string()),
            "{path}"
        );
        assert_eq!(h.header("content-type"), g.header("content-type"), "{path}");
    }
    let r = head(&s.addr, &ta, &file, "Range: bytes=10-19\r\n").await;
    assert_eq!(r.status, 206);
    assert!(r.body.is_empty());
    assert_eq!(r.header("content-length").as_deref(), Some("10"));
    // Still only for those who may read it, and not for the API at large.
    assert_eq!(head(&s.addr, "nope", &file, "").await.status, 401);
    assert_ne!(head(&s.addr, &ta, "/api/state", "").await.status, 200);
}

#[tokio::test]
async fn web_files_are_revalidated_and_compressed() {
    let s = start("webgz", false).await;
    let plain = get_range(&s.addr, "", "/app.js", "").await;
    assert_eq!(plain.status, 200);
    assert_eq!(plain.header("content-encoding"), None);
    let tag = plain.header("etag").unwrap();
    assert!(tag.starts_with('"') && !tag.ends_with("-gz\""), "{tag}");

    let gz = get_range(&s.addr, "", "/app.js", "Accept-Encoding: gzip, br\r\n").await;
    assert_eq!(gz.status, 200);
    assert_eq!(gz.header("content-encoding").as_deref(), Some("gzip"));
    assert_eq!(gz.header("vary").as_deref(), Some("Accept-Encoding"));
    assert_eq!(gz.header("content-type"), plain.header("content-type"));
    assert!(gz.header("content-security-policy").is_some());
    let n = gz.body.len();
    assert!(n * 2 < plain.body.len(), "{n} of {}", plain.body.len());
    let inflated = miniz_oxide::inflate::decompress_to_vec(&gz.body[10..n - 8]).unwrap();
    assert_eq!(inflated, plain.body);
    let gz_tag = gz.header("etag").unwrap();
    assert_eq!(gz_tag, format!("{}-gz\"", &tag[..tag.len() - 1]));
    // HEAD tells the size of what GET would send.
    let h = head(&s.addr, "", "/app.js", "Accept-Encoding: gzip\r\n").await;
    assert_eq!(h.header("content-length"), Some(n.to_string()));

    // Either copy's tag means the client has the file.
    for (t, enc) in [
        (&tag, ""),
        (&gz_tag, "Accept-Encoding: gzip\r\n"),
        (&gz_tag, ""),
    ] {
        let r = get_range(
            &s.addr,
            "",
            "/app.js",
            &format!("If-None-Match: {t}\r\n{enc}"),
        )
        .await;
        assert_eq!(r.status, 304, "{t} {enc}");
        assert!(r.body.is_empty());
        assert!(r.header("etag").is_some());
    }
    let r = get_range(&s.addr, "", "/app.js", "If-None-Match: \"other\"\r\n").await;
    assert_eq!(r.status, 200);
    // A different file has a different tag.
    let css = get_range(&s.addr, "", "/app.css", "").await;
    assert_ne!(css.header("etag"), Some(tag.clone()));
    let r = get_range(
        &s.addr,
        "",
        "/app.css",
        &format!("If-None-Match: {tag}\r\n"),
    )
    .await;
    assert_eq!(r.status, 200);
    // Refused or tiny: as is.
    let r = get_range(&s.addr, "", "/app.js", "Accept-Encoding: gzip;q=0\r\n").await;
    assert_eq!(r.header("content-encoding"), None);
    assert_eq!(r.body, plain.body);
}
