//! The doctor check `reach`: the addresses checks and channels may connect
//! to, as the `--reach` doctor was given sets them. Doctor cannot read the
//! running server's flags, so the detail says which reach it judged with.
//! With `public` it names each HTTP monitor and webhook or Slack channel
//! whose URL the server refuses without asking DNS, this host's own
//! addresses included, as it fails at every run. It names them by id only,
//! because a channel URL is a credential.

use super::{Check, Status, not_ok, ok};
use crate::net::Reach;
use rusqlite::hooks::{AuthContext, Authorization};
use std::net::IpAddr;
use std::path::Path;

const NAME: &str = "reach";
const ANY: &str = "with --reach any, as given to doctor: checks and channels may connect to \
                   any address, this host and its network included";
const PUBLIC: &str = "with --reach public, as given to doctor: checks and channels connect \
                      only to public addresses that are not this host's own";

/// The reach of the server of the data directory `data`, which `d` names
/// for a shell.
pub(super) fn reach(data: &Path, reach: Reach, d: &str) -> Check {
    if reach == Reach::Any {
        return ok(NAME, ANY);
    }
    let host = match crate::net::host_addrs() {
        Ok(host) => host,
        Err(e) => {
            return not_ok(
                NAME,
                Status::Fail,
                format!("{PUBLIC}, but the addresses of this host were not read: {e}"),
                "davy serve --reach public refuses to start without them; run it with --reach any"
                    .to_owned(),
            );
        }
    };
    if !data.join(crate::store::DB_FILE).exists() {
        return check(&[], &[], d);
    }
    match crate::query::open(data).and_then(|mut c| {
        // The reader hides URLs from agent SQL. Doctor runs for the
        // operator and prints no URL, only the ids it refuses.
        c.authorizer(None::<fn(AuthContext<'_>) -> Authorization>)?;
        Ok((
            refused(&c, "SELECT id,url FROM monitors WHERE kind='http'", &host)?,
            refused(&c, "SELECT id,url FROM channels WHERE kind<>'email'", &host)?,
        ))
    }) {
        Ok((monitors, channels)) => check(&monitors, &channels, d),
        Err(e) => not_ok(
            NAME,
            Status::Warn,
            format!("the checks and channels were not read: {e:#}"),
            format!("make {d} readable by the user doctor runs as"),
        ),
    }
}

/// The ids of the rows of `sql`, an id and a URL each, whose URL
/// `Reach::Public` refuses on a host with the addresses `host`.
fn refused(c: &rusqlite::Connection, sql: &str, host: &[IpAddr]) -> rusqlite::Result<Vec<i64>> {
    let mut q = c.prepare(sql)?;
    let rows = q.query_map([], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?)))?;
    let mut ids = vec![];
    for row in rows {
        let (id, url) = row?;
        if Reach::Public.refuses(&url, host) {
            ids.push(id);
        }
    }
    Ok(ids)
}

/// A warning naming the refused `monitors` and `channels`, else ok.
fn check(monitors: &[i64], channels: &[i64], d: &str) -> Check {
    if monitors.is_empty() && channels.is_empty() {
        return ok(NAME, PUBLIC);
    }
    let ids = |what: &str, ids: &[i64]| {
        (!ids.is_empty()).then(|| {
            let ids: Vec<String> = ids.iter().map(ToString::to_string).collect();
            format!("{what} {}", ids.join(", "))
        })
    };
    let named: Vec<String> = [ids("monitors", monitors), ids("channels", channels)]
        .into_iter()
        .flatten()
        .collect();
    not_ok(
        NAME,
        Status::Warn,
        format!(
            "{PUBLIC}, so these fail with \"address is not public\" at every run: {}",
            named.join("; ")
        ),
        format!(
            "give each monitor a public URL with davy monitor edit ID --url URL --data {d}, \
             and replace each channel: davy channel remove ID --data {d}, then add it with a public URL"
        ),
    )
}

#[cfg(test)]
#[path = "doctor_reach_tests.rs"]
mod tests;
