//! The list of pages costs memory reads, not check rows: it is built from
//! the views the status cache keeps, and a page the cache has no view of,
//! or whose drafts cannot be read, is shown as such without failing the
//! others.

use super::{ANN, Site, site, token};
use crate::{
    ledger::Who,
    status::{
        DAY_MS, Effect, Impact, Kind, NoticeState, Slug, Text,
        store::{self as pages, NewComponent, NewNotice, NewPage, Preview},
    },
    time,
};
use rusqlite::hooks::{AuthAction, AuthContext, Authorization};
use serde_json::{Value, json};
use std::sync::{Arc, Mutex};

/// `n` passed checks of `monitor`, one each millisecond back from `at`.
fn checks(s: &Site, monitor: i64, n: i64, at: i64) {
    s.ui.db
        .execute(
            "WITH RECURSIVE n(i) AS (SELECT 0 UNION ALL SELECT i+1 FROM n WHERE i+1<?2)
             INSERT INTO checks(monitor_id,at,ok) SELECT ?1, ?3-i, 1 FROM n",
            rusqlite::params![monitor, n, at],
        )
        .unwrap();
}

/// The tables each statement the web UI's read connection prepares from
/// now on reads, one entry per table and column.
fn watch_reads(s: &Site) -> Arc<Mutex<Vec<String>>> {
    let read = Arc::new(Mutex::new(Vec::new()));
    let seen = Arc::clone(&read);
    s.ui.reads
        .db()
        .authorizer(Some(move |ctx: AuthContext<'_>| {
            if let AuthAction::Read { table_name, .. } = ctx.action {
                seen.lock().unwrap().push(table_name.to_owned());
            }
            Authorization::Allow
        }))
        .unwrap();
    read
}

/// Page `beta` with the component `Web` over the monitor of `acme`, made
/// after the cache's last pass, and an incident on it drafted by a token.
fn beta(s: &Site) -> Preview {
    let now = time::now_ms();
    let page = NewPage {
        slug: Slug::parse("beta").unwrap(),
        title: Text::parse("Beta").unwrap(),
        host: None,
    };
    pages::add_page(&s.ui.db, now, "davy.example", &page)
        .unwrap()
        .unwrap();
    let component = NewComponent {
        page: Slug::parse("beta").unwrap(),
        monitor: s.monitor,
        name: Text::parse("Web").unwrap(),
        group: None,
        description: None,
        position: None,
        with_history: false,
    };
    let web = pages::add_component(&s.ui.db, now, &component)
        .unwrap()
        .unwrap();
    let n = NewNotice {
        page: Slug::parse("beta").unwrap(),
        kind: Kind::Incident,
        title: Text::parse("Web slow").unwrap(),
        impact: Impact::Minor,
        components: vec![(web, Effect::DegradedPerformance)],
        state: NoticeState::Investigating,
        body: Text::parse("Pages load slowly.").unwrap(),
        window: None,
        started: None,
    };
    pages::draft_notice(&s.ui.db, &token("ci"), now, &n)
        .unwrap()
        .unwrap()
}

fn uptime(pages: &Value) -> &Value {
    &pages["pages"][0]["components"][0]["uptime_90d"]
}

/// A poll used to fold the day's checks of every component, under the
/// web UI's one read connection. Now it reads only status tables, so no
/// check row however many there are.
#[tokio::test]
async fn a_poll_reads_no_check_row_and_shows_what_readers_see() {
    let s = site().await;
    let read = watch_reads(&s);
    checks(&s, s.monitor, 2_880, time::now_ms());
    for _ in 0..3 {
        assert_eq!(uptime(&s.pages().await), &json!(null));
    }
    s.cache.minute().await.unwrap();
    for _ in 0..3 {
        assert_eq!(uptime(&s.pages().await), &json!(100.0));
    }
    let mut tables = read.lock().unwrap().clone();
    tables.sort_unstable();
    tables.dedup();
    assert_eq!(
        tables,
        [
            "status_components",
            "status_notices",
            "status_pages",
            "status_updates"
        ]
    );
}

#[tokio::test]
async fn a_page_the_cache_has_not_built_is_listed_with_its_drafts() {
    let s = site().await;
    let d = beta(&s);
    let pages = s.pages().await;
    let page = &pages["pages"][1];
    assert_eq!(
        [
            &page["slug"],
            &page["served"],
            &page["state"],
            &page["words"],
            &page["updated"],
            &page["components"],
            &page["notices"],
            &page["unread"],
        ],
        [
            &json!("beta"),
            &json!(false),
            &json!(null),
            &json!(null),
            &json!(null),
            &json!([]),
            &json!([]),
            &json!(false),
        ]
    );
    assert_eq!(page["drafts"][0]["draft"], d.draft);
    assert_eq!(pages["pages"][0]["served"], true);
    s.cache.refresh().await.unwrap();
    let page = &s.pages().await["pages"][1];
    assert_eq!(
        [
            &page["served"],
            &page["state"],
            &page["components"][0]["name"]
        ],
        [&json!(true), &json!("no_data"), &json!("Web")]
    );
}

#[tokio::test]
async fn a_page_whose_drafts_cannot_be_read_leaves_the_others_usable() {
    let s = site().await;
    let broken = s.incident(&token("ci"));
    s.ui.db
        .execute(
            "UPDATE status_updates SET body=x'ff' WHERE id=?1",
            [broken.draft],
        )
        .unwrap();
    let d = beta(&s);
    s.cache.refresh().await.unwrap();
    let pages = s.pages().await;
    let (acme, beta) = (&pages["pages"][0], &pages["pages"][1]);
    assert_eq!(
        [
            &acme["unread"],
            &acme["drafts"],
            &acme["served"],
            &acme["components"][0]["name"]
        ],
        [&json!(true), &json!([]), &json!(true), &json!("API")]
    );
    assert_eq!(
        [&beta["unread"], &beta["drafts"][0]["draft"]],
        [&json!(false), &json!(d.draft)]
    );
    assert_eq!(s.publish(d.draft, &d.digest).await.0, 200);
}

#[tokio::test]
async fn a_draft_of_a_notice_the_page_no_longer_shows_is_an_update() {
    let s = site().await;
    let first = s.incident(&Who::Person(ANN.to_owned()));
    assert_eq!(s.publish(first.draft, &first.digest).await.0, 200);
    let closed = time::now_ms() - 15 * DAY_MS;
    s.ui.db
        .execute(
            "UPDATE status_notices SET starts_at=?2-1, ends_at=?2 WHERE id=?1",
            [first.notice, closed],
        )
        .unwrap();
    s.cache.minute().await.unwrap();
    let update = s.update(&token("ci"), first.notice, "It came back.");
    let fresh = s.incident(&token("ci"));
    let page = &s.pages().await["pages"][0];
    assert_eq!(
        [
            &page["notices"],
            &page["updates"],
            &page["drafts"][0]["draft"],
            &page["drafts"][1]["draft"],
        ],
        [
            &json!([]),
            &json!([first.notice]),
            &json!(update.draft),
            &json!(fresh.draft),
        ]
    );
}
