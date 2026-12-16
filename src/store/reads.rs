//! Reads of issues and their events for the CLI, the web UI and the
//! tools.

use crate::{event::Timestamp, time};
use anyhow::Result;
use rusqlite::{Connection, OptionalExtension, params};
use serde::Serialize;

#[derive(Serialize, Debug)]
pub struct Issue {
    pub id: i64,
    pub status: String,
    pub count: i64,
    pub title: String,
    pub culprit: Option<String>,
    /// When a person discarded the issue, RFC 3339, null when it is not
    /// discarded, see src/discard.rs.
    pub discarded_at: Option<String>,
}
/// The issues of project `project`, or of every project, the most
/// recently seen first, with `discarded` only the discarded ones.
pub fn issues(c: &Connection, project: Option<&str>, discarded: bool) -> Result<Vec<Issue>> {
    let mut q = c.prepare("SELECT i.id,i.status,i.event_count,i.title,i.culprit,i.discarded_at FROM issues i JOIN projects p ON p.id=i.project_id WHERE (?1 IS NULL OR p.slug=?1) AND (?2=0 OR i.discarded_at IS NOT NULL) ORDER BY i.last_seen DESC,i.id DESC")?;
    Ok(q.query_map(params![project, discarded], |r| {
        Ok(Issue {
            id: r.get(0)?,
            status: r.get(1)?,
            count: r.get(2)?,
            title: r.get(3)?,
            culprit: r.get(4)?,
            discarded_at: r.get::<_, Option<Timestamp>>(5)?.map(time::rfc3339_ms),
        })
    })?
    .collect::<rusqlite::Result<_>>()?)
}
/// The newest event of an issue. It always keeps its payload, older ones only in the sample.
pub fn payload(c: &Connection, issue: i64) -> Result<Option<serde_json::Value>> {
    let Some((_, b)) = crate::issues::stored_payload(c, issue, None)? else {
        return Ok(None);
    };
    Ok(Some(serde_json::from_slice(&zstd::stream::decode_all(
        b.as_slice(),
    )?)?))
}
#[derive(Debug, Serialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct IssueDetail {
    pub id: i64,
    pub project_id: i64,
    pub project: String,
    pub title: String,
    pub culprit: Option<String>,
    pub level: String,
    pub status: crate::issues::Status,
    pub resolved_in_release: Option<String>,
    pub resolved_at: Option<String>,
    pub regressed_at: Option<String>,
    pub first_seen: String,
    pub last_seen: String,
    #[serde(skip)]
    pub last_seen_ms: Timestamp,
    pub event_count: i64,
    /// When a person discarded the issue, null when it is not discarded:
    /// a discarded issue's new events are counted, not stored, so its
    /// `last_seen` stops while the error goes on, see src/discard.rs.
    pub discarded_at: Option<String>,
}
pub fn issue(c: &Connection, id: i64) -> Result<Option<IssueDetail>> {
    let ts = |ms: Option<Timestamp>| ms.map(time::rfc3339_ms);
    Ok(c.query_row(
        "SELECT i.id,i.project_id,p.slug,i.title,i.culprit,i.level,i.status,i.resolved_in_release,i.resolved_at,i.regressed_at,i.first_seen,i.last_seen,i.event_count,i.discarded_at FROM issues i JOIN projects p ON p.id=i.project_id WHERE i.id=?1",
        [id],
        |r| {
            Ok(IssueDetail {
                id: r.get(0)?,
                project_id: r.get(1)?,
                project: r.get(2)?,
                title: r.get(3)?,
                culprit: r.get(4)?,
                level: r.get(5)?,
                status: r.get(6)?,
                resolved_in_release: r.get(7)?,
                resolved_at: ts(r.get(8)?),
                regressed_at: ts(r.get(9)?),
                first_seen: time::rfc3339_ms(r.get(10)?),
                last_seen: time::rfc3339_ms(r.get(11)?),
                last_seen_ms: r.get(11)?,
                event_count: r.get(12)?,
                discarded_at: ts(r.get(13)?),
            })
        },
    )
    .optional()?)
}
#[derive(Debug, Serialize)]
pub struct EventRow {
    pub event_id: String,
    pub timestamp: String,
    pub release: Option<String>,
    pub environment: Option<String>,
    pub trace_id: Option<String>,
    pub user_id: Option<String>,
}
/// The newest 10 events of an issue.
pub fn recent_events(c: &Connection, issue: i64) -> Result<Vec<EventRow>> {
    let mut q = c.prepare("SELECT event_id,timestamp,release,environment,trace_id,user_id FROM events WHERE issue_id=?1 ORDER BY id DESC LIMIT 10")?;
    Ok(q.query_map([issue], |r| {
        Ok(EventRow {
            event_id: r.get(0)?,
            timestamp: time::rfc3339_ms(r.get(1)?),
            release: r.get(2)?,
            environment: r.get(3)?,
            trace_id: r.get(4)?,
            user_id: r.get(5)?,
        })
    })?
    .collect::<rusqlite::Result<_>>()?)
}
#[derive(Debug, Serialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct ReleaseCount {
    pub release: String,
    pub events: i64,
    pub last_seen: String,
}
/// The releases an issue's events came from, most recent first.
pub fn issue_releases(c: &Connection, issue: i64) -> Result<Vec<ReleaseCount>> {
    let mut q = c.prepare("SELECT release,count(*),max(timestamp) FROM events WHERE issue_id=?1 AND release IS NOT NULL GROUP BY release ORDER BY max(timestamp) DESC, release DESC LIMIT 20")?;
    Ok(q.query_map([issue], |r| {
        Ok(ReleaseCount {
            release: r.get(0)?,
            events: r.get(1)?,
            last_seen: time::rfc3339_ms(r.get(2)?),
        })
    })?
    .collect::<rusqlite::Result<_>>()?)
}
