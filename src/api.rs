//! HTTP API: JSON commands. Runs on blocking threads (SQLite, argon2).

use crate::auth;
use crate::store::{Error, Role, Store, User};
use serde_json::{Value, json};
use std::sync::Arc;

pub const SESSION_COOKIE: &str = "tebektalk_session";

pub struct Request {
    pub method: String,
    pub path: String,
    pub query: String,
    pub cookie: Option<String>,
    pub authorization: Option<String>,
    pub origin: Option<String>,
    pub host: Option<String>,
    pub content_type: Option<String>,
    pub body: String,
    pub client_ip: std::net::IpAddr,
}

pub struct Response {
    pub status: u16,
    pub headers: Vec<(String, String)>,
    pub body: String,
}

impl Response {
    pub fn json(status: u16, v: &Value) -> Response {
        Response {
            status,
            headers: vec![
                ("content-type".into(), "application/json".into()),
                ("cache-control".into(), "no-store".into()),
            ],
            body: v.to_string(),
        }
    }
    pub fn error(status: u16, msg: &str) -> Response {
        Response::json(status, &json!({"error": msg}))
    }
}

pub(crate) fn from_err(e: Error) -> Response {
    match e {
        Error::NotFound => Response::error(404, "not found"),
        Error::Forbidden => Response::error(403, "forbidden"),
        Error::Conflict(m) => Response::error(409, &m),
        Error::Invalid(m) => Response::error(400, &m),
        Error::Db(m) => {
            eprintln!("database error: {m}");
            Response::error(500, "internal error")
        }
    }
}

/// Set once at start when browsers reach the server over HTTPS (built-in TLS
/// or a TLS proxy): session cookies are then marked `Secure`.
pub static SECURE_COOKIES: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

/// Attributes every cookie of this server carries.
pub fn cookie_attrs() -> &'static str {
    if SECURE_COOKIES.load(std::sync::atomic::Ordering::Relaxed) {
        "HttpOnly; SameSite=Lax; Secure"
    } else {
        "HttpOnly; SameSite=Lax"
    }
}

pub fn query_param(query: &str, name: &str) -> Option<String> {
    query.split('&').find_map(|kv| {
        let (k, v) = kv.split_once('=').unwrap_or((kv, ""));
        (k == name).then(|| v.to_string())
    })
}

/// The session token from `Authorization: Bearer` or the session cookie.
pub fn session_token(authorization: Option<&str>, cookie: Option<&str>) -> Option<String> {
    if let Some(t) = authorization.and_then(|a| a.strip_prefix("Bearer ")) {
        return Some(t.trim().to_string());
    }
    cookie?.split(';').find_map(|c| {
        let (k, v) = c.trim().split_once('=')?;
        (k == SESSION_COOKIE).then(|| v.to_string())
    })
}

/// Cross-site requests are refused: a browser always sends `Origin` on
/// cross-origin POSTs and WebSocket handshakes, and it must name this host.
/// Requests without `Origin` (non-browser clients) pass.
pub fn same_origin(origin: Option<&str>, host: Option<&str>) -> bool {
    let Some(origin) = origin else { return true };
    let Some(host) = host else { return false };
    let Some((_, rest)) = origin.split_once("://") else {
        return false;
    };
    rest.trim_end_matches('/').eq_ignore_ascii_case(host)
}

pub struct Api {
    pub store: Arc<Store>,
    pub limiter: crate::limit::Limiter,
    pub signals: crate::limit::SignalLimiter,
    pub typing: crate::limit::TypingLimiter,
    pub hub: Arc<crate::signal::Hub>,
    /// Website inquiries, when enabled (`--inquiries`).
    pub inquiry: std::sync::OnceLock<Inquiry>,
    /// Company-account sign-in, when configured.
    pub oidc: std::sync::OnceLock<Arc<crate::oidc::Oidc>>,
    /// Web Push, when the worker runs.
    pub push: std::sync::OnceLock<Arc<crate::webpush::Push>>,
}

/// A cookie's value from a Cookie header.
pub fn cookie(header: Option<&str>, name: &str) -> Option<String> {
    header?.split(';').find_map(|c| {
        let (k, v) = c.trim().split_once('=')?;
        (k == name).then(|| v.to_string())
    })
}

pub struct Inquiry {
    pub scenario: Arc<crate::inquiry::Scenario>,
    /// Sites allowed to embed the widget (CSP frame-ancestors).
    pub widget_origins: Vec<String>,
    /// Wakes the mailer when an inquiry is queued.
    pub wake: Arc<tokio::sync::Notify>,
}

