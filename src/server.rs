//! HTTP and WebSocket layer (hyper + tokio-tungstenite).
//!
//! Commands are plain HTTP requests handled by `Api` on blocking threads.
//! `GET /api/ws?since=N` upgrades to a WebSocket that streams events after N.
//! Live events come from one shared feed: a single task reads each new batch
//! of the log once, with each channel's members, and every stream filters it
//! in memory (no database read per connection per message). A stream that
//! falls behind the feed, or resumes after a disconnect, catches up from the
//! log itself; the feed keeps only a bounded number of recent batches.

use crate::api::{Api, Request, Response, query_param, same_origin, session_token};
use crate::store::{FeedEvent, Store, User};
use futures_util::{SinkExt, StreamExt};
use http_body_util::combinators::BoxBody;
use http_body_util::{BodyExt, Full, Limited, StreamBody};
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
/// Batches the live feed keeps for streams that are a little behind.
const FEED_BACKLOG: usize = 256;

type Feed = tokio::sync::broadcast::Sender<Arc<Vec<FeedEvent>>>;

pub struct App {
    pub api: Api,
    feed: std::sync::OnceLock<Feed>,
    /// Avatar face tracking for browsers, when the server has the kit.
    pub avatar_kit: std::sync::OnceLock<crate::avatar_kit::Kit>,
    /// Reverse proxies whose `X-Forwarded-For` names the client.
    pub trusted_proxies: std::sync::OnceLock<crate::proxy::TrustedProxies>,
}

impl App {
    pub fn new(store: Arc<Store>) -> Arc<App> {
        Arc::new(App {
            api: Api {
                store,
                limiter: crate::limit::Limiter::default(),
                signals: crate::limit::SignalLimiter::default(),
                typing: crate::limit::TypingLimiter::default(),
                hub: Arc::new(crate::signal::Hub::default()),
                inquiry: std::sync::OnceLock::new(),
                oidc: std::sync::OnceLock::new(),
                push: std::sync::OnceLock::new(),
            },
            feed: std::sync::OnceLock::new(),
            avatar_kit: std::sync::OnceLock::new(),
            trusted_proxies: std::sync::OnceLock::new(),
        })
    }
    fn store(&self) -> &Arc<Store> {
        &self.api.store
    }

    /// The shared live feed, started on first use (inside the runtime).
    fn feed(&self) -> &Feed {
        self.feed.get_or_init(|| {
            let (tx, _) = tokio::sync::broadcast::channel(FEED_BACKLOG);
            let store = self.store().clone();
            let out = tx.clone();
            tokio::spawn(async move {
                let mut rx = store.subscribe();
                let mut cursor = store.latest_seq();
                rx.mark_changed();
                while rx.changed().await.is_ok() {
                    loop {
                        let s = store.clone();
                        let batch =
                            match tokio::task::spawn_blocking(move || s.feed_after(cursor, BATCH))
                                .await
                            {
                                Ok(Ok(b)) => b,
                                // Database trouble: try again on the next change.
                                _ => break,
                            };
                        let Some(last) = batch.last() else { break };
                        cursor = last.seq;
                        let full = batch.len() == BATCH;
                        let _ = out.send(Arc::new(batch));
                        if !full {
                            break;
                        }
                    }
                }
            });
            tx
        })
    }
}

pub async fn serve(listener: TcpListener, app: Arc<App>) {
    serve_with(listener, app, None).await
}

/// Serves HTTPS (and WSS) with the given acceptor; responses carry HSTS.
pub async fn serve_tls(listener: TcpListener, app: Arc<App>, tls: tokio_rustls::TlsAcceptor) {
    serve_with(listener, app, Some(tls)).await
}

