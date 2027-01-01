//! People who sign in through the OpenID Connect provider: the link from
//! the provider's issuer and subject to a user, and the session such a
//! sign-in opens. See "Sign in with OIDC" in docs/design.md.

use super::{Email, SecretHash};
use crate::{event::Timestamp, store::Outcome};
use anyhow::Result;
use rusqlite::{Connection, OptionalExtension, params};

/// Migration 29: one link per issuer and subject and per user and issuer,
/// and the hard end of a session, null for password sessions.
pub const MIGRATION: &str = "CREATE TABLE identities(user_id INTEGER NOT NULL REFERENCES users(id) ON DELETE CASCADE, issuer TEXT NOT NULL, subject TEXT NOT NULL, created_at INTEGER NOT NULL, UNIQUE(issuer,subject), UNIQUE(user_id,issuer));
ALTER TABLE sessions ADD COLUMN ends_at INTEGER;";

/// Undoes [`MIGRATION`], for tests that run the migrations again.
pub const UNDO: &str = "ALTER TABLE sessions DROP COLUMN ends_at; DROP TABLE identities;";

/// Migration 46: the hash of the provider's session id for each session a
/// provider opened with one, so a logout token with `sid` ends that
/// session alone. See "Back-channel logout" in docs/design.md.
pub const SIDS: &str = "ALTER TABLE sessions ADD COLUMN sid BLOB;
CREATE INDEX sessions_sid ON sessions(sid) WHERE sid IS NOT NULL;";

/// Undoes [`SIDS`].
pub const SIDS_UNDO: &str = "DROP INDEX sessions_sid; ALTER TABLE sessions DROP COLUMN sid;";

/// Migration 47: the mapped roles the ID token held, as a JSON array of
/// names, sorted, and the [`issuer_hash`] of the issuer that opened the
/// session. Both are null for a password session; `roles` also for a
/// sign-in without a mapping, whose `roles_issuer` 0.12.0 left null too.
/// See "Roles" in docs/design.md.
pub const ROLES: &str = "ALTER TABLE sessions ADD COLUMN roles TEXT;
ALTER TABLE sessions ADD COLUMN roles_issuer BLOB;";

/// Undoes [`ROLES`].
pub const ROLES_UNDO: &str =
    "ALTER TABLE sessions DROP COLUMN roles_issuer; ALTER TABLE sessions DROP COLUMN roles;";

/// The e-mail has no user, and the setting makes none.
pub const UNKNOWN: &str = "no user has this e-mail";
/// The user is linked to another subject of this issuer.
pub const LINKED: &str = "the user signs in as another account of the provider";

/// A sign-in the provider vouched for, to be turned into a session.
#[derive(Debug)]
pub struct SignIn {
    pub issuer: String,
    pub subject: String,
    pub email: Email,
    /// Whether an e-mail without a user gets one.
    pub may_create: bool,
    pub session: SecretHash,
    /// The [`sid_hash`] of the provider's session id, when the ID token
    /// named one.
    pub sid: Option<SecretHash>,
    /// The mapped roles the ID token held, sorted; `None` without a
    /// mapping.
    pub roles: Option<Vec<String>>,
    pub at: Timestamp,
    /// When the session ends, used or not.
    pub ends_at: Timestamp,
}

/// A logout the provider sent, to be turned into ended sessions.
#[derive(Debug)]
pub struct SignOut {
    pub issuer: String,
    pub subject: Option<String>,
    pub sid: Option<SecretHash>,
    /// Whether password sessions end too, as they do when passwords are
    /// off.
    pub passwords_off: bool,
    /// Set to the number of sessions ended, once the job commits.
    pub ended: std::sync::Arc<std::sync::atomic::AtomicUsize>,
}

/// The hash a session keeps of the provider's session id. The issuer is
/// part of it, so a logout of one issuer cannot match a session id another
/// issuer handed out.
pub fn sid_hash(issuer: &str, sid: &str) -> SecretHash {
    let mut h = blake3::Hasher::new();
    h.update(issuer.as_bytes());
    h.update(&[0]);
    h.update(sid.as_bytes());
    *h.finalize().as_bytes()
}

/// The hash a session keeps of the issuer that opened it, so a role name
/// counts only for the issuer that gave it, and a new issuer ends it.
pub fn issuer_hash(issuer: &str) -> SecretHash {
    *blake3::hash(issuer.as_bytes()).as_bytes()
}

