//! Rows of `users`, `sessions` and `invites`. The CLI changes users from its
//! own process; the server changes sessions and passwords through the writer
//! with a [`Change`].

use super::{Email, INVITE_MS, SESSION_IDLE_MS, SESSION_MAX_MS, SecretHash, TOUCH_EVERY_MS};
use crate::{event::Timestamp, store::Outcome};
use anyhow::{Context as _, Result};
use rusqlite::{Connection, OptionalExtension, params};
use serde::Serialize;

#[derive(Serialize, Debug, PartialEq, Eq)]
pub struct User {
    pub id: i64,
    pub email: String,
    /// False until the person sets a password with a welcome link.
    pub active: bool,
    pub created_at: Timestamp,
}

/// Adds a user without a password and an invite with the hash `invite`.
/// Returns the new user's id, or `None` when the e-mail has a user.
pub fn add(
    c: &Connection,
    email: &Email,
    invite: &SecretHash,
    now: Timestamp,
) -> Result<Option<i64>> {
    let tx = c.unchecked_transaction()?;
    let inserted = tx.execute(
        "INSERT INTO users(email,created_at) VALUES (?1,?2) ON CONFLICT(email) DO NOTHING",
        params![email.as_str(), now],
    )?;
    if inserted == 0 {
        return Ok(None);
    }
    let id = tx.last_insert_rowid();
    invite_user(&tx, id, invite, now)?;
    tx.commit()?;
    Ok(Some(id))
}

/// Takes away the user's password, sessions and invites and adds an invite
/// with the hash `invite`. False when the e-mail has no user.
pub fn reset(c: &Connection, email: &Email, invite: &SecretHash, now: Timestamp) -> Result<bool> {
    let tx = c.unchecked_transaction()?;
    let Some(id) = user_id(&tx, email)? else {
        return Ok(false);
    };
    tx.execute("UPDATE users SET password=NULL WHERE id=?1", params![id])?;
    tx.execute("DELETE FROM sessions WHERE user_id=?1", params![id])?;
    tx.execute("DELETE FROM invites WHERE user_id=?1", params![id])?;
    tx.execute("DELETE FROM identities WHERE user_id=?1", params![id])?;
    invite_user(&tx, id, invite, now)?;
    tx.commit()?;
    Ok(true)
}

fn invite_user(c: &Connection, user: i64, invite: &SecretHash, now: Timestamp) -> Result<()> {
    c.execute(
        "INSERT INTO invites(hash,user_id,expires_at) VALUES (?1,?2,?3)",
        params![invite.as_slice(), user, now + INVITE_MS],
    )?;
    Ok(())
}

/// Removes a user with their sessions and invites. False when there is none.
pub fn remove(c: &Connection, email: &Email) -> Result<bool> {
    Ok(c.execute("DELETE FROM users WHERE email=?1", params![email.as_str()])? == 1)
}

