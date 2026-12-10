//! The columns of a TCP monitor: migration 37, a round trip through
//! `add` and `read`, the target `list` shows, rows that no longer parse,
//! and the gate on `due`.

use super::checkin_store_tests::memory;
use super::http_store::ReadError;
use super::name::Host;
use super::{NewMonitor, Target, store, tcp_store};
use rusqlite::Connection;
use std::time::Duration;

fn tcp(host: &str, port: u16, tls: bool) -> Target {
    Target::Tcp {
        host: Host::parse(host).unwrap(),
        port,
        tls,
        timeout: Duration::from_secs(10),
    }
}

fn add(c: &Connection, target: Target) -> i64 {
    let m = NewMonitor::new("db", target, None).unwrap();
    store::add(c, 1, &m, 0).unwrap().id
}

/// The text of the error `read` gives for monitor `id`, which must be
/// unreadable.
fn unreadable(c: &Connection, id: i64) -> String {
    match tcp_store::read(c, id) {
        Err(ReadError::Unreadable(e)) => e.to_string(),
        other => panic!("expected an unreadable row, got {other:?}"),
    }
}

#[test]
fn migration_37_adds_the_host_port_and_tls_of_a_tcp_monitor() {
    let c = memory();
    let version: i64 = c
        .query_row("PRAGMA user_version", [], |r| r.get(0))
        .unwrap();
    assert_eq!(version, 38);
    let columns: Vec<(String, String)> = c
        .prepare("SELECT name,type FROM pragma_table_info('monitors') WHERE name IN ('host','port','tls') ORDER BY cid")
        .unwrap()
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap();
    let column = |name: &str, kind: &str| (name.to_owned(), kind.to_owned());
    assert_eq!(
        columns,
        [
            column("host", "TEXT"),
            column("port", "INTEGER"),
            column("tls", "INTEGER")
        ]
    );
}

#[test]
fn a_tcp_monitor_reads_back_as_it_was_added_and_lists_as_host_and_port() {
    let c = memory();
    let name = add(&c, tcp("db.example.com", 5432, true));
    let v6 = add(&c, tcp("[2001:db8::1]", 6379, false));
    let v4 = add(&c, tcp("192.0.2.7", 22, false));
    assert_eq!(
        tcp_store::read(&c, name).unwrap(),
        Some(tcp("db.example.com", 5432, true))
    );
    assert_eq!(
        tcp_store::read(&c, v6).unwrap(),
        Some(tcp("2001:db8::1", 6379, false))
    );
    let row: (String, i64, bool, i64, Option<String>, Option<i64>) = c
        .query_row(
            "SELECT host,port,tls,timeout_s,url,tls_expiry_s FROM monitors WHERE id=?1",
            [v6],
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
        .unwrap();
    assert_eq!(row, ("2001:db8::1".into(), 6379, false, 10, None, None));
    let expiry: Option<i64> = c
        .query_row(
            "SELECT tls_expiry_s FROM monitors WHERE id=?1",
            [name],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(expiry, Some(1_209_600));
    let listed: Vec<(i64, String)> = store::list(&c)
        .unwrap()
        .into_iter()
        .map(|m| (m.id, m.target))
        .collect();
    assert_eq!(
        listed,
        [
            (name, "db.example.com:5432".to_owned()),
            (v6, "[2001:db8::1]:6379".to_owned()),
            (v4, "192.0.2.7:22".to_owned())
        ]
    );
    assert_eq!(
        tcp_store::written(&Host::parse("2001:db8::1").unwrap(), 6379),
        "[2001:db8::1]:6379"
    );
}

#[test]
fn read_skips_other_kinds_and_monitors_of_a_project_being_removed() {
    let c = memory();
    let beat = Target::Heartbeat {
        grace: Duration::from_mins(5),
        slug: None,
    };
    let beat = add(&c, beat);
    assert_eq!(tcp_store::read(&c, beat).unwrap(), None);
    let id = add(&c, tcp("db.example.com", 5432, false));
    c.execute(
        "INSERT INTO removed_projects(id,slug,removed_at) VALUES (1,'shop',0)",
        [],
    )
    .unwrap();
    assert_eq!(tcp_store::read(&c, id).unwrap(), None);
}

#[test]
fn a_row_that_no_longer_parses_is_unreadable_and_names_the_column_without_its_value() {
    let c = memory();
    let id = add(&c, tcp("db.example.com", 5432, false));
    for (set, column) in [
        ("host='db example!'", "host"),
        ("host=NULL", "host"),
        ("host='DB.example.com'", "host"),
        ("host='[2001:db8::1]'", "host"),
        ("host='db.example.com.'", "host"),
        ("port=0", "port"),
        ("port=65536", "port"),
        ("port='x'", "port"),
        ("tls='yes'", "tls"),
        ("timeout_s=0", "timeout_s"),
        ("timeout_s=61", "timeout_s"),
    ] {
        c.execute_batch(&format!(
            "UPDATE monitors SET host='db.example.com',port=5432,tls=0,timeout_s=10; \
             UPDATE monitors SET {set}"
        ))
        .unwrap();
        assert_eq!(
            unreadable(&c, id),
            format!("TCP monitor {id}: the column {column} holds no valid value"),
            "{set}"
        );
    }
    c.execute_batch("UPDATE monitors SET host='db.example.com',port=5432,tls=NULL,timeout_s=10")
        .unwrap();
    assert_eq!(
        tcp_store::read(&c, id).unwrap(),
        Some(tcp("db.example.com", 5432, false))
    );
}

#[test]
fn due_lists_a_tcp_monitor_only_when_tcp_checks_are_on() {
    let c = memory();
    let http = Target::Http(super::http::HttpTarget::get(
        super::CheckUrl::parse("https://api.example.com/").unwrap(),
        super::Expect::Status,
        Duration::from_secs(10),
    ));
    let http = add(&c, http);
    let tcp = add(&c, tcp("db.example.com", 5432, false));
    let due = |on: bool| -> Vec<i64> {
        store::due(&c, 1_000, on)
            .unwrap()
            .into_iter()
            .map(|d| d.id)
            .collect()
    };
    assert_eq!(due(false), [http]);
    assert_eq!(due(true), [http, tcp]);
}