/// Plain-http listener that sends every request to the same host and path
/// over https (port `https_port`).
pub async fn redirect_to_https(listener: TcpListener, https_port: u16) {
    loop {
        let Ok((stream, _)) = listener.accept().await else {
            continue;
        };
        tokio::spawn(async move {
            let svc = service_fn(move |req: hyper::Request<Incoming>| async move {
                let host = header(&req, "host").unwrap_or_default();
                // The host without its port (IPv6 literals keep their brackets).
                let name = match host.rsplit_once(':') {
                    Some((h, p)) if !p.contains(']') && p.bytes().all(|b| b.is_ascii_digit()) => h,
                    _ => host.as_str(),
                };
                let valid = !name.is_empty()
                    && name
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b".-[]:".contains(&b));
                let path = req
                    .uri()
                    .path_and_query()
                    .map(|p| p.as_str())
                    .unwrap_or("/");
                let r = if valid {
                    let port = if https_port == 443 {
                        String::new()
                    } else {
                        format!(":{https_port}")
                    };
                    hyper::Response::builder()
                        .status(308)
                        .header("location", format!("https://{name}{port}{path}"))
                        .body(full(Bytes::new()))
                } else {
                    hyper::Response::builder()
                        .status(400)
                        .body(full("Host header required"))
                };
                Ok::<_, std::convert::Infallible>(
                    r.unwrap_or_else(|_| hyper::Response::new(full(""))),
                )
            });
            let mut http = hyper::server::conn::http1::Builder::new();
            http.timer(TokioTimer::new())
                .header_read_timeout(Duration::from_secs(10));
            let _ = http.serve_connection(TokioIo::new(stream), svc).await;
        });
    }
}

/// Time a client gets to finish the TLS handshake.
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);

async fn serve_with(listener: TcpListener, app: Arc<App>, tls: Option<tokio_rustls::TlsAcceptor>) {
    tokio::spawn(search_upkeep(app.store().clone(), app.api.hub.clone()));
    let mut shutdown = Box::pin(tokio::signal::ctrl_c());
    loop {
        let (stream, peer) = tokio::select! {
            r = listener.accept() => match r { Ok(x) => x, Err(_) => continue },
            _ = &mut shutdown => return,
        };
        let app = app.clone();
        let tls = tls.clone();
        tokio::spawn(async move {
            let peer = peer.ip();
            match tls {
                None => serve_connection(stream, app, peer, false).await,
                Some(acceptor) => {
                    let Ok(Ok(s)) =
                        tokio::time::timeout(HANDSHAKE_TIMEOUT, acceptor.accept(stream)).await
                    else {
                        return;
                    };
                    serve_connection(s, app, peer, true).await
                }
            }
        });
    }
}

async fn serve_connection<S>(stream: S, app: Arc<App>, peer: std::net::IpAddr, tls: bool)
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send + 'static,
{
    let svc = service_fn(move |req| {
        let app = app.clone();
        async move {
            let mut r = respond(app, req, peer).await?;
            if tls {
                // Browsers then refuse plain http for this host for a year.
                r.headers_mut().insert(
                    "strict-transport-security",
                    hyper::header::HeaderValue::from_static("max-age=31536000"),
                );
            }
            Ok::<_, std::convert::Infallible>(r)
        }
    });
    let mut http = hyper::server::conn::http1::Builder::new();
    http.timer(TokioTimer::new())
        .header_read_timeout(Duration::from_secs(10))
        .max_buf_size(64 * 1024);
    let _ = http
        .serve_connection(TokioIo::new(stream), svc)
        .with_upgrades()
        .await;
}

/// Pages merged per search index step: small enough that a post waits at
/// most a few milliseconds behind one.
const MERGE_PAGES: u32 = 32;

/// Keeps the search index merged, a small step at a time, so posting never
/// does a large merge itself; hourly, drops expired secret messages.
async fn search_upkeep(store: Arc<Store>, hub: Arc<crate::signal::Hub>) {
    let mut tick = tokio::time::interval(Duration::from_secs(1));
    let mut n: u64 = 0;
    loop {
        tick.tick().await;
        n += 1;
        if n.is_multiple_of(20) {
            // People in a call whose chat is closed everywhere (browser gone
            // without hanging up) are taken out; empty calls end.
            let s = store.clone();
            let h = hub.clone();
            let _ = tokio::task::spawn_blocking(move || {
                for call in s.active_calls().unwrap_or_default() {
                    let id = call["id"].as_i64().unwrap_or(0);
                    for u in call["active"].as_array().into_iter().flatten() {
                        let u = u.as_i64().unwrap_or(0);
                        if !h.online(u) {
                            let _ = s.drop_from_call(id, u);
                        }
                    }
                }
            })
            .await;
        }
        if n % 3600 == 1 {
            // Hourly: secret messages no device fetched in time.
            let s = store.clone();
            let _ = tokio::task::spawn_blocking(move || s.prune_secret_messages()).await;
        }
        loop {
            let s = store.clone();
            match tokio::task::spawn_blocking(move || s.search_merge_step(MERGE_PAGES)).await {
                Ok(Ok(true)) => tokio::task::yield_now().await,
                _ => break,
            }
        }
    }
}

