//! Files in an S3-compatible bucket, against a real Girnel server
//! (https://github.com/EchoNull0/girnel). Set TEBEKTALK_TEST_GIRNEL to its
//! binary; without it the test says so and passes.

use serde_json::{Value, json};
use std::sync::Arc;
use tebektalk::files::Files;
use tebektalk::s3::{Bucket, GetError, Signer};
use tebektalk::store::{Role, Store};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

const ACCESS: &str = "tebektalk-test";
const SECRET: &str = "tebektalk-test-secret-0123456789";

struct Girnel {
    child: std::process::Child,
    addr: String,
}

impl Drop for Girnel {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

async fn girnel(bin: &str) -> Girnel {
    let dir = std::env::temp_dir().join(format!("tebektalk-girnel-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let port = std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let addr = format!("127.0.0.1:{port}");
    let child = std::process::Command::new(bin)
        .args(["serve", dir.to_str().unwrap(), "--listen", &addr])
        .env("GIRNEL_ACCESS_KEY", ACCESS)
        .env("GIRNEL_SECRET_KEY", SECRET)
        .spawn()
        .expect("start girnel");
    let g = Girnel { child, addr };
    for _ in 0..100 {
        if TcpStream::connect(&g.addr).await.is_ok() {
            return g;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    panic!("girnel did not start");
}

/// `PUT /BUCKET`, signed: the bucket API of Tebektalk has no such call.
async fn create_bucket(addr: &str, name: &str) {
    let empty = "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855";
    let date = tebektalk::s3::amz_date(tebektalk::util::now());
    let signer = Signer {
        region: "us-east-1".into(),
        access_key: ACCESS.into(),
        secret_key: SECRET.into(),
    };
    let path = format!("/{name}");
    let auth = signer.authorization(
        "PUT",
        &path,
        &[
            ("host", addr.to_string()),
            ("x-amz-content-sha256", empty.into()),
            ("x-amz-date", date.clone()),
        ],
        empty,
        &date,
    );
    let head = format!(
        "PUT {path} HTTP/1.1\r\nHost: {addr}\r\nx-amz-content-sha256: {empty}\r\n\
         x-amz-date: {date}\r\nAuthorization: {auth}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
    );
    let r = raw(addr, &head, b"").await;
    assert_eq!(r.status, 200, "{}", String::from_utf8_lossy(&r.body));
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

async fn request(
    addr: &str,
    token: &str,
    method: &str,
    path: &str,
    extra: &str,
    body: &[u8],
) -> Reply {
    let head = format!(
        "{method} {path} HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\nAuthorization: Bearer {token}\r\n\
         {extra}Content-Length: {}\r\n\r\n",
        body.len()
    );
    raw(addr, &head, body).await
}

async fn post_json(addr: &str, token: &str, path: &str, body: &Value) -> Reply {
    request(
        addr,
        token,
        "POST",
        path,
        "Content-Type: application/json\r\n",
        body.to_string().as_bytes(),
    )
    .await
}

async fn login(addr: &str, store: &Store, name: &str) -> String {
    let hash = tebektalk::auth::hash_password("password-123").unwrap();
    store.create_user(name, "", &hash, Role::Member).unwrap();
    let r = post_json(
        addr,
        "",
        "/api/login",
        &json!({"name": name, "password": "password-123"}),
    )
    .await;
    r.json()["token"].as_str().unwrap().to_string()
}

async fn gone(bucket: &Bucket, key: &str) -> bool {
    for _ in 0..100 {
        if bucket.get_all(key, 1 << 20).await == Err(GetError::NotFound) {
            return true;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    false
}

#[tokio::test]
async fn files_live_in_the_bucket() {
    let Ok(bin) = std::env::var("TEBEKTALK_TEST_GIRNEL") else {
        eprintln!("skipped: set TEBEKTALK_TEST_GIRNEL to a girnel binary");
        return;
    };
    let g = girnel(&bin).await;
    create_bucket(&g.addr, "chat").await;
    let url = format!("http://{}/chat/files", g.addr);

    // Wrong keys or a missing bucket are found at start.
    let wrong = Bucket::new(&url, "us-east-1", ACCESS, "not-the-secret").unwrap();
    let e = wrong.check().await.unwrap_err();
    assert!(e.contains("403"), "{e}");
    let missing = Bucket::new(
        &format!("http://{}/nobucket", g.addr),
        "us-east-1",
        ACCESS,
        SECRET,
    )
    .unwrap();
    assert!(missing.check().await.unwrap_err().contains("404"));
    let bucket = Bucket::new(&url, "us-east-1", ACCESS, SECRET).unwrap();
    bucket.check().await.unwrap();

    let dir = std::env::temp_dir().join(format!("tebektalk-s3-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let db = dir.join("t.db");
    let store = Arc::new(Store::open(&db).unwrap());
    let key_of = |id: i64, col: &str| -> String {
        rusqlite::Connection::open(&db)
            .unwrap()
            .query_row(
                &format!("SELECT {col} FROM files WHERE id = ?1"),
                [id],
                |r| r.get(0),
            )
            .unwrap()
    };
    let fdir = dir.join("files");
    store.set_files(Files::with_bucket(&fdir, 1024 * 1024, bucket.clone()).unwrap());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap().to_string();
    tokio::spawn(tebektalk::server::serve(
        listener,
        tebektalk::server::App::new(store.clone()),
    ));
    let ta = login(&addr, &store, "ana").await;
    let ch = post_json(&addr, &ta, "/api/channels", &json!({"name": "team"}))
        .await
        .json()["id"]
        .as_i64()
        .unwrap();

    // Larger than one 64 KB chunk.
    let data: Vec<u8> = (0..200_000u32).map(|i| (i * 7 % 251) as u8).collect();
    let r = request(
        &addr,
        &ta,
        "POST",
        &format!("/api/files?channel={ch}"),
        "Content-Type: image/png\r\nX-File-Name: a.png\r\n",
        &data,
    )
    .await;
    assert_eq!(r.status, 201, "{}", String::from_utf8_lossy(&r.body));
    let id = r.json()["id"].as_i64().unwrap();
    let key = key_of(id, "key");
    // Nothing stays on local disk.
    let local: Vec<_> = std::fs::read_dir(&fdir)
        .unwrap()
        .flatten()
        .filter(|e| e.file_name() != "tmp")
        .collect();
    assert!(local.is_empty(), "{local:?}");
    assert_eq!(std::fs::read_dir(fdir.join("tmp")).unwrap().count(), 0);
    assert_eq!(bucket.get_all(&key, 1 << 20).await.unwrap(), data);

    let path = format!("/api/files/{id}");
    let whole = request(&addr, &ta, "GET", &path, "", b"").await;
    assert_eq!(whole.status, 200);
    assert_eq!(whole.body, data);
    for (h, a, b) in [
        ("bytes=0-0", 0, 0),
        ("bytes=65530-70000", 65530, 70000),
        ("bytes=-10", 199_990, 199_999),
        ("bytes=199000-", 199_000, 199_999),
    ] {
        let r = request(&addr, &ta, "GET", &path, &format!("Range: {h}\r\n"), b"").await;
        assert_eq!(r.status, 206, "{h}");
        assert_eq!(r.body, data[a..=b], "{h}");
        assert_eq!(
            r.header("content-range"),
            Some(format!("bytes {a}-{b}/200000")),
            "{h}"
        );
    }
    let r = request(&addr, &ta, "GET", &path, "Range: bytes=200000-\r\n", b"").await;
    assert_eq!(r.status, 416);

    // A preview goes to the bucket too.
    let thumb = b"\x89PNG small preview".to_vec();
    let r = request(
        &addr,
        &ta,
        "POST",
        &format!("/api/thumbs/{id}?w=64&h=48"),
        "Content-Type: image/png\r\n",
        &thumb,
    )
    .await;
    assert_eq!(r.status, 201, "{}", String::from_utf8_lossy(&r.body));
    let r = request(&addr, &ta, "GET", &format!("/api/thumbs/{id}"), "", b"").await;
    assert_eq!(r.status, 200);
    assert_eq!(r.body, thumb);
    let thumb_key = key_of(id, "thumb_key");

    // Posting and deleting the message removes both objects.
    let mid = post_json(
        &addr,
        &ta,
        "/api/messages",
        &json!({"channel_id": ch, "body": "", "file_ids": [id]}),
    )
    .await
    .json()["id"]
        .as_i64()
        .unwrap();
    let r = post_json(
        &addr,
        &ta,
        &format!("/api/messages/{mid}/delete"),
        &json!({}),
    )
    .await;
    assert_eq!(r.status, 200);
    assert!(gone(&bucket, &key).await, "file object deleted");
    assert!(gone(&bucket, &thumb_key).await, "preview object deleted");
    assert_eq!(request(&addr, &ta, "GET", &path, "", b"").await.status, 404);

    // An object lost from the bucket is a 404, not a hang or a short file.
    let r = request(
        &addr,
        &ta,
        "POST",
        &format!("/api/files?channel={ch}"),
        "Content-Type: text/plain\r\nX-File-Name: b.txt\r\n",
        b"hello",
    )
    .await;
    let id = r.json()["id"].as_i64().unwrap();
    let key = key_of(id, "key");
    bucket.delete(&key).await.unwrap();
    let r = request(&addr, &ta, "GET", &format!("/api/files/{id}"), "", b"").await;
    assert_eq!(r.status, 404);
    drop(g);
    // The bucket gone: a clear error, not a hang.
    let r = request(&addr, &ta, "GET", &format!("/api/files/{id}"), "", b"").await;
    assert_eq!(r.status, 502);
}