fn too_many_signals(wait: u64) -> Response {
    let mut r = Response::error(429, "too many connection signals, slow down");
    r.headers.push(("retry-after".into(), wait.to_string()));
    r
}

/// Inquiries per address in the limiter window (15 minutes).
pub const INQUIRIES_PER_ADDRESS: u32 = 5;

impl Api {
    pub fn authenticate(&self, req: &Request) -> Option<User> {
        let token = session_token(req.authorization.as_deref(), req.cookie.as_deref())?;
        self.store.session_user(&token).ok().flatten()
    }

    pub fn handle(&self, req: &Request) -> Response {
        if !req.path.starts_with("/api/") {
            return Response::error(404, "not found");
        }
        if req.method != "GET" && req.method != "HEAD" {
            if !same_origin(req.origin.as_deref(), req.host.as_deref()) {
                return Response::error(403, "cross-origin request refused");
            }
            // A JSON content type cannot be sent cross-site without a CORS
            // preflight, which this server never grants.
            let json_ct = req
                .content_type
                .as_deref()
                .is_some_and(|c| c.starts_with("application/json"));
            if !json_ct {
                return Response::error(415, "use Content-Type: application/json");
            }
        }
        let parts: Vec<&str> = req.path.trim_matches('/').split('/').collect();
        let m = req.method.as_str();
        if let (["api", "login"], "POST") = (parts.as_slice(), m) {
            return self.login(req);
        }
        if let (["api", "widget", "config"], "GET") = (parts.as_slice(), m) {
            return match self.inquiry.get() {
                Some(i) => {
                    Response::json(200, &json!({"enabled": true, "scenario": i.scenario.json}))
                }
                None => Response::json(200, &json!({"enabled": false})),
            };
        }
        if let (["api", "auth", "config"], "GET") = (parts.as_slice(), m) {
            let label = self.oidc.get().map(|o| o.cfg.label.clone());
            return Response::json(200, &json!({"oidc": label}));
        }
        if let (["api", "inquiry"], "POST") = (parts.as_slice(), m) {
            return self.inquire(req);
        }
        let Some(user) = self.authenticate(req) else {
            return Response::error(401, "sign in first");
        };
        let body: Value = if req.body.is_empty() {
            json!({})
        } else {
            match serde_json::from_str(&req.body) {
                Ok(v) => v,
                Err(_) => return Response::error(400, "body is not JSON"),
            }
        };
        let r = match (parts.as_slice(), m) {
            (["api", "logout"], "POST") => {
                if let Some(t) = session_token(req.authorization.as_deref(), req.cookie.as_deref())
                {
                    let _ = self.store.delete_session(&t);
                }
                let mut r = Response::json(200, &json!({}));
                r.headers.push((
                    "set-cookie".into(),
                    format!("{SESSION_COOKIE}=; Path=/; {}; Max-Age=0", cookie_attrs()),
                ));
                return r;
            }
            (["api", "state"], "GET") => self.store.state(&user).map(|v| (200, v)),
            (["api", "rtc"], "GET") => Ok((200, self.store.rtc_for(&user))),
            (["api", "users"], "POST") => self.create_user(&user, &body),
            (["api", "channels"], "POST") => {
                let name = body["name"].as_str().unwrap_or("");
                let private = body["private"].as_bool().unwrap_or(false);
                self.store
                    .create_channel(&user, name, private)
                    .map(|c| (201, c))
            }
            (["api", "channels", id, "join"], "POST") => {
                let id = parse_id(id);
                self.store.join_channel(&user, id).map(|c| (200, c))
            }
            (["api", "channels", id, "leave"], "POST") => self
                .store
                .remove_member(&user, parse_id(id), user.id)
                .map(|_| (200, json!({}))),
            (["api", "channels", id, "members"], "POST") => {
                let uid = body["user_id"].as_i64().unwrap_or(0);
                self.store
                    .add_member(&user, parse_id(id), uid)
                    .map(|_| (200, json!({})))
            }
            (["api", "channels", id, "members", uid, "remove"], "POST") => self
                .store
                .remove_member(&user, parse_id(id), parse_id(uid))
                .map(|_| (200, json!({}))),
            (["api", "channels", id, "messages"], "GET") => {
                let before = query_param(&req.query, "before").and_then(|s| s.parse().ok());
                let limit = query_param(&req.query, "limit")
                    .and_then(|s| s.parse().ok())
                    .unwrap_or(50);
                self.store
                    .messages(&user, parse_id(id), before, limit)
                    .map(|v| (200, json!({"messages": v})))
            }
            (["api", "dms"], "POST") => {
                let ids: Vec<i64> = body["user_ids"]
                    .as_array()
                    .map(|a| a.iter().filter_map(Value::as_i64).collect())
                    .unwrap_or_default();
                self.store.open_dm(&user, &ids).map(|c| (200, c))
            }
            (["api", "messages"], "POST") => {
                let channel = body["channel_id"].as_i64().unwrap_or(0);
                let Some(text) = body["body"].as_str() else {
                    return Response::error(400, "body: string required");
                };
                let nonce = body["nonce"].as_str();
                let root = match &body["thread_root"] {
                    Value::Null => None,
                    v => match v.as_i64() {
                        Some(r) => Some(r),
                        None => return Response::error(400, "thread_root: message id"),
                    },
                };
                let files: Vec<i64> = match &body["file_ids"] {
                    Value::Null => Vec::new(),
                    Value::Array(a) if a.iter().all(Value::is_i64) => {
                        a.iter().filter_map(Value::as_i64).collect()
                    }
                    _ => return Response::error(400, "file_ids: list of file ids"),
                };
                self.store
                    .post(&user, channel, root, text, nonce, &files)
                    .map(|(msg, created)| (if created { 201 } else { 200 }, msg))
            }
            (["api", "messages", id, "edit"], "POST") => {
                let Some(text) = body["body"].as_str() else {
                    return Response::error(400, "body: string required");
                };
                self.store
                    .edit_message(&user, parse_id(id), text)
                    .map(|m| (200, m))
            }
            (["api", "messages", id, "delete"], "POST") => self
                .store
                .delete_message(&user, parse_id(id))
                .map(|m| (200, m)),
            (["api", "messages", id, "reactions"], "POST") => {
                let emoji = body["emoji"].as_str().unwrap_or("");
                let add = body["add"].as_bool().unwrap_or(true);
                self.store
                    .react(&user, parse_id(id), emoji, add)
                    .map(|m| (200, m))
            }
            (["api", "search"], "GET") => {
                let q = query_param(&req.query, "q")
                    .map(|s| url_decode(&s))
                    .unwrap_or_default();
                let channel = query_param(&req.query, "channel").and_then(|s| s.parse().ok());
                let before = query_param(&req.query, "before").and_then(|s| s.parse().ok());
                let limit = query_param(&req.query, "limit")
                    .and_then(|s| s.parse().ok())
                    .unwrap_or(20);
                self.store
                    .search(&user, &q, channel, before, limit)
                    .map(|v| (200, json!({"results": v})))
            }
            (["api", "files", "offer"], "POST") => {
                let channel = body["channel_id"].as_i64().unwrap_or(0);
                let name = body["name"].as_str().unwrap_or("");
                let size = body["size"].as_i64().unwrap_or(0);
                let mime = crate::files::clean_mime(body["type"].as_str());
                self.store
                    .offer_file(&user, channel, name, size, &mime)
                    .map(|f| (201, f))
            }
            (["api", "files", id, "signal"], "POST") => {
                let id = parse_id(id);
                let to = body["to"].as_i64().unwrap_or(0);
                if body["data"].to_string().len() > 16 * 1024 {
                    return Response::error(413, "data: at most 16 KB");
                }
                if let Err(wait) = self.signals.take(user.id) {
                    return too_many_signals(wait);
                }
                self.store.may_signal(&user, id, to).map(|_| {
                    let msg = json!({"type": "signal", "file_id": id, "from": user.id,
                                     "data": body["data"]});
                    let delivered = self.hub.send(to, &msg.to_string());
                    (200, json!({"delivered": delivered}))
                })
            }
            (["api", "messages", id, "thread"], "GET") => {
                self.store.thread(&user, parse_id(id)).map(|t| (200, t))
            }
            (["api", "channels", id, "read"], "POST") => {
                let Some(mid) = body["message_id"].as_i64() else {
                    return Response::error(400, "message_id: number required");
                };
                self.store
                    .mark_read(&user, parse_id(id), mid)
                    .map(|p| (200, p))
            }
            // "… is typing": passed on to the members' open streams, never
            // stored. Too-frequent notes are accepted and dropped.
            (["api", "channels", id, "typing"], "POST") => {
                let id = parse_id(id);
                self.store.typing_peers(&user, id).map(|peers| {
                    if self.typing.allow(user.id, id) {
                        let msg = json!({"type": "typing", "channel_id": id, "user_id": user.id})
                            .to_string();
                        for p in peers {
                            self.hub.send(p, &msg);
                        }
                    }
                    (200, json!({}))
                })
            }
            (["api", "channels", id, "notify"], "POST") => {
                let level = body["notify"].as_str().unwrap_or("");
                self.store
                    .set_notify(&user, parse_id(id), level)
                    .map(|p| (200, p))
            }
            (["api", "push"], "GET") => match self.push.get() {
                Some(p) => self.store.push_sub_count(&user).map(|n| {
                    (
                        200,
                        json!({"enabled": true, "key": p.vapid.public, "subscriptions": n}),
                    )
                }),
                None => Ok((200, json!({"enabled": false}))),
            },
            (["api", "push", "subscribe"], "POST") => {
                let Some(p) = self.push.get() else {
                    return Response::error(404, "notifications are not enabled");
                };
                match crate::webpush::check_subscription(p, &body) {
                    Ok((endpoint, key, auth)) => self
                        .store
                        .add_push_sub(&user, &endpoint, &key, &auth)
                        .map(|_| (201, json!({}))),
                    Err(e) => Err(Error::Invalid(e)),
                }
            }
            (["api", "push", "unsubscribe"], "POST") => {
                let endpoint = body["endpoint"].as_str().unwrap_or("");
                self.store
                    .remove_push_sub(&user, endpoint)
                    .map(|removed| (200, json!({"removed": removed})))
            }
            (["api", "secret"], "GET") => self.store.secret_state(&user).map(|v| (200, v)),
            (["api", "secret", "devices"], "POST") => {
                self.store.add_secret_device(&user, &body).map(|v| (201, v))
            }
            (["api", "secret", "devices", id], "POST") => self
                .store
                .refill_secret_device(&user, parse_id(id), &body)
                .map(|v| (200, v)),
            (["api", "secret", "devices", id, "remove"], "POST") => self
                .store
                .remove_secret_device(&user, parse_id(id))
                .map(|_| (200, json!({}))),
            (["api", "secret", "users", id, "devices"], "GET") => self
                .store
                .secret_devices_of(&user, parse_id(id))
                .map(|v| (200, json!({"devices": v}))),
            (["api", "secret", "chats"], "POST") => {
                let (Some(mine), Some(peer)) =
                    (body["device_id"].as_i64(), body["peer_device"].as_i64())
                else {
                    return Response::error(400, "device_id and peer_device: device ids");
                };
                self.store
                    .start_secret_chat(&user, mine, peer)
                    .map(|v| (201, v))
            }
            (["api", "secret", "chats", id, "end"], "POST") => self
                .store
                .end_secret_chat(&user, parse_id(id))
                .map(|_| (200, json!({}))),
            (["api", "secret", "chats", id, "messages"], "POST") => {
                let Some(from) = body["from_device"].as_i64() else {
                    return Response::error(400, "from_device: device id");
                };
                self.store
                    .send_secret(&user, parse_id(id), from, &body["data"])
                    .map(|v| (201, v))
            }
            (["api", "secret", "inbox"], "GET") => {
                let device = query_param(&req.query, "device")
                    .and_then(|s| s.parse().ok())
                    .unwrap_or(0);
                let limit = query_param(&req.query, "limit")
                    .and_then(|s| s.parse().ok())
                    .unwrap_or(200usize)
                    .min(500);
                self.store
                    .secret_inbox(&user, device, limit)
                    .map(|v| (200, json!({"messages": v})))
            }
            (["api", "secret", "inbox", "ack"], "POST") => {
                let (Some(device), Some(upto)) = (body["device"].as_i64(), body["upto"].as_i64())
                else {
                    return Response::error(400, "device and upto: numbers");
                };
                self.store
                    .ack_secret(&user, device, upto)
                    .map(|n| (200, json!({"removed": n})))
            }
            (["api", "admin", "users"], "GET") => self
                .store
                .admin_users(&user)
                .map(|v| (200, json!({"users": v}))),
            (["api", "admin", "users", id], "POST") => {
                let role = match body["role"].as_str() {
                    None => None,
                    Some(r) => match Role::parse(r) {
                        Some(r) => Some(r),
                        None => return Response::error(400, "role: admin, member or guest"),
                    },
                };
                let disabled = body["disabled"].as_bool();
                self.store
                    .admin_update_user(&user, parse_id(id), role, disabled)
                    .map(|v| (200, v))
            }
            (["api", "admin", "users", id, "password"], "POST") => {
                let password = body["password"].as_str().unwrap_or("");
                if password.chars().count() < 8 {
                    return Response::error(400, "password: at least 8 characters");
                }
                match auth::hash_password(password) {
                    Ok(h) => self
                        .store
                        .admin_set_password(&user, parse_id(id), &h)
                        .map(|_| (200, json!({}))),
                    Err(e) => Err(Error::Db(e)),
                }
            }
            (["api", "admin", "audit"], "GET") => {
                let before = query_param(&req.query, "before").and_then(|s| s.parse().ok());
                self.store
                    .audit_log(&user, before, 100)
                    .map(|v| (200, json!({"entries": v})))
            }
            (["api", "me", "password"], "POST") => {
                let current = body["current"].as_str().unwrap_or("");
                let new = body["new"].as_str().unwrap_or("");
                if new.chars().count() < 8 {
                    return Response::error(400, "new password: at least 8 characters");
                }
                let stored = match self.store.password_hash_of(&user) {
                    Ok(h) => h,
                    Err(e) => return from_err(e),
                };
                let Some(stored) = stored else {
                    return Response::error(400, "this account signs in with the company account");
                };
                if !auth::verify_password(current, Some(&stored)) {
                    return Response::error(403, "the current password is wrong");
                }
                let token = session_token(req.authorization.as_deref(), req.cookie.as_deref())
                    .unwrap_or_default();
                match auth::hash_password(new) {
                    Ok(h) => self
                        .store
                        .change_own_password(&user, &h, &token)
                        .map(|_| (200, json!({}))),
                    Err(e) => Err(Error::Db(e)),
                }
            }
            (["api", "calls"], "POST") => {
                let Some(channel) = body["channel_id"].as_i64() else {
                    return Response::error(400, "channel_id: a direct message");
                };
                let video = body["video"].as_bool().unwrap_or(false);
                let r = self
                    .store
                    .start_call(&user, channel, video)
                    .map(|v| (201, v));
                if r.is_ok()
                    && let Some(p) = self.push.get()
                {
                    p.wake.notify_one();
                }
                r
            }
            (["api", "calls", id, "join"], "POST") => {
                self.store.join_call(&user, parse_id(id)).map(|v| (200, v))
            }
            (["api", "calls", id, "leave"], "POST") => {
                self.store.leave_call(&user, parse_id(id)).map(|v| (200, v))
            }
            (["api", "calls", id, "decline"], "POST") => self
                .store
                .decline_call(&user, parse_id(id))
                .map(|v| (200, v)),
            (["api", "calls", id, "signal"], "POST") => {
                let id = parse_id(id);
                let to = body["to"].as_i64().unwrap_or(0);
                if body["data"].to_string().len() > 16 * 1024 {
                    return Response::error(413, "data: at most 16 KB");
                }
                if let Err(wait) = self.signals.take(user.id) {
                    return too_many_signals(wait);
                }
                self.store.may_call_signal(&user, id, to).map(|_| {
                    let msg = json!({"type": "call_signal", "call_id": id, "from": user.id,
                                     "data": body["data"]});
                    let delivered = self.hub.send(to, &msg.to_string());
                    (200, json!({"delivered": delivered}))
                })
            }
            (["api", "push", "test"], "POST") => {
                let Some(p) = self.push.get() else {
                    return Response::error(404, "notifications are not enabled");
                };
                self.store.queue_test_push(&user).map(|_| {
                    p.wake.notify_one();
                    (202, json!({}))
                })
            }
            _ => return Response::error(404, "no such endpoint"),
        };
        match r {
            Ok((status, v)) => Response::json(status, &v),
            Err(e) => from_err(e),
        }
    }