pub fn list(c: &Connection) -> Result<Vec<User>> {
    let mut stmt = c.prepare(
        "SELECT id,email,password IS NOT NULL OR id IN (SELECT user_id FROM identities),created_at
         FROM users ORDER BY email",
    )?;
    let rows = stmt.query_map([], |r| {
        Ok(User {
            id: r.get(0)?,
            email: r.get(1)?,
            active: r.get(2)?,
            created_at: r.get(3)?,
        })
    })?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

fn user_id(c: &Connection, email: &Email) -> Result<Option<i64>> {
    Ok(c.query_row(
        "SELECT id FROM users WHERE email=?1",
        params![email.as_str()],
        |r| r.get(0),
    )
    .optional()?)
}

/// The id and password hash of the user with `email`. The hash is `None`
/// until the person sets one.
pub fn password(c: &Connection, email: &Email) -> Result<Option<(i64, Option<String>)>> {
    Ok(c.query_row(
        "SELECT id,password FROM users WHERE email=?1",
        params![email.as_str()],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )
    .optional()?)
}

/// The password hash of user `id`.
pub fn password_of(c: &Connection, id: i64) -> Result<Option<String>> {
    Ok(
        c.query_row("SELECT password FROM users WHERE id=?1", params![id], |r| {
            r.get(0)
        })
        .optional()?
        .flatten(),
    )
}

/// Whether `invite` is the hash of a link that still works.
pub fn invite_works(c: &Connection, invite: &SecretHash, now: Timestamp) -> Result<bool> {
    Ok(c.query_row(
        "SELECT EXISTS(SELECT 1 FROM invites WHERE hash=?1 AND expires_at>?2)",
        params![invite.as_slice(), now],
        |r| r.get(0),
    )?)
}

/// A live session: whose it is and whether its last use should be written
/// down again. It holds no [`super::Person`], whose level needs the
/// setting's mapping of roles, which the caller knows.
#[derive(Debug, PartialEq, Eq)]
pub struct Session {
    pub user_id: i64,
    pub email: Email,
    pub stale: bool,
    /// Whether the provider opened it, which ends it at a fixed time.
    pub sso: bool,
    /// The mapped roles its sign-in held; `None` for a password session
    /// and a sign-in without a mapping.
    pub roles: Option<Vec<String>>,
    /// The [`super::sso::issuer_hash`] of the issuer that opened the
    /// session, null for a password session and for a provider session
    /// 0.12.0 opened without a mapping.
    pub roles_issuer: Option<Vec<u8>>,
}

/// The session with the hash `session`, unless it ended at `now`.
pub fn session(c: &Connection, session: &SecretHash, now: Timestamp) -> Result<Option<Session>> {
    type Row = (
        i64,
        String,
        Timestamp,
        bool,
        Option<String>,
        Option<Vec<u8>>,
    );
    let row: Option<Row> = c
        .query_row(
            "SELECT u.id,u.email,s.used_at,s.ends_at IS NOT NULL,s.roles,s.roles_issuer FROM sessions s
             JOIN users u ON u.id=s.user_id
             WHERE s.hash=?1 AND s.used_at>?2 AND s.created_at>?3
             AND (s.ends_at IS NULL OR s.ends_at>?4)",
            params![
                session.as_slice(),
                now - SESSION_IDLE_MS,
                now - SESSION_MAX_MS,
                now
            ],
            |r| {
                Ok((
                    r.get(0)?,
                    r.get(1)?,
                    r.get(2)?,
                    r.get(3)?,
                    r.get(4)?,
                    r.get(5)?,
                ))
            },
        )
        .optional()?;
    let Some((user_id, email, used_at, sso, roles, roles_issuer)) = row else {
        return Ok(None);
    };
    let roles = roles
        .map(|text| serde_json::from_str(&text))
        .transpose()
        .context("the roles of a session are not a list of names")?;
    Ok(Some(Session {
        user_id,
        email: Email(email),
        stale: now - used_at >= TOUCH_EVERY_MS,
        sso,
        roles,
        roles_issuer,
    }))
}

/// A change to sessions or passwords, applied by the writer.
#[derive(Debug)]
pub enum Change {
    /// Starts a session for `user` if their password is still `password`,
    /// the hash the login checked, so a login cannot outlive a reset that
    /// ran while it was checked.
    Login {
        user: i64,
        password: String,
        session: SecretHash,
        at: Timestamp,
    },
    Logout {
        session: SecretHash,
    },
    /// Ends every session of `user` but `keep`.
    LogoutOthers {
        user: i64,
        keep: SecretHash,
    },
    /// Uses up the invite, sets the password and starts a session.
    Welcome {
        invite: SecretHash,
        password: String,
        session: SecretHash,
        at: Timestamp,
    },
    /// Replaces the password `old` with `new` and ends every other session.
    SetPassword {
        user: i64,
        old: String,
        new: String,
        keep: SecretHash,
    },
    /// Writes down that a session was used.
    Touch {
        session: SecretHash,
        at: Timestamp,
    },
    /// Opens a session for whom the provider vouched, see [`super::sso`].
    OidcLogin(super::sso::SignIn),
    /// Ends the sessions a logout token from the provider names.
    OidcLogout(super::sso::SignOut),
}

pub const PASSWORD_CHANGED: &str = "the password changed";
pub const LINK_USED: &str = "the link was used or expired";

pub fn apply(c: &Connection, change: &Change) -> Result<Outcome> {
    let refused = |reason: &str, changed: usize| {
        Ok(if changed == 0 {
            Err(reason.to_owned())
        } else {
            Ok(())
        })
    };
    match change {
        Change::Login {
            user,
            password,
            session,
            at,
        } => refused(
            PASSWORD_CHANGED,
            c.execute(
                "INSERT INTO sessions(hash,user_id,created_at,used_at)
                 SELECT ?1,id,?3,?3 FROM users WHERE id=?2 AND password=?4",
                params![session.as_slice(), user, at, password],
            )?,
        ),
        Change::Logout { session } => {
            c.execute(
                "DELETE FROM sessions WHERE hash=?1",
                params![session.as_slice()],
            )?;
            Ok(Ok(()))
        }
        Change::LogoutOthers { user, keep } => {
            end_others(c, *user, keep)?;
            Ok(Ok(()))
        }
        Change::Welcome {
            invite,
            password,
            session,
            at,
        } => welcome(c, invite, password, session, *at),
        Change::SetPassword {
            user,
            old,
            new,
            keep,
        } => {
            let changed = c.execute(
                "UPDATE users SET password=?3 WHERE id=?1 AND password=?2",
                params![user, old, new],
            )?;
            if changed == 1 {
                end_others(c, *user, keep)?;
            }
            refused(PASSWORD_CHANGED, changed)
        }
        Change::Touch { session, at } => {
            c.execute(
                "UPDATE sessions SET used_at=?2 WHERE hash=?1",
                params![session.as_slice(), at],
            )?;
            Ok(Ok(()))
        }
        Change::OidcLogin(sign_in) => super::sso::sign_in(c, sign_in),
        Change::OidcLogout(sign_out) => super::sso::sign_out(c, sign_out),
    }
}

fn end_others(c: &Connection, user: i64, keep: &SecretHash) -> Result<()> {
    c.execute(
        "DELETE FROM sessions WHERE user_id=?1 AND hash<>?2",
        params![user, keep.as_slice()],
    )?;
    Ok(())
}

fn welcome(
    c: &Connection,
    invite: &SecretHash,
    password: &str,
    session: &SecretHash,
    at: Timestamp,
) -> Result<Outcome> {
    let user: Option<i64> = c
        .query_row(
            "DELETE FROM invites WHERE hash=?1 AND expires_at>?2 RETURNING user_id",
            params![invite.as_slice(), at],
            |r| r.get(0),
        )
        .optional()?;
    let Some(user) = user else {
        return Ok(Err(LINK_USED.to_owned()));
    };
    c.execute("DELETE FROM invites WHERE user_id=?1", params![user])?;
    c.execute(
        "UPDATE users SET password=?2 WHERE id=?1",
        params![user, password],
    )?;
    c.execute(
        "INSERT INTO sessions(hash,user_id,created_at,used_at) VALUES (?1,?2,?3,?3)",
        params![session.as_slice(), user, at],
    )?;
    Ok(Ok(()))
}

/// Deletes sessions and invites that ended before `at`.
pub fn sweep(c: &Connection, at: Timestamp) -> Result<()> {
    c.execute(
        "DELETE FROM sessions WHERE used_at<=?1 OR created_at<=?2 OR ends_at<=?3",
        params![at - SESSION_IDLE_MS, at - SESSION_MAX_MS, at],
    )?;
    c.execute("DELETE FROM invites WHERE expires_at<=?1", params![at])?;
    Ok(())
}
