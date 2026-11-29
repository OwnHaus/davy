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
    pub at: Timestamp,
    /// When the session ends, used or not.
    pub ends_at: Timestamp,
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
    c.execute(
        "INSERT INTO sessions(hash,user_id,created_at,used_at,ends_at) VALUES (?1,?2,?3,?3,?4)",
        params![s.session.as_slice(), user, s.at, s.ends_at],
    )?;
    Ok(Ok(()))
}

/// Ends every session a password opened, for a server that starts with
/// passwords off. The number of sessions ended.
pub fn end_password_sessions(c: &Connection) -> Result<usize> {
    Ok(c.execute("DELETE FROM sessions WHERE ends_at IS NULL", [])?)
}

/// Ends the sessions a provider opened that `issuer`, the one set now,
/// would not have: every one when no provider is set, else those of
/// people with no link to it. A session keeps no issuer of its own, so a
/// person linked to the old issuer and the new one keeps theirs. Run at
/// start, where `davy oidc off` or a new issuer applies. The number of
/// sessions ended.
pub fn end_provider_sessions(c: &Connection, issuer: Option<&str>) -> Result<usize> {
    Ok(c.execute(
        "DELETE FROM sessions WHERE ends_at IS NOT NULL
         AND user_id NOT IN (SELECT user_id FROM identities WHERE issuer IS ?1)",
        params![issuer],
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
