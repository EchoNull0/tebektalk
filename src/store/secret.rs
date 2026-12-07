//! Secret chats: one-to-one, end-to-end encrypted between two devices
//! (web/e2ee.js). The server keeps public keys, hands out one-time prekeys
//! once, and relays ciphertext it cannot read, deleting each message when
//! the receiving device confirms it. Nothing here touches the normal message
//! tables, so search, mentions, history and notification previews never see
//! secret chats.

use super::{Error, Result, Role, Store, User, emit, get_user};
use crate::util::now;
use base64::Engine;
use rusqlite::{Connection, OptionalExtension, params};
use serde_json::{Value, json};

const B64: base64::engine::GeneralPurpose = base64::engine::general_purpose::STANDARD;
/// Devices with secret-chat keys per person; a new one beyond this replaces
/// the one used longest ago.
pub const MAX_DEVICES: i64 = 10;
/// One-time prekeys kept per device.
pub const MAX_PREKEYS: i64 = 100;
/// Size of one encrypted message as the client sends it (JSON).
pub const MAX_CIPHERTEXT: usize = 32 * 1024;
/// Undelivered messages per receiving device.
pub const MAX_PENDING: i64 = 5000;
/// Undelivered messages are dropped after this long (the device is gone).
pub const PENDING_SECS: i64 = 30 * 86400;

const IK_LABEL: &[u8] = b"tebektalk e2ee v1 identity";
const SPK_LABEL: &[u8] = b"tebektalk e2ee v1 signed prekey";

fn invalid(msg: &str) -> Error {
    Error::Invalid(msg.to_string())
}

/// A P-256 public key: base64 of the 65-byte uncompressed point.
fn point(v: &Value, what: &str) -> Result<Vec<u8>> {
    let b = v
        .as_str()
        .and_then(|s| B64.decode(s).ok())
        .ok_or_else(|| invalid(&format!("{what}: base64 public key")))?;
    if b.len() != 65 || b[0] != 4 || p256::PublicKey::from_sec1_bytes(&b).is_err() {
        return Err(invalid(&format!("{what}: not a P-256 public key")));
    }
    Ok(b)
}

/// Checks a WebCrypto ECDSA P-256/SHA-256 signature (raw r||s).
fn verify(sk: &[u8], msg: &[u8], sig: &Value, what: &str) -> Result<()> {
    use p256::ecdsa::signature::Verifier;
    let sig = sig
        .as_str()
        .and_then(|s| B64.decode(s).ok())
        .and_then(|b| p256::ecdsa::Signature::from_slice(&b).ok())
        .ok_or_else(|| invalid(&format!("{what}: signature")))?;
    let key = p256::ecdsa::VerifyingKey::from_sec1_bytes(sk).map_err(|_| invalid("sk"))?;
    key.verify(msg, &sig)
        .map_err(|_| invalid(&format!("{what}: signature does not verify")))
}

fn prekey_id(v: &Value) -> Result<i64> {
    v.as_i64()
        .filter(|n| (1..=u32::MAX as i64).contains(n))
        .ok_or_else(|| invalid("prekey id: 1 to 2^32-1"))
}

/// Checks a signed prekey `{id, pub, sig}` against the device's keys.
fn signed_prekey(spk: &Value, ik: &[u8], sk: &[u8]) -> Result<(i64, String, String)> {
    let id = prekey_id(&spk["id"])?;
    let p = point(&spk["pub"], "spk.pub")?;
    let mut msg = SPK_LABEL.to_vec();
    msg.extend_from_slice(&(id as u32).to_be_bytes());
    msg.extend_from_slice(ik);
    msg.extend_from_slice(&p);
    verify(sk, &msg, &spk["sig"], "spk")?;
    Ok((
        id,
        B64.encode(&p),
        spk["sig"].as_str().unwrap_or("").to_string(),
    ))
}

