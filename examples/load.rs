//! Load measurement: many people connected at once, messages posted over HTTP,
//! delivery over the WebSocket event stream. The server runs in this process
//! on a real database file (WAL), so numbers include SQLite but share the CPU
//! with the simulated clients.
//!
//! usage: cargo run --release --example load -- DIR [users] [messages] [rate/s] [history]
//!   DIR      empty directory for the database (removed and recreated)
//!   users    connected people (default 1000), all in #general, each also in
//!            5 of 50 team channels
//!   messages posted during the run (default 2000), 20% to #general
//!   rate     messages per second (default 50)
//!   history  messages written before the run, spread over the channels
//!            (default 0); measures sign-in state and history reads on a big log
//!
//! Reports: post latency (HTTP round trip), delivery latency (post sent →
//! event received, per recipient), deliveries expected vs received, and the
//! time of state / history / unread reads with the given history.

use futures_util::StreamExt;
use serde_json::{Value, json};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tebektalk::store::{Role, Store, User};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;

const TEAMS: usize = 50;
const TEAMS_EACH: usize = 5;

fn arg(i: usize, default: usize) -> usize {
    std::env::args()
        .nth(i)
        .map(|s| s.parse().expect("number"))
        .unwrap_or(default)
}

/// Small deterministic generator (no extra dependency).
struct Rng(u64);
impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
    fn below(&mut self, n: usize) -> usize {
        (self.next() % n as u64) as usize
    }
}

async fn http(
    addr: &str,
    method: &str,
    path: &str,
    token: &str,
    body: Option<&Value>,
) -> (u16, Value) {
    let mut s = TcpStream::connect(addr).await.unwrap();
    let body = body.map(|b| b.to_string()).unwrap_or_default();
    let req = format!(
        "{method} {path} HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\nAuthorization: Bearer {token}\r\n\
         Content-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
        body.len()
    );
    s.write_all(req.as_bytes()).await.unwrap();
    let mut out = Vec::new();
    s.read_to_end(&mut out).await.unwrap();
    let text = String::from_utf8_lossy(&out);
    let status = text[9..12].parse().unwrap();
    let body = text.split_once("\r\n\r\n").map(|x| x.1).unwrap_or("");
    (status, serde_json::from_str(body).unwrap_or(Value::Null))
}

fn pct(v: &mut [u64], p: f64) -> f64 {
    if v.is_empty() {
        return 0.0;
    }
    v.sort_unstable();
    let i = ((v.len() as f64 - 1.0) * p).round() as usize;
    v[i] as f64 / 1000.0
}

fn timed<T>(label: &str, n: usize, mut f: impl FnMut(usize) -> T) {
    let mut v = Vec::with_capacity(n);
    for i in 0..n {
        let t = Instant::now();
        std::hint::black_box(f(i));
        let us = t.elapsed().as_micros() as u64;
        if std::env::var_os("LOAD_TRACE").is_some() && us > 100_000 {
            eprintln!("{label} #{i}: {} ms", us / 1000);
        }
        v.push(us);
    }
    println!(
        "{label}: p50 {:.1} ms, p99 {:.1} ms, max {:.1} ms (n={n})",
        pct(&mut v, 0.5),
        pct(&mut v, 0.99),
        pct(&mut v, 1.0)
    );
}