type HyperResponse = hyper::Response<BoxBody<Bytes, std::io::Error>>;

fn full(b: impl Into<Bytes>) -> BoxBody<Bytes, std::io::Error> {
    Full::new(b.into()).map_err(|never| match never {}).boxed()
}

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
    let peer = match app.trusted_proxies.get() {
        Some(t) => t.client_ip(
            peer,
            req.headers()
                .get_all("x-forwarded-for")
                .iter()
                .filter_map(|v| v.to_str().ok()),
        ),
        None => peer,
    };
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
    // HEAD is GET without the body (hyper leaves it out); link checkers,
    // download managers and `curl -I` ask this way.
    let read = matches!(request_base.method.as_str(), "GET" | "HEAD");
    if read && let Some(r) = crate::web::asset(&request_base.path, app.avatar_kit.get().is_some()) {
        return Ok(static_text(&req, &request_base.path, r));
    }
    if read && let Some(png) = crate::web::icon(&request_base.path) {
        return Ok(hyper::Response::builder()
            .status(200)
            .header("content-type", "image/png")
            .header("cache-control", "max-age=86400")
            .header("x-content-type-options", "nosniff")
            .body(full(png))
            .unwrap_or_else(|_| build(Response::error(500, "internal error"))));
    }
    if read
        && let Some(kit) = app.avatar_kit.get()
        && let Some((ctype, body)) = kit.get(&request_base.path)
    {
        return Ok(hyper::Response::builder()
            .status(200)
            .header("content-type", ctype)
            .header("cache-control", "max-age=86400")
            .header("x-content-type-options", "nosniff")
            .body(full(body))
            .unwrap_or_else(|_| build(Response::error(500, "internal error"))));
    }
    if read
        && let Some(r) = crate::web::widget_asset(
            &request_base.path,
            app.api.inquiry.get().map(|i| i.widget_origins.as_slice()),
        )
    {
        return Ok(static_text(&req, &request_base.path, r));
    }
    if request_base.method == "GET" && request_base.path == "/api/oidc/login" {
        return Ok(oidc_login(app).await);
    }
    if request_base.method == "GET" && request_base.path == "/api/oidc/callback" {
        return Ok(oidc_callback(app, request_base).await);
    }
    if request_base.path == "/api/files" && request_base.method == "POST" {
        return Ok(upload(app, req, request_base).await);
    }
    if request_base.path.starts_with("/api/thumbs/") {
        match request_base.method.as_str() {
            "POST" => return Ok(upload_thumb(app, req, request_base).await),
            "GET" | "HEAD" => return Ok(download_thumb(app, request_base).await),
            _ => {}
        }
    }
    if request_base.path.starts_with("/api/files/") && read {
        let range = header(&req, "range");
        let if_range = header(&req, "if-range");
        return Ok(download(app, request_base, range, if_range).await);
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
    b.body(full(r.body))
        .unwrap_or_else(|_| hyper::Response::new(full("internal error")))
}

/// A compiled-in web file: revalidated with its ETag (they are `no-cache`,
/// so every load asks), gzip for clients that take it.
fn static_text(req: &hyper::Request<Incoming>, path: &str, r: Response) -> HyperResponse {
    let (status, headers, body) = crate::web::finish(
        path,
        r,
        header(req, "accept-encoding").as_deref(),
        header(req, "if-none-match").as_deref(),
    );
    let mut b = hyper::Response::builder().status(status);
    for (k, v) in &headers {
        b = b.header(k, v);
    }
    b.body(full(body))
        .unwrap_or_else(|_| build(Response::error(500, "internal error")))
}

fn redirect(to: &str, cookies: &[String]) -> HyperResponse {
    let mut b = hyper::Response::builder()
        .status(302)
        .header("location", to)
        .header("cache-control", "no-store")
        .header("referrer-policy", "no-referrer");
    for c in cookies {
        b = b.header("set-cookie", c);
    }
    b.body(full(Bytes::new()))
        .unwrap_or_else(|_| build(Response::error(500, "internal error")))
}

