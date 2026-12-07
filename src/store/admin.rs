//! Administration: everyone's accounts, roles, turning people off, setting
//! passwords, and an audit log of these actions.

use super::{Error, Result, Role, Store, User, WORKSPACE, emit};
use crate::util::now;
use rusqlite::{Connection, params};
use serde_json::{Value, json};

fn admin_only(actor: &User) -> Result<()> {
    if actor.role == Role::Admin {
        Ok(())
    } else {
        Err(Error::Forbidden)
    }
}

/// Writes one line of the audit log.
pub(super) fn audit(
    c: &Connection,
    actor: Option<i64>,
    action: &str,
    target: Option<i64>,
    detail: &Value,
) -> Result<()> {
    c.execute(
        "INSERT INTO audit (at, actor, action, target, detail) VALUES (?1, ?2, ?3, ?4, ?5)",
        params![now(), actor, action, target, detail.to_string()],
    )?;
    Ok(())
}

fn active_admins(c: &Connection) -> Result<i64> {
    Ok(c.query_row(
        "SELECT count(*) FROM users WHERE workspace_id = ?1 AND role = 'admin' AND disabled = 0",
        [WORKSPACE],
        |r| r.get(0),
    )?)
}

fn row(r: &rusqlite::Row) -> rusqlite::Result<Value> {
    Ok(json!({
        "id": r.get::<_, i64>(0)?,
        "name": r.get::<_, String>(1)?,
        "display_name": r.get::<_, String>(2)?,
        "role": r.get::<_, String>(3)?,
        "disabled": r.get::<_, bool>(4)?,
        "created_at": r.get::<_, i64>(5)?,
        "password": r.get::<_, bool>(6)?,
        "company_account": r.get::<_, bool>(7)?,
        "waiting_for_claim": r.get::<_, bool>(8)?,
        "bot": r.get::<_, bool>(9)?,
    }))
}

const USER_COLUMNS: &str = "u.id, u.name, u.display_name, u.role, u.disabled, u.created_at,
     coalesce(u.password_hash, '') LIKE '$argon2%',
     EXISTS (SELECT 1 FROM oidc_links l WHERE l.user_id = u.id),
     u.import_claim = 1,
     u.password_hash = ''";

impl Store {
    /// Every account, also turned-off ones, with how it signs in.
    pub fn admin_users(&self, actor: &User) -> Result<Vec<Value>> {
        admin_only(actor)?;
        let c = self.lock();
        let mut st = c.prepare(&format!(
            "SELECT {USER_COLUMNS} FROM users u WHERE u.workspace_id = ?1 ORDER BY u.name"
        ))?;
        st.query_map([WORKSPACE], row)?
            .collect::<std::result::Result<_, _>>()
            .map_err(Error::from)
    }