#[tokio::main]
async fn main() {
    let dir = std::path::PathBuf::from(
        std::env::args()
            .nth(1)
            .expect("usage: load DIR [users] [messages] [rate] [history]"),
    );
    let (users_n, msgs, rate, history) = (arg(2, 1000), arg(3, 2000), arg(4, 50), arg(5, 0));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let store = Arc::new(Store::open(&dir.join("tebektalk.db")).unwrap());

    // People, sessions, channels.
    let t = Instant::now();
    let hash = tebektalk::auth::hash_password("password-123").unwrap();
    let admin = store.create_user("admin", "", &hash, Role::Admin).unwrap();
    let general = store.create_channel(&admin, "general", false).unwrap()["id"]
        .as_i64()
        .unwrap();
    let teams: Vec<i64> = (0..TEAMS)
        .map(|i| {
            store
                .create_channel(&admin, &format!("team-{i}"), false)
                .unwrap()["id"]
                .as_i64()
                .unwrap()
        })
        .collect();
    let mut rng = Rng(0x9e3779b97f4a7c15);
    let mut people: Vec<(User, String)> = Vec::new();
    let mut members: Vec<Vec<usize>> = vec![Vec::new(); TEAMS]; // team -> people
    for i in 0..users_n {
        let u = store
            .create_user(&format!("user{i}"), "", &hash, Role::Member)
            .unwrap();
        store.add_member(&admin, general, u.id).unwrap();
        let mut mine = Vec::new();
        while mine.len() < TEAMS_EACH.min(TEAMS) {
            let k = rng.below(TEAMS);
            if !mine.contains(&k) {
                mine.push(k);
            }
        }
        for &k in &mine {
            store.add_member(&admin, teams[k], u.id).unwrap();
            members[k].push(i);
        }
        let tok = store.create_session(u.id).unwrap();
        people.push((u, tok));
    }
    println!(
        "setup: {users_n} people, {} channels in {:.1}s",
        TEAMS + 1,
        t.elapsed().as_secs_f64()
    );

    // History written straight through the store (same code path as the API).
    if history > 0 {
        let t = Instant::now();
        for i in 0..history {
            let (ch, who) = if i % 5 == 0 {
                (general, rng.below(users_n))
            } else {
                let k = rng.below(TEAMS);
                if members[k].is_empty() {
                    continue;
                }
                (teams[k], members[k][rng.below(members[k].len())])
            };
            let body = format!("기록 메시지 {i} 회의 자료는 공유 폴더에 올려 두었습니다");
            store.post_message(&people[who].0, ch, &body, None).unwrap();
            // What the server's background upkeep does about once a second.
            if i % 50 == 49 {
                while store.search_merge_step(32).unwrap() {}
            }
        }
        println!(
            "history: {history} messages in {:.1}s",
            t.elapsed().as_secs_f64()
        );
        let u = &people[0].0;
        timed("state (sign-in: channels, unread, people)", 20, |_| {
            store.state(u).unwrap()
        });
        timed("history page (50 newest, #general)", 50, |_| {
            store.messages(u, general, None, 50).unwrap()
        });
        let tail = store.latest_seq();
        timed("events_since near the end (resume)", 50, |_| {
            store.events_since(u, tail - 100, 500).unwrap()
        });
        // Upkeep alongside, as in the server.
        let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let upkeep = {
            let (s, stop) = (store.clone(), stop.clone());
            std::thread::spawn(move || {
                while !stop.load(Ordering::Relaxed) {
                    loop {
                        let t = Instant::now();
                        let more = s.search_merge_step(32).unwrap();
                        if std::env::var_os("LOAD_TRACE").is_some()
                            && t.elapsed() > Duration::from_millis(50)
                        {
                            eprintln!("slow merge step: {} ms", t.elapsed().as_millis());
                        }
                        if !more {
                            break;
                        }
                    }
                    std::thread::sleep(Duration::from_secs(1));
                }
            })
        };
        timed("post to #general (store, no server)", 2000, |i| {
            store
                .post_message(u, general, &format!("측정 {i}"), None)
                .unwrap()
        });
        stop.store(true, Ordering::Relaxed);
        upkeep.join().unwrap();
    }

    // Server.
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap().to_string();
    tokio::spawn(tebektalk::server::serve(
        listener,
        tebektalk::server::App::new(store.clone()),
    ));

    // Everyone connects.
    let t0 = Instant::now();
    let lat: Arc<Mutex<Vec<u64>>> = Arc::new(Mutex::new(Vec::new()));
    let received = Arc::new(AtomicU64::new(0));
    let mut ready = Vec::new();
    for (_, tok) in &people {
        let mut req = format!("ws://{addr}/api/ws").into_client_request().unwrap();
        req.headers_mut()
            .insert("authorization", format!("Bearer {tok}").parse().unwrap());
        let (mut ws, _) = loop {
            match tokio_tungstenite::connect_async(req.clone()).await {
                Ok(x) => break x,
                Err(_) => tokio::time::sleep(Duration::from_millis(20)).await,
            }
        };
        let hello = ws.next().await.unwrap().unwrap();
        assert!(hello.to_text().unwrap().contains("hello"));
        let (lat, received) = (lat.clone(), received.clone());
        let (tx, rx) = tokio::sync::oneshot::channel::<()>();
        ready.push(tx);
        tokio::spawn(async move {
            let mut mine = Vec::new();
            let mut stop = rx;
            loop {
                tokio::select! {
                    m = ws.next() => match m {
                        Some(Ok(Message::Text(text))) => {
                            let v: Value = serde_json::from_str(&text).unwrap_or(Value::Null);
                            if v["kind"] == "message_posted" {
                                let body = v["data"]["body"].as_str().unwrap_or("");
                                if let Some(sent) = body.strip_prefix("t=").and_then(|s| s.split(' ').next()).and_then(|s| s.parse::<u64>().ok()) {
                                    let now = t0.elapsed().as_micros() as u64;
                                    mine.push(now.saturating_sub(sent));
                                    received.fetch_add(1, Ordering::Relaxed);
                                }
                            }
                        }
                        Some(Ok(_)) => {}
                        _ => { eprintln!("a stream ended early"); break; }
                    },
                    _ = &mut stop => break,
                }
            }
            lat.lock().unwrap().extend(mine);
        });
    }
    println!(
        "connect: {users_n} streams in {:.1}s",
        t0.elapsed().as_secs_f64()
    );

    // Post at a steady rate from random members.
    let mut expected = 0u64;
    let mut posts = Vec::new();
    let gap = Duration::from_secs_f64(1.0 / rate as f64);
    let start = Instant::now();
    for i in 0..msgs {
        let (ch, who, audience) = if i % 5 == 0 {
            (general, rng.below(users_n), users_n)
        } else {
            let k = rng.below(TEAMS);
            if members[k].is_empty() {
                continue;
            }
            (
                teams[k],
                members[k][rng.below(members[k].len())],
                members[k].len(),
            )
        };
        expected += audience as u64;
        let tok = people[who].1.clone();
        let addr = addr.clone();
        let sent = t0.elapsed().as_micros() as u64;
        posts.push(tokio::spawn(async move {
            let body = json!({"channel_id": ch, "body": format!("t={sent} 부하 측정 메시지 {i}"), "nonce": format!("n{i}")});
            let t = Instant::now();
            let (st, _) = http(&addr, "POST", "/api/messages", &tok, Some(&body)).await;
            assert_eq!(st, 201);
            let took = t.elapsed().as_micros() as u64;
            if std::env::var_os("LOAD_TRACE").is_some() && took > 200_000 {
                eprintln!("slow post at {:.1}s: {} ms", sent as f64 / 1e6, took / 1000);
            }
            took
        }));
        let next = start + gap * (i as u32 + 1);
        tokio::time::sleep_until(next.into()).await;
    }
    let mut post_lat = Vec::new();
    for p in posts {
        post_lat.push(p.await.unwrap());
    }
    let sending = start.elapsed().as_secs_f64();
    // Wait for delivery to finish (or stall).
    let mut last = 0;
    let mut quiet = 0;
    while received.load(Ordering::Relaxed) < expected && quiet < 50 {
        tokio::time::sleep(Duration::from_millis(100)).await;
        let now = received.load(Ordering::Relaxed);
        quiet = if now == last { quiet + 1 } else { 0 };
        last = now;
    }
    let drained = start.elapsed().as_secs_f64();
    for tx in ready {
        let _ = tx.send(());
    }
    tokio::time::sleep(Duration::from_millis(500)).await;
    let mut lat = lat.lock().unwrap().clone();
    println!(
        "posted {msgs} messages in {sending:.1}s ({:.0}/s), all delivered after {drained:.1}s",
        msgs as f64 / sending
    );
    println!(
        "post (HTTP): p50 {:.1} ms, p99 {:.1} ms",
        pct(&mut post_lat, 0.5),
        pct(&mut post_lat, 0.99)
    );
    println!(
        "delivery: {} of {expected} events; p50 {:.1} ms, p99 {:.1} ms, max {:.1} ms",
        lat.len(),
        pct(&mut lat, 0.5),
        pct(&mut lat, 0.99),
        pct(&mut lat, 1.0)
    );
}
