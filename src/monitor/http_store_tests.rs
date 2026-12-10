use super::check::Due;
use super::checkin_store_tests::memory;
use super::http::{Body, Headers, HttpTarget, Method, Statuses};
use super::http_store::{self, ReadError, Readers};
use super::{CheckUrl, Expect, NewMonitor, Target, store};
use rusqlite::Connection;
use serde_json::{Value, json};
use std::{sync::Arc, time::Duration};

/// A POST with a bearer token and a JSON body, which counts 200 to 299 and
/// 401 as up and follows no redirect.
fn post() -> HttpTarget {
    HttpTarget::new(
        CheckUrl::parse("https://api.example/ping").unwrap(),
        Method::Post,
        Headers::parse(&[
            "Authorization: Bearer sk_live_51secret",
            "Content-Type: application/json",
        ])
        .unwrap(),
        Some(Body::parse(br#"{"ping":"pong"}"#.to_vec()).unwrap()),
        Expect::Status,
        Some(Statuses::parse("200-299, 401").unwrap()),
        false,
        Duration::from_secs(10),
    )
    .unwrap()
}

fn get() -> HttpTarget {
    HttpTarget::get(
        CheckUrl::parse("https://shop.example/health").unwrap(),
        Expect::Keyword("ok".into()),
        Duration::from_secs(10),
    )
}

fn add(c: &Connection, target: HttpTarget) -> i64 {
    let m = NewMonitor::new("API", Target::Http(target), None).unwrap();
    store::add(c, 1, &m, 0).unwrap().id
}

type Columns = (
    Option<String>,
    Option<String>,
    Option<Vec<u8>>,
    Option<String>,
    Option<i64>,
);

fn columns(c: &Connection, id: i64) -> Columns {
    c.query_row(
        "SELECT method,headers,body,statuses,redirects FROM monitors WHERE id=?1",
        [id],
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
    )
    .unwrap()
}

#[test]
fn a_monitor_reads_back_what_it_sends_and_the_due_list_holds_only_its_id() {
    let c = memory();
    let id = add(&c, post());
    assert_eq!(
        columns(&c, id),
        (
            Some("POST".into()),
            Some(
                r#"[["Authorization","Bearer sk_live_51secret"],["Content-Type","application/json"]]"#
                    .into()
            ),
            Some(br#"{"ping":"pong"}"#.to_vec()),
            Some("200-299,401".into()),
            Some(0),
        )
    );
    assert_eq!(http_store::read(&c, id).unwrap(), Some(post()));
    assert_eq!(store::due(&c, 0, false).unwrap(), [Due { id }]);
}

#[test]
fn a_plain_get_is_stored_as_a_row_from_before_migration_35() {
    let c = memory();
    let id = add(&c, get());
    assert_eq!(columns(&c, id), (None, None, None, None, None));
    assert_eq!(http_store::read(&c, id).unwrap(), Some(get()));
}

#[test]
fn the_debug_of_a_monitor_names_its_headers_but_shows_no_value_and_no_body() {
    let m = NewMonitor::new("API", Target::Http(post()), None).unwrap();
    for debug in [format!("{:?}", post()), format!("{m:?}")] {
        assert!(debug.contains("Authorization"), "{debug}");
        assert!(debug.contains("***"), "{debug}");
        assert!(!debug.contains("sk_live"), "{debug}");
        assert!(!debug.contains("pong"), "{debug}");
    }
}

#[test]
fn a_row_that_no_longer_parses_names_the_monitor_and_header_but_no_value() {
    let c = memory();
    let id = add(&c, post());
    let read = |headers: &dyn rusqlite::ToSql| {
        c.execute("UPDATE monitors SET headers=?2 WHERE id=?1", (id, headers))
            .unwrap();
        match http_store::read(&c, id).unwrap_err() {
            e @ ReadError::Unreadable(_) => e.to_string(),
            e @ ReadError::Database(_) => panic!("a database error: {e}"),
        }
    };
    assert_eq!(
        read(&"[[\"X-Api-Key\",\"sk_live_51secret\\u0001\"]]"),
        "HTTP monitor 1: X-Api-Key: a header value holds only visible ASCII, spaces and tabs, no line break"
    );
    assert_eq!(
        read(&"[[\"X-Api-Key\",\"sk_live_51secret"),
        "HTTP monitor 1: the stored headers are not a JSON list of pairs"
    );
    assert_eq!(
        read(&"[[\"X-Api-Key\",\"sk_live_51secret\"]]"),
        "HTTP monitor 1: a body needs a Content-Type header with a value"
    );
    assert_eq!(
        read(&"[[\"Host\",\"sk_live_51secret\"],[\"Content-Type\",\"text/plain\"]]"),
        "HTTP monitor 1: the header Host is set from the URL and the body, so a check does not send it"
    );
    assert_eq!(
        read(&b"sk_live_51secret".to_vec()),
        "HTTP monitor 1: the column headers holds a value of the wrong type"
    );
}

#[test]
fn a_monitor_gone_or_of_a_project_being_removed_is_not_read() {
    let c = memory();
    let id = add(&c, post());
    c.execute_batch("INSERT INTO removed_projects(id, slug, removed_at) VALUES (1, 'shop', 5);")
        .unwrap();
    assert_eq!(http_store::read(&c, id).unwrap(), None);
    c.execute_batch("DELETE FROM removed_projects; DELETE FROM monitors;")
        .unwrap();
    assert_eq!(http_store::read(&c, id).unwrap(), None);
}

#[tokio::test]
async fn the_readers_read_a_row_through_a_store_a_server_opened() {
    let data = crate::test_support::scratch("http-store");
    let c = crate::store::open(&data).unwrap();
    crate::store::create_project(&c, "shop").unwrap();
    let id = add(&c, post());
    let readers = Arc::new(Readers::open(&data, 2).unwrap());
    assert_eq!(
        readers.read(id, 0).await.unwrap(),
        Some(Target::Http(post()))
    );
    assert_eq!(readers.read(id + 1, 0).await.unwrap(), None);
    drop((c, readers));
    std::fs::remove_dir_all(data).unwrap();
}

#[tokio::test]
async fn the_readers_read_the_committed_row_while_a_writer_holds_a_write_transaction() {
    let data = crate::test_support::scratch("http-store-wal");
    let c = crate::store::open(&data).unwrap();
    crate::store::create_project(&c, "shop").unwrap();
    let id = add(&c, post());
    let readers = Arc::new(Readers::open(&data, 1).unwrap());
    c.execute_batch(
        "BEGIN IMMEDIATE; UPDATE monitors SET method=NULL,headers=NULL,body=NULL,statuses=NULL,redirects=NULL;",
    )
    .unwrap();
    assert_eq!(
        readers.read(id, 0).await.unwrap(),
        Some(Target::Http(post()))
    );
    c.execute_batch("COMMIT").unwrap();
    let plain = HttpTarget::new(
        CheckUrl::parse("https://api.example/ping").unwrap(),
        Method::Get,
        Headers::default(),
        None,
        Expect::Status,
        None,
        true,
        Duration::from_secs(10),
    )
    .unwrap();
    assert_eq!(
        readers.read(id, 0).await.unwrap(),
        Some(Target::Http(plain))
    );
    drop((c, readers));
    std::fs::remove_dir_all(data).unwrap();
}

#[test]
fn sql_reads_the_headers_and_body_of_a_monitor_as_null() {
    let data = crate::test_support::scratch("http-store-sql");
    let c = crate::store::open(&data).unwrap();
    crate::store::create_project(&c, "shop").unwrap();
    add(&c, post());
    let q = crate::query::open(&data).unwrap();
    let r = crate::query::run(
        &q,
        "SELECT method, headers, body, headers IS NULL, length(body), statuses FROM monitors",
    )
    .unwrap();
    assert_eq!(
        r.rows,
        [vec![
            json!("POST"),
            Value::Null,
            Value::Null,
            json!(1),
            Value::Null,
            json!("200-299,401"),
        ]]
    );
    let found = crate::query::run(
        &q,
        "SELECT count(*) FROM monitors WHERE headers LIKE '%sk_live%' OR CAST(body AS TEXT) LIKE '%pong%'",
    )
    .unwrap();
    assert_eq!(found.rows, [vec![json!(0)]]);
    drop((c, q));
    std::fs::remove_dir_all(data).unwrap();
}
