//! SQLite storage and the event log.
//!
//! Every change that clients need to see is written as an event in the same
//! transaction as the change itself. Events get a server-wide, strictly
//! increasing `seq`; clients resume a stream from the last seq they saw.
//! Who may see an event is decided when it is read (see `events_since`), from
//! the reader's memberships at that moment.

use crate::util::{now, now_ms, random_token, token_hash};

mod admin;
mod calls;
mod import;
mod secret;
pub use calls::MAX_IN_CALL;
pub use import::{Import, ImportChannel, ImportMessage, ImportReport, ImportUser, channel_name};
use rusqlite::{Connection, OpenFlags, OptionalExtension, Transaction, params};
pub use secret::{MAX_CIPHERTEXT, MAX_DEVICES, MAX_PREKEYS};
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::{Arc, Mutex, MutexGuard};
use tokio::sync::watch;

pub const SCHEMA_VERSION: i64 = 17;

/// Notification levels a member can choose for a channel.
pub const NOTIFY_LEVELS: [&str; 3] = ["default", "all", "mute"];
/// Push subscriptions kept per user (browsers and devices); the oldest go.
pub const MAX_PUSH_SUBS: i64 = 10;
pub const MAX_BODY_CHARS: usize = 8000;
pub const MAX_DM_MEMBERS: usize = 8;
/// Distinct reactions on one message.
pub const MAX_REACTIONS: usize = 24;
pub const MAX_THREAD_REPLIES: usize = 1000;
pub const MAX_FILES_PER_MESSAGE: usize = 10;
/// Channels with this many members or more show no "… is typing".
pub const TYPING_MAX_MEMBERS: usize = 100;
/// Largest width or height a picture with a preview may claim.
pub const MAX_IMAGE_SIDE: i64 = 100_000;
/// Largest file offered peer to peer (the bytes never reach the server; the
/// limit only keeps the declared size sane for receiving browsers).
pub const MAX_P2P_SIZE: i64 = 4 * 1024 * 1024 * 1024;
/// Uploaded files not attached to a message within this time are removed.
pub const PENDING_FILE_SECS: i64 = 24 * 3600;
/// Names that mention everyone in the channel; no user may take them.
pub const CHANNEL_MENTIONS: [&str; 3] = ["channel", "here", "all"];
pub const SESSION_SECS: i64 = 30 * 86400;
/// How far event numbers jump after a restore: beyond any number a client
/// could have seen before.
pub const RESTORE_GAP: i64 = 1_000_000_000;
const WORKSPACE: i64 = 1;

#[derive(Debug, PartialEq)]
pub enum Error {
    NotFound,
    Forbidden,
    Conflict(String),
    Invalid(String),
    Db(String),
}

impl From<rusqlite::Error> for Error {
    fn from(e: rusqlite::Error) -> Self {
        Error::Db(e.to_string())
    }
}

pub type Result<T> = std::result::Result<T, Error>;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Role {
    Admin,
    Member,
    Guest,
}

impl Role {
    pub fn parse(s: &str) -> Option<Role> {
        match s {
            "admin" => Some(Role::Admin),
            "member" => Some(Role::Member),
            "guest" => Some(Role::Guest),
            _ => None,
        }
    }
    pub fn as_str(self) -> &'static str {
        match self {
            Role::Admin => "admin",
            Role::Member => "member",
            Role::Guest => "guest",
        }
    }
}

#[derive(Clone, Debug)]
pub struct User {
    pub id: i64,
    pub name: String,
    pub display_name: String,
    pub role: Role,
}

impl User {
    pub fn json(&self) -> Value {
        json!({"id": self.id, "name": self.name, "display_name": self.display_name, "role": self.role.as_str()})
    }
}

/// What a resuming client gets when its position cannot be continued.
#[derive(Debug, PartialEq)]
pub struct Resync;

/// One event of the shared live feed. `readers`: the channel's members when
/// the feed read it (None for events without a channel).
pub struct FeedEvent {
    pub seq: i64,
    pub target_user: Option<i64>,
    pub all_users: bool,
    pub readers: Option<Arc<HashSet<i64>>>,
    pub text: String,
}

impl FeedEvent {
    /// The rule of `events_since`, decided in memory.
    pub fn visible_to(&self, user: i64, guest: bool) -> bool {
        self.target_user == Some(user)
            || (self.all_users && !guest)
            || self.readers.as_ref().is_some_and(|r| r.contains(&user))
    }
}

/// Read-only connections kept beside the one that writes (file databases
/// only). Reads that may take a while — search, history, state, the event
/// feed, backups — use these, so they neither wait behind a write nor hold
/// one up. WAL lets them read the last commit while a write is under way.
pub const READERS: usize = 4;

pub struct Store {
    conn: Mutex<Connection>,
    readers: Vec<Mutex<Connection>>,
    next_reader: std::sync::atomic::AtomicUsize,
    latest: watch::Sender<i64>,
    files: std::sync::OnceLock<crate::files::Files>,
    rtc: std::sync::OnceLock<Value>,
    turn: std::sync::OnceLock<crate::turn::Turn>,
}

/// See `Store::read`. Ends its read transaction when dropped.
struct ReadConn<'a> {
    guard: MutexGuard<'a, Connection>,
    txn: bool,
}

impl std::ops::Deref for ReadConn<'_> {
    type Target = Connection;
    fn deref(&self) -> &Connection {
        &self.guard
    }
}

impl Drop for ReadConn<'_> {
    fn drop(&mut self) {
        if self.txn {
            // Nothing was written; ending the transaction lets the WAL be
            // checkpointed past this snapshot.
            let _ = self.guard.execute_batch("ROLLBACK");
        }
    }
}

/// What is known about a file a reader asked for.
#[derive(Debug)]
pub struct FileInfo {
    pub key: String,
    pub name: String,
    pub mime: String,
    pub size: i64,
    pub uploader: i64,
    /// "disk": bytes on this server; "p2p": only in the sender's browser.
    pub storage: String,
    /// Key and type of the preview image, if the uploader's browser made one.
    pub thumb: Option<(String, String)>,
}

pub fn valid_user_name(n: &str) -> bool {
    (1..=32).contains(&n.len())
        && n.bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b"._-".contains(&b))
}

/// A user name made from a provider's name or address: lower case, only
/// the characters user names allow, at most 32.
pub fn account_name(n: &str) -> String {
    n.to_lowercase()
        .chars()
        .filter(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || "._-".contains(*c))
        .take(32)
        .collect()
}

pub fn valid_channel_name(n: &str) -> bool {
    let len = n.chars().count();
    (1..=64).contains(&len)
        && n.chars().all(|c| {
            !c.is_whitespace() && !c.is_control() && !c.is_uppercase() && c != '#' && c != '@'
        })
}

impl Store {
    pub fn open(path: &Path) -> Result<Store> {
        let conn = Connection::open(path)?;
        let mut store = Self::init(conn)?;
        // Opened after `init`, so they see the migrated schema.
        for _ in 0..READERS {
            let r = Connection::open_with_flags(
                path,
                OpenFlags::SQLITE_OPEN_READ_ONLY
                    | OpenFlags::SQLITE_OPEN_NO_MUTEX
                    | OpenFlags::SQLITE_OPEN_URI,
            )?;
            r.busy_timeout(std::time::Duration::from_secs(5))?;
            store.readers.push(Mutex::new(r));
        }
        Ok(store)
    }

    /// An in-memory database has no readers: another connection would be
    /// another database. Reads then share the writing connection.
    pub fn open_in_memory() -> Result<Store> {
        Self::init(Connection::open_in_memory()?)
    }

    fn init(mut conn: Connection) -> Result<Store> {
        conn.busy_timeout(std::time::Duration::from_secs(5))?;
        // Writes take the write lock when they begin, where a busy lock is
        // waited for. A deferred transaction that reads first and then
        // writes gets SQLITE_BUSY at once, without waiting, if the lock is
        // taken in between, and a reading connection takes it for a moment
        // whenever it catches the WAL index header mid-update.
        conn.set_transaction_behavior(rusqlite::TransactionBehavior::Immediate);
        conn.pragma_update(None, "journal_mode", "WAL")?;
        // A message is acknowledged only after it is durable.
        conn.pragma_update(None, "synchronous", "FULL")?;
        conn.pragma_update(None, "foreign_keys", "ON")?;
        migrate(&conn)?;
        let max: i64 =
            conn.query_row("SELECT coalesce(max(seq), 0) FROM events", [], |r| r.get(0))?;
        let floor = get_floor(&conn)?;
        let (latest, _) = watch::channel(max.max(floor));
        Ok(Store {
            conn: Mutex::new(conn),
            readers: Vec::new(),
            next_reader: std::sync::atomic::AtomicUsize::new(0),
            latest,
            files: std::sync::OnceLock::new(),
            rtc: std::sync::OnceLock::new(),
            turn: std::sync::OnceLock::new(),
        })
    }

    /// Where uploaded files live. Without it, uploads are refused.
    pub fn set_files(&self, files: crate::files::Files) {
        let _ = self.files.set(files);
    }

    pub fn files(&self) -> Option<&crate::files::Files> {
        self.files.get()
    }

    /// WebRTC settings handed to clients for peer-to-peer files: `iceServers`
    /// and the port of the built-in STUN server, if any.
    pub fn set_rtc(&self, v: Value) {
        let _ = self.rtc.set(v);
    }

    /// A TURN relay that checks short-lived credentials (`--turn`).
    pub fn set_turn(&self, t: crate::turn::Turn) {
        let _ = self.turn.set(t);
    }

    /// The WebRTC settings for `actor`: with a TURN relay, its own credentials
    /// and `expires` (Unix seconds), after which the client asks again.
    pub fn rtc_for(&self, actor: &User) -> Value {
        let mut rtc = self
            .rtc
            .get()
            .cloned()
            .unwrap_or_else(|| json!({"ice_servers": []}));
        if let Some(t) = self.turn.get() {
            let (server, expires) = t.credentials(actor.id, crate::util::now());
            if let Some(list) = rtc["ice_servers"].as_array_mut() {
                list.push(server);
            } else {
                rtc["ice_servers"] = json!([server]);
            }
            rtc["expires"] = json!(expires);
        }
        rtc
    }

