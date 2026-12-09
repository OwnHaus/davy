//! The data directories the spike reads: the served page of 20
//! components, and the pages at every limit. Pages, components, monitors
//! and the served page's notices go through the store's own functions;
//! the 90 days of rollups, today's checks and the at-limit notices are
//! written with SQL, as the sweep and publishes over months would leave
//! them.

use anyhow::{Result, anyhow};
use davy::{
    ledger::Who,
    monitor::{CheckUrl, Expect, NewMonitor, Target, store as monitors},
    status::{
        DAY_MS, Day, Effect, Impact, Kind, MAX_BODY, MAX_DESCRIPTION, MAX_NAME, MAX_TITLE,
        NoticeState, Slug, Text,
        store::{NewComponent, NewNotice, NewPage, add_component, add_page, draft_notice, publish},
    },
    store,
};
use rusqlite::{Connection, params};
use std::time::Duration;

/// The host of the public URL the spike's server runs under.
pub const MAIN: &str = "localhost";
/// Days of history each page shows.
const DAYS: i64 = 90;
/// Check interval of every monitor, so a day holds 2,880 checks.
pub const EVERY_MS: i64 = 30_000;

fn ok<T>(r: Result<T, String>) -> Result<T> {
    r.map_err(|e| anyhow!(e))
}

fn slug(s: &str) -> Result<Slug> {
    ok(Slug::parse(s))
}

fn person() -> Who {
    Who::Person("ann@example.com".to_owned())
}

/// `count` HTTP monitors of project 1 checked every 30 s, made 91 days
/// before `now`, up, with every check of today until `now` stored.
fn monitors(c: &Connection, count: usize, prefix: &str, now: i64) -> Result<Vec<i64>> {
    let made = Day(Day::of(now).0 - DAYS - 1).start();
    let mut ids = Vec::with_capacity(count);
    for i in 0..count {
        let target = Target::Http(davy::monitor::http::HttpTarget::get(
            ok(CheckUrl::parse(&format!(
                "https://{prefix}{i}.example/health"
            )))?,
            Expect::Status,
            Duration::from_secs(10),
        ));
        let m = ok(NewMonitor::new(
            &format!("{prefix} {i}"),
            target,
            Some(Duration::from_millis(EVERY_MS.cast_unsigned())),
        ))?;
        ids.push(monitors::add(c, 1, &m, made)?.id);
    }
    let tx = c.unchecked_transaction()?;
    {
        let mut check =
            tx.prepare("INSERT INTO checks(monitor_id,at,ok,status,ms) VALUES(?1,?2,1,200,40)")?;
        for &id in &ids {
            let mut at = Day::of(now).start();
            while at < now {
                check.execute(params![id, at])?;
                at += EVERY_MS;
            }
            tx.execute(
                "UPDATE monitors SET state='up', first_check_at=?2, last_check_at=?3 WHERE id=?1",
                params![id, made, at - EVERY_MS],
            )?;
        }
    }
    tx.commit()?;
    Ok(ids)
}

/// Rollup rows for the 90 days before today of each of `monitors`,
/// a few minutes down on some days, or all but a minute when `worst`.
fn rollups(c: &Connection, monitors: &[i64], now: i64, worst: bool) -> Result<()> {
    let today = Day::of(now).0;
    let tx = c.unchecked_transaction()?;
    {
        let mut row = tx.prepare(
            "INSERT OR REPLACE INTO status_daily(monitor_id,day,unseen_ms,down_ms) VALUES(?1,?2,0,?3)",
        )?;
        for (n, &id) in monitors.iter().enumerate() {
            for day in today - DAYS..today {
                let n = i64::try_from(n)?;
                let down = if worst {
                    DAY_MS - 60_000
                } else if (day + n) % 17 == 0 {
                    (day % 7 + 1) * 60_000
                } else {
                    0
                };
                row.execute(params![id, day, down])?;
            }
        }
    }
    tx.execute(
        "UPDATE status_components SET history_from=?1",
        [today - (DAYS - 1)],
    )?;
    tx.commit()?;
    Ok(())
}