    fn login(&self, req: &Request) -> Response {
        let Ok(body) = serde_json::from_str::<Value>(&req.body) else {
            return Response::error(400, "body is not JSON");
        };
        let name = body["name"].as_str().unwrap_or("");
        let password = body["password"].as_str().unwrap_or("");
        let keys = [
            format!("ip:{}", crate::limit::ip_key(req.client_ip)),
            format!("name:{name}"),
        ];
        if let Some(wait) = self.limiter.blocked(&keys) {
            let mut r = Response::error(429, "too many failed sign-ins, try again later");
            r.headers.push(("retry-after".into(), wait.to_string()));
            return r;
        }
        let found = match self.store.user_for_login(name) {
            Ok(f) => f,
            Err(e) => return from_err(e),
        };
        let ok = auth::verify_password(password, found.as_ref().map(|(_, h)| h.as_str()));
        let Some((user, _)) = found.filter(|_| ok) else {
            self.limiter.failed(&keys);
            return Response::error(401, "wrong name or password");
        };
        self.limiter.succeeded(&keys[1]);
        let token = match self.store.create_session(user.id) {
            Ok(t) => t,
            Err(e) => return from_err(e),
        };
        let mut r = Response::json(200, &json!({"token": token, "user": user.json()}));
        r.headers.push((
            "set-cookie".into(),
            format!(
                "{SESSION_COOKIE}={token}; Path=/; {}; Max-Age={}",
                cookie_attrs(),
                crate::store::SESSION_SECS
            ),
        ));
        r
    }