    fn lock(&self) -> MutexGuard<'_, Connection> {
        self.conn.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// A connection for reading only, inside one read transaction: every
    /// query through it sees the same snapshot (the last commit when it
    /// was taken). Without readers, the writing connection.
    fn read(&self) -> Result<ReadConn<'_>> {
        self.reader(true)
    }

    /// A reading connection without a transaction (VACUUM INTO refuses
    /// to run inside one).
    fn reader(&self, txn: bool) -> Result<ReadConn<'_>> {
        if self.readers.is_empty() {
            return Ok(ReadConn {
                guard: self.lock(),
                txn: false,
            });
        }
        let n = self.readers.len();
        let start = self
            .next_reader
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        // A free one if there is one, else wait for the next in turn.
        let guard = (0..n)
            .find_map(|i| self.readers[(start + i) % n].try_lock().ok())
            .unwrap_or_else(|| {
                self.readers[start % n]
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
            });
        if txn {
            guard.execute_batch("BEGIN")?;
        }
        Ok(ReadConn { guard, txn })
    }

    /// Fires with the newest seq after each commit that wrote events.
    pub fn subscribe(&self) -> watch::Receiver<i64> {
        self.latest.subscribe()
    }

    fn committed(&self, tx: Transaction, last_seq: Option<i64>) -> Result<()> {
        tx.commit()?;
        if let Some(s) = last_seq {
            self.latest.send_if_modified(|v| {
                if s > *v {
                    *v = s;
                    true
                } else {
                    false
                }
            });
        }
        Ok(())
    }

    // ---- users and sessions ----

    pub fn create_user(
        &self,
        name: &str,
        display_name: &str,
        password_hash: &str,
        role: Role,
    ) -> Result<User> {
        if !valid_user_name(name) {
            return Err(Error::Invalid(
                "user name: 1-32 of a-z 0-9 . _ -".to_string(),
            ));
        }
        if CHANNEL_MENTIONS.contains(&name) {
            return Err(Error::Invalid(format!(
                "user name: {name} is reserved (@{name} mentions the channel)"
            )));
        }
        let display = if display_name.trim().is_empty() {
            name.to_string()
        } else {
            display_name.trim().chars().take(64).collect()
        };
        let mut c = self.lock();
        let tx = c.transaction()?;
        let exists: bool = tx.query_row(
            "SELECT count(*) FROM users WHERE workspace_id = ?1 AND name = ?2",
            params![WORKSPACE, name],
            |r| r.get::<_, i64>(0).map(|n| n > 0),
        )?;
        if exists {
            return Err(Error::Conflict("user name taken".to_string()));
        }
        tx.execute(
            "INSERT INTO users (workspace_id, name, display_name, password_hash, role, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![
                WORKSPACE,
                name,
                display,
                password_hash,
                role.as_str(),
                now()
            ],
        )?;
        let user = User {
            id: tx.last_insert_rowid(),
            name: name.to_string(),
            display_name: display,
            role,
        };
        let seq = emit(&tx, "user_created", None, None, true, &user.json())?;
        self.committed(tx, Some(seq))?;
        Ok(user)
    }

    /// The user and their password hash, for sign-in.
    /// Sets a person's password (and lets an imported person in this way
    /// instead of by a company sign-in).
    pub fn set_password(&self, name: &str, password_hash: &str) -> Result<User> {
        let c = self.lock();
        let n = c.execute(
            "UPDATE users SET password_hash = ?1, import_claim = 0 WHERE workspace_id = ?2 AND name = ?3",
            params![password_hash, WORKSPACE, name],
        )?;
        if n == 0 {
            return Err(Error::NotFound);
        }
        let id: i64 = c.query_row(
            "SELECT id FROM users WHERE workspace_id = ?1 AND name = ?2",
            params![WORKSPACE, name],
            |r| r.get(0),
        )?;
        get_user(&c, id)
    }

    pub fn user_for_login(&self, name: &str) -> Result<Option<(User, String)>> {
        let c = self.read()?;
        Ok(c.query_row(
            "SELECT id, name, display_name, role, password_hash FROM users
             WHERE workspace_id = ?1 AND name = ?2 AND disabled = 0",
            params![WORKSPACE, name],
            // No password (company sign-in or imported): never matches.
            |r| {
                Ok((
                    row_user(r)?,
                    r.get::<_, Option<String>>(4)?.unwrap_or_default(),
                ))
            },
        )
        .optional()?)
    }

    pub fn user(&self, id: i64) -> Result<User> {
        let c = self.read()?;
        get_user(&c, id)
    }

    pub fn create_session(&self, user_id: i64) -> Result<String> {
        self.create_session_for(user_id, SESSION_SECS)
    }

    /// A session lasting `secs` (bot tokens are long-lived).
    pub fn create_session_for(&self, user_id: i64, secs: i64) -> Result<String> {
        let token = random_token();
        let c = self.lock();
        let t = now();
        c.execute("DELETE FROM sessions WHERE expires_at < ?1", [t])?;
        c.execute(
            "INSERT INTO sessions (token_hash, user_id, created_at, expires_at) VALUES (?1, ?2, ?3, ?4)",
            params![token_hash(&token), user_id, t, t.saturating_add(secs)],
        )?;
        Ok(token)
    }

    pub fn user_by_name(&self, name: &str) -> Result<Option<User>> {
        let c = self.read()?;
        Ok(c.query_row(
            "SELECT id, name, display_name, role FROM users
             WHERE workspace_id = ?1 AND name = ?2 AND disabled = 0",
            params![WORKSPACE, name],
            row_user,
        )
        .optional()?)
    }

    // ---- company accounts ----

    /// The local user for a company account, created on first sign-in. A
    /// new account never takes over an existing local user with the same
    /// name: the name gets a number instead.
    pub fn oidc_user(&self, issuer: &str, claims: &Value) -> Result<User> {
        let sub = claims["sub"].as_str().unwrap_or("");
        let mut c = self.lock();
        let tx = c.transaction()?;
        let linked: Option<i64> = tx
            .query_row(
                "SELECT user_id FROM oidc_links WHERE issuer = ?1 AND subject = ?2",
                params![issuer, sub],
                |r| r.get(0),
            )
            .optional()?;
        if let Some(id) = linked {
            // A disabled user stays out (get_user skips them).
            return get_user(&tx, id);
        }
        // An imported person (Slack, Mattermost) becomes this account on
        // their first company sign-in: matched by verified e-mail, else by
        // user name. Claimed once; afterwards the link decides.
        let verified = claims["email_verified"].as_bool() == Some(true);
        let email = claims["email"].as_str().filter(|_| verified);
        let pname = claims["preferred_username"]
            .as_str()
            .map(account_name)
            .unwrap_or_default();
        if let Some(id) = import::claimable(&tx, email, &pname)? {
            tx.execute("UPDATE users SET import_claim = 0 WHERE id = ?1", [id])?;
            tx.execute(
                "INSERT INTO oidc_links (issuer, subject, user_id, created_at) VALUES (?1, ?2, ?3, ?4)",
                params![issuer, sub, id, now()],
            )?;
            let user = get_user(&tx, id)?;
            tx.commit()?;
            return Ok(user);
        }
        let wanted = [
            claims["preferred_username"].as_str(),
            claims["email"].as_str().and_then(|e| e.split('@').next()),
            Some("user"),
        ];
        let base = wanted
            .iter()
            .flatten()
            .map(|n| account_name(n))
            .find(|n| !n.is_empty() && !CHANNEL_MENTIONS.contains(&n.as_str()))
            .unwrap_or_else(|| "user".into());
        let mut name = base.clone();
        let mut i = 2;
        while tx.query_row(
            "SELECT count(*) FROM users WHERE workspace_id = ?1 AND name = ?2",
            params![WORKSPACE, name],
            |r| r.get::<_, i64>(0),
        )? > 0
            || CHANNEL_MENTIONS.contains(&name.as_str())
        {
            let suffix = format!("-{i}");
            name = format!("{}{suffix}", &base[..base.len().min(32 - suffix.len())]);
            i += 1;
        }
        let display: String = claims["name"]
            .as_str()
            .unwrap_or(&name)
            .trim()
            .chars()
            .filter(|c| !c.is_control())
            .take(64)
            .collect();
        let display = if display.is_empty() {
            name.clone()
        } else {
            display
        };
        tx.execute(
            "INSERT INTO users (workspace_id, name, display_name, password_hash, role, created_at)
             VALUES (?1, ?2, ?3, NULL, 'member', ?4)",
            params![WORKSPACE, name, display, now()],
        )?;
        let id = tx.last_insert_rowid();
        tx.execute(
            "INSERT INTO oidc_links (issuer, subject, user_id, created_at) VALUES (?1, ?2, ?3, ?4)",
            params![issuer, sub, id, now()],
        )?;
        let user = get_user(&tx, id)?;
        let seq = emit(&tx, "user_created", None, None, true, &user.json())?;
        self.committed(tx, Some(seq))?;
        Ok(user)
    }

    // ---- website inquiries, waiting to be mailed ----

    /// Keeps an inquiry until it is mailed (then it is deleted).
    pub fn queue_inquiry(&self, data: &Value) -> Result<i64> {
        let c = self.lock();
        c.execute(
            "INSERT INTO inquiry_mail (data, created_at, attempts, next_try) VALUES (?1, ?2, 0, 0)",
            params![data.to_string(), now()],
        )?;
        Ok(c.last_insert_rowid())
    }

    /// Inquiries due for a (re)try: id, data, attempts so far.
    pub fn due_inquiries(&self) -> Result<Vec<(i64, Value, i64)>> {
        let c = self.lock();
        let mut st = c.prepare(
            "SELECT id, data, attempts FROM inquiry_mail WHERE next_try <= ?1 ORDER BY id LIMIT 20",
        )?;
        let rows = st
            .query_map([now()], |r| {
                let d: String = r.get(1)?;
                Ok((
                    r.get(0)?,
                    serde_json::from_str(&d).unwrap_or(Value::Null),
                    r.get(2)?,
                ))
            })?
            .collect::<std::result::Result<_, _>>()?;
        Ok(rows)
    }

    /// Mailed, or given up on: the inquiry leaves the server.
    pub fn drop_inquiry(&self, id: i64) -> Result<()> {
        self.lock()
            .execute("DELETE FROM inquiry_mail WHERE id = ?1", [id])?;
        Ok(())
    }

    pub fn retry_inquiry_later(&self, id: i64, after_secs: i64, error: &str) -> Result<()> {
        self.lock().execute(
            "UPDATE inquiry_mail SET attempts = attempts + 1, next_try = ?1, last_error = ?2 WHERE id = ?3",
            params![now() + after_secs, error, id],
        )?;
        Ok(())
    }

    // ---- Web Push ----

    /// The VAPID private key, made on first use and kept in `meta`.
    pub fn vapid_secret(&self) -> Result<Vec<u8>> {
        use base64::Engine;
        let b64 = base64::engine::general_purpose::URL_SAFE_NO_PAD;
        let c = self.lock();
        let found: Option<String> = c
            .query_row("SELECT value FROM meta WHERE key = 'vapid_key'", [], |r| {
                r.get(0)
            })
            .optional()?;
        if let Some(k) = found {
            return b64
                .decode(k)
                .map_err(|_| Error::Db("meta vapid_key: bad base64".into()));
        }
        let key = loop {
            let b = crate::util::random_bytes::<32>();
            if p256::SecretKey::from_slice(&b).is_ok() {
                break b;
            }
        };
        c.execute(
            "INSERT INTO meta (key, value) VALUES ('vapid_key', ?1)",
            [b64.encode(key)],
        )?;
        Ok(key.to_vec())
    }

    /// Records a browser's subscription for the actor. The same browser
    /// signed in as someone else moves to that person.
    pub fn add_push_sub(
        &self,
        actor: &User,
        endpoint: &str,
        p256dh: &str,
        auth: &str,
    ) -> Result<()> {
        let mut c = self.lock();
        let tx = c.transaction()?;
        tx.execute(
            "INSERT INTO push_subs (user_id, endpoint, p256dh, auth, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5)
             ON CONFLICT (endpoint) DO UPDATE SET
               user_id = excluded.user_id, p256dh = excluded.p256dh,
               auth = excluded.auth, created_at = excluded.created_at",
            params![actor.id, endpoint, p256dh, auth, now()],
        )?;
        tx.execute(
            "DELETE FROM push_subs WHERE user_id = ?1 AND id NOT IN
               (SELECT id FROM push_subs WHERE user_id = ?1 ORDER BY created_at DESC, id DESC LIMIT ?2)",
            params![actor.id, MAX_PUSH_SUBS],
        )?;
        tx.commit()?;
        Ok(())
    }

    /// Forgets the actor's subscription (signing out, or notifications off).
    pub fn remove_push_sub(&self, actor: &User, endpoint: &str) -> Result<bool> {
        let n = self.lock().execute(
            "DELETE FROM push_subs WHERE user_id = ?1 AND endpoint = ?2",
            params![actor.id, endpoint],
        )?;
        Ok(n > 0)
    }

    pub fn push_sub_count(&self, actor: &User) -> Result<i64> {
        Ok(self.lock().query_row(
            "SELECT count(*) FROM push_subs WHERE user_id = ?1",
            [actor.id],
            |r| r.get(0),
        )?)
    }

    /// Whether the subscription is still there (checked before a retry).
    pub fn push_sub_exists(&self, id: i64) -> Result<bool> {
        Ok(self.lock().query_row(
            "SELECT EXISTS (SELECT 1 FROM push_subs WHERE id = ?1)",
            [id],
            |r| r.get(0),
        )?)
    }

    /// The push service said the subscription is gone.
    pub fn drop_push_sub(&self, id: i64) -> Result<()> {
        self.lock()
            .execute("DELETE FROM push_subs WHERE id = ?1", [id])?;
        Ok(())
    }

    /// A notification to all of the actor's browsers, to check that they work.
    pub fn queue_test_push(&self, actor: &User) -> Result<()> {
        self.lock().execute(
            "INSERT INTO push_queue (user_id, message_id, created_at) VALUES (?1, NULL, ?2)",
            params![actor.id, now()],
        )?;
        Ok(())
    }

    /// Takes up to `n` queued notifications off the queue, with what to send
    /// and where. Messages deleted, or no longer readable, are dropped.
    pub fn take_push_batch(&self, n: usize) -> Result<Vec<PushJob>> {
        let mut c = self.lock();
        let tx = c.transaction()?;
        type Queued = (i64, i64, Option<i64>, Option<i64>, Option<i64>);
        let queued: Vec<Queued> = {
            let mut st = tx.prepare(
                "SELECT id, user_id, message_id, secret_chat, call_id FROM push_queue ORDER BY id LIMIT ?1",
            )?;
            st.query_map([n as i64], |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?))
            })?
            .collect::<std::result::Result<_, _>>()?
        };
        let mut jobs = Vec::new();
        for (qid, uid, mid, secret_chat, call_id) in queued {
            tx.execute("DELETE FROM push_queue WHERE id = ?1", [qid])?;
            let subs: Vec<PushSub> = {
                let mut st = tx.prepare_cached(
                    "SELECT p.id, p.endpoint, p.p256dh, p.auth FROM push_subs p
                     JOIN users u ON u.id = p.user_id
                     WHERE p.user_id = ?1 AND u.disabled = 0 ORDER BY p.id",
                )?;
                st.query_map([uid], |r| {
                    Ok(PushSub {
                        id: r.get(0)?,
                        endpoint: r.get(1)?,
                        p256dh: r.get(2)?,
                        auth: r.get(3)?,
                    })
                })?
                .collect::<std::result::Result<_, _>>()?
            };
            if subs.is_empty() {
                continue;
            }
            if let Some(call_id) = call_id {
                // Still ringing: the call goes on and they have not joined.
                let v = calls::call_json(&tx, call_id)?;
                let joined = v["active"]
                    .as_array()
                    .is_some_and(|a| a.iter().any(|x| *x == uid));
                if v["ended_at"].is_null() && !joined {
                    let caller = get_user(&tx, v["started_by"].as_i64().unwrap_or(0))
                        .map(|u| u.display_name)
                        .unwrap_or_default();
                    jobs.push(PushJob {
                        user_id: uid,
                        always: false,
                        note: PushNote::Call {
                            channel_id: v["channel_id"].as_i64().unwrap_or(0),
                            caller,
                            video: v["video"].as_bool().unwrap_or(false),
                        },
                        subs,
                    });
                }
                continue;
            }
            if let Some(chat_id) = secret_chat {
                // No sender, no text: the server does not know the text, and
                // even who wrote is left out of what the push service sees.
                jobs.push(PushJob {
                    user_id: uid,
                    always: false,
                    note: PushNote::Secret { chat_id },
                    subs,
                });
                continue;
            }
            let Some(mid) = mid else {
                jobs.push(PushJob {
                    user_id: uid,
                    always: true,
                    note: PushNote::Test,
                    subs,
                });
                continue;
            };
            let found: Option<(i64, String, String, String, bool, String)> = tx
                .query_row(
                    "SELECT m.channel_id, ch.kind, ch.name, coalesce(nullif(u.display_name, ''), u.name),
                            EXISTS (SELECT 1 FROM members x WHERE x.channel_id = m.channel_id AND x.user_id = ?2),
                            m.body
                     FROM messages m JOIN channels ch ON ch.id = m.channel_id
                     JOIN users u ON u.id = m.user_id
                     WHERE m.id = ?1 AND m.deleted_at IS NULL",
                    params![mid, uid],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?)),
                )
                .optional()?;
            let Some((channel_id, kind, name, sender, member, text)) = found else {
                continue;
            };
            if !member {
                continue;
            }
            jobs.push(PushJob {
                user_id: uid,
                always: false,
                note: PushNote::Message {
                    channel_id,
                    message_id: mid,
                    channel: (kind != "dm").then_some(name),
                    sender,
                    text,
                },
                subs,
            });
        }
        tx.commit()?;
        Ok(jobs)
    }

    pub fn pending_inquiries(&self) -> Result<i64> {
        Ok(self
            .lock()
            .query_row("SELECT count(*) FROM inquiry_mail", [], |r| r.get(0))?)
    }

    pub fn session_user(&self, token: &str) -> Result<Option<User>> {
        let c = self.read()?;
        Ok(c.query_row(
            "SELECT u.id, u.name, u.display_name, u.role FROM sessions s
             JOIN users u ON u.id = s.user_id
             WHERE s.token_hash = ?1 AND s.expires_at >= ?2 AND u.disabled = 0",
            params![token_hash(token), now()],
            row_user,
        )
        .optional()?)
    }

    pub fn delete_session(&self, token: &str) -> Result<()> {
        self.lock().execute(
            "DELETE FROM sessions WHERE token_hash = ?1",
            [token_hash(token)],
        )?;
        Ok(())
    }

    // ---- channels ----

    pub fn create_channel(&self, actor: &User, name: &str, private: bool) -> Result<Value> {
        if actor.role == Role::Guest {
            return Err(Error::Forbidden);
        }
        if !valid_channel_name(name) {
            return Err(Error::Invalid(
                "channel name: 1-64 characters, lower case, no spaces, # or @".to_string(),
            ));
        }
        let mut c = self.lock();
        let tx = c.transaction()?;
        let taken: i64 = tx.query_row(
            "SELECT count(*) FROM channels WHERE workspace_id = ?1 AND kind != 'dm' AND name = ?2",
            params![WORKSPACE, name],
            |r| r.get(0),
        )?;
        if taken > 0 {
            return Err(Error::Conflict("channel name taken".to_string()));
        }
        let kind = if private { "private" } else { "public" };
        tx.execute(
            "INSERT INTO channels (workspace_id, kind, name, created_by, created_at) VALUES (?1, ?2, ?3, ?4, ?5)",
            params![WORKSPACE, kind, name, actor.id, now()],
        )?;
        let id = tx.last_insert_rowid();
        add_member_row(&tx, id, actor.id)?;
        let ch = channel_json(&tx, id)?;
        // A public channel is announced to everyone (except guests) so it can
        // be found and joined; a private one only to its members.
        let seq = emit(
            &tx,
            "channel_created",
            Some(id),
            Some(actor.id),
            !private,
            &json!({"channel": ch}),
        )?;
        self.committed(tx, Some(seq))?;
        Ok(ch)
    }

    pub fn join_channel(&self, actor: &User, channel_id: i64) -> Result<Value> {
        let mut c = self.lock();
        let tx = c.transaction()?;
        let kind = channel_kind(&tx, channel_id)?;
        if is_member(&tx, channel_id, actor.id)? {
            return channel_json(&tx, channel_id);
        }
        if kind != "public" {
            // do not reveal that a private channel or DM exists
            return Err(Error::NotFound);
        }
        if actor.role == Role::Guest {
            return Err(Error::Forbidden);
        }
        let seq = add_member_with_event(&tx, channel_id, actor.id, actor.id)?;
        let ch = channel_json(&tx, channel_id)?;
        self.committed(tx, Some(seq))?;
        Ok(ch)
    }

    pub fn add_member(&self, actor: &User, channel_id: i64, user_id: i64) -> Result<()> {
        let mut c = self.lock();
        let tx = c.transaction()?;
        let kind = channel_kind(&tx, channel_id)?;
        if !is_member(&tx, channel_id, actor.id)? {
            return Err(Error::NotFound);
        }
        if kind == "dm" || actor.role == Role::Guest {
            return Err(Error::Forbidden);
        }
        let target = get_user(&tx, user_id)?;
        // Inviting a guest widens what an outsider can see: admins only.
        if target.role == Role::Guest && actor.role != Role::Admin {
            return Err(Error::Forbidden);
        }
        if is_member(&tx, channel_id, user_id)? {
            return Ok(());
        }
        let seq = add_member_with_event(&tx, channel_id, user_id, actor.id)?;
        self.committed(tx, Some(seq))
    }

    /// Leaving (actor == user) or removal by an administrator.
    pub fn remove_member(&self, actor: &User, channel_id: i64, user_id: i64) -> Result<()> {
        let mut c = self.lock();
        let tx = c.transaction()?;
        let kind = channel_kind(&tx, channel_id)?;
        let actor_member = is_member(&tx, channel_id, actor.id)?;
        if actor.id != user_id && actor.role != Role::Admin {
            return Err(if actor_member {
                Error::Forbidden
            } else {
                Error::NotFound
            });
        }
        if kind == "dm" {
            return Err(Error::Forbidden);
        }
        if !is_member(&tx, channel_id, user_id)? {
            return Ok(());
        }
        // The event is written while the user is still a member, and also
        // addressed to them, so they learn they left even though they can no
        // longer see the channel's other events.
        let seq = emit(
            &tx,
            "member_left",
            Some(channel_id),
            Some(user_id),
            false,
            &json!({"channel_id": channel_id, "user_id": user_id, "by": actor.id}),
        )?;
        tx.execute(
            "DELETE FROM members WHERE channel_id = ?1 AND user_id = ?2",
            params![channel_id, user_id],
        )?;
        self.committed(tx, Some(seq))
    }

    /// Finds or creates the direct-message channel for exactly this set of
    /// people (the actor included).
    pub fn open_dm(&self, actor: &User, others: &[i64]) -> Result<Value> {
        if actor.role == Role::Guest {
            return Err(Error::Forbidden);
        }
        let mut ids: Vec<i64> = others.to_vec();
        ids.push(actor.id);
        ids.sort_unstable();
        ids.dedup();
        if ids.len() > MAX_DM_MEMBERS {
            return Err(Error::Invalid(format!(
                "at most {MAX_DM_MEMBERS} people in a direct message"
            )));
        }
        let key = ids.iter().map(i64::to_string).collect::<Vec<_>>().join(",");
        let mut c = self.lock();
        let tx = c.transaction()?;
        for &id in &ids {
            get_user(&tx, id)?;
        }
        let existing: Option<i64> = tx
            .query_row(
                "SELECT id FROM channels WHERE workspace_id = ?1 AND kind = 'dm' AND dm_key = ?2",
                params![WORKSPACE, key],
                |r| r.get(0),
            )
            .optional()?;
        if let Some(id) = existing {
            return channel_json(&tx, id);
        }
        tx.execute(
            "INSERT INTO channels (workspace_id, kind, name, dm_key, created_by, created_at)
             VALUES (?1, 'dm', '', ?2, ?3, ?4)",
            params![WORKSPACE, key, actor.id, now()],
        )?;
        let id = tx.last_insert_rowid();
        for &uid in &ids {
            add_member_row(&tx, id, uid)?;
        }
        let ch = channel_json(&tx, id)?;
        let seq = emit(
            &tx,
            "channel_created",
            Some(id),
            None,
            false,
            &json!({"channel": ch}),
        )?;
        self.committed(tx, Some(seq))?;
        Ok(ch)
    }

    // ---- messages ----

    /// Returns the message and whether it was created now (false: the nonce
    /// was already used, and this is the message from the earlier attempt).
    pub fn post_message(
        &self,
        actor: &User,
        channel_id: i64,
        body: &str,
        nonce: Option<&str>,
    ) -> Result<(Value, bool)> {
        self.post(actor, channel_id, None, body, nonce, &[])
    }

    /// Posts a message, or a reply in the thread under `thread_root`.
    pub fn post(
        &self,
        actor: &User,
        channel_id: i64,
        thread_root: Option<i64>,
        body: &str,
        nonce: Option<&str>,
        file_ids: &[i64],
    ) -> Result<(Value, bool)> {
        let body = check_text(body, !file_ids.is_empty())?;
        let mut file_ids = file_ids.to_vec();
        file_ids.sort_unstable();
        file_ids.dedup();
        if file_ids.len() > MAX_FILES_PER_MESSAGE {
            return Err(Error::Invalid(format!(
                "at most {MAX_FILES_PER_MESSAGE} files on a message"
            )));
        }
        if let Some(n) = nonce
            && !(1..=64).contains(&n.len())
        {
            return Err(Error::Invalid("nonce: 1-64 bytes".to_string()));
        }
        let mut c = self.lock();
        let tx = c.transaction()?;
        channel_kind(&tx, channel_id)?;
        if !is_member(&tx, channel_id, actor.id)? {
            return Err(Error::NotFound);
        }
        if let Some(n) = nonce {
            let prior: Option<(i64, i64)> = tx
                .query_row(
                    "SELECT message_id, channel_id FROM nonces n JOIN messages m ON m.id = n.message_id
                     WHERE n.user_id = ?1 AND n.nonce = ?2",
                    params![actor.id, n],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .optional()?;
            if let Some((mid, cid)) = prior {
                if cid != channel_id {
                    return Err(Error::Conflict(
                        "nonce already used for another channel".to_string(),
                    ));
                }
                return Ok((message_json(&tx, mid)?, false));
            }
        }
        if let Some(root) = thread_root {
            // One level of threads: the root is a live top-level message of
            // this channel.
            let ok: Option<(i64, Option<i64>, Option<i64>)> = tx
                .query_row(
                    "SELECT channel_id, thread_root, deleted_at FROM messages WHERE id = ?1",
                    [root],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                )
                .optional()?;
            match ok {
                Some((cid, None, None)) if cid == channel_id => {}
                Some((cid, _, _)) if cid == channel_id => {
                    return Err(Error::Invalid(
                        "replies go under a top-level message that is not deleted".to_string(),
                    ));
                }
                _ => return Err(Error::NotFound),
            }
        }
        let (mention_names, mention_all) = parse_mentions(body);
        tx.execute(
            "INSERT INTO messages (channel_id, user_id, body, created_at, thread_root, mention_channel)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![channel_id, actor.id, body, now_ms(), thread_root, mention_all],
        )?;
        let mid = tx.last_insert_rowid();
        // Only the poster's own uploads to this channel, not yet attached.
        for &f in &file_ids {
            let n = tx.execute(
                "UPDATE files SET message_id = ?1
                 WHERE id = ?2 AND uploader = ?3 AND channel_id = ?4 AND message_id IS NULL",
                params![mid, f, actor.id, channel_id],
            )?;
            if n == 0 {
                return Err(Error::Invalid(format!(
                    "file {f}: not an unattached upload of yours to this channel"
                )));
            }
        }
        set_mentions(&tx, mid, channel_id, &mention_names)?;
        index_message(&tx, mid, Some(body))?;
        queue_push(&tx, mid, channel_id, actor.id, thread_root, mention_all)?;
        // Posting means having read the channel up to here.
        tx.execute(
            "UPDATE members SET last_read = max(last_read, ?1) WHERE channel_id = ?2 AND user_id = ?3",
            params![mid, channel_id, actor.id],
        )?;
        if let Some(n) = nonce {
            tx.execute(
                "INSERT INTO nonces (user_id, nonce, message_id, created_at) VALUES (?1, ?2, ?3, ?4)",
                params![actor.id, n, mid, now()],
            )?;
        }
        let pre = message_json(&tx, mid)?;
        let seq = emit(&tx, "message_posted", Some(channel_id), None, false, &pre)?;
        tx.execute(
            "UPDATE messages SET seq = ?1 WHERE id = ?2",
            params![seq, mid],
        )?;
        let msg = message_json(&tx, mid)?;
        // The stored event carries the same seq as the message.
        tx.execute(
            "UPDATE events SET data = ?1 WHERE seq = ?2",
            params![msg.to_string(), seq],
        )?;
        let mut last = seq;
        if let Some(root) = thread_root {
            // The root's reply count changed.
            last = emit_message_updated(&tx, root)?;
        }
        self.committed(tx, Some(last))?;
        Ok((msg, true))
    }

    /// Replaces the text of the actor's own message.
    pub fn edit_message(&self, actor: &User, message_id: i64, body: &str) -> Result<Value> {
        let mut c = self.lock();
        let tx = c.transaction()?;
        let m = visible_message(&tx, actor, message_id)?;
        let has_files: bool = tx.query_row(
            "SELECT count(*) > 0 FROM files WHERE message_id = ?1",
            [message_id],
            |r| r.get(0),
        )?;
        let body = check_text(body, has_files)?;
        if m.user_id != actor.id {
            return Err(Error::Forbidden);
        }
        if m.deleted {
            return Err(Error::Conflict("message was deleted".to_string()));
        }
        let (names, all) = parse_mentions(body);
        tx.execute(
            "UPDATE messages SET body = ?1, edited_at = ?2, mention_channel = ?3 WHERE id = ?4",
            params![body, now_ms(), all, message_id],
        )?;
        set_mentions(&tx, message_id, m.channel_id, &names)?;
        index_message(&tx, message_id, Some(body))?;
        scrub_events(&tx, message_id, m.channel_id)?;
        let seq = emit_message_updated(&tx, message_id)?;
        let msg = message_json(&tx, message_id)?;
        self.committed(tx, Some(seq))?;
        Ok(msg)
    }

    /// Deletes the text, reactions and mentions of a message, leaving a
    /// trace in its place (replies under it stay). The author or an admin.
    pub fn delete_message(&self, actor: &User, message_id: i64) -> Result<Value> {
        let mut c = self.lock();
        let tx = c.transaction()?;
        let m = visible_message(&tx, actor, message_id)?;
        if m.user_id != actor.id && actor.role != Role::Admin {
            return Err(Error::Forbidden);
        }
        if m.deleted {
            return message_json(&tx, message_id);
        }
        tx.execute(
            "UPDATE messages SET body = '', deleted_at = ?1, mention_channel = 0 WHERE id = ?2",
            params![now_ms(), message_id],
        )?;
        tx.execute("DELETE FROM reactions WHERE message_id = ?1", [message_id])?;
        tx.execute("DELETE FROM mentions WHERE message_id = ?1", [message_id])?;
        index_message(&tx, message_id, None)?;
        let (_, keys) = take_files(&tx, "message_id = ?1", message_id)?;
        scrub_events(&tx, message_id, m.channel_id)?;
        let seq = emit_message_updated(&tx, message_id)?;
        let msg = message_json(&tx, message_id)?;
        self.committed(tx, Some(seq))?;
        self.remove_blobs(&keys);
        Ok(msg)
    }

    /// Adds or removes the actor's reaction. Idempotent either way.
    pub fn react(&self, actor: &User, message_id: i64, emoji: &str, add: bool) -> Result<Value> {
        if emoji.is_empty()
            || emoji.len() > 64
            || emoji.chars().any(|c| c.is_whitespace() || c.is_control())
        {
            return Err(Error::Invalid(
                "emoji: 1-64 bytes without spaces".to_string(),
            ));
        }
        let mut c = self.lock();
        let tx = c.transaction()?;
        let m = visible_message(&tx, actor, message_id)?;
        if m.deleted {
            return Err(Error::Conflict("message was deleted".to_string()));
        }
        let changed = if add {
            let distinct: i64 = tx.query_row(
                "SELECT count(DISTINCT emoji) FROM reactions WHERE message_id = ?1 AND emoji != ?2",
                params![message_id, emoji],
                |r| r.get(0),
            )?;
            if distinct as usize >= MAX_REACTIONS {
                return Err(Error::Invalid(format!(
                    "at most {MAX_REACTIONS} different reactions on a message"
                )));
            }
            tx.execute(
                "INSERT OR IGNORE INTO reactions (message_id, emoji, user_id, created_at) VALUES (?1, ?2, ?3, ?4)",
                params![message_id, emoji, actor.id, now_ms()],
            )?
        } else {
            tx.execute(
                "DELETE FROM reactions WHERE message_id = ?1 AND emoji = ?2 AND user_id = ?3",
                params![message_id, emoji, actor.id],
            )?
        };
        if changed == 0 {
            return message_json(&tx, message_id);
        }
        let seq = emit_message_updated(&tx, message_id)?;
        let msg = message_json(&tx, message_id)?;
        self.committed(tx, Some(seq))?;
        Ok(msg)
    }

    /// Moves the actor's read position in a channel forward (never back) to
    /// `message_id`, capped at the channel's newest message. The actor's
    /// other devices get a `read_updated` event.
    pub fn mark_read(&self, actor: &User, channel_id: i64, message_id: i64) -> Result<Value> {
        let mut c = self.lock();
        let tx = c.transaction()?;
        channel_kind(&tx, channel_id)?;
        if !is_member(&tx, channel_id, actor.id)? {
            return Err(Error::NotFound);
        }
        let newest: i64 = tx.query_row(
            "SELECT coalesce(max(id), 0) FROM messages WHERE channel_id = ?1",
            [channel_id],
            |r| r.get(0),
        )?;
        let target = message_id.min(newest);
        let changed = tx.execute(
            "UPDATE members SET last_read = ?1 WHERE channel_id = ?2 AND user_id = ?3 AND last_read < ?1",
            params![target, channel_id, actor.id],
        )?;
        let pos = read_position(&tx, channel_id, actor.id)?;
        if changed == 0 {
            return Ok(pos);
        }
        // Addressed to the actor alone: no channel id on the event, or every
        // member would see it.
        let seq = emit(&tx, "read_updated", None, Some(actor.id), false, &pos)?;
        self.committed(tx, Some(seq))?;
        Ok(pos)
    }

    /// The other members of a channel the actor is in, for a typing note;
    /// none in a channel over `TYPING_MAX_MEMBERS`, where such notes would
    /// be noise (and costly to pass on).
    pub fn typing_peers(&self, actor: &User, channel_id: i64) -> Result<Vec<i64>> {
        let c = self.read()?;
        channel_kind(&c, channel_id)?;
        if !is_member(&c, channel_id, actor.id)? {
            return Err(Error::NotFound);
        }
        let mut st = c.prepare(
            "SELECT user_id FROM members WHERE channel_id = ?1 AND user_id != ?2 LIMIT ?3",
        )?;
        let peers = st
            .query_map(
                params![channel_id, actor.id, TYPING_MAX_MEMBERS as i64 - 1],
                |r| r.get(0),
            )?
            .collect::<rusqlite::Result<Vec<i64>>>()?;
        // The actor plus TYPING_MAX_MEMBERS - 1 others: too many.
        Ok(if peers.len() >= TYPING_MAX_MEMBERS - 1 {
            Vec::new()
        } else {
            peers
        })
    }

    /// Sets how the actor is notified of messages in a channel: `default`,
    /// `all` or `mute` (see `queue_push`). The actor's other devices get a
    /// `read_updated` event, which carries the level.
    pub fn set_notify(&self, actor: &User, channel_id: i64, level: &str) -> Result<Value> {
        if !NOTIFY_LEVELS.contains(&level) {
            return Err(Error::Invalid("notify: default, all or mute".into()));
        }
        let mut c = self.lock();
        let tx = c.transaction()?;
        channel_kind(&tx, channel_id)?;
        if !is_member(&tx, channel_id, actor.id)? {
            return Err(Error::NotFound);
        }
        let changed = tx.execute(
            "UPDATE members SET notify = ?1 WHERE channel_id = ?2 AND user_id = ?3 AND notify != ?1",
            params![level, channel_id, actor.id],
        )?;
        let pos = read_position(&tx, channel_id, actor.id)?;
        if changed == 0 {
            return Ok(pos);
        }
        let seq = emit(&tx, "read_updated", None, Some(actor.id), false, &pos)?;
        self.committed(tx, Some(seq))?;
        Ok(pos)
    }

    // ---- files ----

    /// Records an upload already written under `key`, owned by the actor and
    /// meant for a channel they are a member of. Unattached until posted.
    pub fn add_file(
        &self,
        actor: &User,
        channel_id: i64,
        key: &str,
        name: &str,
        size: i64,
        mime: &str,
    ) -> Result<Value> {
        let mut c = self.lock();
        let tx = c.transaction()?;
        self.check_can_upload_in(&tx, actor, channel_id)?;
        tx.execute(
            "INSERT INTO files (key, uploader, channel_id, name, size, mime, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            params![
                key,
                actor.id,
                channel_id,
                clean_file_name(name),
                size,
                mime,
                now()
            ],
        )?;
        let id = tx.last_insert_rowid();
        let v = file_json(&tx, id)?;
        tx.commit()?;
        Ok(v)
    }

    /// Announces a file that stays in the actor's browser and is sent peer to
    /// peer to whoever asks. Only its name, size and type are stored.
    pub fn offer_file(
        &self,
        actor: &User,
        channel_id: i64,
        name: &str,
        size: i64,
        mime: &str,
    ) -> Result<Value> {
        if !(1..=MAX_P2P_SIZE).contains(&size) {
            return Err(Error::Invalid(format!("size: 1 to {MAX_P2P_SIZE} bytes")));
        }
        let mut c = self.lock();
        let tx = c.transaction()?;
        self.check_can_upload_in(&tx, actor, channel_id)?;
        tx.execute(
            "INSERT INTO files (key, uploader, channel_id, name, size, mime, created_at, storage)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, 'p2p')",
            params![
                random_token(),
                actor.id,
                channel_id,
                clean_file_name(name),
                size,
                mime,
                now()
            ],
        )?;
        let id = tx.last_insert_rowid();
        let v = file_json(&tx, id)?;
        tx.commit()?;
        Ok(v)
    }

    /// Whether `actor` may pass a WebRTC signal about peer-to-peer file `id`
    /// to user `to`: a reader may reach the sender, and the sender may
    /// answer anyone who may read the file.
    pub fn may_signal(&self, actor: &User, id: i64, to: i64) -> Result<()> {
        let f = self.file_for_reader(actor, id)?;
        if f.storage != "p2p" {
            return Err(Error::Invalid("not a peer-to-peer file".to_string()));
        }
        if to == actor.id {
            return Err(Error::Invalid("to: someone else".to_string()));
        }
        if actor.id == f.uploader {
            let target = self.user(to)?;
            self.file_for_reader(&target, id)?;
            Ok(())
        } else if to == f.uploader {
            Ok(())
        } else {
            Err(Error::Forbidden)
        }
    }

    /// Checked before an upload is accepted, so nothing is stored for
    /// someone who could not post it.
    pub fn can_upload_in(&self, actor: &User, channel_id: i64) -> Result<()> {
        let c = self.lock();
        self.check_can_upload_in(&c, actor, channel_id)
    }

    fn check_can_upload_in(&self, c: &Connection, actor: &User, channel_id: i64) -> Result<()> {
        channel_kind(c, channel_id)?;
        if !is_member(c, channel_id, actor.id)? {
            return Err(Error::NotFound);
        }
        Ok(())
    }

    /// The stored key, name, type and size of a file the actor may read:
    /// attached to a message they can read (and not deleted), or their own
    /// unattached upload.
    pub fn file_for_reader(&self, actor: &User, id: i64) -> Result<FileInfo> {
        let c = self.lock();
        let row: Option<(FileInfo, Option<i64>)> = c
            .query_row(
                "SELECT key, name, mime, size, uploader, storage, message_id, thumb_key, thumb_mime
                 FROM files WHERE id = ?1",
                [id],
                |r| {
                    Ok((
                        FileInfo {
                            key: r.get(0)?,
                            name: r.get(1)?,
                            mime: r.get(2)?,
                            size: r.get(3)?,
                            uploader: r.get(4)?,
                            storage: r.get(5)?,
                            thumb: match (r.get(7)?, r.get(8)?) {
                                (Some(k), Some(m)) => Some((k, m)),
                                _ => None,
                            },
                        },
                        r.get(6)?,
                    ))
                },
            )
            .optional()?;
        let Some((info, message)) = row else {
            return Err(Error::NotFound);
        };
        match message {
            None if info.uploader == actor.id => {}
            None => return Err(Error::NotFound),
            Some(mid) => {
                if readable_message(&c, actor, mid)?.deleted {
                    return Err(Error::NotFound);
                }
            }
        }
        Ok(info)
    }

    /// Stores the preview the uploader's browser made of their own picture,
    /// already written under `key`, before it is posted. One per picture.
    pub fn set_thumb(
        &self,
        actor: &User,
        id: i64,
        key: &str,
        mime: &str,
        width: i64,
        height: i64,
    ) -> Result<Value> {
        if !crate::files::thumb_type(mime) {
            return Err(Error::Invalid(
                "preview type: image/png, image/jpeg or image/webp".into(),
            ));
        }
        if !(1..=MAX_IMAGE_SIDE).contains(&width) || !(1..=MAX_IMAGE_SIDE).contains(&height) {
            return Err(Error::Invalid(format!(
                "w and h: the picture's size, 1 to {MAX_IMAGE_SIDE}"
            )));
        }
        let mut c = self.lock();
        let tx = c.transaction()?;
        let row: Option<(String, String, Option<String>)> = tx
            .query_row(
                "SELECT mime, storage, thumb_key FROM files
                 WHERE id = ?1 AND uploader = ?2 AND message_id IS NULL",
                params![id, actor.id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .optional()?;
        let Some((orig, storage, old)) = row else {
            return Err(Error::NotFound);
        };
        if storage != "disk" || !crate::files::thumb_type(&orig) {
            return Err(Error::Invalid(
                "only stored PNG, JPEG and WebP pictures get a preview".into(),
            ));
        }
        if old.is_some() {
            return Err(Error::Conflict("this picture already has a preview".into()));
        }
        tx.execute(
            "UPDATE files SET thumb_key = ?1, thumb_mime = ?2, width = ?3, height = ?4 WHERE id = ?5",
            params![key, mime, width, height, id],
        )?;
        let v = file_json(&tx, id)?;
        tx.commit()?;
        Ok(v)
    }

    /// Removes uploads never attached to a message within `max_age_secs`.
    pub fn prune_pending_files(&self, max_age_secs: i64) -> Result<usize> {
        let (n, keys) = {
            let mut c = self.lock();
            let tx = c.transaction()?;
            let (n, keys) = take_files(
                &tx,
                "message_id IS NULL AND created_at < ?1",
                now() - max_age_secs,
            )?;
            tx.commit()?;
            (n, keys)
        };
        self.remove_blobs(&keys);
        Ok(n)
    }

    fn remove_blobs(&self, keys: &[String]) {
        if let Some(f) = self.files() {
            for k in keys {
                f.remove(k);
            }
        }
    }

    /// Messages (replies included) matching every term of `query`, newest
    /// first, from channels the actor may read; optionally one channel, and
    /// older than `before` (a message id).
    pub fn search(
        &self,
        actor: &User,
        query: &str,
        channel_id: Option<i64>,
        before: Option<i64>,
        limit: usize,
    ) -> Result<Vec<Value>> {
        let q = SearchQuery::parse(query)?;
        let c = self.read()?;
        if let Some(ch) = channel_id
            && !may_read(&c, actor, ch)?
        {
            return Err(Error::NotFound);
        }
        let mut sql = String::from(
            "SELECT m.id FROM search s JOIN messages m ON m.id = s.rowid
             WHERE search MATCH ?1 AND s.rowid < ?2 AND m.deleted_at IS NULL
               AND (m.channel_id IN (SELECT channel_id FROM members WHERE user_id = ?3)
                    OR (?4 AND m.channel_id IN
                        (SELECT id FROM channels WHERE workspace_id = ?5 AND kind = 'public')))
               AND (?6 IS NULL OR m.channel_id = ?6)",
        );
        let mut args: Vec<rusqlite::types::Value> = vec![
            q.fts.clone().into(),
            before.unwrap_or(i64::MAX).into(),
            actor.id.into(),
            (actor.role != Role::Guest).into(),
            WORKSPACE.into(),
            channel_id.map_or(rusqlite::types::Value::Null, Into::into),
            (limit.clamp(1, 100) as i64).into(),
        ];
        for short in &q.short {
            args.push(format!("%{}%", like_escape(short)).into());
            sql += &format!(" AND m.body LIKE ?{} ESCAPE '\\'", args.len());
        }
        sql += " ORDER BY s.rowid DESC LIMIT ?7";
        let mut st = c.prepare(&sql)?;
        let ids: Vec<i64> = st
            .query_map(rusqlite::params_from_iter(args), |r| r.get(0))?
            .collect::<std::result::Result<_, _>>()?;
        ids.into_iter().map(|id| message_json(&c, id)).collect()
    }

    /// A thread: its root and replies, oldest first. Given a reply, the
    /// thread it belongs to.
    pub fn thread(&self, actor: &User, message_id: i64) -> Result<Value> {
        let c = self.read()?;
        let m = readable_message(&c, actor, message_id)?;
        let root = m.thread_root.unwrap_or(message_id);
        let mut st =
            c.prepare("SELECT id FROM messages WHERE thread_root = ?1 ORDER BY id LIMIT ?2")?;
        let ids: Vec<i64> = st
            .query_map(params![root, MAX_THREAD_REPLIES as i64], |r| r.get(0))?
            .collect::<std::result::Result<_, _>>()?;
        let replies = ids
            .into_iter()
            .map(|id| message_json(&c, id))
            .collect::<Result<Vec<_>>>()?;
        Ok(json!({"root": message_json(&c, root)?, "replies": replies}))
    }

    /// Top-level messages, newest first, older than `before` (a message id)
    /// when given. Replies are fetched with `thread`.
    pub fn messages(
        &self,
        actor: &User,
        channel_id: i64,
        before: Option<i64>,
        limit: usize,
    ) -> Result<Vec<Value>> {
        let c = self.read()?;
        if !may_read(&c, actor, channel_id)? {
            return Err(Error::NotFound);
        }
        let mut st = c.prepare(
            "SELECT id FROM messages WHERE channel_id = ?1 AND thread_root IS NULL AND id < ?2
             ORDER BY id DESC LIMIT ?3",
        )?;
        let ids: Vec<i64> = st
            .query_map(
                params![
                    channel_id,
                    before.unwrap_or(i64::MAX),
                    limit.clamp(1, 200) as i64
                ],
                |r| r.get(0),
            )?
            .collect::<std::result::Result<_, _>>()?;
        ids.into_iter().map(|id| message_json(&c, id)).collect()
    }

    // ---- sync ----

    /// Everything a client needs to start, and the seq to resume events from.
    /// Read in one transaction, so the snapshot and the seq agree.
    pub fn state(&self, actor: &User) -> Result<Value> {
        let c = self.read()?;
        let seq = current_seq(&c)?;
        let floor = get_floor(&c)?;
        let seq = seq.max(floor);
        let mut st = c.prepare(
            "SELECT c.id FROM channels c WHERE c.workspace_id = ?1 AND (
                 c.id IN (SELECT channel_id FROM members WHERE user_id = ?2)
                 OR (c.kind = 'public' AND ?3))
             ORDER BY c.id",
        )?;
        let ids: Vec<i64> = st
            .query_map(
                params![WORKSPACE, actor.id, actor.role != Role::Guest],
                |r| r.get(0),
            )?
            .collect::<std::result::Result<_, _>>()?;
        let mut channels = Vec::new();
        for id in ids {
            let mut ch = channel_json(&c, id)?;
            let member = is_member(&c, id, actor.id)?;
            ch["member"] = json!(member);
            if member {
                let pos = read_position(&c, id, actor.id)?;
                for k in ["last_read", "unread", "mentions", "notify"] {
                    ch[k] = pos[k].clone();
                }
            }
            channels.push(ch);
        }
        let mut st = c.prepare(
            "SELECT id, name, display_name, role FROM users WHERE workspace_id = ?1 AND disabled = 0 AND (?2 OR id = ?3
               OR id IN (SELECT m2.user_id FROM members m1 JOIN members m2 ON m1.channel_id = m2.channel_id WHERE m1.user_id = ?3))
             ORDER BY id",
        )?;
        let users: Vec<Value> = st
            .query_map(
                params![WORKSPACE, actor.role != Role::Guest, actor.id],
                row_user,
            )?
            .map(|u| u.map(|u| u.json()))
            .collect::<std::result::Result<_, _>>()?;
        let max_upload = self.files().map(|f| f.max_upload);
        let rtc = self.rtc_for(actor);
        Ok(
            json!({"seq": seq, "me": actor.json(), "channels": channels, "users": users,
                  "limits": {"max_upload": max_upload, "max_files": MAX_FILES_PER_MESSAGE,
                             "max_p2p": MAX_P2P_SIZE},
                  "rtc": rtc}),
        )
    }

    /// Events after `since` that `user` may see now, oldest first.
    pub fn events_since(
        &self,
        user: &User,
        since: i64,
        limit: usize,
    ) -> std::result::Result<Vec<Value>, Resync> {
        let c = self.read().map_err(|_| Resync)?;
        let floor = get_floor(&c).map_err(|_| Resync)?;
        let max = current_seq(&c).map_err(|_| Resync)?.max(floor);
        // Before the floor: those events are gone. Past the end: the client
        // saw a different history (e.g. the server was restored from backup).
        if since < floor || since > max {
            return Err(Resync);
        }
        let mut st = c
            .prepare_cached(
                "SELECT seq, kind, channel_id, data FROM events WHERE seq > ?1 AND (
                     target_user = ?2
                     OR (all_users = 1 AND ?3)
                     OR channel_id IN (SELECT channel_id FROM members WHERE user_id = ?2))
                 ORDER BY seq LIMIT ?4",
            )
            .map_err(|_| Resync)?;
        let rows = st
            .query_map(
                params![since, user.id, user.role != Role::Guest, limit as i64],
                |r| {
                    let data: String = r.get(3)?;
                    Ok(json!({
                        "type": "event",
                        "seq": r.get::<_, i64>(0)?,
                        "kind": r.get::<_, String>(1)?,
                        "channel_id": r.get::<_, Option<i64>>(2)?,
                        "data": serde_json::from_str::<Value>(&data).unwrap_or(Value::Null),
                    }))
                },
            )
            .map_err(|_| Resync)?;
        rows.collect::<std::result::Result<_, _>>()
            .map_err(|_| Resync)
    }

    /// Like `events_since`, and also how far the log was scanned: a stream can
    /// move its cursor past events it may not see and not scan them again.
    pub fn events_since_upto(
        &self,
        user: &User,
        since: i64,
        limit: usize,
    ) -> std::result::Result<(Vec<Value>, i64), Resync> {
        // The head is read first: anything committed later has a higher seq
        // and is either in this read or comes after `upto`.
        let head = current_seq(&*self.read().map_err(|_| Resync)?).map_err(|_| Resync)?;
        let events = self.events_since(user, since, limit)?;
        let last = events
            .last()
            .and_then(|e| e["seq"].as_i64())
            .unwrap_or(since);
        let upto = if events.len() == limit {
            last
        } else {
            head.max(last).max(since)
        };
        Ok((events, upto))
    }

    /// Every event after `since`, for the shared live feed: rendered once, with
    /// who may see it decided now (the same rule as `events_since`, which a
    /// stream uses to catch up).
    pub fn feed_after(&self, since: i64, limit: usize) -> Result<Vec<FeedEvent>> {
        let c = self.read()?;
        let mut st = c.prepare_cached(
            "SELECT seq, kind, channel_id, target_user, all_users, data FROM events
             WHERE seq > ?1 ORDER BY seq LIMIT ?2",
        )?;
        type Row = (i64, String, Option<i64>, Option<i64>, bool, String);
        let rows: Vec<Row> = st
            .query_map(params![since, limit as i64], |r| {
                Ok((
                    r.get(0)?,
                    r.get(1)?,
                    r.get(2)?,
                    r.get(3)?,
                    r.get(4)?,
                    r.get(5)?,
                ))
            })?
            .collect::<std::result::Result<_, _>>()?;
        let mut members: HashMap<i64, Arc<HashSet<i64>>> = HashMap::new();
        let mut out = Vec::with_capacity(rows.len());
        for (seq, kind, channel_id, target_user, all_users, data) in rows {
            let readers = match channel_id {
                Some(ch) => Some(match members.get(&ch) {
                    Some(m) => m.clone(),
                    None => {
                        let mut st =
                            c.prepare_cached("SELECT user_id FROM members WHERE channel_id = ?1")?;
                        let m: HashSet<i64> = st
                            .query_map([ch], |r| r.get(0))?
                            .collect::<std::result::Result<_, _>>()?;
                        let m = Arc::new(m);
                        members.insert(ch, m.clone());
                        m
                    }
                }),
                None => None,
            };
            let text = json!({
                "type": "event",
                "seq": seq,
                "kind": kind,
                "channel_id": channel_id,
                "data": serde_json::from_str::<Value>(&data).unwrap_or(Value::Null),
            })
            .to_string();
            out.push(FeedEvent {
                seq,
                target_user,
                all_users,
                readers,
                text,
            });
        }
        Ok(out)
    }

    /// One small step of search index upkeep: merges up to `pages` pages of
    /// index segments. Returns whether there was work, so a caller repeats
    /// until there is none (the store is free between steps).
    pub fn search_merge_step(&self, pages: u32) -> Result<bool> {
        let c = self.lock();
        let before = c.total_changes();
        c.execute(
            "INSERT INTO search (search, rank) VALUES ('merge', ?1)",
            [pages],
        )?;
        // FTS5: fewer than two changes means the merge found nothing to do.
        Ok(c.total_changes() - before >= 2)
    }

    /// The seq of the last event that `events_since` would scan up to; used by
    /// streams to know where they are even when nothing visible happened.
    pub fn latest_seq(&self) -> i64 {
        *self.latest.borrow()
    }

    /// A consistent copy of the whole database at `dest` (a new file), taken
    /// while the server runs.
    pub fn backup_to(&self, dest: &Path) -> Result<()> {
        if dest.exists() {
            return Err(Error::Conflict(format!(
                "{} exists already",
                dest.display()
            )));
        }
        let d = dest
            .to_str()
            .ok_or_else(|| Error::Invalid("backup path: not UTF-8".to_string()))?;
        self.reader(false)?.execute("VACUUM INTO ?1", [d])?;
        Ok(())
    }

    /// After restoring a backup: event numbers jump far ahead and everything
    /// before is out of reach, so every client that saw the newer, lost
    /// history starts over instead of resuming into numbers that now mean
    /// something else.
    pub fn after_restore(&self) -> Result<i64> {
        let mut c = self.lock();
        let tx = c.transaction()?;
        let high = current_seq(&tx)?.max(get_floor(&tx)?);
        let jump = high + RESTORE_GAP;
        tx.execute("DELETE FROM events", [])?;
        // sqlite_sequence has no key on name: update, or add the row.
        if tx.execute(
            "UPDATE sqlite_sequence SET seq = ?1 WHERE name = 'events'",
            [jump],
        )? == 0
        {
            tx.execute(
                "INSERT INTO sqlite_sequence (name, seq) VALUES ('events', ?1)",
                [jump],
            )?;
        }
        tx.execute(
            "INSERT INTO meta (key, value) VALUES ('events_floor', ?1)
             ON CONFLICT (key) DO UPDATE SET value = excluded.value",
            [jump.to_string()],
        )?;
        tx.commit()?;
        self.latest.send_replace(jump);
        Ok(jump)
    }

    /// Deletes events up to and including `upto`. Clients behind that point
    /// are told to resync.
    pub fn prune_events(&self, upto: i64) -> Result<()> {
        let mut c = self.lock();
        let tx = c.transaction()?;
        let floor = get_floor(&tx)?;
        if upto <= floor {
            return Ok(());
        }
        tx.execute("DELETE FROM events WHERE seq <= ?1", [upto])?;
        tx.execute(
            "INSERT INTO meta (key, value) VALUES ('events_floor', ?1)
             ON CONFLICT (key) DO UPDATE SET value = excluded.value",
            [upto.to_string()],
        )?;
        tx.commit()?;
        Ok(())
    }
}

