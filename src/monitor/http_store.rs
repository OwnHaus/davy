//! The columns of what an HTTP monitor sends: its method, headers, body,
//! expected statuses and whether it follows redirects. Headers and body
//! are credentials, so the scheduler's list of due monitors never holds
//! them, and a check reads its own row by id through [`Readers`] when it
//! starts. See "Shared rules for the new kinds" in `docs/design.md`.

use super::{
    CheckUrl,
    http::{Body, Headers, HttpTarget, Method, Statuses},
    store,
};
use crate::event::Timestamp;
use anyhow::{Context as _, Result};
use rusqlite::{Connection, OpenFlags, OptionalExtension, Row, params};
use std::{
    collections::{HashMap, HashSet},
    path::Path,
    sync::{Arc, Mutex, PoisonError},
    time::Duration,
};

/// Migration 35. A `NULL` method is `GET`, `NULL` headers and body send
/// none, `NULL` statuses count every status below 400 as up, and `NULL`
/// redirects follow as the method allows, so a row from before reads as
/// the check it was.
pub const MIGRATION: &str = "ALTER TABLE monitors ADD COLUMN method TEXT;
ALTER TABLE monitors ADD COLUMN headers TEXT;
ALTER TABLE monitors ADD COLUMN body BLOB;
ALTER TABLE monitors ADD COLUMN statuses TEXT;
ALTER TABLE monitors ADD COLUMN redirects INTEGER;";

/// Undoes [`MIGRATION`], for tests that run the migrations again.
pub const UNDO: &str = "ALTER TABLE monitors DROP COLUMN redirects; ALTER TABLE monitors DROP COLUMN statuses; ALTER TABLE monitors DROP COLUMN body; ALTER TABLE monitors DROP COLUMN headers; ALTER TABLE monitors DROP COLUMN method;";

/// The columns of an HTTP target as stored. It has no `Debug`, as it holds
/// the headers and the body.
pub(super) struct Raw {
    url: Option<String>,
    method: Option<String>,
    headers: Option<String>,
    body: Option<Vec<u8>>,
    expect: Option<String>,
    keyword: Option<String>,
    statuses: Option<String>,
    redirects: Option<bool>,
    timeout: Option<i64>,
}

impl Raw {
    /// The columns `url`, `method`, `headers`, `body`, `expect`,
    /// `keyword`, `statuses`, `redirects` and `timeout_s` of `r`, in this
    /// order from index `first`.
    pub(super) fn at(r: &Row<'_>, first: usize) -> rusqlite::Result<Self> {
        Ok(Self {
            url: r.get(first)?,
            method: r.get(first + 1)?,
            headers: r.get(first + 2)?,
            body: r.get(first + 3)?,
            expect: r.get(first + 4)?,
            keyword: r.get(first + 5)?,
            statuses: r.get(first + 6)?,
            redirects: r.get(first + 7)?,
            timeout: r.get(first + 8)?,
        })
    }

    /// The target of monitor `id`. An error names the monitor and a header
    /// by name, never a header value or the body.
    pub(super) fn target(self, id: i64) -> Result<HttpTarget> {
        let fail = |e: String| anyhow::anyhow!("HTTP monitor {id}: {e}");
        let url = CheckUrl::parse(self.url.as_deref().unwrap_or_default()).map_err(fail)?;
        let method = self
            .method
            .as_deref()
            .map_or(Ok(Method::Get), Method::parse)
            .map_err(fail)?;
        let headers = self
            .headers
            .as_deref()
            .map_or_else(|| Ok(Headers::default()), decode)
            .map_err(fail)?;
        let body = self.body.map(Body::parse).transpose().map_err(fail)?;
        let expect = store::stored_expect(id, self.expect.as_deref(), self.keyword)?;
        let statuses = self
            .statuses
            .as_deref()
            .map(Statuses::parse)
            .transpose()
            .map_err(fail)?;
        let timeout = self
            .timeout
            .and_then(|s| u64::try_from(s).ok())
            .with_context(|| format!("HTTP monitor {id} has no timeout"))?;
        HttpTarget::new(
            url,
            method,
            headers,
            body,
            expect,
            statuses,
            self.redirects != Some(false),
            Duration::from_secs(timeout),
        )
        .map_err(fail)
    }
}

/// Headers stored as a JSON list of `[name, value]` pairs. The error holds
/// no value, as a JSON error can quote one.
fn decode(json: &str) -> Result<Headers, String> {
    let pairs: Vec<(String, String)> = serde_json::from_str(json)
        .map_err(|_quotes_a_value| "the stored headers are not a JSON list of pairs".to_owned())?;
    let lines: Vec<String> = pairs.iter().map(|(n, v)| format!("{n}: {v}")).collect();
    Headers::parse(&lines.iter().map(String::as_str).collect::<Vec<_>>())
}

/// Why the row of an HTTP monitor could not be read. It shows as the inner
/// error, which names the monitor and a header by name, never a header
/// value or the body.
#[derive(Debug)]
pub enum ReadError {
    /// The row holds what Davy cannot read as a target, such as a header
    /// the rules refuse. Reading it again gives the same answer.
    Unreadable(anyhow::Error),
    /// SQLite failed, so a later read may succeed.
    Database(anyhow::Error),
}

