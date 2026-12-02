//! Projects: making one, and finding one by slug or by its DSN's key.

use crate::time;
use anyhow::{Result, bail};
use rusqlite::{Connection, OptionalExtension as _, Transaction, TransactionBehavior, params};

/// Why a project being removed takes nothing new.
const REMOVING: &str = "a running davy serve finishes within minutes, a stopped one at its next start; run davy project remove {slug} to see what is left";

/// Creates the project, or returns the one that has this slug, so running
/// `davy project create` again prints the same DSN. A new project takes one
/// more than the highest id of a project there is or was, so it never gets
/// the id of a removed project, whose logs may still be on the disk. A slug
/// whose project is being removed is refused until the removal finishes.
/// The check and the insert run in one transaction, so a removal cannot
/// start between them and hand back the key it revoked.
pub fn create_project(c: &Connection, slug: &str) -> Result<(i64, String)> {
    if !c.is_autocommit() {
        return create(c, slug);
    }
    let tx = Transaction::new_unchecked(c, TransactionBehavior::Immediate)?;
    let made = create(&tx, slug)?;
    tx.commit()?;
    Ok(made)
}

fn create(c: &Connection, slug: &str) -> Result<(i64, String)> {
    let key = uuid::Uuid::new_v4().simple().to_string();
    // `WHERE true`, so SQLite reads ON CONFLICT as the upsert's.
    c.execute(
        "INSERT INTO projects(id, slug, public_key, created_at)
         SELECT max(coalesce((SELECT max(id) FROM projects), 0),
                    coalesce((SELECT max(id) FROM removed_projects), 0)) + 1, ?1, ?2, ?3
         WHERE true ON CONFLICT(slug) DO NOTHING",
        params![slug, key, time::now_ms()],
    )?;
    let (id, key, removing): (i64, String, bool) = c.query_row(
        "SELECT id, public_key, id IN (SELECT id FROM removed_projects) FROM projects WHERE slug=?1",
        params![slug],
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
    )?;
    if removing {
        bail!(
            "project {slug:?} is being removed: {}",
            REMOVING.replace("{slug}", slug)
        );
    }
    Ok((id, key))
}

/// The id of the project `slug` when it takes new monitors, channels and
/// rules, or why not: it is unknown, or being removed, which would delete
/// them again.
pub fn live_project(c: &Connection, slug: &str) -> Result<std::result::Result<i64, String>> {
    let found: Option<(i64, bool)> = c
        .query_row(
            "SELECT id, id IN (SELECT id FROM removed_projects) FROM projects WHERE slug=?1",
            params![slug],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;
    Ok(match found {
        None => Err(format!("unknown project {slug:?}")),
        Some((_, true)) => Err(format!(
            "project {slug:?} is being removed: {}",
            REMOVING.replace("{slug}", slug)
        )),
        Some((id, false)) => Ok(id),
    })
}

/// The project whose DSN has `key`. None for an unknown key and for the
/// key of a project being removed, whose DSN is revoked.
pub fn project_for_key(c: &Connection, key: &str) -> Result<Option<i64>> {
    Ok(c.query_row(
        "SELECT id FROM projects WHERE public_key=?1
         AND id NOT IN (SELECT id FROM removed_projects)",
        params![key],
        |r| r.get(0),
    )
    .optional()?)
}

/// The id of the project `slug`, or an error that names it.
pub fn project_by_slug(c: &Connection, slug: &str) -> Result<i64> {
    project_id(c, slug)?.ok_or_else(|| anyhow::anyhow!("unknown project {slug:?}"))
}

pub fn project_id(c: &Connection, slug: &str) -> Result<Option<i64>> {
    Ok(c.query_row(
        "SELECT id FROM projects WHERE slug=?1",
        params![slug],
        |r| r.get(0),
    )
    .optional()?)
}