fn migrate(c: &Connection) -> Result<()> {
    c.execute_batch(
        "CREATE TABLE IF NOT EXISTS meta (key TEXT PRIMARY KEY, value TEXT NOT NULL);",
    )?;
    let v: i64 = c
        .query_row(
            "SELECT value FROM meta WHERE key = 'schema_version'",
            [],
            |r| r.get::<_, String>(0),
        )
        .optional()?
        .and_then(|s| s.parse().ok())
        .unwrap_or(0);
    if v > SCHEMA_VERSION {
        return Err(Error::Db(format!(
            "database schema v{v} is newer than this program (v{SCHEMA_VERSION})"
        )));
    }
    if v < 1 {
        c.execute_batch(
            "BEGIN;
            CREATE TABLE users (
                id INTEGER PRIMARY KEY,
                workspace_id INTEGER NOT NULL,
                name TEXT NOT NULL,
                display_name TEXT NOT NULL,
                password_hash TEXT,
                role TEXT NOT NULL CHECK (role IN ('admin', 'member', 'guest')),
                disabled INTEGER NOT NULL DEFAULT 0,
                created_at INTEGER NOT NULL,
                UNIQUE (workspace_id, name)
            );
            CREATE TABLE sessions (
                token_hash TEXT PRIMARY KEY,
                user_id INTEGER NOT NULL REFERENCES users(id),
                created_at INTEGER NOT NULL,
                expires_at INTEGER NOT NULL
            );
            CREATE TABLE channels (
                id INTEGER PRIMARY KEY,
                workspace_id INTEGER NOT NULL,
                kind TEXT NOT NULL CHECK (kind IN ('public', 'private', 'dm')),
                name TEXT NOT NULL,
                dm_key TEXT,
                created_by INTEGER NOT NULL REFERENCES users(id),
                created_at INTEGER NOT NULL
            );
            CREATE UNIQUE INDEX channels_name ON channels (workspace_id, name) WHERE kind != 'dm';
            CREATE UNIQUE INDEX channels_dm ON channels (workspace_id, dm_key) WHERE kind = 'dm';
            CREATE TABLE members (
                channel_id INTEGER NOT NULL REFERENCES channels(id),
                user_id INTEGER NOT NULL REFERENCES users(id),
                joined_at INTEGER NOT NULL,
                PRIMARY KEY (channel_id, user_id)
            ) WITHOUT ROWID;
            CREATE INDEX members_user ON members (user_id, channel_id);
            CREATE TABLE messages (
                id INTEGER PRIMARY KEY,
                channel_id INTEGER NOT NULL REFERENCES channels(id),
                user_id INTEGER NOT NULL REFERENCES users(id),
                body TEXT NOT NULL,
                created_at INTEGER NOT NULL,
                seq INTEGER
            );
            CREATE INDEX messages_channel ON messages (channel_id, id);
            CREATE TABLE nonces (
                user_id INTEGER NOT NULL,
                nonce TEXT NOT NULL,
                message_id INTEGER NOT NULL REFERENCES messages(id),
                created_at INTEGER NOT NULL,
                PRIMARY KEY (user_id, nonce)
            ) WITHOUT ROWID;
            CREATE TABLE events (
                seq INTEGER PRIMARY KEY AUTOINCREMENT,
                kind TEXT NOT NULL,
                channel_id INTEGER,
                target_user INTEGER,
                all_users INTEGER NOT NULL DEFAULT 0,
                data TEXT NOT NULL,
                created_at INTEGER NOT NULL
            );
            INSERT INTO meta (key, value) VALUES ('schema_version', '1')
                ON CONFLICT (key) DO UPDATE SET value = excluded.value;
            COMMIT;",
        )?;
    }
    if v < 2 {
        // Threads, edits, deletions, reactions, mentions, read positions.
        c.execute_batch(
            "BEGIN;
            ALTER TABLE messages ADD COLUMN thread_root INTEGER REFERENCES messages(id);
            ALTER TABLE messages ADD COLUMN edited_at INTEGER;
            ALTER TABLE messages ADD COLUMN deleted_at INTEGER;
            ALTER TABLE messages ADD COLUMN mention_channel INTEGER NOT NULL DEFAULT 0;
            CREATE INDEX messages_thread ON messages (thread_root, id) WHERE thread_root IS NOT NULL;
            ALTER TABLE members ADD COLUMN last_read INTEGER NOT NULL DEFAULT 0;
            CREATE TABLE reactions (
                id INTEGER PRIMARY KEY,
                message_id INTEGER NOT NULL REFERENCES messages(id),
                emoji TEXT NOT NULL,
                user_id INTEGER NOT NULL REFERENCES users(id),
                created_at INTEGER NOT NULL,
                UNIQUE (message_id, emoji, user_id)
            );
            CREATE TABLE mentions (
                user_id INTEGER NOT NULL REFERENCES users(id),
                message_id INTEGER NOT NULL REFERENCES messages(id),
                PRIMARY KEY (user_id, message_id)
            ) WITHOUT ROWID;
            CREATE INDEX mentions_message ON mentions (message_id);
            UPDATE meta SET value = '2' WHERE key = 'schema_version';
            COMMIT;",
        )?;
    }
    if v < 3 {
        // Search index: see `search_tokens`.
        c.execute_batch(
            "BEGIN;
            CREATE VIRTUAL TABLE search USING fts5(
                t, content = '', contentless_delete = 1,
                tokenize = 'unicode61 remove_diacritics 2');",
        )?;
        let fill = (|| -> Result<()> {
            let mut st = c.prepare("SELECT id, body FROM messages WHERE deleted_at IS NULL")?;
            let rows = st.query_map([], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?)))?;
            for row in rows {
                let (id, body) = row?;
                index_message(c, id, Some(&body))?;
            }
            c.execute(
                "UPDATE meta SET value = '3' WHERE key = 'schema_version'",
                [],
            )?;
            Ok(())
        })();
        match fill {
            Ok(()) => c.execute_batch("COMMIT;")?,
            Err(e) => {
                let _ = c.execute_batch("ROLLBACK;");
                return Err(e);
            }
        }
    }
    if v < 4 {
        // Uploaded files. The bytes live outside the database under `key`.
        c.execute_batch(
            "BEGIN;
            CREATE TABLE files (
                id INTEGER PRIMARY KEY,
                key TEXT NOT NULL UNIQUE,
                uploader INTEGER NOT NULL REFERENCES users(id),
                channel_id INTEGER NOT NULL REFERENCES channels(id),
                message_id INTEGER REFERENCES messages(id),
                name TEXT NOT NULL,
                size INTEGER NOT NULL,
                mime TEXT NOT NULL,
                created_at INTEGER NOT NULL
            );
            CREATE INDEX files_message ON files (message_id);
            CREATE INDEX files_pending ON files (created_at) WHERE message_id IS NULL;
            UPDATE meta SET value = '4' WHERE key = 'schema_version';
            COMMIT;",
        )?;
    }
    if v < 5 {
        // Files that stay in the sender's browser (peer to peer).
        c.execute_batch(
            "BEGIN;
            ALTER TABLE files ADD COLUMN storage TEXT NOT NULL DEFAULT 'disk'
                CHECK (storage IN ('disk', 'p2p'));
            UPDATE meta SET value = '5' WHERE key = 'schema_version';
            COMMIT;",
        )?;
    }
    if v < 6 {
        // Website inquiries: a visitor's channel, and whether staff took over.
        c.execute_batch(
            "BEGIN;
            CREATE TABLE inquiries (
                channel_id INTEGER PRIMARY KEY REFERENCES channels(id),
                visitor_id INTEGER NOT NULL REFERENCES users(id),
                handed_off INTEGER NOT NULL DEFAULT 0,
                created_at INTEGER NOT NULL
            );
            UPDATE meta SET value = '6' WHERE key = 'schema_version';
            COMMIT;",
        )?;
    }
    if v < 7 {
        // Website inquiries are mailed, not chatted: the visitor channels of
        // v6 go, and inquiries wait here only until mailed.
        c.execute_batch(
            "BEGIN;
            DROP TABLE inquiries;
            CREATE TABLE inquiry_mail (
                id INTEGER PRIMARY KEY,
                data TEXT NOT NULL,
                created_at INTEGER NOT NULL,
                attempts INTEGER NOT NULL,
                next_try INTEGER NOT NULL,
                last_error TEXT
            );
            UPDATE meta SET value = '7' WHERE key = 'schema_version';
            COMMIT;",
        )?;
    }
    if v < 8 {
        // Company accounts (OpenID Connect): which local user an issuer's
        // subject is.
        c.execute_batch(
            "BEGIN;
            CREATE TABLE oidc_links (
                issuer TEXT NOT NULL,
                subject TEXT NOT NULL,
                user_id INTEGER NOT NULL REFERENCES users(id),
                created_at INTEGER NOT NULL,
                PRIMARY KEY (issuer, subject)
            ) WITHOUT ROWID;
            UPDATE meta SET value = '8' WHERE key = 'schema_version';
            COMMIT;",
        )?;
    }
    if v < 9 {
        // Web Push: browsers' subscriptions, and notifications waiting to
        // be sent (message_id NULL: a test notification).
        c.execute_batch(
            "BEGIN;
            CREATE TABLE push_subs (
                id INTEGER PRIMARY KEY,
                user_id INTEGER NOT NULL REFERENCES users(id),
                endpoint TEXT NOT NULL UNIQUE,
                p256dh TEXT NOT NULL,
                auth TEXT NOT NULL,
                created_at INTEGER NOT NULL
            );
            CREATE INDEX push_subs_user ON push_subs (user_id);
            CREATE TABLE push_queue (
                id INTEGER PRIMARY KEY,
                user_id INTEGER NOT NULL,
                message_id INTEGER,
                created_at INTEGER NOT NULL
            );
            UPDATE meta SET value = '9' WHERE key = 'schema_version';
            COMMIT;",
        )?;
    }
    if v < 10 {
        // The search index is merged in the background in small steps
        // (`search_merge_step`), not inside the posting transaction: an
        // automatic merge of large segments held the store for hundreds of
        // milliseconds once the index held ~100k messages.
        c.execute_batch(
            "BEGIN;
            INSERT INTO search (search, rank) VALUES ('automerge', 0);
            UPDATE meta SET value = '10' WHERE key = 'schema_version';
            COMMIT;",
        )?;
    }
    if v < 11 {
        // Secret chats (store/secret.rs).
        c.execute_batch(secret::SCHEMA_V11)?;
    }
    if v < 12 {
        // Which device of a person is in use.
        c.execute_batch(secret::SCHEMA_V12)?;
    }
    if v < 13 {
        // Imported people, waiting to be claimed by a company sign-in.
        c.execute_batch(import::SCHEMA_V13)?;
    }
    if v < 14 {
        // Audit log of administrative actions.
        c.execute_batch(admin::SCHEMA_V14)?;
    }
    if v < 15 {
        // Calls in direct messages.
        c.execute_batch(calls::SCHEMA_V15)?;
    }
    if v < 16 {
        // Per-channel notification level (`set_notify`).
        c.execute_batch(
            "BEGIN;
            ALTER TABLE members ADD COLUMN notify TEXT NOT NULL DEFAULT 'default'
                CHECK (notify IN ('default', 'all', 'mute'));
            UPDATE meta SET value = '16' WHERE key = 'schema_version';
            COMMIT;",
        )?;
    }
    if v < 17 {
        // Previews of uploaded pictures (`set_thumb`).
        c.execute_batch(
            "BEGIN;
            ALTER TABLE files ADD COLUMN thumb_key TEXT;
            ALTER TABLE files ADD COLUMN thumb_mime TEXT;
            ALTER TABLE files ADD COLUMN width INTEGER;
            ALTER TABLE files ADD COLUMN height INTEGER;
            UPDATE meta SET value = '17' WHERE key = 'schema_version';
            COMMIT;",
        )?;
    }
    Ok(())
}