/// Page `name` with a component over each of `monitors`, in groups of 5.
fn page(c: &Connection, name: &str, monitors: &[i64], now: i64) -> Result<Vec<i64>> {
    let p = NewPage {
        slug: slug(name)?,
        title: ok(Text::parse(&format!("{name} status")))?,
        host: None,
    };
    ok(add_page(c, now - DAYS * DAY_MS, MAIN, &p)?)?;
    let mut ids = Vec::with_capacity(monitors.len());
    for (i, &monitor) in monitors.iter().enumerate() {
        let n = NewComponent {
            page: slug(name)?,
            monitor,
            name: ok(Text::parse(&format!("Service {i}")))?,
            group: Some(ok(Text::parse(&format!("Region {}", i / 5)))?),
            description: Some(ok(Text::parse("Answers the public API."))?),
            position: None,
            with_history: false,
        };
        ids.push(ok(add_component(c, now - DAYS * DAY_MS, &n)?)?);
    }
    Ok(ids)
}

/// A published incident on page `name` that names `components`.
fn incident(
    c: &Connection,
    name: &str,
    components: Vec<(i64, Effect)>,
    n: u32,
    now: i64,
) -> Result<i64> {
    let states = [
        NoticeState::Investigating,
        NoticeState::Identified,
        NoticeState::Monitoring,
    ];
    let notice = NewNotice {
        page: slug(name)?,
        kind: Kind::Incident,
        title: ok(Text::parse(&format!("Slow responses in region {n}")))?,
        impact: Impact::Minor,
        components,
        state: states[usize::try_from(n)? % states.len()],
        body: ok(Text::parse(
            "We are looking into slower responses from this region.",
        ))?,
        window: None,
        started: None,
    };
    let at = now - i64::from(n + 1) * 600_000;
    let d = ok(draft_notice(c, &person(), at, &notice)?)?;
    ok(publish(c, &person(), at, d.draft, &d.digest, false)?)?;
    Ok(d.notice)
}

/// The served data directory.
pub struct Served {
    /// The project key ingest takes.
    pub key: String,
    /// The monitor the spike takes down and up, behind a component no
    /// notice names.
    pub flip: i64,
    /// The component over it.
    pub component: i64,
}

/// Page `acme` of 20 components over 20 monitors, 90 days of rollups and
/// 3 open incidents, the newest checks of today stored.
pub fn served(c: &Connection, now: i64) -> Result<Served> {
    let (_, key) = store::create_project(c, "shop")?;
    let ids = monitors(c, 20, "svc", now)?;
    let comps = page(c, "acme", &ids, now)?;
    rollups(c, &ids, now, false)?;
    for (n, &comp) in (1_u32..).zip(&comps[1..4]) {
        incident(c, "acme", vec![(comp, Effect::DegradedPerformance)], n, now)?;
    }
    Ok(Served {
        key,
        flip: ids[0],
        component: comps[0],
    })
}

/// `n` characters, each `"`, which HTML escapes to six bytes, or a
/// four-byte character from a wide range, so the bytes hardly compress.
/// The same text as the view fixtures' worst case.
fn worst(n: usize, seed: u32) -> String {
    let mut x = seed.wrapping_mul(2_654_435_761).wrapping_add(1);
    (0..n)
        .map(|_| {
            x = x.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            if x >> 31 == 0 {
                '"'
            } else {
                char::from_u32(0x1_0000 + (x >> 8) % 0xD_0000).unwrap_or('"')
            }
        })
        .collect()
}

/// The at-limit data directory: its pages by slug.
pub struct Limits {
    pub pages: Vec<String>,
    /// The 100 monitors of every page but `bounds`.
    pub monitors: Vec<i64>,
}

/// 20 pages: `c20` of 20 components, `c100` and 17 more of 100, and
/// `bounds` at every limit; each with 20 drafts by a person and 20 by
/// the admin token, for the web UI's list.
pub fn limits(c: &Connection, now: i64) -> Result<Limits> {
    store::create_project(c, "shop")?;
    let shared = monitors(c, 100, "svc", now)?;
    let own = monitors(c, 100, "edge", now)?;
    let mut pages = vec!["c20".to_owned(), "c100".to_owned(), "bounds".to_owned()];
    pages.extend((4..=20).map(|n| format!("p{n:02}")));
    let mut first = Vec::new();
    for name in &pages {
        let over = match name.as_str() {
            "c20" => &shared[..20],
            "bounds" => &own[..],
            _ => &shared[..],
        };
        first.push(page(c, name, over, now)?[0]);
    }
    rollups(c, &shared, now, false)?;
    rollups(c, &own, now, true)?;
    bounds(c, now)?;
    for (name, comp) in pages.iter().zip(first) {
        for (who, n) in [(person(), 0), (Who::Admin, 1)] {
            for i in 0..20 {
                let notice = NewNotice {
                    page: slug(name)?,
                    kind: Kind::Incident,
                    title: ok(Text::parse(&format!("Draft {n} {i}")))?,
                    impact: Impact::Minor,
                    components: vec![(comp, Effect::PartialOutage)],
                    state: NoticeState::Investigating,
                    body: ok(Text::parse("Not sent yet."))?,
                    window: None,
                    started: None,
                };
                ok(draft_notice(c, &who, now - 60_000, &notice)?)?;
            }
        }
    }
    Ok(Limits {
        pages,
        monitors: shared,
    })
}