    /// Changes a person's role and/or turns them off or on. Turning off ends
    /// their sessions and notifications at once. An admin cannot change
    /// themselves this way, and one active admin always remains.
    pub fn admin_update_user(
        &self,
        actor: &User,
        id: i64,
        role: Option<Role>,
        disabled: Option<bool>,
    ) -> Result<Value> {
        admin_only(actor)?;
        if id == actor.id {
            return Err(Error::Invalid(
                "not your own account: ask another admin".to_string(),
            ));
        }
        let mut c = self.lock();
        let tx = c.transaction()?;
        let (old_role, old_disabled): (String, bool) = tx
            .query_row(
                "SELECT role, disabled FROM users WHERE id = ?1 AND workspace_id = ?2",
                params![id, WORKSPACE],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .map_err(|_| Error::NotFound)?;
        if let Some(r) = role {
            tx.execute(
                "UPDATE users SET role = ?1 WHERE id = ?2",
                params![r.as_str(), id],
            )?;
        }
        if let Some(d) = disabled {
            tx.execute(
                "UPDATE users SET disabled = ?1 WHERE id = ?2",
                params![d, id],
            )?;
            if d {
                tx.execute("DELETE FROM sessions WHERE user_id = ?1", [id])?;
                tx.execute("DELETE FROM push_subs WHERE user_id = ?1", [id])?;
            }
        }
        if active_admins(&tx)? == 0 {
            return Err(Error::Invalid(
                "at least one active admin must remain".to_string(),
            ));
        }
        let v = tx.query_row(
            &format!("SELECT {USER_COLUMNS} FROM users u WHERE u.id = ?1"),
            [id],
            row,
        )?;
        audit(
            &tx,
            Some(actor.id),
            "user_updated",
            Some(id),
            &json!({"role": [old_role, v["role"]], "disabled": [old_disabled, v["disabled"]]}),
        )?;
        let public = json!({"id": id, "name": v["name"], "display_name": v["display_name"],
                            "role": v["role"], "disabled": v["disabled"]});
        let seq = emit(&tx, "user_updated", None, None, true, &public)?;
        self.committed(tx, Some(seq))?;
        Ok(v)
    }

    /// Sets someone's password (they are signed out everywhere).
    pub fn admin_set_password(&self, actor: &User, id: i64, hash: &str) -> Result<()> {
        admin_only(actor)?;
        let c = self.lock();
        let n = c.execute(
            "UPDATE users SET password_hash = ?1, import_claim = 0 WHERE id = ?2 AND workspace_id = ?3 AND password_hash IS NOT ''",
            params![hash, id, WORKSPACE],
        )?;
        if n == 0 {
            return Err(Error::NotFound);
        }
        c.execute("DELETE FROM sessions WHERE user_id = ?1", [id])?;
        audit(&c, Some(actor.id), "password_set", Some(id), &json!({}))?;
        Ok(())
    }

    /// One's own password: the current one must be right (checked by the
    /// caller against `password_hash_of`). Other sessions end; `keep` stays.
    pub fn change_own_password(&self, actor: &User, hash: &str, keep_token: &str) -> Result<()> {
        let c = self.lock();
        c.execute(
            "UPDATE users SET password_hash = ?1 WHERE id = ?2",
            params![hash, actor.id],
        )?;
        c.execute(
            "DELETE FROM sessions WHERE user_id = ?1 AND token_hash != ?2",
            params![actor.id, crate::util::token_hash(keep_token)],
        )?;
        audit(
            &c,
            Some(actor.id),
            "own_password_changed",
            Some(actor.id),
            &json!({}),
        )?;
        Ok(())
    }

    /// The stored password hash, if the person has a password.
    pub fn password_hash_of(&self, actor: &User) -> Result<Option<String>> {
        let c = self.lock();
        let h: Option<String> = c.query_row(
            "SELECT password_hash FROM users WHERE id = ?1",
            [actor.id],
            |r| r.get(0),
        )?;
        Ok(h.filter(|h| h.starts_with("$argon2")))
    }

    /// Records an administrative action done elsewhere (e.g. creating a user).
    pub fn record_audit(
        &self,
        actor: &User,
        action: &str,
        target: Option<i64>,
        detail: &Value,
    ) -> Result<()> {
        audit(&self.lock(), Some(actor.id), action, target, detail)
    }

    /// The newest audit lines first.
    pub fn audit_log(&self, actor: &User, before: Option<i64>, limit: usize) -> Result<Vec<Value>> {
        admin_only(actor)?;
        let c = self.lock();
        let mut st = c.prepare(
            "SELECT a.id, a.at, a.actor, ua.name, a.action, a.target, ut.name, a.detail
             FROM audit a LEFT JOIN users ua ON ua.id = a.actor LEFT JOIN users ut ON ut.id = a.target
             WHERE a.id < ?1 ORDER BY a.id DESC LIMIT ?2",
        )?;
        st.query_map(params![before.unwrap_or(i64::MAX), limit as i64], |r| {
            let detail: String = r.get(7)?;
            Ok(json!({
                "id": r.get::<_, i64>(0)?,
                "at": r.get::<_, i64>(1)?,
                "actor": r.get::<_, Option<i64>>(2)?,
                "actor_name": r.get::<_, Option<String>>(3)?,
                "action": r.get::<_, String>(4)?,
                "target": r.get::<_, Option<i64>>(5)?,
                "target_name": r.get::<_, Option<String>>(6)?,
                "detail": serde_json::from_str::<Value>(&detail).unwrap_or(Value::Null),
            }))
        })?
        .collect::<std::result::Result<_, _>>()
        .map_err(Error::from)
    }
}

pub(super) const SCHEMA_V14: &str = "BEGIN;
    CREATE TABLE audit (
        id INTEGER PRIMARY KEY,
        at INTEGER NOT NULL,
        actor INTEGER,
        action TEXT NOT NULL,
        target INTEGER,
        detail TEXT NOT NULL
    );
    UPDATE meta SET value = '14' WHERE key = 'schema_version';
    COMMIT;";