// ---- files ----

/// Deletes file rows matching `cond` (with one parameter) and returns how
/// many, and their keys and preview keys, for removing the stored bytes
/// after commit.
fn take_files(c: &Connection, cond: &str, arg: i64) -> Result<(usize, Vec<String>)> {
    let mut st = c.prepare(&format!("SELECT key, thumb_key FROM files WHERE {cond}"))?;
    let rows: Vec<(String, Option<String>)> = st
        .query_map([arg], |r| Ok((r.get(0)?, r.get(1)?)))?
        .collect::<std::result::Result<_, _>>()?;
    c.execute(&format!("DELETE FROM files WHERE {cond}"), [arg])?;
    let n = rows.len();
    let keys = rows
        .into_iter()
        .flat_map(|(k, t)| std::iter::once(k).chain(t))
        .collect();
    Ok((n, keys))
}

/// A file name for display and download: no path, no control characters,
/// at most 200 characters.
pub fn clean_file_name(name: &str) -> String {
    let base = name.rsplit(['/', '\\']).next().unwrap_or("");
    let n: String = base.chars().filter(|c| !c.is_control()).take(200).collect();
    let n = n.trim().trim_start_matches('.').to_string();
    if n.is_empty() { "file".to_string() } else { n }
}

fn file_json(c: &Connection, id: i64) -> Result<Value> {
    Ok(c.query_row(
        "SELECT id, name, size, mime, storage, uploader, thumb_key IS NOT NULL, width, height
         FROM files WHERE id = ?1",
        [id],
        |r| {
            let mut v = json!({"id": r.get::<_, i64>(0)?, "name": r.get::<_, String>(1)?,
                  "size": r.get::<_, i64>(2)?, "type": r.get::<_, String>(3)?,
                  "storage": r.get::<_, String>(4)?, "uploader": r.get::<_, i64>(5)?});
            if r.get::<_, bool>(6)? {
                // The picture's own size, so the page can keep room for it.
                v["thumb"] = json!(true);
                v["w"] = json!(r.get::<_, i64>(7)?);
                v["h"] = json!(r.get::<_, i64>(8)?);
            }
            Ok(v)
        },
    )?)
}

