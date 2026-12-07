//! Voice and video calls in direct messages. The media goes browser to
//! browser (WebRTC, encrypted with DTLS-SRTP); the server only keeps who is
//! in which call, tells the others, and passes the connection signals on
//! (`signal.rs`, never stored).

use super::{Error, Result, Store, User, channel_kind, emit, is_member};
use crate::util::now;
use rusqlite::{Connection, OptionalExtension, params};
use serde_json::{Value, json};

/// People in one call at most: every browser sends to every other one.
pub const MAX_IN_CALL: i64 = 4;

pub(super) const SCHEMA_V15: &str = "BEGIN;
    CREATE TABLE calls (
        id INTEGER PRIMARY KEY,
        channel_id INTEGER NOT NULL REFERENCES channels(id),
        started_by INTEGER NOT NULL REFERENCES users(id),
        video INTEGER NOT NULL,
        started_at INTEGER NOT NULL,
        ended_at INTEGER
    );
    CREATE INDEX calls_channel ON calls (channel_id) WHERE ended_at IS NULL;
    CREATE TABLE call_members (
        call_id INTEGER NOT NULL REFERENCES calls(id),
        user_id INTEGER NOT NULL REFERENCES users(id),
        joined_at INTEGER,
        left_at INTEGER,
        declined INTEGER NOT NULL DEFAULT 0,
        PRIMARY KEY (call_id, user_id)
    ) WITHOUT ROWID;
    ALTER TABLE push_queue ADD COLUMN call_id INTEGER;
    UPDATE meta SET value = '15' WHERE key = 'schema_version';
    COMMIT;";

