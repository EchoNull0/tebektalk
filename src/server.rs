//! HTTP and WebSocket layer (hyper + tokio-tungstenite).
//!
//! Commands are plain HTTP requests handled by `Api` on blocking threads.
//! `GET /api/ws?since=N` upgrades to a WebSocket that streams events after N.
//! A stream does not keep its own queue: it reads the next batch from the
//! event log whenever the log grows, so a slow client costs no memory beyond
//! one batch, and resuming after a disconnect uses the same code path.

use crate::api::{Api, Request, Response, query_param, same_origin, session_token};
use crate::store::{Store, User};
use futures_util::{SinkExt, StreamExt};
use http_body_util::{BodyExt, Full, Limited};
use hyper::body::{Bytes, Incoming};
use hyper::service::service_fn;
use hyper_util::rt::{TokioIo, TokioTimer};
use std::sync::Arc;
use std::time::Duration;
use tokio::net::TcpListener;
use tokio_tungstenite::WebSocketStream;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::handshake::derive_accept_key;
use tokio_tungstenite::tungstenite::protocol::{Role, WebSocketConfig};

const MAX_BODY: usize = 64 * 1024;
const BATCH: usize = 500;
const PING_EVERY: Duration = Duration::from_secs(30);
const SEND_TIMEOUT: Duration = Duration::from_secs(10);
const IDLE_LIMIT: Duration = Duration::from_secs(75);

pub struct App {
    pub api: Api,
}

impl App {
    pub fn new(store: Arc<Store>) -> Arc<App> {
        Arc::new(App {
            api: Api {
                store,
                limiter: crate::limit::Limiter::default(),
            },
        })
    }
    fn store(&self) -> &Arc<Store> {
        &self.api.store
    }
}

pub async fn serve(listener: TcpListener, app: Arc<App>) {
    let mut shutdown = Box::pin(tokio::signal::ctrl_c());
    loop {
        let (stream, peer) = tokio::select! {
            r = listener.accept() => match r { Ok(x) => x, Err(_) => continue },
            _ = &mut shutdown => return,
        };
        let app = app.clone();
        tokio::spawn(async move {
            let peer = peer.ip();
            let svc = service_fn(move |req| respond(app.clone(), req, peer));
            let mut http = hyper::server::conn::http1::Builder::new();
            http.timer(TokioTimer::new())
                .header_read_timeout(Duration::from_secs(10))
                .max_buf_size(64 * 1024);
            let _ = http
                .serve_connection(TokioIo::new(stream), svc)
                .with_upgrades()
                .await;
        });
    }
}

type HyperResponse = hyper::Response<Full<Bytes>>;

fn header(req: &hyper::Request<Incoming>, n: &str) -> Option<String> {
    req.headers()
        .get(n)
        .and_then(|v| v.to_str().ok())
        .map(str::to_string)
}

async fn respond(
    app: Arc<App>,
    req: hyper::Request<Incoming>,
    peer: std::net::IpAddr,
) -> Result<HyperResponse, std::convert::Infallible> {
    if req.uri().path() == "/api/ws" {
        return Ok(websocket(app, req).await);
    }
    let request_base = Request {
        method: req.method().to_string(),
        path: req.uri().path().to_string(),
        query: req.uri().query().unwrap_or("").to_string(),
        cookie: header(&req, "cookie"),
        authorization: header(&req, "authorization"),
        origin: header(&req, "origin"),
        host: header(&req, "host"),
        content_type: header(&req, "content-type"),
        body: String::new(),
        client_ip: peer,
    };
    if request_base.method == "GET"
        && let Some(r) = crate::web::asset(&request_base.path)
    {
        return Ok(build(r));
    }
    let body = match Limited::new(req.into_body(), MAX_BODY).collect().await {
        Ok(b) => b.to_bytes(),
        Err(_) => return Ok(build(Response::error(413, "request body too large"))),
    };
    let Ok(body) = String::from_utf8(body.to_vec()) else {
        return Ok(build(Response::error(400, "body is not UTF-8")));
    };
    let request = Request {
        body,
        ..request_base
    };
    let r = tokio::task::spawn_blocking(move || app.api.handle(&request)).await;
    Ok(match r {
        Ok(r) => build(r),
        Err(_) => build(Response::error(500, "internal error")),
    })
}

fn build(r: Response) -> HyperResponse {
    let mut b = hyper::Response::builder().status(r.status);
    for (k, v) in &r.headers {
        b = b.header(k, v);
    }
    b.body(Full::new(Bytes::from(r.body)))
        .unwrap_or_else(|_| hyper::Response::new(Full::new(Bytes::from("internal error"))))
}