// ---- search ----
//
// Korean attaches particles and endings to words ("서버가", "서버에서"), so
// whole-word tokens do not find "서버" inside them, and a trigram index
// cannot look up the many two-syllable words. Instead every word is indexed
// as its overlapping two-character pieces ("서버가" -> "서버" "버가") and a
// search term becomes the phrase of its own pieces: any substring of two or
// more characters within a word is then found, in any script. Measured on a
// million generated Korean messages, it matched a full LIKE scan exactly, in
// well under a millisecond, with an index smaller than the trigram one
// (project notes, stage 4). Punctuation separates words and is not searched.

/// Index tokens for a text: two-character pieces of each word; a
/// one-character word is kept whole.
pub fn search_tokens(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    for word in text.split(|c: char| !c.is_alphanumeric()) {
        let cs: Vec<char> = word.chars().flat_map(char::to_lowercase).collect();
        match cs.len() {
            0 => {}
            1 => out.push(cs[0].to_string()),
            _ => out.extend(cs.windows(2).map(|w| w.iter().collect::<String>())),
        }
    }
    out
}

pub const MAX_SEARCH_CHARS: usize = 200;
pub const MAX_SEARCH_TERMS: usize = 10;

#[derive(Debug, PartialEq)]
pub struct SearchQuery {
    /// FTS5 query: one phrase per term, all required.
    pub fts: String,
    /// One-character terms, which the index cannot look up; matched with
    /// LIKE among the other terms' results.
    pub short: Vec<String>,
}