fn add_prekeys(c: &Connection, device: i64, opks: &Value) -> Result<usize> {
    let Some(list) = opks.as_array() else {
        return Err(invalid("opks: list of {id, pub}"));
    };
    let have: i64 = c.query_row(
        "SELECT count(*) FROM e2e_prekeys WHERE device_id = ?1",
        [device],
        |r| r.get(0),
    )?;
    if have + list.len() as i64 > MAX_PREKEYS {
        return Err(invalid(&format!("at most {MAX_PREKEYS} one-time prekeys")));
    }
    // Ids only grow, so an id is never given twice, even after its key was
    // used and deleted: a reused id could pair a new key with a session
    // started against the old one.
    let mut max: i64 = c.query_row(
        "SELECT opk_max FROM e2e_devices WHERE id = ?1",
        [device],
        |r| r.get(0),
    )?;
    for o in list {
        let id = prekey_id(&o["id"])?;
        let p = point(&o["pub"], "opk.pub")?;
        if id <= max {
            return Err(Error::Conflict(format!(
                "prekey ids must grow: {id} is not above {max}"
            )));
        }
        max = id;
        c.execute(
            "INSERT INTO e2e_prekeys (device_id, id, pub) VALUES (?1, ?2, ?3)",
            params![device, id, B64.encode(&p)],
        )?;
    }
    c.execute(
        "UPDATE e2e_devices SET opk_max = ?1 WHERE id = ?2",
        params![max, device],
    )?;
    Ok(list.len())
}

/// The caller's own, not removed device.
fn own_device(c: &Connection, actor: &User, device: i64) -> Result<()> {
    let ok: bool = c.query_row(
        "SELECT count(*) > 0 FROM e2e_devices WHERE id = ?1 AND user_id = ?2 AND removed_at IS NULL",
        params![device, actor.id],
        |r| r.get(0),
    )?;
    if ok { Ok(()) } else { Err(Error::NotFound) }
}

fn device_json(c: &Connection, id: i64) -> Result<Value> {
    Ok(c.query_row(
        "SELECT d.id, d.user_id, d.label, d.ik, d.sk, d.created_at,
                (SELECT count(*) FROM e2e_prekeys p WHERE p.device_id = d.id), d.seen_at
         FROM e2e_devices d WHERE d.id = ?1",
        [id],
        |r| {
            Ok(json!({
                "id": r.get::<_, i64>(0)?,
                "user_id": r.get::<_, i64>(1)?,
                "label": r.get::<_, String>(2)?,
                "ik": r.get::<_, String>(3)?,
                "sk": r.get::<_, String>(4)?,
                "created_at": r.get::<_, i64>(5)?,
                "prekeys": r.get::<_, i64>(6)?,
                "seen_at": r.get::<_, i64>(7)?,
            }))
        },
    )?)
}

fn chat_json(c: &Connection, id: i64) -> Result<Value> {
    c.query_row(
        "SELECT id, a_user, a_device, b_user, b_device, created_at, ended_at FROM e2e_chats WHERE id = ?1",
        [id],
        |r| {
            Ok(json!({
                "id": r.get::<_, i64>(0)?,
                "a_user": r.get::<_, i64>(1)?, "a_device": r.get::<_, i64>(2)?,
                "b_user": r.get::<_, i64>(3)?, "b_device": r.get::<_, i64>(4)?,
                "created_at": r.get::<_, i64>(5)?,
                "ended_at": r.get::<_, Option<i64>>(6)?,
            }))
        },
    )
    .optional()?
    .ok_or(Error::NotFound)
}

/// Tells both people of a chat (each event addressed to one of them).
fn emit_both(c: &Connection, kind: &str, chat: &Value) -> Result<i64> {
    emit(c, kind, None, chat["a_user"].as_i64(), false, chat)?;
    emit(c, kind, None, chat["b_user"].as_i64(), false, chat)
}

/// Ends a chat: no more messages; undelivered ones are dropped.
fn end_chat(c: &Connection, id: i64) -> Result<Option<i64>> {
    let n = c.execute(
        "UPDATE e2e_chats SET ended_at = ?1 WHERE id = ?2 AND ended_at IS NULL",
        params![now(), id],
    )?;
    if n == 0 {
        return Ok(None);
    }
    c.execute("DELETE FROM e2e_messages WHERE chat_id = ?1", [id])?;
    let chat = chat_json(c, id)?;
    Ok(Some(emit_both(c, "secret_chat_ended", &chat)?))
}