/// Back to the app with a message for the sign-in form.
fn login_error(msg: &str) -> HyperResponse {
    eprintln!("company sign-in failed: {msg}");
    redirect(
        &format!("/?login_error={}", crate::oidc::pct(msg)),
        &[format!(
            "{}=; Path=/api/oidc; {}; Max-Age=0",
            crate::oidc::STATE_COOKIE,
            crate::api::cookie_attrs()
        )],
    )
}

/// `GET /api/oidc/login`: off to the company's sign-in page.
async fn oidc_login(app: Arc<App>) -> HyperResponse {
    let Some(o) = app.api.oidc.get().cloned() else {
        return build(Response::error(404, "company sign-in is not set up"));
    };
    match o.begin().await {
        Ok((url, state)) => redirect(
            &url,
            &[format!(
                "{}={state}; Path=/api/oidc; {}; Max-Age=600",
                crate::oidc::STATE_COOKIE,
                crate::api::cookie_attrs()
            )],
        ),
        Err(e) => login_error(&format!("the sign-in service cannot be reached ({e})")),
    }
}

/// `GET /api/oidc/callback?code=…&state=…`: back from the company's page.
async fn oidc_callback(app: Arc<App>, r: Request) -> HyperResponse {
    let Some(o) = app.api.oidc.get().cloned() else {
        return build(Response::error(404, "company sign-in is not set up"));
    };
    let q = |k: &str| query_param(&r.query, k).map(|v| crate::api::url_decode(&v));
    if let Some(e) = q("error") {
        return login_error(&format!("the sign-in service said: {e}"));
    }
    let (Some(code), Some(state)) = (q("code"), q("state")) else {
        return login_error("incomplete answer from the sign-in service");
    };
    let mine = crate::api::cookie(r.cookie.as_deref(), crate::oidc::STATE_COOKIE);
    let claims = match o.finish(&state, &code, mine.as_deref()).await {
        Ok(c) => c,
        Err(e) => return login_error(&e),
    };
    let (store, issuer) = (app.store().clone(), o.cfg.issuer.clone());
    let made = tokio::task::spawn_blocking(move || {
        let user = store.oidc_user(&issuer, &claims)?;
        store.create_session(user.id)
    })
    .await;
    let Ok(Ok(token)) = made else {
        return login_error("this account cannot sign in here");
    };
    redirect(
        "/",
        &[
            format!(
                "{}={token}; Path=/; {}; Max-Age={}",
                crate::api::SESSION_COOKIE,
                crate::api::cookie_attrs(),
                crate::store::SESSION_SECS
            ),
            format!(
                "{}=; Path=/api/oidc; {}; Max-Age=0",
                crate::oidc::STATE_COOKIE,
                crate::api::cookie_attrs()
            ),
        ],
    )
}

async fn user_of(app: &Arc<App>, req: &Request) -> Option<User> {
    let token = session_token(req.authorization.as_deref(), req.cookie.as_deref())?;
    let store = app.store().clone();
    match tokio::task::spawn_blocking(move || store.session_user(&token)).await {
        Ok(Ok(Some(u))) => Some(u),
        _ => None,
    }
}