impl SearchQuery {
    pub fn parse(query: &str) -> Result<SearchQuery> {
        if query.chars().count() > MAX_SEARCH_CHARS {
            return Err(Error::Invalid(format!(
                "search: at most {MAX_SEARCH_CHARS} characters"
            )));
        }
        let terms: Vec<&str> = query.split_whitespace().collect();
        if terms.len() > MAX_SEARCH_TERMS {
            return Err(Error::Invalid(format!(
                "search: at most {MAX_SEARCH_TERMS} words"
            )));
        }
        let mut phrases = Vec::new();
        let mut short = Vec::new();
        for term in terms {
            let words: Vec<&str> = term
                .split(|c: char| !c.is_alphanumeric())
                .filter(|w| !w.is_empty())
                .collect();
            if words.is_empty() {
                continue;
            }
            if words.iter().all(|w| w.chars().count() == 1) {
                short.extend(words.iter().map(|w| w.to_lowercase()));
                continue;
            }
            // Tokens are letters and digits only, so they cannot break out
            // of the quotes.
            phrases.push(format!("\"{}\"", search_tokens(term).join(" ")));
        }
        if phrases.is_empty() {
            return Err(Error::Invalid(
                "search: use a word of at least two characters".to_string(),
            ));
        }
        Ok(SearchQuery {
            fts: phrases.join(" AND "),
            short,
        })
    }
}