/// Finds the person by the link, else by e-mail and links them, else makes
/// them when allowed, and opens the session. Runs as one job on the
/// writer, so two sign-ins of one new person cannot make two users.
pub fn sign_in(c: &Connection, s: &SignIn) -> Result<Outcome> {
    let linked: Option<i64> = c
        .query_row(
            "SELECT user_id FROM identities WHERE issuer=?1 AND subject=?2",
            params![s.issuer, s.subject],
            |r| r.get(0),
        )
        .optional()?;
    let user = match linked {
        Some(user) => user,
        None => match link(c, s)? {
            Ok(user) => user,
            Err(why) => return Ok(Err(why)),
        },
    };
    let roles = s.roles.as_ref().map(serde_json::to_string).transpose()?;
    let roles_issuer = issuer_hash(&s.issuer);
    c.execute(
        "INSERT INTO sessions(hash,user_id,created_at,used_at,ends_at,sid,roles,roles_issuer) VALUES (?1,?2,?3,?3,?4,?5,?6,?7)",
        params![
            s.session.as_slice(),
            user,
            s.at,
            s.ends_at,
            s.sid.as_ref().map(<[u8; 32]>::as_slice),
            roles,
            roles_issuer.as_slice()
        ],
    )?;
    Ok(Ok(()))
}

/// Ends the sessions a logout token names: with `sid` alone, the sessions
/// from that session at the provider; with `sub` and `sid`, those of the
/// linked user, and every session the provider opened for that user
/// without a `sid`, which no `sid` can match; with `sub` alone, every
/// session the provider opened for the linked user, and their password
/// sessions when passwords are off. A subject or session Davy does not
/// know ends nothing.
pub fn sign_out(c: &Connection, s: &SignOut) -> Result<Outcome> {
    let user = "SELECT user_id FROM identities WHERE issuer=?1 AND subject=?2";
    let ended = match (&s.sid, &s.subject) {
        (Some(sid), Some(subject)) => c.execute(
            &format!(
                "DELETE FROM sessions WHERE (sid=?3 OR (sid IS NULL AND ends_at IS NOT NULL))
                 AND user_id IN ({user})"
            ),
            params![s.issuer, subject, sid.as_slice()],
        )?,
        (Some(sid), None) => {
            c.execute("DELETE FROM sessions WHERE sid=?1", params![sid.as_slice()])?
        }
        (None, Some(subject)) => c.execute(
            &format!(
                "DELETE FROM sessions WHERE (ends_at IS NOT NULL OR ?3) AND user_id IN ({user})"
            ),
            params![s.issuer, subject, s.passwords_off],
        )?,
        (None, None) => 0,
    };
    s.ended.store(ended, std::sync::atomic::Ordering::Relaxed);
    Ok(Ok(()))
}

/// Ends every session a password opened, for a server that starts with
/// passwords off. The number of sessions ended.
pub fn end_password_sessions(c: &Connection) -> Result<usize> {
    Ok(c.execute("DELETE FROM sessions WHERE ends_at IS NULL", [])?)
}

/// Ends the sessions a provider opened that `issuer`, the one set now,
/// did not: every one when no provider is set, else those that record
/// another issuer, and of those that record none, the ones of people with
/// no link to it. Run at start, where `davy oidc off` or a new issuer
/// applies. The number of sessions ended.
pub fn end_provider_sessions(c: &Connection, issuer: Option<&str>) -> Result<usize> {
    let hash = issuer.map(issuer_hash);
    Ok(c.execute(
        "DELETE FROM sessions WHERE ends_at IS NOT NULL AND (
           ?2 IS NULL
           OR (roles_issuer IS NOT NULL AND roles_issuer IS NOT ?2)
           OR (roles_issuer IS NULL
               AND user_id NOT IN (SELECT user_id FROM identities WHERE issuer IS ?1)))",
        params![issuer, hash.as_ref().map(<[u8; 32]>::as_slice)],
    )?)
}

/// The user of the e-mail, made when allowed, now linked to the subject.
fn link(c: &Connection, s: &SignIn) -> Result<Result<i64, String>> {
    let found: Option<i64> = c
        .query_row(
            "SELECT id FROM users WHERE email=?1",
            params![s.email.as_str()],
            |r| r.get(0),
        )
        .optional()?;
    let user = match found {
        Some(user) => user,
        None if s.may_create => {
            c.execute(
                "INSERT INTO users(email,created_at) VALUES (?1,?2)",
                params![s.email.as_str(), s.at],
            )?;
            c.last_insert_rowid()
        }
        None => return Ok(Err(UNKNOWN.to_owned())),
    };
    let linked = c.execute(
        "INSERT INTO identities(user_id,issuer,subject,created_at) VALUES (?1,?2,?3,?4)
         ON CONFLICT DO NOTHING",
        params![user, s.issuer, s.subject, s.at],
    )?;
    Ok(if linked == 1 {
        Ok(user)
    } else {
        Err(LINKED.to_owned())
    })
}

#[cfg(test)]
#[path = "sso_tests.rs"]
mod tests;