/// `POST /api/files?channel=ID` with the raw file as the body and its name,
/// URL-encoded, in `X-File-Name`. The custom header cannot be sent cross-site
/// without a CORS preflight, which this server never grants.
async fn upload(app: Arc<App>, req: hyper::Request<Incoming>, r: Request) -> HyperResponse {
    let err = |status, msg: &str| build(Response::error(status, msg));
    if !same_origin(r.origin.as_deref(), r.host.as_deref()) {
        return err(403, "cross-origin request refused");
    }
    let Some(name) = header(&req, "x-file-name") else {
        return err(400, "X-File-Name header required");
    };
    let name = crate::api::url_decode(&name);
    let Some(user) = user_of(&app, &r).await else {
        return err(401, "sign in first");
    };
    let Some(files) = app.store().files() else {
        return err(503, "file uploads are not configured");
    };
    let max = files.max_upload;
    let declared = header(&req, "content-length").and_then(|v| v.parse::<u64>().ok());
    if declared.is_some_and(|n| n > max) {
        return err(413, &format!("file larger than {} MB", max / (1024 * 1024)));
    }
    let Some(channel) = query_param(&r.query, "channel").and_then(|c| c.parse::<i64>().ok()) else {
        return err(400, "channel: a channel id");
    };
    let (store, u) = (app.store().clone(), user.clone());
    match tokio::task::spawn_blocking(move || {
        // Old unattached uploads go first, so they cannot pile up.
        let _ = store.prune_pending_files(crate::store::PENDING_FILE_SECS);
        store.can_upload_in(&u, channel)
    })
    .await
    {
        Ok(Ok(())) => {}
        Ok(Err(crate::store::Error::NotFound)) => return err(404, "not found"),
        Ok(Err(crate::store::Error::Forbidden)) => return err(403, "forbidden"),
        _ => return err(500, "internal error"),
    }
    let mime = crate::files::clean_mime(r.content_type.as_deref());
    let (key, size) = match files.receive(req.into_body()).await {
        Ok(x) => x,
        Err(crate::files::UploadError::TooLarge) => {
            return err(413, &format!("file larger than {} MB", max / (1024 * 1024)));
        }
        Err(crate::files::UploadError::Empty) => return err(400, "empty file"),
        Err(crate::files::UploadError::Io(e)) => {
            eprintln!("upload failed: {e}");
            return err(500, "could not store the file");
        }
    };
    let store = app.store().clone();
    let k = key.clone();
    let added = tokio::task::spawn_blocking(move || {
        store.add_file(&user, channel, &k, &name, size as i64, &mime)
    })
    .await;
    match added {
        Ok(Ok(v)) => build(Response::json(201, &v)),
        other => {
            files.remove(&key);
            match other {
                Ok(Err(crate::store::Error::NotFound)) => err(404, "not found"),
                _ => err(500, "internal error"),
            }
        }
    }
}

fn thumb_id(path: &str) -> Option<i64> {
    path.strip_prefix("/api/thumbs/")?.parse().ok()
}

/// `POST /api/thumbs/ID?w=W&h=H`: the uploader's browser stores a small
/// preview (PNG, JPEG or WebP, at most `MAX_THUMB` bytes) of its own picture
/// `ID`, `W`×`H` pixels, before posting it. The server keeps the bytes as
/// given and never decodes them; the preview is served like the picture.
async fn upload_thumb(app: Arc<App>, req: hyper::Request<Incoming>, r: Request) -> HyperResponse {
    let err = |status, msg: &str| build(Response::error(status, msg));
    if !same_origin(r.origin.as_deref(), r.host.as_deref()) {
        return err(403, "cross-origin request refused");
    }
    let Some(id) = thumb_id(&r.path) else {
        return err(404, "not found");
    };
    let Some(user) = user_of(&app, &r).await else {
        return err(401, "sign in first");
    };
    let Some(files) = app.store().files() else {
        return err(404, "not found");
    };
    let mime = crate::files::clean_mime(r.content_type.as_deref());
    if !crate::files::thumb_type(&mime) {
        return err(400, "preview type: image/png, image/jpeg or image/webp");
    }
    let side = |n| query_param(&r.query, n).and_then(|v| v.parse::<i64>().ok());
    let (Some(w), Some(h)) = (side("w"), side("h")) else {
        return err(400, "w and h: the picture's size in pixels");
    };
    let max = crate::files::MAX_THUMB;
    let too_large = || err(413, &format!("preview larger than {} KB", max / 1024));
    if header(&req, "content-length")
        .and_then(|v| v.parse::<u64>().ok())
        .is_some_and(|n| n > max)
    {
        return too_large();
    }
    let key = match files.receive_max(req.into_body(), max).await {
        Ok((k, _)) => k,
        Err(crate::files::UploadError::TooLarge) => return too_large(),
        Err(crate::files::UploadError::Empty) => return err(400, "empty file"),
        Err(crate::files::UploadError::Io(e)) => {
            eprintln!("preview upload failed: {e}");
            return err(500, "could not store the file");
        }
    };
    let store = app.store().clone();
    let k = key.clone();
    let set =
        tokio::task::spawn_blocking(move || store.set_thumb(&user, id, &k, &mime, w, h)).await;
    let refused = match set {
        Ok(Ok(v)) => return build(Response::json(201, &v)),
        Ok(Err(e)) => crate::api::from_err(e),
        Err(_) => Response::error(500, "internal error"),
    };
    files.remove(&key);
    build(refused)
}

