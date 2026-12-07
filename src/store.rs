//! SQLite storage and the event log.
//!
//! Every change that clients need to see is written as an event in the same
//! transaction as the change itself. Events get a server-wide, strictly
//! increasing `seq`; clients resume a stream from the last seq they saw.
//! Who may see an event is decided when it is read (see `events_since`), from
//! the reader's memberships at that moment.

use crate::util::{now, now_ms, random_token, token_hash};
use rusqlite::{Connection, OptionalExtension, Transaction, params};
use serde_json::{Value, json};
use std::path::Path;
use std::sync::{Mutex, MutexGuard};
use tokio::sync::watch;

pub const SCHEMA_VERSION: i64 = 1;
pub const MAX_BODY_CHARS: usize = 8000;
pub const MAX_DM_MEMBERS: usize = 8;
pub const SESSION_SECS: i64 = 30 * 86400;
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

pub struct Store {
    conn: Mutex<Connection>,
    latest: watch::Sender<i64>,
}

pub fn valid_user_name(n: &str) -> bool {
    (1..=32).contains(&n.len())
        && n.bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b"._-".contains(&b))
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
        Self::init(conn)
    }

    pub fn open_in_memory() -> Result<Store> {
        Self::init(Connection::open_in_memory()?)
    }

    fn init(conn: Connection) -> Result<Store> {
        conn.busy_timeout(std::time::Duration::from_secs(5))?;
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
            latest,
        })
    }

    fn lock(&self) -> MutexGuard<'_, Connection> {
        self.conn.lock().unwrap_or_else(|p| p.into_inner())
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
    pub fn user_for_login(&self, name: &str) -> Result<Option<(User, String)>> {
        let c = self.lock();
        Ok(c.query_row(
            "SELECT id, name, display_name, role, password_hash FROM users
             WHERE workspace_id = ?1 AND name = ?2 AND disabled = 0",
            params![WORKSPACE, name],
            |r| Ok((row_user(r)?, r.get(4)?)),
        )
        .optional()?)
    }

    pub fn user(&self, id: i64) -> Result<User> {
        let c = self.lock();
        get_user(&c, id)
    }

    pub fn create_session(&self, user_id: i64) -> Result<String> {
        let token = random_token();
        let c = self.lock();
        let t = now();
        c.execute("DELETE FROM sessions WHERE expires_at < ?1", [t])?;
        c.execute(
            "INSERT INTO sessions (token_hash, user_id, created_at, expires_at) VALUES (?1, ?2, ?3, ?4)",
            params![token_hash(&token), user_id, t, t + SESSION_SECS],
        )?;
        Ok(token)
    }

    pub fn session_user(&self, token: &str) -> Result<Option<User>> {
        let c = self.lock();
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
        let body = body.trim_end();
        if body.trim().is_empty() {
            return Err(Error::Invalid("empty message".to_string()));
        }
        if body.chars().count() > MAX_BODY_CHARS {
            return Err(Error::Invalid(format!(
                "message longer than {MAX_BODY_CHARS} characters"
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
        tx.execute(
            "INSERT INTO messages (channel_id, user_id, body, created_at) VALUES (?1, ?2, ?3, ?4)",
            params![channel_id, actor.id, body, now_ms()],
        )?;
        let mid = tx.last_insert_rowid();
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
        self.committed(tx, Some(seq))?;
        Ok((msg, true))
    }

    /// Newest first, older than `before` (a message id) when given.
    pub fn messages(
        &self,
        actor: &User,
        channel_id: i64,
        before: Option<i64>,
        limit: usize,
    ) -> Result<Vec<Value>> {
        let c = self.lock();
        let kind = channel_kind(&c, channel_id)?;
        let member = is_member(&c, channel_id, actor.id)?;
        let may_read = member || (kind == "public" && actor.role != Role::Guest);
        if !may_read {
            return Err(Error::NotFound);
        }
        let mut st = c.prepare(
            "SELECT id FROM messages WHERE channel_id = ?1 AND id < ?2 ORDER BY id DESC LIMIT ?3",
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
    /// Read under one lock, so the snapshot and the seq agree.
    pub fn state(&self, actor: &User) -> Result<Value> {
        let c = self.lock();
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
            ch["member"] = json!(is_member(&c, id, actor.id)?);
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
        Ok(json!({"seq": seq, "me": actor.json(), "channels": channels, "users": users}))
    }

    /// Events after `since` that `user` may see now, oldest first.
    pub fn events_since(
        &self,
        user: &User,
        since: i64,
        limit: usize,
    ) -> std::result::Result<Vec<Value>, Resync> {
        let c = self.lock();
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

    /// The seq of the last event that `events_since` would scan up to; used by
    /// streams to know where they are even when nothing visible happened.
    pub fn latest_seq(&self) -> i64 {
        *self.latest.borrow()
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
    Ok(())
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
    Ok(c.query_row(
        "SELECT id, channel_id, user_id, body, created_at, seq FROM messages WHERE id = ?1",
        [id],
        |r| {
            Ok(json!({
                "id": r.get::<_, i64>(0)?,
                "channel_id": r.get::<_, i64>(1)?,
                "user_id": r.get::<_, i64>(2)?,
                "body": r.get::<_, String>(3)?,
                "created_at": r.get::<_, i64>(4)?,
                "seq": r.get::<_, Option<i64>>(5)?,
            }))
        },
    )?)
}