impl std::fmt::Display for ReadError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Unreadable(e) | Self::Database(e) => write!(f, "{e:#}"),
        }
    }
}

impl std::error::Error for ReadError {}

/// Monitor `id`'s target as its row holds it now. None when the monitor is
/// gone, is not an HTTP check or belongs to a project being removed.
pub fn read(c: &Connection, id: i64) -> Result<Option<HttpTarget>, ReadError> {
    let database = |e: rusqlite::Error| ReadError::Database(e.into());
    // The row converts inside the query, so a failure to convert a value
    // stays apart from a failure of SQLite.
    let raw = c
        .prepare_cached(
            "SELECT url,method,headers,body,expect,keyword,statuses,redirects,timeout_s FROM monitors
             WHERE id=?1 AND kind='http' AND project_id NOT IN (SELECT id FROM removed_projects)",
        )
        .map_err(database)?
        .query_row([id], |r| Ok(Raw::at(r, 0)))
        .optional()
        .map_err(database)?;
    let Some(raw) = raw else {
        return Ok(None);
    };
    raw.map_err(|e| anyhow::anyhow!("HTTP monitor {id}: {e}"))
        .and_then(|raw| raw.target(id))
        .map(Some)
        .map_err(ReadError::Unreadable)
}

/// Stores what `target` sends in monitor `id`'s row, or clears it for a
/// monitor that is not an HTTP check. A `GET` that follows redirects and
/// counts every status below 400 as up is stored as `NULL`s, as a row from
/// before migration 35 holds it.
pub(super) fn write(c: &Connection, id: i64, target: Option<&HttpTarget>) -> Result<()> {
    let (method, headers, body, statuses, redirects) = match target {
        None => (None, None, None, None, None),
        Some(t) => (
            (t.method() != Method::Get).then(|| t.method().as_str()),
            encode(t.headers())?,
            t.body().map(Body::reveal),
            t.statuses().map(ToString::to_string),
            (!t.redirects()).then_some(false),
        ),
    };
    c.execute(
        "UPDATE monitors SET method=?2,headers=?3,body=?4,statuses=?5,redirects=?6 WHERE id=?1",
        params![id, method, headers, body, statuses, redirects],
    )?;
    Ok(())
}

/// `NULL` for no headers, else a JSON list of `[name, value]` pairs.
fn encode(headers: &Headers) -> Result<Option<String>> {
    if headers.is_empty() {
        return Ok(None);
    }
    let pairs: Vec<[&str; 2]> = headers.reveal().map(|(n, v)| [n, v]).collect();
    Ok(Some(serde_json::to_string(&pairs)?))
}

/// Read-only connections to the store, one per check in flight, through
/// which a check reads its own row when it starts, and the monitors whose
/// row SQLite failed to read, each with the time it may be read again.
pub struct Readers {
    free: Mutex<Vec<Connection>>,
    waiting: Mutex<HashMap<i64, Timestamp>>,
}

impl Readers {
    /// `n` read-only connections to the store in `data`, which a server
    /// has opened and migrated already.
    pub fn open(data: &Path, n: usize) -> Result<Self> {
        let path = crate::store::exists(data)?;
        let connections = (0..n)
            .map(|_| {
                let c = Connection::open_with_flags(
                    &path,
                    OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
                )?;
                c.busy_timeout(crate::store::BUSY_TIMEOUT)?;
                Ok(c)
            })
            .collect::<Result<_>>()?;
        Ok(Self {
            free: Mutex::new(connections),
            waiting: Mutex::default(),
        })
    }

    /// Monitor `id`'s target, as [`read`] reads it, through a free
    /// connection on the blocking pool, as a busy store can hold a read for
    /// its busy timeout. A monitor whose read fails in SQLite waits until
    /// `retry_at`, so a row that keeps failing is not read every second.
    pub(super) async fn read(
        self: &Arc<Self>,
        id: i64,
        retry_at: Timestamp,
    ) -> Result<Option<HttpTarget>, ReadError> {
        let readers = Arc::clone(self);
        let read = tokio::task::spawn_blocking(move || readers.read_now(id))
            .await
            .unwrap_or_else(|e| {
                Err(ReadError::Database(anyhow::anyhow!(
                    "the read of monitor {id} stopped: {e}"
                )))
            });
        if matches!(read, Err(ReadError::Database(_))) {
            self.waits().insert(id, retry_at);
        }
        read
    }

    fn read_now(&self, id: i64) -> Result<Option<HttpTarget>, ReadError> {
        let free = || self.free.lock().unwrap_or_else(PoisonError::into_inner);
        let c = free().pop().ok_or_else(|| {
            ReadError::Database(anyhow::anyhow!("no free connection to read monitor {id}"))
        })?;
        let target = read(&c, id);
        free().push(c);
        target
    }

    /// The monitors that wait at `now` after a failed read. Those whose time
    /// has come are forgotten, so they are read again.
    pub(super) fn waiting(&self, now: Timestamp) -> HashSet<i64> {
        let mut waits = self.waits();
        waits.retain(|_, retry_at| *retry_at > now);
        waits.keys().copied().collect()
    }

    fn waits(&self) -> std::sync::MutexGuard<'_, HashMap<i64, Timestamp>> {
        self.waiting.lock().unwrap_or_else(PoisonError::into_inner)
    }
}
