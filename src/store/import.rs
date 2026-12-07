//! Writing an import (src/import.rs reads Slack and Mattermost exports into
//! `Import`) in one transaction. Imported history is not replayed as events:
//! run it with the server stopped; clients load it as ordinary history.

use super::{
    CHANNEL_MENTIONS, Result, Store, WORKSPACE, account_name, add_member_row, index_message,
    parse_mentions, set_mentions, valid_channel_name,
};
use crate::util::now;
use rusqlite::{Connection, OptionalExtension, params};
use std::collections::HashMap;

#[derive(Debug, Default)]
pub struct Import {
    pub users: Vec<ImportUser>,
    pub channels: Vec<ImportChannel>,
    /// Any order; written per channel in time order.
    pub messages: Vec<ImportMessage>,
}

#[derive(Debug)]
pub struct ImportUser {
    /// The export's id for the person (Slack user id, Mattermost user name).
    pub key: String,
    pub name: String,
    pub display_name: String,
    pub email: Option<String>,
    /// Deactivated in the old system: imported disabled.
    pub deleted: bool,
}

#[derive(Debug)]
pub struct ImportChannel {
    pub key: String,
    pub name: String,
    pub private: bool,
    /// A direct message (one-to-one or group) between `members`.
    pub direct: bool,
    pub members: Vec<String>,
}

#[derive(Debug)]
pub struct ImportMessage {
    pub key: String,
    pub channel: String,
    pub user: String,
    pub at_ms: i64,
    /// Already in Tebektalk's form (mentions as `@name`).
    pub text: String,
    /// `key` of the top-level message this replies to.
    pub thread: Option<String>,
    pub edited_ms: Option<i64>,
    /// (emoji, user keys)
    pub reactions: Vec<(String, Vec<String>)>,
}

#[derive(Debug, Default, PartialEq)]
pub struct ImportReport {
    pub users_created: usize,
    pub users_matched: usize,
    pub channels_created: usize,
    pub channels_matched: usize,
    pub messages: usize,
    pub replies_without_parent: usize,
    pub skipped: usize,
}

/// A free user name from `wanted` (adding -2, -3 … if taken).
fn free_name(
    c: &Connection,
    wanted: &str,
    taken: impl Fn(&Connection, &str) -> Result<bool>,
) -> Result<String> {
    let base = {
        let b = account_name(wanted);
        if b.is_empty() || CHANNEL_MENTIONS.contains(&b.as_str()) {
            "user".to_string()
        } else {
            b
        }
    };
    let mut name = base.clone();
    let mut i = 2;
    while taken(c, &name)? || CHANNEL_MENTIONS.contains(&name.as_str()) {
        let suffix = format!("-{i}");
        name = format!("{}{suffix}", &base[..base.len().min(32 - suffix.len())]);
        i += 1;
    }
    Ok(name)
}

/// A channel name Tebektalk accepts: lower case, no spaces, `#` or `@`.
pub fn channel_name(n: &str) -> String {
    let s: String = n
        .trim()
        .to_lowercase()
        .chars()
        .map(|c| {
            if c.is_whitespace() || c == '#' || c == '@' || c.is_control() {
                '-'
            } else {
                c
            }
        })
        .take(64)
        .collect();
    if valid_channel_name(&s) {
        s
    } else {
        "imported".to_string()
    }
}