async fn websocket(app: Arc<App>, mut req: hyper::Request<Incoming>) -> HyperResponse {
    let upgrade_ok = header(&req, "upgrade").is_some_and(|u| u.eq_ignore_ascii_case("websocket"))
        && header(&req, "connection").is_some_and(|c| {
            c.to_ascii_lowercase()
                .split(',')
                .any(|t| t.trim() == "upgrade")
        })
        && header(&req, "sec-websocket-version").as_deref() == Some("13")
        && req.method() == hyper::Method::GET;
    let Some(key) = header(&req, "sec-websocket-key").filter(|_| upgrade_ok) else {
        return build(Response::error(400, "WebSocket upgrade expected"));
    };
    // Cross-site WebSocket hijacking: the browser sends the session cookie
    // with any page's handshake, so the page must be ours.
    if !same_origin(
        header(&req, "origin").as_deref(),
        header(&req, "host").as_deref(),
    ) {
        return build(Response::error(403, "cross-origin request refused"));
    }
    let Some(token) = session_token(
        header(&req, "authorization").as_deref(),
        header(&req, "cookie").as_deref(),
    ) else {
        return build(Response::error(401, "sign in first"));
    };
    let store = app.store().clone();
    let t = token.clone();
    let user = match tokio::task::spawn_blocking(move || store.session_user(&t)).await {
        Ok(Ok(Some(u))) => u,
        _ => return build(Response::error(401, "sign in first")),
    };
    let query = req.uri().query().unwrap_or("").to_string();
    let since = match query_param(&query, "since") {
        Some(s) => match s.parse::<i64>() {
            Ok(n) if n >= 0 => Some(n),
            _ => return build(Response::error(400, "since: a non-negative number")),
        },
        None => None,
    };
    let upgrade = hyper::upgrade::on(&mut req);
    tokio::spawn(async move {
        let Ok(upgraded) = upgrade.await else { return };
        let mut cfg = WebSocketConfig::default();
        cfg.max_message_size = Some(64 * 1024);
        cfg.max_frame_size = Some(64 * 1024);
        let ws =
            WebSocketStream::from_raw_socket(TokioIo::new(upgraded), Role::Server, Some(cfg)).await;
        stream_events(app, ws, user, token, since).await;
    });
    hyper::Response::builder()
        .status(101)
        .header("upgrade", "websocket")
        .header("connection", "Upgrade")
        .header("sec-websocket-accept", derive_accept_key(key.as_bytes()))
        .body(Full::new(Bytes::new()))
        .unwrap()
}

async fn stream_events<S>(
    app: Arc<App>,
    mut ws: WebSocketStream<S>,
    user: User,
    token: String,
    since: Option<i64>,
) where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
{
    let store = app.store().clone();
    let mut rx = store.subscribe();
    rx.mark_changed();
    let mut cursor = since.unwrap_or_else(|| store.latest_seq());
    let hello = serde_json::json!({"type": "hello", "seq": cursor, "user_id": user.id});
    if send(&mut ws, hello.to_string()).await.is_err() {
        return;
    }
    let user = Arc::new(user);
    let mut ping = tokio::time::interval(PING_EVERY);
    ping.tick().await;
    let mut last_heard = tokio::time::Instant::now();
    loop {
        tokio::select! {
            changed = rx.changed() => {
                if changed.is_err() { return; }
                // Drain everything visible up to now, one batch at a time.
                loop {
                    let (s, u) = (store.clone(), user.clone());
                    let batch = tokio::task::spawn_blocking(move || s.events_since(&u, cursor, BATCH)).await;
                    let events = match batch {
                        Ok(Ok(ev)) => ev,
                        Ok(Err(_resync)) => {
                            let _ = send(&mut ws, r#"{"type":"resync"}"#.to_string()).await;
                            let _ = ws.close(None).await;
                            return;
                        }
                        Err(_) => return,
                    };
                    let full = events.len() == BATCH;
                    for ev in events {
                        cursor = ev["seq"].as_i64().unwrap_or(cursor);
                        if send(&mut ws, ev.to_string()).await.is_err() {
                            return; // slow or gone: the client resumes from its last seq
                        }
                    }
                    if !full { break; }
                }
            }
            incoming = ws.next() => {
                match incoming {
                    Some(Ok(Message::Close(_))) | None | Some(Err(_)) => return,
                    Some(Ok(_)) => last_heard = tokio::time::Instant::now(),
                }
            }
            _ = ping.tick() => {
                if last_heard.elapsed() > IDLE_LIMIT {
                    let _ = ws.close(None).await;
                    return;
                }
                // Signed out or disabled since the stream started: stop.
                let (s, t) = (store.clone(), token.clone());
                let still = tokio::task::spawn_blocking(move || s.session_user(&t)).await;
                if !matches!(still, Ok(Ok(Some(_)))) {
                    let _ = send(&mut ws, r#"{"type":"signed_out"}"#.to_string()).await;
                    let _ = ws.close(None).await;
                    return;
                }
                if tokio::time::timeout(SEND_TIMEOUT, ws.send(Message::Ping(Bytes::new()))).await.ok().and_then(Result::ok).is_none() {
                    return;
                }
            }
        }
    }
}

async fn send<S>(ws: &mut WebSocketStream<S>, text: String) -> Result<(), ()>
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
{
    match tokio::time::timeout(SEND_TIMEOUT, ws.send(Message::text(text))).await {
        Ok(Ok(())) => Ok(()),
        _ => Err(()),
    }
}