fn like_escape(s: &str) -> String {
    s.replace('\\', "\\\\")
        .replace('%', "\\%")
        .replace('_', "\\_")
}

/// Replaces a message's entry in the search index (`None`: removes it).
fn index_message(c: &Connection, id: i64, body: Option<&str>) -> Result<()> {
    c.execute("DELETE FROM search WHERE rowid = ?1", [id])?;
    if let Some(b) = body {
        c.execute(
            "INSERT INTO search (rowid, t) VALUES (?1, ?2)",
            params![id, search_tokens(b).join(" ")],
        )?;
    }
    Ok(())
}

/// Message text: may be empty only when files carry the message.
fn check_text(body: &str, may_be_empty: bool) -> Result<&str> {
    let body = body.trim_end();
    if body.trim().is_empty() && !may_be_empty {
        return Err(Error::Invalid("empty message".to_string()));
    }
    if body.chars().count() > MAX_BODY_CHARS {
        return Err(Error::Invalid(format!(
            "message longer than {MAX_BODY_CHARS} characters"
        )));
    }
    Ok(body)
}

fn is_name_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-')
}

/// `@name` tokens (lower-cased) and whether the channel is mentioned
/// (`@channel`, `@here`, `@all`). An `@` right after a name character (as in
/// an e-mail address) does not start a mention. A trailing `.` is kept here
/// and dropped during resolution if no user has the longer name.
pub fn parse_mentions(body: &str) -> (Vec<String>, bool) {
    let mut names = Vec::new();
    let mut all = false;
    let mut prev: Option<char> = None;
    let mut it = body.char_indices().peekable();
    while let Some((i, c)) = it.next() {
        if c == '@' && !prev.is_some_and(is_name_char) {
            let start = i + 1;
            let mut end = start;
            while let Some(&(j, d)) = it.peek() {
                if !is_name_char(d) {
                    break;
                }
                end = j + d.len_utf8();
                prev = Some(d);
                it.next();
            }
            let name = body[start..end].to_ascii_lowercase();
            let bare = name.trim_end_matches('.');
            if CHANNEL_MENTIONS.contains(&bare) {
                all = true;
            } else if !name.is_empty() && !names.contains(&name) {
                names.push(name);
            }
            if end > start {
                continue;
            }
        }
        prev = Some(c);
    }
    (names, all)
}