impl Store {
    /// Writes `imp` in one transaction. People and channels with the same
    /// name as existing ones are joined to them, not duplicated.
    pub fn import(&self, imp: &Import) -> Result<ImportReport> {
        let mut rep = ImportReport::default();
        let mut c = self.lock();
        let tx = c.transaction()?;
        let t = now();

        // People.
        let mut users: HashMap<&str, i64> = HashMap::new();
        for u in &imp.users {
            let wanted = account_name(&u.name);
            let existing: Option<i64> = if wanted.is_empty() {
                None
            } else {
                tx.query_row(
                    "SELECT id FROM users WHERE workspace_id = ?1 AND name = ?2",
                    params![WORKSPACE, wanted],
                    |r| r.get(0),
                )
                .optional()?
            };
            let id = match existing {
                Some(id) => {
                    rep.users_matched += 1;
                    id
                }
                None => {
                    let name = free_name(&tx, &u.name, |c, n| {
                        Ok(c.query_row(
                            "SELECT count(*) > 0 FROM users WHERE workspace_id = ?1 AND name = ?2",
                            params![WORKSPACE, n],
                            |r| r.get(0),
                        )?)
                    })?;
                    let display: String = u
                        .display_name
                        .trim()
                        .chars()
                        .filter(|c| !c.is_control())
                        .take(64)
                        .collect();
                    // No password: they sign in with the company account
                    // (claimed by e-mail or name) or get one from an admin.
                    tx.execute(
                        "INSERT INTO users (workspace_id, name, display_name, password_hash, role, disabled,
                                            created_at, import_claim, import_email)
                         VALUES (?1, ?2, ?3, NULL, 'member', ?4, ?5, 1, ?6)",
                        params![
                            WORKSPACE,
                            name,
                            if display.is_empty() { name.clone() } else { display },
                            u.deleted,
                            t,
                            u.email.as_deref().map(str::to_lowercase)
                        ],
                    )?;
                    rep.users_created += 1;
                    tx.last_insert_rowid()
                }
            };
            users.insert(u.key.as_str(), id);
        }

        // Channels and who is in them.
        let mut channels: HashMap<&str, i64> = HashMap::new();
        for ch in &imp.channels {
            let mut members: Vec<i64> = ch
                .members
                .iter()
                .filter_map(|k| users.get(k.as_str()).copied())
                .collect();
            members.sort_unstable();
            members.dedup();
            let id = if ch.direct {
                if members.is_empty() {
                    rep.skipped += 1;
                    continue;
                }
                let key = members
                    .iter()
                    .map(i64::to_string)
                    .collect::<Vec<_>>()
                    .join(",");
                let found: Option<i64> = tx
                    .query_row(
                        "SELECT id FROM channels WHERE workspace_id = ?1 AND kind = 'dm' AND dm_key = ?2",
                        params![WORKSPACE, key],
                        |r| r.get(0),
                    )
                    .optional()?;
                match found {
                    Some(id) => {
                        rep.channels_matched += 1;
                        id
                    }
                    None => {
                        tx.execute(
                            "INSERT INTO channels (workspace_id, kind, name, dm_key, created_by, created_at)
                             VALUES (?1, 'dm', '', ?2, ?3, ?4)",
                            params![WORKSPACE, key, members[0], t],
                        )?;
                        rep.channels_created += 1;
                        tx.last_insert_rowid()
                    }
                }
            } else {
                let name = channel_name(&ch.name);
                let found: Option<i64> = tx
                    .query_row(
                        "SELECT id FROM channels WHERE workspace_id = ?1 AND kind != 'dm' AND name = ?2",
                        params![WORKSPACE, name],
                        |r| r.get(0),
                    )
                    .optional()?;
                match found {
                    Some(id) => {
                        rep.channels_matched += 1;
                        id
                    }
                    None => {
                        let creator = members
                            .first()
                            .copied()
                            .or_else(|| users.values().next().copied());
                        let Some(creator) = creator else {
                            rep.skipped += 1;
                            continue;
                        };
                        tx.execute(
                            "INSERT INTO channels (workspace_id, kind, name, dm_key, created_by, created_at)
                             VALUES (?1, ?2, ?3, NULL, ?4, ?5)",
                            params![WORKSPACE, if ch.private { "private" } else { "public" }, name, creator, t],
                        )?;
                        rep.channels_created += 1;
                        tx.last_insert_rowid()
                    }
                }
            };
            for &m in &members {
                let is: bool = tx.query_row(
                    "SELECT count(*) > 0 FROM members WHERE channel_id = ?1 AND user_id = ?2",
                    params![id, m],
                    |r| r.get(0),
                )?;
                if !is {
                    add_member_row(&tx, id, m)?;
                }
            }
            channels.insert(ch.key.as_str(), id);
        }

