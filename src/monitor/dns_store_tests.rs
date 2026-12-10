//! The columns of a DNS monitor: migration 38, a round trip through `add`
//! and `read`, the target `list` shows, rows that no longer parse, and the
//! gate on `due`.

use super::checkin_store_tests::memory;
use super::dns::{DnsValue, RecordType};
use super::http_store::ReadError;
use super::name::DnsName;
use super::{NewMonitor, Target, dns_store, store, tcp_store};
use rusqlite::Connection;
use std::{net::SocketAddr, time::Duration};

fn dns(name: &str, record: RecordType, expect: &[&str], resolver: Option<&str>) -> Target {
    Target::Dns {
        name: DnsName::parse(name).unwrap(),
        record,
        expect: DnsValue::parse_all(record, expect).unwrap(),
        resolver: resolver.map(|r| r.parse::<SocketAddr>().unwrap()),
        timeout: Duration::from_secs(10),
    }
}

fn add(c: &Connection, target: Target) -> i64 {
    let m = NewMonitor::new("dns", target, None).unwrap();
    store::add(c, 1, &m, 0).unwrap().id
}

fn unreadable(c: &Connection, id: i64) -> String {
    match dns_store::read(c, id) {
        Err(ReadError::Unreadable(e)) => e.to_string(),
        other => panic!("expected an unreadable row, got {other:?}"),
    }
}

#[test]
fn migration_38_adds_the_type_expected_values_and_resolver() {
    let c = memory();
    let version: i64 = c
        .query_row("PRAGMA user_version", [], |r| r.get(0))
        .unwrap();
    assert_eq!(version, 38);
    let columns: Vec<(String, String)> = c
        .prepare(
            "SELECT name,type FROM pragma_table_info('monitors')
             WHERE name IN ('dns_type','dns_expect','resolver') ORDER BY cid",
        )
        .unwrap()
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap();
    let column = |name: &str| (name.to_owned(), "TEXT".to_owned());
    assert_eq!(
        columns,
        [column("dns_type"), column("dns_expect"), column("resolver")]
    );
}

#[test]
fn a_dns_monitor_reads_back_as_it_was_added_and_lists_as_name_and_type() {
    let c = memory();
    let spf = dns(
        "Example.com",
        RecordType::Txt,
        &["v=spf1 -all", "a\\001\"b"],
        Some("[2001:db8::53]:5353"),
    );
    let mx = dns("example.com", RecordType::Mx, &["10 MX.example.com."], None);
    let bare = dns("www.example.com", RecordType::A, &[], Some("9.9.9.9:53"));
    let ids = [spf.clone(), mx.clone(), bare.clone()].map(|t| add(&c, t));
    for (id, target) in ids.iter().zip([spf, mx, bare]) {
        assert_eq!(dns_store::read(&c, *id).unwrap(), Some(target));
    }
    let row: (String, String, String, Option<String>, Option<String>) = c
        .query_row(
            "SELECT host,dns_type,dns_expect,resolver,url FROM monitors WHERE id=?1",
            [ids[0]],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
        )
        .unwrap();
    let stored = (
        "example.com".to_owned(),
        "TXT".to_owned(),
        r#"["v=spf1 -all","a\\001\"b"]"#.to_owned(),
        Some("[2001:db8::53]:5353".to_owned()),
        None,
    );
    assert_eq!(row, stored);
    let listed: Vec<(i64, String)> = store::list(&c)
        .unwrap()
        .into_iter()
        .map(|m| (m.id, m.target))
        .collect();
    let expected = ["example.com TXT", "example.com MX", "www.example.com A"];
    assert_eq!(
        listed,
        ids.into_iter()
            .zip(expected.map(String::from))
            .collect::<Vec<_>>()
    );
    assert_eq!(tcp_store::read(&c, ids[0]).unwrap(), None);
}

#[test]
fn read_skips_other_kinds_and_monitors_of_a_project_being_removed() {
    let c = memory();
    let beat = Target::Heartbeat {
        grace: Duration::from_mins(5),
        slug: None,
    };
    let beat = add(&c, beat);
    assert_eq!(dns_store::read(&c, beat).unwrap(), None);
    let id = add(&c, dns("example.com", RecordType::A, &[], None));
    c.execute(
        "INSERT INTO removed_projects(id,slug,removed_at) VALUES (1,'shop',0)",
        [],
    )
    .unwrap();
    assert_eq!(dns_store::read(&c, id).unwrap(), None);
}

#[test]
fn a_row_that_no_longer_parses_is_unreadable_and_names_the_column_without_its_value() {
    let c = memory();
    let id = add(&c, dns("example.com", RecordType::A, &["192.0.2.1"], None));
    for (set, column) in [
        ("host='Example.com'", "host"),
        ("host=NULL", "host"),
        ("dns_type='a'", "dns_type"),
        ("dns_type='SRV'", "dns_type"),
        ("dns_expect='192.0.2.1'", "dns_expect"),
        ("dns_expect='[\"192.0.2.01\"]'", "dns_expect"),
        ("dns_expect='[\"example.com\"]'", "dns_expect"),
        ("dns_expect=x'00'", "dns_expect"),
        ("resolver='9.9.9.9'", "resolver"),
        ("resolver='dns.example:53'", "resolver"),
        ("resolver=53", "resolver"),
        ("timeout_s=0", "timeout_s"),
    ] {
        c.execute_batch(&format!(
            "UPDATE monitors SET host='example.com',dns_type='A',dns_expect='[\"192.0.2.1\"]',\
             resolver=NULL,timeout_s=10; UPDATE monitors SET {set}"
        ))
        .unwrap();
        assert_eq!(
            unreadable(&c, id),
            format!("DNS monitor {id}: the column {column} holds no valid value"),
            "{set}"
        );
    }
    c.execute_batch("UPDATE monitors SET dns_type='A',dns_expect=NULL,resolver=NULL,timeout_s=10")
        .unwrap();
    assert_eq!(
        dns_store::read(&c, id).unwrap(),
        Some(dns("example.com", RecordType::A, &[], None))
    );
    let values = |n: u8| {
        let list = (1..=n).map(|i| format!("\"192.0.2.{i}\""));
        format!("[{}]", list.collect::<Vec<_>>().join(","))
    };
    c.execute("UPDATE monitors SET dns_expect=?1", [values(11)])
        .unwrap();
    assert_eq!(
        unreadable(&c, id),
        format!("DNS monitor {id}: the column dns_expect holds no valid value")
    );
    c.execute("UPDATE monitors SET dns_expect=?1", [values(10)])
        .unwrap();
    let ten = (1..=10).map(|i| format!("192.0.2.{i}")).collect::<Vec<_>>();
    let ten = ten.iter().map(String::as_str).collect::<Vec<_>>();
    assert_eq!(
        dns_store::read(&c, id).unwrap(),
        Some(dns("example.com", RecordType::A, &ten, None))
    );
}

#[test]
fn due_lists_a_dns_monitor_only_when_uptime_checks_are_on() {
    let c = memory();
    let tcp = Target::Tcp {
        host: super::name::Host::parse("db.example.com").unwrap(),
        port: 5432,
        tls: false,
        timeout: Duration::from_secs(10),
    };
    let tcp = add(&c, tcp);
    let dns = add(&c, dns("example.com", RecordType::A, &[], None));
    let due = |on: bool| -> Vec<i64> {
        store::due(&c, 1_000, on)
            .unwrap()
            .into_iter()
            .map(|d| d.id)
            .collect()
    };
    assert_eq!(due(false), Vec::<i64>::new());
    assert_eq!(due(true), [tcp, dns]);
}