    /// A website visitor sends an inquiry (no account). It waits in the
    /// database only until mailed. Limited per address: anyone can call it.
    fn inquire(&self, req: &Request) -> Response {
        let Some(inq) = self.inquiry.get() else {
            return Response::error(404, "inquiries are not enabled");
        };
        let key = [format!("inquiry:{}", crate::limit::ip_key(req.client_ip))];
        if let Some(wait) = self.limiter.blocked_after(&key, INQUIRIES_PER_ADDRESS) {
            let mut r = Response::error(429, "too many inquiries from here, try again later");
            r.headers.push(("retry-after".into(), wait.to_string()));
            return r;
        }
        let Ok(body) = serde_json::from_str::<Value>(&req.body) else {
            return Response::error(400, "body is not JSON");
        };
        let values = match inq.scenario.check(&body["fields"]) {
            Ok(v) => v,
            Err(e) => return Response::error(400, &e),
        };
        self.limiter.failed(&key);
        let data = crate::inquiry::to_mail_data(&inq.scenario.title, &values, crate::util::now());
        match self.store.queue_inquiry(&data) {
            Ok(_) => {
                inq.wake.notify_one();
                Response::json(201, &json!({}))
            }
            Err(e) => from_err(e),
        }
    }

    fn create_user(&self, actor: &User, body: &Value) -> Result<(u16, Value), Error> {
        if actor.role != Role::Admin {
            return Err(Error::Forbidden);
        }
        let name = body["name"].as_str().unwrap_or("");
        let password = body["password"].as_str().unwrap_or("");
        if password.chars().count() < 8 {
            return Err(Error::Invalid("password: at least 8 characters".into()));
        }
        let role = Role::parse(body["role"].as_str().unwrap_or("member"))
            .ok_or_else(|| Error::Invalid("role: admin, member or guest".into()))?;
        let hash = auth::hash_password(password).map_err(Error::Db)?;
        let display = body["display_name"].as_str().unwrap_or("");
        let u = self.store.create_user(name, display, &hash, role)?;
        self.store.record_audit(
            actor,
            "user_created",
            Some(u.id),
            &json!({"role": role.as_str()}),
        )?;
        Ok((201, u.json()))
    }
}

fn parse_id(s: &str) -> i64 {
    s.parse().unwrap_or(0)
}

/// Decodes a query-string value (`%XX` escapes, `+` as space). Invalid
/// escapes are kept as they are; invalid UTF-8 is replaced.
pub fn url_decode(s: &str) -> String {
    fn hex(b: u8) -> Option<u8> {
        (b as char).to_digit(16).map(|d| d as u8)
    }
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        match b[i] {
            b'+' => out.push(b' '),
            b'%' if i + 2 < b.len() => match (hex(b[i + 1]), hex(b[i + 2])) {
                (Some(h), Some(l)) => {
                    out.push(h * 16 + l);
                    i += 3;
                    continue;
                }
                _ => out.push(b'%'),
            },
            c => out.push(c),
        }
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

#[cfg(test)]
mod tests {
    use super::url_decode;

    #[test]
    fn decodes_query_values() {
        assert_eq!(url_decode("%EC%84%9C%EB%B2%84+a"), "서버 a");
        assert_eq!(url_decode("100%"), "100%");
        assert_eq!(url_decode("%zz%4"), "%zz%4");
        assert_eq!(url_decode("%41"), "A");
        assert_eq!(url_decode("%FF"), "\u{FFFD}");
    }
}