/// `GET /api/thumbs/ID`: a picture's preview, for those who may read it.
async fn download_thumb(app: Arc<App>, r: Request) -> HyperResponse {
    let err = |status, msg: &str| build(Response::error(status, msg));
    let Some(user) = user_of(&app, &r).await else {
        return err(401, "sign in first");
    };
    let (Some(files), Some(id)) = (app.store().files(), thumb_id(&r.path)) else {
        return err(404, "not found");
    };
    let store = app.store().clone();
    let found = tokio::task::spawn_blocking(move || store.file_for_reader(&user, id)).await;
    let Ok(Ok(crate::store::FileInfo {
        thumb: Some((key, mime)),
        ..
    })) = found
    else {
        return err(404, "not found");
    };
    let bytes = match files.path(&key) {
        Some(p) => tokio::fs::read(p).await,
        None => return err(404, "not found"),
    };
    let bytes = match bytes {
        Ok(b) => b,
        Err(e) => {
            eprintln!("preview of file {id} missing on disk: {e}");
            return err(404, "not found");
        }
    };
    hyper::Response::builder()
        .header("content-type", mime)
        .header("content-length", bytes.len().to_string())
        .header("content-disposition", "inline")
        .header("x-content-type-options", "nosniff")
        .header("content-security-policy", "default-src 'none'; sandbox")
        .header("cross-origin-resource-policy", "same-origin")
        .header("cache-control", "private, max-age=86400")
        .body(full(bytes))
        .unwrap_or_else(|_| build(Response::error(500, "internal error")))
}