/// Records which channel members a message mentions (people outside the
/// channel cannot see it, so mentioning them does nothing).
/// Queues notifications for a new message, to members with a subscription,
/// by their level for the channel: `all` gets every message; `default` gets
/// DMs, mentions (by name or @channel) and replies to threads they started;
/// `mute` gets only mentions by name. The worker skips those who have the
/// chat open.
fn queue_push(
    c: &Connection,
    message_id: i64,
    channel_id: i64,
    author: i64,
    thread_root: Option<i64>,
    mention_all: bool,
) -> Result<()> {
    c.execute(
        "INSERT INTO push_queue (user_id, message_id, created_at)
         SELECT m.user_id, ?1, ?2 FROM members m JOIN users u ON u.id = m.user_id
         WHERE m.channel_id = ?3 AND m.user_id != ?4 AND u.disabled = 0
           AND EXISTS (SELECT 1 FROM push_subs p WHERE p.user_id = m.user_id)
           AND (m.notify = 'all'
                OR EXISTS (SELECT 1 FROM mentions x WHERE x.message_id = ?1 AND x.user_id = m.user_id)
                OR (m.notify = 'default'
                    AND ((SELECT kind FROM channels WHERE id = ?3) = 'dm'
                         OR ?5
                         OR m.user_id = (SELECT user_id FROM messages WHERE id = ?6))))",
        params![message_id, now(), channel_id, author, mention_all, thread_root],
    )?;
    Ok(())
}

#[derive(Clone)]
pub struct PushSub {
    pub id: i64,
    pub endpoint: String,
    pub p256dh: String,
    pub auth: String,
}

pub enum PushNote {
    Test,
    /// Someone is calling.
    Call {
        channel_id: i64,
        caller: String,
        video: bool,
    },
    /// A message in a secret chat: nothing about it is shown.
    Secret {
        chat_id: i64,
    },
    Message {
        channel_id: i64,
        message_id: i64,
        /// Channel name; None for direct messages.
        channel: Option<String>,
        sender: String,
        text: String,
    },
}

pub struct PushJob {
    pub user_id: i64,
    /// Send even if the user has the chat open (test notifications).
    pub always: bool,
    pub note: PushNote,
    pub subs: Vec<PushSub>,
}

fn set_mentions(c: &Connection, message_id: i64, channel_id: i64, names: &[String]) -> Result<()> {
    c.execute("DELETE FROM mentions WHERE message_id = ?1", [message_id])?;
    let mut find = c.prepare_cached(
        "SELECT u.id FROM users u JOIN members m ON m.user_id = u.id AND m.channel_id = ?1
         WHERE u.workspace_id = ?2 AND u.name = ?3 AND u.disabled = 0",
    )?;
    for name in names {
        let mut id: Option<i64> = None;
        for candidate in [name.as_str(), name.trim_end_matches('.')] {
            if candidate.is_empty() {
                continue;
            }
            id = find
                .query_row(params![channel_id, WORKSPACE, candidate], |r| r.get(0))
                .optional()?;
            if id.is_some() {
                break;
            }
        }
        if let Some(uid) = id {
            c.execute(
                "INSERT OR IGNORE INTO mentions (user_id, message_id) VALUES (?1, ?2)",
                params![uid, message_id],
            )?;
        }
    }
    Ok(())
}

/// The reader's position in a channel and what is unread after it: top-level
/// messages from others, and messages (replies included) that mention them.
fn read_position(c: &Connection, channel_id: i64, user_id: i64) -> Result<Value> {
    let (last_read, notify): (i64, String) = c.query_row(
        "SELECT last_read, notify FROM members WHERE channel_id = ?1 AND user_id = ?2",
        params![channel_id, user_id],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    let (unread, mentions): (i64, i64) = c.query_row(
        "SELECT
            count(*) FILTER (WHERE m.thread_root IS NULL),
            count(*) FILTER (WHERE m.mention_channel = 1
                OR EXISTS (SELECT 1 FROM mentions x WHERE x.user_id = ?2 AND x.message_id = m.id))
         FROM messages m
         WHERE m.channel_id = ?1 AND m.id > ?3 AND m.user_id != ?2 AND m.deleted_at IS NULL",
        params![channel_id, user_id, last_read],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    Ok(
        json!({"channel_id": channel_id, "last_read": last_read, "unread": unread, "mentions": mentions,
               "notify": notify}),
    )
}

struct MessageRef {
    channel_id: i64,
    user_id: i64,
    thread_root: Option<i64>,
    deleted: bool,
}

fn message_ref(c: &Connection, id: i64) -> Result<MessageRef> {
    c.query_row(
        "SELECT channel_id, user_id, thread_root, deleted_at IS NOT NULL FROM messages WHERE id = ?1",
        [id],
        |r| {
            Ok(MessageRef {
                channel_id: r.get(0)?,
                user_id: r.get(1)?,
                thread_root: r.get(2)?,
                deleted: r.get(3)?,
            })
        },
    )
    .optional()?
    .ok_or(Error::NotFound)
}

/// A message in a channel the actor is a member of (needed to change it).
fn visible_message(c: &Connection, actor: &User, id: i64) -> Result<MessageRef> {
    let m = message_ref(c, id)?;
    channel_kind(c, m.channel_id)?;
    if !is_member(c, m.channel_id, actor.id)? {
        return Err(Error::NotFound);
    }
    Ok(m)
}

/// A message the actor may read (members, and non-guests in public channels).
fn readable_message(c: &Connection, actor: &User, id: i64) -> Result<MessageRef> {
    let m = message_ref(c, id)?;
    if !may_read(c, actor, m.channel_id)? {
        return Err(Error::NotFound);
    }
    Ok(m)
}

fn may_read(c: &Connection, actor: &User, channel_id: i64) -> Result<bool> {
    let kind = channel_kind(c, channel_id)?;
    Ok(is_member(c, channel_id, actor.id)? || (kind == "public" && actor.role != Role::Guest))
}

/// After an edit or deletion the old text must not live on in the event
/// log (a resuming client would still receive it). Earlier events about the
/// message are rewritten to its current state; clients apply them in order
/// and end in the same place.
fn scrub_events(c: &Connection, message_id: i64, channel_id: i64) -> Result<()> {
    let now = message_json(c, message_id)?;
    c.execute(
        "UPDATE events SET data = ?1
         WHERE channel_id = ?2 AND kind IN ('message_posted', 'message_updated')
           AND json_extract(data, '$.id') = ?3",
        params![now.to_string(), channel_id, message_id],
    )?;
    Ok(())
}

fn emit_message_updated(c: &Connection, id: i64) -> Result<i64> {
    let msg = message_json(c, id)?;
    let channel_id = msg["channel_id"].as_i64();
    emit(c, "message_updated", channel_id, None, false, &msg)
}

fn emit(
    tx: &Connection,
    kind: &str,
    channel_id: Option<i64>,
    target_user: Option<i64>,
    all_users: bool,
    data: &Value,
) -> Result<i64> {
    tx.execute(
        "INSERT INTO events (kind, channel_id, target_user, all_users, data, created_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
        params![
            kind,
            channel_id,
            target_user,
            all_users,
            data.to_string(),
            now()
        ],
    )?;
    Ok(tx.last_insert_rowid())
}

fn current_seq(c: &Connection) -> Result<i64> {
    // AUTOINCREMENT keeps the high-water mark even when events are pruned.
    Ok(c.query_row(
        "SELECT coalesce((SELECT seq FROM sqlite_sequence WHERE name = 'events'), 0)",
        [],
        |r| r.get(0),
    )?)
}

fn get_floor(c: &Connection) -> Result<i64> {
    Ok(c.query_row(
        "SELECT value FROM meta WHERE key = 'events_floor'",
        [],
        |r| r.get::<_, String>(0),
    )
    .optional()?
    .and_then(|s| s.parse().ok())
    .unwrap_or(0))
}

fn row_user(r: &rusqlite::Row) -> rusqlite::Result<User> {
    let role: String = r.get(3)?;
    Ok(User {
        id: r.get(0)?,
        name: r.get(1)?,
        display_name: r.get(2)?,
        role: Role::parse(&role).unwrap_or(Role::Guest),
    })
}

fn get_user(c: &Connection, id: i64) -> Result<User> {
    c.query_row(
        "SELECT id, name, display_name, role FROM users WHERE id = ?1 AND workspace_id = ?2 AND disabled = 0",
        params![id, WORKSPACE],
        row_user,
    )
    .optional()?
    .ok_or(Error::NotFound)
}

fn channel_kind(c: &Connection, id: i64) -> Result<String> {
    c.query_row(
        "SELECT kind FROM channels WHERE id = ?1 AND workspace_id = ?2",
        params![id, WORKSPACE],
        |r| r.get(0),
    )
    .optional()?
    .ok_or(Error::NotFound)
}

fn is_member(c: &Connection, channel_id: i64, user_id: i64) -> Result<bool> {
    Ok(c.query_row(
        "SELECT count(*) FROM members WHERE channel_id = ?1 AND user_id = ?2",
        params![channel_id, user_id],
        |r| r.get::<_, i64>(0),
    )? > 0)
}

fn add_member_row(c: &Connection, channel_id: i64, user_id: i64) -> Result<()> {
    c.execute(
        "INSERT INTO members (channel_id, user_id, joined_at) VALUES (?1, ?2, ?3)",
        params![channel_id, user_id, now()],
    )?;
    Ok(())
}

fn add_member_with_event(c: &Connection, channel_id: i64, user_id: i64, by: i64) -> Result<i64> {
    add_member_row(c, channel_id, user_id)?;
    let ch = channel_json(c, channel_id)?;
    emit(
        c,
        "member_joined",
        Some(channel_id),
        Some(user_id),
        false,
        &json!({"channel_id": channel_id, "user_id": user_id, "by": by, "channel": ch}),
    )
}

fn channel_json(c: &Connection, id: i64) -> Result<Value> {
    let (kind, name, created_by): (String, String, i64) = c.query_row(
        "SELECT kind, name, created_by FROM channels WHERE id = ?1",
        [id],
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
    )?;
    let mut st =
        c.prepare_cached("SELECT user_id FROM members WHERE channel_id = ?1 ORDER BY user_id")?;
    let members: Vec<i64> = st
        .query_map([id], |r| r.get(0))?
        .collect::<std::result::Result<_, _>>()?;
    Ok(json!({"id": id, "kind": kind, "name": name, "created_by": created_by, "members": members}))
}

fn message_json(c: &Connection, id: i64) -> Result<Value> {
    let mut v = c.query_row(
        "SELECT id, channel_id, user_id, body, created_at, seq, thread_root, edited_at,
                deleted_at IS NOT NULL, mention_channel,
                (SELECT count(*) FROM messages r WHERE r.thread_root = m.id),
                (SELECT max(created_at) FROM messages r WHERE r.thread_root = m.id)
         FROM messages m WHERE id = ?1",
        [id],
        |r| {
            Ok(json!({
                "id": r.get::<_, i64>(0)?,
                "channel_id": r.get::<_, i64>(1)?,
                "user_id": r.get::<_, i64>(2)?,
                "body": r.get::<_, String>(3)?,
                "created_at": r.get::<_, i64>(4)?,
                "seq": r.get::<_, Option<i64>>(5)?,
                "thread_root": r.get::<_, Option<i64>>(6)?,
                "edited_at": r.get::<_, Option<i64>>(7)?,
                "deleted": r.get::<_, bool>(8)?,
                "mention_channel": r.get::<_, bool>(9)?,
                "reply_count": r.get::<_, i64>(10)?,
                "last_reply_at": r.get::<_, Option<i64>>(11)?,
            }))
        },
    )?;
    let mut st =
        c.prepare_cached("SELECT emoji, user_id FROM reactions WHERE message_id = ?1 ORDER BY id")?;
    // Grouped by emoji, in the order each emoji was first used (ids are
    // assigned in insertion order; timestamps can tie).
    let mut reactions: Vec<(String, Vec<i64>)> = Vec::new();
    for row in st.query_map([id], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)))? {
        let (emoji, uid) = row?;
        match reactions.iter_mut().find(|(e, _)| *e == emoji) {
            Some((_, users)) => users.push(uid),
            None => reactions.push((emoji, vec![uid])),
        }
    }
    v["reactions"] = reactions
        .into_iter()
        .map(|(emoji, users)| json!({"emoji": emoji, "users": users}))
        .collect();
    let mut st =
        c.prepare_cached("SELECT user_id FROM mentions WHERE message_id = ?1 ORDER BY user_id")?;
    let mentions: Vec<i64> = st
        .query_map([id], |r| r.get(0))?
        .collect::<std::result::Result<_, _>>()?;
    v["mentions"] = json!(mentions);
    let mut st = c.prepare_cached("SELECT id FROM files WHERE message_id = ?1 ORDER BY id")?;
    let fids: Vec<i64> = st
        .query_map([id], |r| r.get(0))?
        .collect::<std::result::Result<_, _>>()?;
    v["files"] = fids
        .into_iter()
        .map(|f| file_json(c, f))
        .collect::<Result<Vec<_>>>()?
        .into();
    Ok(v)
}