        // Messages, oldest first within each channel; replies after roots.
        let mut order: Vec<&ImportMessage> = imp.messages.iter().collect();
        order.sort_by_key(|m| (m.thread.is_some(), m.at_ms));
        let mut ids: HashMap<&str, i64> = HashMap::new();
        let mut channel_max: HashMap<i64, i64> = HashMap::new();
        for m in order {
            let (Some(&ch), Some(&uid)) =
                (channels.get(m.channel.as_str()), users.get(m.user.as_str()))
            else {
                rep.skipped += 1;
                continue;
            };
            let text: String = m.text.chars().take(super::MAX_BODY_CHARS).collect();
            if text.trim().is_empty() {
                rep.skipped += 1;
                continue;
            }
            // People who wrote in a channel are in it (exports leave out
            // those who left).
            let is: bool = tx.query_row(
                "SELECT count(*) > 0 FROM members WHERE channel_id = ?1 AND user_id = ?2",
                params![ch, uid],
                |r| r.get(0),
            )?;
            if !is {
                add_member_row(&tx, ch, uid)?;
            }
            let root = match &m.thread {
                Some(k) => match ids.get(k.as_str()) {
                    Some(&r) => Some(r),
                    None => {
                        rep.replies_without_parent += 1;
                        None
                    }
                },
                None => None,
            };
            let (names, all) = parse_mentions(&text);
            tx.execute(
                "INSERT INTO messages (channel_id, user_id, body, created_at, thread_root, mention_channel, edited_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                params![ch, uid, text, m.at_ms, root, all, m.edited_ms],
            )?;
            let id = tx.last_insert_rowid();
            set_mentions(&tx, id, ch, &names)?;
            index_message(&tx, id, Some(&text))?;
            for (emoji, who) in &m.reactions {
                for k in who {
                    if let Some(&u) = users.get(k.as_str()) {
                        tx.execute(
                            "INSERT OR IGNORE INTO reactions (message_id, emoji, user_id, created_at)
                             VALUES (?1, ?2, ?3, ?4)",
                            params![id, emoji, u, m.at_ms],
                        )?;
                    }
                }
            }
            ids.insert(m.key.as_str(), id);
            channel_max.insert(ch, id.max(channel_max.get(&ch).copied().unwrap_or(0)));
            rep.messages += 1;
        }
        // Imported history counts as read.
        for (ch, max) in channel_max {
            tx.execute(
                "UPDATE members SET last_read = max(last_read, ?1) WHERE channel_id = ?2",
                params![max, ch],
            )?;
        }
        tx.commit()?;
        Ok(rep)
    }
}

/// An imported person not yet claimed whom a company sign-in matches: by
/// verified e-mail first, else by user name.
pub(super) fn claimable(c: &Connection, email: Option<&str>, name: &str) -> Result<Option<i64>> {
    if let Some(e) = email {
        let found: Option<i64> = c
            .query_row(
                "SELECT id FROM users WHERE workspace_id = ?1 AND import_claim = 1 AND disabled = 0 AND import_email = ?2",
                params![WORKSPACE, e.to_lowercase()],
                |r| r.get(0),
            )
            .optional()?;
        if found.is_some() {
            return Ok(found);
        }
    }
    if name.is_empty() {
        return Ok(None);
    }
    Ok(c.query_row(
        "SELECT id FROM users WHERE workspace_id = ?1 AND import_claim = 1 AND disabled = 0 AND name = ?2",
        params![WORKSPACE, name],
        |r| r.get(0),
    )
    .optional()?)
}

pub(super) const SCHEMA_V13: &str = "BEGIN;
    ALTER TABLE users ADD COLUMN import_claim INTEGER NOT NULL DEFAULT 0;
    ALTER TABLE users ADD COLUMN import_email TEXT;
    UPDATE meta SET value = '13' WHERE key = 'schema_version';
    COMMIT;";