/// `GET /api/files/ID[/NAME]`: the bytes, for those who may read the message.
/// One byte range may be asked for (resuming, seeking); stored files never
/// change, so the ETag is just the id and size.
async fn download(
    app: Arc<App>,
    r: Request,
    range: Option<String>,
    if_range: Option<String>,
) -> HyperResponse {
    let err = |status, msg: &str| build(Response::error(status, msg));
    let Some(user) = user_of(&app, &r).await else {
        return err(401, "sign in first");
    };
    let Some(files) = app.store().files() else {
        return err(404, "not found");
    };
    let id = r
        .path
        .trim_start_matches("/api/files/")
        .split('/')
        .next()
        .and_then(|s| s.parse::<i64>().ok())
        .unwrap_or(0);
    let store = app.store().clone();
    let found = tokio::task::spawn_blocking(move || store.file_for_reader(&user, id)).await;
    let Ok(Ok(info)) = found else {
        return err(404, "not found");
    };
    if info.storage != "disk" {
        return err(
            404,
            "this file is sent directly by its sender, not stored here",
        );
    }
    let crate::store::FileInfo {
        key,
        name,
        mime,
        size,
        ..
    } = info;
    let Some(path) = files.path(&key) else {
        return err(404, "not found");
    };
    let size = u64::try_from(size).unwrap_or(0);
    let etag = format!("\"f{id}-{size}\"");
    // If-Range with anything but our ETag (a date, an old tag): whole file.
    let range = if if_range.is_some_and(|v| v.trim() != etag) {
        crate::files::Range::Full
    } else {
        crate::files::parse_range(range.as_deref(), size)
    };
    let (status, start, len) = match range {
        crate::files::Range::Full => (200, 0, size),
        crate::files::Range::Part(a, b) => (206, a, b - a + 1),
        crate::files::Range::Unsatisfiable => {
            let mut resp = build(Response::error(416, "range not satisfiable"));
            if let Ok(v) = format!("bytes */{size}").parse() {
                resp.headers_mut().insert("content-range", v);
            }
            return resp;
        }
    };
    let mut file = match tokio::fs::File::open(&path).await {
        Ok(f) => f,
        Err(e) => {
            eprintln!("file {id} missing on disk: {e}");
            return err(404, "not found");
        }
    };
    if start > 0 {
        use tokio::io::AsyncSeekExt;
        if let Err(e) = file.seek(std::io::SeekFrom::Start(start)).await {
            eprintln!("file {id} seek: {e}");
            return err(500, "internal error");
        }
    }
    let inline = crate::files::inline_type(&mime);
    let ctype = if inline {
        mime.as_str()
    } else {
        "application/octet-stream"
    };
    let body = tokio::io::AsyncReadExt::take(file, len);
    let stream = futures_util::stream::unfold(body, |mut f| async move {
        use tokio::io::AsyncReadExt;
        let mut buf = vec![0u8; 64 * 1024];
        match f.read(&mut buf).await {
            Ok(0) => None,
            Ok(n) => {
                buf.truncate(n);
                Some((Ok(hyper::body::Frame::data(Bytes::from(buf))), f))
            }
            Err(e) => Some((Err(e), f)),
        }
    });
    let mut b = hyper::Response::builder()
        .status(status)
        .header("content-type", ctype)
        .header("content-length", len.to_string())
        .header("accept-ranges", "bytes")
        .header("etag", &etag);
    if status == 206 {
        b = b.header(
            "content-range",
            format!("bytes {start}-{}/{size}", start + len - 1),
        );
    }
    b.header(
        "content-disposition",
        crate::files::disposition(inline, &name),
    )
    .header("x-content-type-options", "nosniff")
    .header("content-security-policy", "default-src 'none'; sandbox")
    .header("cross-origin-resource-policy", "same-origin")
    .header("cache-control", "private, max-age=3600")
    .body(BodyExt::boxed(StreamBody::new(stream)))
    .unwrap_or_else(|_| build(Response::error(500, "internal error")))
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
        .body(full(Bytes::new()))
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
    // Subscribe before reading the log: whatever commits after the catch-up
    // read is published to the feed after this point.
    let mut feed = app.feed().subscribe();
    let mut cursor = since.unwrap_or_else(|| store.latest_seq());
    let hello = serde_json::json!({"type": "hello", "seq": cursor, "user_id": user.id});
    if send(&mut ws, hello.to_string()).await.is_err() {
        return;
    }
    let hub = app.api.hub.clone();
    let mut signals = hub.register(user.id);
    let guest = user.role == crate::store::Role::Guest;
    let user = Arc::new(user);
    if catch_up(&store, &mut ws, &user, &mut cursor).await.is_err() {
        return;
    }
    let mut ping = tokio::time::interval(PING_EVERY);
    ping.tick().await;
    let mut last_heard = tokio::time::Instant::now();
    loop {
        tokio::select! {
            batch = feed.recv() => match batch {
                Ok(batch) => {
                    for ev in batch.iter() {
                        if ev.seq <= cursor {
                            continue;
                        }
                        cursor = ev.seq;
                        if ev.visible_to(user.id, guest) && send(&mut ws, ev.text.clone()).await.is_err() {
                            return; // slow or gone: the client resumes from its last seq
                        }
                    }
                }
                // Fell behind the feed's backlog: read the log instead.
                Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {
                    if catch_up(&store, &mut ws, &user, &mut cursor).await.is_err() {
                        return;
                    }
                }
                Err(tokio::sync::broadcast::error::RecvError::Closed) => return,
            },
            Some(sig) = signals.rx.recv() => {
                if send(&mut ws, sig).await.is_err() {
                    return;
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

/// Sends everything visible after `cursor` from the log itself, batch by
/// batch, and moves the cursor to where the log was read up to.
async fn catch_up<S>(
    store: &Arc<Store>,
    ws: &mut WebSocketStream<S>,
    user: &Arc<User>,
    cursor: &mut i64,
) -> Result<(), ()>
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
{
    loop {
        let (s, u, from) = (store.clone(), user.clone(), *cursor);
        let (events, upto) =
            match tokio::task::spawn_blocking(move || s.events_since_upto(&u, from, BATCH)).await {
                Ok(Ok(x)) => x,
                Ok(Err(_resync)) => {
                    let _ = send(ws, r#"{"type":"resync"}"#.to_string()).await;
                    let _ = ws.close(None).await;
                    return Err(());
                }
                Err(_) => return Err(()),
            };
        let full = events.len() == BATCH;
        for ev in events {
            send(ws, ev.to_string()).await?;
        }
        *cursor = upto;
        if !full {
            return Ok(());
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