/// Page `bounds` at every limit: the longest worst-case title, names,
/// groups and descriptions, each component in a group of its own and in
/// maintenance most of every day, and 1,000 published notices of which
/// the newest 10 are open, name all 100 components and have 50 updates
/// of 2,000 characters, and the 20 newest have updates of 2,000.
fn bounds(c: &Connection, now: i64) -> Result<()> {
    let tx = c.unchecked_transaction()?;
    let page: i64 = tx.query_row("SELECT id FROM status_pages WHERE slug='bounds'", [], |r| {
        r.get(0)
    })?;
    tx.execute(
        "UPDATE status_pages SET title=?2 WHERE id=?1",
        params![page, worst(MAX_TITLE, 7)],
    )?;
    let comps: Vec<i64> = tx
        .prepare("SELECT id FROM status_components WHERE page_id=?1 ORDER BY position")?
        .query_map([page], |r| r.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    let today = Day::of(now).0;
    for (i, &comp) in (0_u32..).zip(&comps) {
        tx.execute(
            "UPDATE status_components SET name=?2, grp=?3, description=?4 WHERE id=?1",
            params![
                comp,
                worst(MAX_NAME, i),
                worst(MAX_NAME, 1_000 + i),
                worst(MAX_DESCRIPTION, 2_000 + i)
            ],
        )?;
        for day in today - DAYS..today {
            tx.execute(
                "INSERT INTO status_component_daily(component_id,day,maint_ms,maint_down_ms) VALUES(?1,?2,?3,?3)",
                params![comp, day, DAY_MS - 60_000],
            )?;
        }
    }
    notices(&tx, page, &comps, now)?;
    tx.commit()?;
    Ok(())
}

/// The 1,000 notices of page `page`, see [`bounds`].
fn notices(c: &Connection, page: i64, comps: &[i64], now: i64) -> Result<()> {
    let mut notice = c.prepare(
        "INSERT INTO status_notices(page_id,kind,title,impact,starts_at,ends_at,published_at,created_at)
         VALUES(?1,'incident',?2,'critical',?3,?4,?5,?3)",
    )?;
    let mut update = c.prepare(
        "INSERT INTO status_updates(notice_id,state,body,author_kind,author,impact,starts_at,created_at,published_at)
         VALUES(?1,?2,?3,'person','ann@example.com','critical',?4,?5,?5)",
    )?;
    let mut named = c.prepare(
        "INSERT INTO status_notice_components(notice_id,component_id,effect) VALUES(?1,?2,'major_outage')",
    )?;
    let span = (DAYS - 1) * DAY_MS;
    for n in 0..1_000_i64 {
        let open = n >= 990;
        let start = now - span + n * (span / 1_000);
        let (ends, published) = if open {
            (None, now - (1_000 - n) * 60_000)
        } else {
            (Some(start + 3_600_000), start + 3_600_000)
        };
        let seed = u32::try_from(n)?;
        notice.execute(params![
            page,
            worst(MAX_TITLE, 3_000 + seed),
            start,
            ends,
            published
        ])?;
        let id = c.last_insert_rowid();
        let updates = if open { 50 } else { 2 };
        let long = n >= 980;
        for u in 0..updates {
            let state = if !open && u == updates - 1 {
                "resolved"
            } else {
                "investigating"
            };
            let body = if long {
                worst(MAX_BODY, 4_000 + seed * 50 + u)
            } else {
                "Fixed and watching.".to_owned()
            };
            let at = published - i64::from(updates - 1 - u) * 1_000;
            update.execute(params![id, state, body, start, at])?;
        }
        let over = if open { comps } else { &comps[..3] };
        for &comp in over {
            named.execute(params![id, comp])?;
        }
    }
    Ok(())
}
