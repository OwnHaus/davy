//! What the Uptime page adds with `--unstable-uptime`: each monitor as the
//! MCP tool `monitors` shows it, built by the same reader so the two never
//! differ, and the maintenance windows ("Web UI" of "More kinds of uptime
//! checks" in `docs/design.md`). Without the flag none of it is routed or
//! read.

use super::{Refusal, issues::Query, issues::Reads, json};
use crate::{
    event::Timestamp,
    monitor::{
        maintenance_list::Listed,
        shown::{self, Pick, Shown},
    },
    time::now_ms,
};
use anyhow::Result;
use axum::{extract::State, http::Uri, response::Response};
use rusqlite::{Connection, Transaction};
use serde::Serialize;
use std::{collections::HashMap, sync::Arc};

#[derive(Debug, Serialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct MaintenancePage {
    /// Every window, as `davy maintenance list --json` and the `monitors`
    /// tool list them.
    #[cfg_attr(test, ts(as = "Vec<crate::monitor::maintenance_list::ListedJson>"))]
    pub windows: Vec<Listed>,
}

/// `GET /ui/api/maintenance`, routed only with `--unstable-uptime`.
pub(super) async fn maintenance(
    State(reads): State<Arc<Reads>>,
    uri: Uri,
) -> Result<Response, Refusal> {
    Query::parse(&uri, &[])?;
    json(&reads.run(|c| windows(c, now_ms())).await?)
}

/// Every window at `now`.
fn windows(c: &Connection, now: Timestamp) -> Result<MaintenancePage> {
    let tx = c.unchecked_transaction()?;
    Ok(MaintenancePage {
        windows: shown::windows(&tx, now)?,
    })
}

/// Monitor `monitor`, or every monitor, as the `monitors` tool shows it at
/// `now`, by id. A monitor of a project being removed is not in it. When
/// the read fails, the error goes to the log and the map is empty, so the
/// page still shows what it showed without the flag.
pub(super) fn tools(
    tx: &Transaction<'_>,
    monitor: Option<i64>,
    now: Timestamp,
) -> HashMap<i64, Shown> {
    // The page lists every monitor, so the tool's page size does not apply.
    let pick = Pick {
        monitor,
        limit: usize::MAX,
        ..Pick::default()
    };
    match shown::read(tx, pick, now) {
        Ok(read) => read.monitors.into_iter().map(|m| (m.id, m)).collect(),
        Err(e) => {
            super::report(&format!(
                "the monitors could not be read as the monitors tool shows them: {e:#}"
            ));
            HashMap::new()
        }
    }
}