/// Takes a device out: its keys go, its chats end.
fn remove_device(c: &Connection, device: i64) -> Result<Option<i64>> {
    c.execute(
        "UPDATE e2e_devices SET removed_at = ?1 WHERE id = ?2",
        params![now(), device],
    )?;
    c.execute("DELETE FROM e2e_prekeys WHERE device_id = ?1", [device])?;
    let chats: Vec<i64> = {
        let mut st = c.prepare(
            "SELECT id FROM e2e_chats WHERE (a_device = ?1 OR b_device = ?1) AND ended_at IS NULL",
        )?;
        st.query_map([device], |r| r.get(0))?
            .collect::<std::result::Result<_, _>>()?
    };
    let mut last = None;
    for id in chats {
        last = end_chat(c, id)?.or(last);
    }
    Ok(last)
}

impl Store {
    /// Registers this browser's secret-chat keys:
    /// `{label, ik, sk, ik_sig, spk: {id, pub, sig}, opks: [{id, pub}]}`.
    pub fn add_secret_device(&self, actor: &User, b: &Value) -> Result<Value> {
        if actor.role == Role::Guest {
            return Err(Error::Forbidden);
        }
        let ik = point(&b["ik"], "ik")?;
        let sk = point(&b["sk"], "sk")?;
        let mut msg = IK_LABEL.to_vec();
        msg.extend_from_slice(&ik);
        verify(&sk, &msg, &b["ik_sig"], "ik_sig")?;
        let (spk_id, spk, spk_sig) = signed_prekey(&b["spk"], &ik, &sk)?;
        let label: String = b["label"].as_str().unwrap_or("").chars().take(60).collect();
        let mut c = self.lock();
        let tx = c.transaction()?;
        let n: i64 = tx.query_row(
            "SELECT count(*) FROM e2e_devices WHERE user_id = ?1 AND removed_at IS NULL",
            [actor.id],
            |r| r.get(0),
        )?;
        let mut last = None;
        if n >= MAX_DEVICES {
            // Full: the device used longest ago makes room (it is most likely
            // a browser no longer used); its chats end.
            let oldest: i64 = tx.query_row(
                "SELECT id FROM e2e_devices WHERE user_id = ?1 AND removed_at IS NULL
                 ORDER BY seen_at, id LIMIT 1",
                [actor.id],
                |r| r.get(0),
            )?;
            last = remove_device(&tx, oldest)?;
        }
        tx.execute(
            "INSERT INTO e2e_devices (user_id, label, ik, sk, ik_sig, spk_id, spk, spk_sig, created_at, seen_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?9)",
            params![actor.id, label, B64.encode(&ik), B64.encode(&sk),
                    b["ik_sig"].as_str().unwrap_or(""), spk_id, spk, spk_sig, now()],
        )?;
        let id = tx.last_insert_rowid();
        if !b["opks"].is_null() {
            add_prekeys(&tx, id, &b["opks"])?;
        }
        let v = device_json(&tx, id)?;
        self.committed(tx, last)?;
        Ok(v)
    }

    /// More one-time prekeys and/or a new signed prekey for an own device.
    pub fn refill_secret_device(&self, actor: &User, device: i64, b: &Value) -> Result<Value> {
        let mut c = self.lock();
        let tx = c.transaction()?;
        own_device(&tx, actor, device)?;
        if !b["spk"].is_null() {
            let (ik, sk): (String, String) = tx.query_row(
                "SELECT ik, sk FROM e2e_devices WHERE id = ?1",
                [device],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )?;
            let (ik, sk) = (
                B64.decode(ik).unwrap_or_default(),
                B64.decode(sk).unwrap_or_default(),
            );
            let (id, spk, sig) = signed_prekey(&b["spk"], &ik, &sk)?;
            tx.execute(
                "UPDATE e2e_devices SET spk_id = ?1, spk = ?2, spk_sig = ?3 WHERE id = ?4",
                params![id, spk, sig, device],
            )?;
        }
        if !b["opks"].is_null() {
            add_prekeys(&tx, device, &b["opks"])?;
        }
        let v = device_json(&tx, device)?;
        tx.commit()?;
        Ok(v)
    }

    /// Removes an own device: its keys go, its chats end.
    pub fn remove_secret_device(&self, actor: &User, device: i64) -> Result<()> {
        let mut c = self.lock();
        let tx = c.transaction()?;
        own_device(&tx, actor, device)?;
        let last = remove_device(&tx, device)?;
        self.committed(tx, last)
    }