pub(super) fn call_json(c: &Connection, id: i64) -> Result<Value> {
    let (channel, by, video, started, ended): (i64, i64, bool, i64, Option<i64>) = c
        .query_row(
            "SELECT channel_id, started_by, video, started_at, ended_at FROM calls WHERE id = ?1",
            [id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
        )
        .optional()?
        .ok_or(Error::NotFound)?;
    let mut st = c.prepare_cached(
        "SELECT user_id FROM call_members WHERE call_id = ?1 AND joined_at IS NOT NULL AND left_at IS NULL ORDER BY joined_at, user_id",
    )?;
    let active: Vec<i64> = st
        .query_map([id], |r| r.get(0))?
        .collect::<std::result::Result<_, _>>()?;
    let mut st =
        c.prepare_cached("SELECT user_id FROM call_members WHERE call_id = ?1 AND declined = 1")?;
    let declined: Vec<i64> = st
        .query_map([id], |r| r.get(0))?
        .collect::<std::result::Result<_, _>>()?;
    Ok(json!({
        "id": id, "channel_id": channel, "started_by": by, "video": video,
        "started_at": started, "ended_at": ended, "active": active, "declined": declined,
    }))
}

/// Ends the call if nobody is left in it, or if everyone else declined.
fn maybe_end(c: &Connection, id: i64) -> Result<()> {
    let v = call_json(c, id)?;
    if !v["ended_at"].is_null() {
        return Ok(());
    }
    let active = v["active"].as_array().map_or(0, Vec::len) as i64;
    let others: i64 = c.query_row(
        "SELECT count(*) FROM members m WHERE m.channel_id = ?1 AND m.user_id != ?2",
        params![v["channel_id"].as_i64(), v["started_by"].as_i64()],
        |r| r.get(0),
    )?;
    let declined = v["declined"].as_array().map_or(0, Vec::len) as i64;
    let alone_and_refused = active <= 1 && others > 0 && declined >= others;
    // One to one: when either hangs up (or the other declined), it is over.
    let left: i64 = c.query_row(
        "SELECT count(*) FROM call_members WHERE call_id = ?1 AND (left_at IS NOT NULL OR declined = 1)",
        [id],
        |r| r.get(0),
    )?;
    let pair_broken = others == 1 && active < 2 && left > 0;
    if active == 0 || alone_and_refused || pair_broken {
        c.execute(
            "UPDATE calls SET ended_at = ?1 WHERE id = ?2",
            params![crate::util::now_ms(), id],
        )?;
        c.execute(
            "UPDATE call_members SET left_at = ?1 WHERE call_id = ?2 AND joined_at IS NOT NULL AND left_at IS NULL",
            params![crate::util::now_ms(), id],
        )?;
    }
    Ok(())
}

fn active_call(c: &Connection, channel: i64) -> Result<Option<i64>> {
    Ok(c.query_row(
        "SELECT id FROM calls WHERE channel_id = ?1 AND ended_at IS NULL",
        [channel],
        |r| r.get(0),
    )
    .optional()?)
}

impl Store {
    /// Starts a call in a direct message (or joins the one already going).
    pub fn start_call(&self, actor: &User, channel: i64, video: bool) -> Result<Value> {
        let mut c = self.lock();
        let tx = c.transaction()?;
        if channel_kind(&tx, channel)? != "dm" {
            return Err(Error::Invalid("calls are in direct messages".to_string()));
        }
        if !is_member(&tx, channel, actor.id)? {
            return Err(Error::NotFound);
        }
        let id = match active_call(&tx, channel)? {
            Some(id) => id,
            None => {
                tx.execute(
                    "INSERT INTO calls (channel_id, started_by, video, started_at) VALUES (?1, ?2, ?3, ?4)",
                    params![channel, actor.id, video, crate::util::now_ms()],
                )?;
                let id = tx.last_insert_rowid();
                // Ring the others who are not here (others see the event).
                tx.execute(
                    "INSERT INTO push_queue (user_id, message_id, created_at, call_id)
                     SELECT m.user_id, NULL, ?1, ?2 FROM members m
                     WHERE m.channel_id = ?3 AND m.user_id != ?4
                       AND EXISTS (SELECT 1 FROM push_subs p WHERE p.user_id = m.user_id)",
                    params![now(), id, channel, actor.id],
                )?;
                id
            }
        };
        join(&tx, id, actor.id)?;
        let v = call_json(&tx, id)?;
        let seq = emit(&tx, "call_updated", Some(channel), None, false, &v)?;
        self.committed(tx, Some(seq))?;
        Ok(v)
    }

    pub fn join_call(&self, actor: &User, id: i64) -> Result<Value> {
        self.call_change(actor, id, |tx| join(tx, id, actor.id))
    }

    pub fn leave_call(&self, actor: &User, id: i64) -> Result<Value> {
        self.call_change(actor, id, |tx| {
            tx.execute(
                "UPDATE call_members SET left_at = ?1 WHERE call_id = ?2 AND user_id = ?3 AND left_at IS NULL",
                params![crate::util::now_ms(), id, actor.id],
            )?;
            Ok(())
        })
    }

    pub fn decline_call(&self, actor: &User, id: i64) -> Result<Value> {
        self.call_change(actor, id, |tx| {
            tx.execute(
                "INSERT INTO call_members (call_id, user_id, declined) VALUES (?1, ?2, 1)
                 ON CONFLICT (call_id, user_id) DO UPDATE SET declined = 1",
                params![id, actor.id],
            )?;
            Ok(())
        })
    }

    fn call_change(
        &self,
        actor: &User,
        id: i64,
        f: impl FnOnce(&Connection) -> Result<()>,
    ) -> Result<Value> {
        let mut c = self.lock();
        let tx = c.transaction()?;
        let v = call_json(&tx, id)?;
        let channel = v["channel_id"].as_i64().unwrap_or(0);
        if !is_member(&tx, channel, actor.id)? {
            return Err(Error::NotFound);
        }
        if !v["ended_at"].is_null() {
            return Err(Error::Conflict("the call has ended".to_string()));
        }
        f(&tx)?;
        maybe_end(&tx, id)?;
        let v = call_json(&tx, id)?;
        let seq = emit(&tx, "call_updated", Some(channel), None, false, &v)?;
        self.committed(tx, Some(seq))?;
        Ok(v)
    }

    /// Whether `actor` may pass a connection signal to `to` in call `id`:
    /// the sender is in the call, the receiver is in it or may join it.
    pub fn may_call_signal(&self, actor: &User, id: i64, to: i64) -> Result<()> {
        let c = self.lock();
        let v = call_json(&c, id)?;
        if !v["ended_at"].is_null() {
            return Err(Error::Conflict("the call has ended".to_string()));
        }
        let channel = v["channel_id"].as_i64().unwrap_or(0);
        let in_call = |u: i64| {
            v["active"]
                .as_array()
                .is_some_and(|a| a.iter().any(|x| *x == u))
        };
        if !in_call(actor.id) {
            return Err(Error::Forbidden);
        }
        if to == actor.id || !is_member(&c, channel, to)? {
            return Err(Error::NotFound);
        }
        Ok(())
    }

    /// The calls going on now, with their people (for upkeep).
    pub fn active_calls(&self) -> Result<Vec<Value>> {
        let c = self.lock();
        let mut st = c.prepare("SELECT id FROM calls WHERE ended_at IS NULL")?;
        let ids: Vec<i64> = st
            .query_map([], |r| r.get(0))?
            .collect::<std::result::Result<_, _>>()?;
        ids.into_iter().map(|id| call_json(&c, id)).collect()
    }

    /// Takes people out of a call whose chat is closed everywhere (their
    /// browser went away without hanging up); ends calls left empty.
    pub fn drop_from_call(&self, id: i64, user: i64) -> Result<()> {
        let mut c = self.lock();
        let tx = c.transaction()?;
        tx.execute(
            "UPDATE call_members SET left_at = ?1 WHERE call_id = ?2 AND user_id = ?3 AND left_at IS NULL",
            params![crate::util::now_ms(), id, user],
        )?;
        maybe_end(&tx, id)?;
        let v = call_json(&tx, id)?;
        let seq = emit(
            &tx,
            "call_updated",
            v["channel_id"].as_i64(),
            None,
            false,
            &v,
        )?;
        self.committed(tx, Some(seq))
    }
}

fn join(c: &Connection, id: i64, user: i64) -> Result<()> {
    let active: i64 = c.query_row(
        "SELECT count(*) FROM call_members WHERE call_id = ?1 AND joined_at IS NOT NULL AND left_at IS NULL AND user_id != ?2",
        params![id, user],
        |r| r.get(0),
    )?;
    if active >= MAX_IN_CALL {
        return Err(Error::Conflict(format!(
            "at most {MAX_IN_CALL} people in a call"
        )));
    }
    c.execute(
        "INSERT INTO call_members (call_id, user_id, joined_at) VALUES (?1, ?2, ?3)
         ON CONFLICT (call_id, user_id) DO UPDATE SET joined_at = excluded.joined_at, left_at = NULL, declined = 0",
        params![id, user, crate::util::now_ms()],
    )?;
    Ok(())
}