    /// The devices of `user_id` someone can start a secret chat with.
    pub fn secret_devices_of(&self, actor: &User, user_id: i64) -> Result<Vec<Value>> {
        if actor.role == Role::Guest {
            return Err(Error::Forbidden);
        }
        let c = self.lock();
        let u = get_user(&c, user_id)?;
        if u.role == Role::Guest {
            return Ok(Vec::new());
        }
        let mut st = c.prepare(
            "SELECT id FROM e2e_devices WHERE user_id = ?1 AND removed_at IS NULL
             ORDER BY seen_at DESC, id DESC",
        )?;
        let ids: Vec<i64> = st
            .query_map([user_id], |r| r.get(0))?
            .collect::<std::result::Result<_, _>>()?;
        ids.into_iter().map(|id| device_json(&c, id)).collect()
    }

    /// Starts a secret chat from an own device to another person's device.
    /// Returns the chat and the other device's key bundle with one one-time
    /// prekey, which is given out only this once.
    pub fn start_secret_chat(
        &self,
        actor: &User,
        my_device: i64,
        peer_device: i64,
    ) -> Result<Value> {
        if actor.role == Role::Guest {
            return Err(Error::Forbidden);
        }
        let mut c = self.lock();
        let tx = c.transaction()?;
        own_device(&tx, actor, my_device)?;
        let peer: Option<(i64, String, String, String, i64, String, String)> = tx
            .query_row(
                "SELECT d.user_id, d.ik, d.sk, d.ik_sig, d.spk_id, d.spk, d.spk_sig
                 FROM e2e_devices d JOIN users u ON u.id = d.user_id
                 WHERE d.id = ?1 AND d.removed_at IS NULL AND u.disabled = 0 AND u.role != 'guest'",
                [peer_device],
                |r| {
                    Ok((
                        r.get(0)?,
                        r.get(1)?,
                        r.get(2)?,
                        r.get(3)?,
                        r.get(4)?,
                        r.get(5)?,
                        r.get(6)?,
                    ))
                },
            )
            .optional()?;
        let Some((peer_user, ik, sk, ik_sig, spk_id, spk, spk_sig)) = peer else {
            return Err(Error::NotFound);
        };
        if peer_user == actor.id {
            return Err(invalid("a secret chat is with someone else"));
        }
        let opk: Option<(i64, String)> = tx
            .query_row(
                "SELECT id, pub FROM e2e_prekeys WHERE device_id = ?1 ORDER BY id LIMIT 1",
                [peer_device],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        if let Some((id, _)) = &opk {
            tx.execute(
                "DELETE FROM e2e_prekeys WHERE device_id = ?1 AND id = ?2",
                params![peer_device, id],
            )?;
        }
        // A new chat each time: the old one between the same devices ends.
        let old: Vec<i64> = {
            let mut st = tx.prepare(
                "SELECT id FROM e2e_chats WHERE ended_at IS NULL AND
                   ((a_device = ?1 AND b_device = ?2) OR (a_device = ?2 AND b_device = ?1))",
            )?;
            st.query_map(params![my_device, peer_device], |r| r.get(0))?
                .collect::<std::result::Result<_, _>>()?
        };
        for id in old {
            end_chat(&tx, id)?;
        }
        tx.execute(
            "INSERT INTO e2e_chats (a_user, a_device, b_user, b_device, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5)",
            params![actor.id, my_device, peer_user, peer_device, now()],
        )?;
        let chat = chat_json(&tx, tx.last_insert_rowid())?;
        let seq = emit_both(&tx, "secret_chat_started", &chat)?;
        let bundle = json!({
            "v": 1, "ik": ik, "sk": sk, "ik_sig": ik_sig,
            "spk": {"id": spk_id, "pub": spk, "sig": spk_sig},
            "opks": opk.map(|(id, p)| vec![json!({"id": id, "pub": p})]).unwrap_or_default(),
        });
        self.committed(tx, Some(seq))?;
        Ok(json!({"chat": chat, "bundle": bundle}))
    }

    pub fn end_secret_chat(&self, actor: &User, chat: i64) -> Result<()> {
        let mut c = self.lock();
        let tx = c.transaction()?;
        let v = chat_json(&tx, chat)?;
        if v["a_user"] != actor.id && v["b_user"] != actor.id {
            return Err(Error::NotFound);
        }
        let seq = end_chat(&tx, chat)?;
        self.committed(tx, seq)
    }

    /// Relays one encrypted message from an own device in the chat to the
    /// other device. `data` is opaque to the server.
    pub fn send_secret(
        &self,
        actor: &User,
        chat: i64,
        from_device: i64,
        data: &Value,
    ) -> Result<Value> {
        let size = data.to_string().len();
        if !data.is_object() || size > MAX_CIPHERTEXT {
            return Err(invalid(&format!(
                "data: an object of at most {MAX_CIPHERTEXT} bytes"
            )));
        }
        let mut c = self.lock();
        let tx = c.transaction()?;
        own_device(&tx, actor, from_device)?;
        let v = chat_json(&tx, chat)?;
        if !v["ended_at"].is_null() {
            return Err(Error::Conflict("this secret chat has ended".to_string()));
        }
        let (to_user, to_device) = if v["a_device"] == from_device && v["a_user"] == actor.id {
            (v["b_user"].as_i64(), v["b_device"].as_i64())
        } else if v["b_device"] == from_device && v["b_user"] == actor.id {
            (v["a_user"].as_i64(), v["a_device"].as_i64())
        } else {
            return Err(Error::NotFound);
        };
        let (Some(to_user), Some(to_device)) = (to_user, to_device) else {
            return Err(Error::NotFound);
        };
        let pending: i64 = tx.query_row(
            "SELECT count(*) FROM e2e_messages WHERE to_device = ?1",
            [to_device],
            |r| r.get(0),
        )?;
        if pending >= MAX_PENDING {
            return Err(Error::Conflict(
                "the other device has too much undelivered".to_string(),
            ));
        }
        tx.execute(
            "INSERT INTO e2e_messages (chat_id, from_device, to_device, data, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5)",
            params![chat, from_device, to_device, data.to_string(), now()],
        )?;
        let id = tx.last_insert_rowid();
        // The event says only that something is waiting; the device fetches it.
        let note = json!({"chat_id": chat, "id": id, "to_device": to_device});
        let seq = emit(&tx, "secret_message", None, Some(to_user), false, &note)?;
        tx.execute(
            "INSERT INTO push_queue (user_id, message_id, created_at, secret_chat)
             SELECT ?1, NULL, ?2, ?3 WHERE EXISTS (SELECT 1 FROM push_subs WHERE user_id = ?1)",
            params![to_user, now(), chat],
        )?;
        self.committed(tx, Some(seq))?;
        Ok(json!({"id": id}))
    }

    /// Messages waiting for an own device, oldest first.
    pub fn secret_inbox(&self, actor: &User, device: i64, limit: usize) -> Result<Vec<Value>> {
        let c = self.lock();
        own_device(&c, actor, device)?;
        // A device checks its inbox whenever its chat is open: the last check
        // says which of a person's devices is in use.
        c.execute(
            "UPDATE e2e_devices SET seen_at = ?1 WHERE id = ?2",
            params![now(), device],
        )?;
        let mut st = c.prepare(
            "SELECT id, chat_id, from_device, data, created_at FROM e2e_messages
             WHERE to_device = ?1 ORDER BY id LIMIT ?2",
        )?;
        st.query_map(params![device, limit as i64], |r| {
            let data: String = r.get(3)?;
            Ok(json!({
                "id": r.get::<_, i64>(0)?,
                "chat_id": r.get::<_, i64>(1)?,
                "from_device": r.get::<_, i64>(2)?,
                "data": serde_json::from_str::<Value>(&data).unwrap_or(Value::Null),
                "created_at": r.get::<_, i64>(4)?,
            }))
        })?
        .collect::<std::result::Result<_, _>>()
        .map_err(Error::from)
    }

    /// The device has stored everything up to `upto`: the server forgets it.
    pub fn ack_secret(&self, actor: &User, device: i64, upto: i64) -> Result<usize> {
        let c = self.lock();
        own_device(&c, actor, device)?;
        Ok(c.execute(
            "DELETE FROM e2e_messages WHERE to_device = ?1 AND id <= ?2",
            params![device, upto],
        )?)
    }

    /// The caller's devices and secret chats (not ended).
    pub fn secret_state(&self, actor: &User) -> Result<Value> {
        let c = self.lock();
        let mut st = c.prepare(
            "SELECT id FROM e2e_devices WHERE user_id = ?1 AND removed_at IS NULL ORDER BY id",
        )?;
        let devices: Vec<Value> = st
            .query_map([actor.id], |r| r.get::<_, i64>(0))?
            .collect::<std::result::Result<Vec<_>, _>>()?
            .into_iter()
            .map(|id| device_json(&c, id))
            .collect::<Result<_>>()?;
        let mut st = c.prepare(
            "SELECT id FROM e2e_chats WHERE (a_user = ?1 OR b_user = ?1) AND ended_at IS NULL ORDER BY id",
        )?;
        let chats: Vec<Value> = st
            .query_map([actor.id], |r| r.get::<_, i64>(0))?
            .collect::<std::result::Result<Vec<_>, _>>()?
            .into_iter()
            .map(|id| chat_json(&c, id))
            .collect::<Result<_>>()?;
        Ok(json!({"devices": devices, "chats": chats}))
    }

    /// Drops messages no device fetched within `PENDING_SECS`.
    pub fn prune_secret_messages(&self) -> Result<usize> {
        Ok(self.lock().execute(
            "DELETE FROM e2e_messages WHERE created_at < ?1",
            [now() - PENDING_SECS],
        )?)
    }
}

pub(super) const SCHEMA_V12: &str = "BEGIN;
    ALTER TABLE e2e_devices ADD COLUMN seen_at INTEGER NOT NULL DEFAULT 0;
    UPDATE e2e_devices SET seen_at = created_at;
    UPDATE meta SET value = '12' WHERE key = 'schema_version';
    COMMIT;";

pub(super) const SCHEMA_V11: &str = "BEGIN;
    CREATE TABLE e2e_devices (
        id INTEGER PRIMARY KEY,
        user_id INTEGER NOT NULL REFERENCES users(id),
        label TEXT NOT NULL,
        ik TEXT NOT NULL,
        sk TEXT NOT NULL,
        ik_sig TEXT NOT NULL,
        spk_id INTEGER NOT NULL,
        spk TEXT NOT NULL,
        spk_sig TEXT NOT NULL,
        opk_max INTEGER NOT NULL DEFAULT 0,
        created_at INTEGER NOT NULL,
        removed_at INTEGER
    );
    CREATE INDEX e2e_devices_user ON e2e_devices (user_id);
    CREATE TABLE e2e_prekeys (
        device_id INTEGER NOT NULL REFERENCES e2e_devices(id),
        id INTEGER NOT NULL,
        pub TEXT NOT NULL,
        PRIMARY KEY (device_id, id)
    ) WITHOUT ROWID;
    CREATE TABLE e2e_chats (
        id INTEGER PRIMARY KEY,
        a_user INTEGER NOT NULL REFERENCES users(id),
        a_device INTEGER NOT NULL REFERENCES e2e_devices(id),
        b_user INTEGER NOT NULL REFERENCES users(id),
        b_device INTEGER NOT NULL REFERENCES e2e_devices(id),
        created_at INTEGER NOT NULL,
        ended_at INTEGER
    );
    CREATE INDEX e2e_chats_a ON e2e_chats (a_device);
    CREATE INDEX e2e_chats_b ON e2e_chats (b_device);
    CREATE TABLE e2e_messages (
        id INTEGER PRIMARY KEY,
        chat_id INTEGER NOT NULL REFERENCES e2e_chats(id),
        from_device INTEGER NOT NULL,
        to_device INTEGER NOT NULL,
        data TEXT NOT NULL,
        created_at INTEGER NOT NULL
    );
    CREATE INDEX e2e_messages_to ON e2e_messages (to_device, id);
    CREATE INDEX e2e_messages_chat ON e2e_messages (chat_id);
    ALTER TABLE push_queue ADD COLUMN secret_chat INTEGER;
    UPDATE meta SET value = '11' WHERE key = 'schema_version';
    COMMIT;";
