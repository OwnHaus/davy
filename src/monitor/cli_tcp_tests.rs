//! `--tcp`, `--tls` and `--no-tls` of `davy monitor add` and `edit`:
//! hidden and off without `--unstable-uptime`, stored as host, port and
//! TLS, and refused beside the flags of another kind.

use super::{Davy, URL, count, davy, fixture, on, refused, rejected, sql};
use clap::{Parser, error::ErrorKind};
use std::path::Path;

/// `host`, `port`, `tls` and `tls_expiry_s` of each monitor.
type Columns = (Option<String>, Option<i64>, Option<bool>, Option<i64>);

fn columns(data: &Path) -> Vec<Columns> {
    let c = crate::store::open(data).unwrap();
    c.prepare("SELECT host,port,tls,tls_expiry_s FROM monitors ORDER BY id")
        .unwrap()
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap()
}

/// The certificate stored for monitor 1: host, `notBefore`, `notAfter`.
fn certificate(data: &Path) -> (Option<String>, Option<i64>, Option<i64>) {
    let c = crate::store::open(data).unwrap();
    c.query_row(
        "SELECT tls_host,tls_valid_from,tls_not_after FROM monitors WHERE id=1",
        [],
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
    )
    .unwrap()
}

fn tcp(host: &str, port: i64, tls: bool, expiry: Option<i64>) -> Columns {
    (Some(host.into()), Some(port), Some(tls), expiry)
}

#[test]
fn tcp_flags_are_hidden_and_off_without_unstable_uptime() {
    for command in ["add", "edit"] {
        let help = Davy::try_parse_from(["davy", "monitor", command, "--help"])
            .err()
            .unwrap()
            .render()
            .to_string();
        for flag in ["--tcp", "--tls", "--no-tls"] {
            assert!(help.split_whitespace().all(|w| w != flag), "{help}");
        }
    }
    let data = fixture("monitor-cli-tcp-gate");
    let add = ["add", "shop", "db", "--tcp", "localhost:5432"];
    assert_eq!(
        davy(&data, &add, "").0.unwrap_err(),
        "--tcp is not finished, so it is off in this release"
    );
    assert_eq!(count(&data), 0);
    on(&data, &add).0.unwrap();
    for (flag, edit) in [
        ("--tcp", ["edit", "1", "--tcp", "localhost:5433"].as_slice()),
        ("--tls", &["edit", "1", "--tls"]),
        ("--no-tls", &["edit", "1", "--no-tls"]),
    ] {
        assert_eq!(
            davy(&data, edit, "").0.unwrap_err(),
            format!("{flag} is not finished, so it is off in this release")
        );
    }
    assert_eq!(columns(&data), [tcp("localhost", 5432, false, None)]);
}

#[test]
fn add_stores_a_tcp_check_and_edit_changes_it() {
    let data = fixture("monitor-cli-tcp-store");
    let (r, out, _) = on(&data, &["add", "shop", "db", "--tcp", "localhost:5432"]);
    r.unwrap();
    assert_eq!(out, "1\tlocalhost:5432\n");
    let six = ["add", "shop", "cache", "--tcp", "[::1]:6379", "--tls"];
    let (r, out, _) = on(&data, &[&six[..], &["--tls-expiry", "3d"]].concat());
    r.unwrap();
    assert_eq!(out, "2\t[::1]:6379\n");
    assert_eq!(
        columns(&data),
        [
            tcp("localhost", 5432, false, None),
            tcp("::1", 6379, true, Some(259_200))
        ]
    );
    on(&data, &["edit", "1", "--tls"]).0.unwrap();
    on(&data, &["edit", "2", "--no-tls"]).0.unwrap();
    assert_eq!(
        columns(&data),
        [
            tcp("localhost", 5432, true, Some(1_209_600)),
            tcp("::1", 6379, false, None)
        ]
    );
    sql(
        &data,
        "UPDATE monitors SET tls_host='localhost:5432',tls_valid_from=1,tls_not_after=2 WHERE id=1;
         INSERT INTO expiry_warnings VALUES (1,'certificate','1',1,2,2);",
    );
    let warnings = |data: &Path| -> i64 {
        let c = crate::store::open(data).unwrap();
        c.query_row("SELECT count(*) FROM expiry_warnings", [], |r| r.get(0))
            .unwrap()
    };
    on(&data, &["edit", "1", "--every", "5m"]).0.unwrap();
    assert_eq!(
        certificate(&data),
        (Some("localhost:5432".into()), Some(1), Some(2))
    );
    assert_eq!(warnings(&data), 1);
    on(&data, &["edit", "1", "--tcp", "db.example.com:5433"])
        .0
        .unwrap();
    assert_eq!(certificate(&data), (None, None, None));
    assert_eq!(warnings(&data), 0);
    assert_eq!(
        columns(&data)[0],
        tcp("db.example.com", 5433, true, Some(1_209_600))
    );
}

#[test]
fn clap_refuses_tcp_beside_the_flags_of_another_kind() {
    let add = |flags: &[&str]| {
        let mut args = vec!["add", "shop", "db"];
        args.extend(flags);
        rejected(&args)
    };
    for flags in [
        ["--url", URL, "--tls"].as_slice(),
        &["--heartbeat", "--tls"],
        &["--tcp", "localhost:5432", "--url", URL],
        &["--tcp", "localhost:5432", "--heartbeat"],
        &["--tcp", "localhost:5432", "--keyword", "ok"],
        &["--tcp", "localhost:5432", "--method", "POST"],
        &["--tcp", "localhost:5432", "--grace", "1m"],
    ] {
        assert_eq!(add(flags), ErrorKind::ArgumentConflict, "{flags:?}");
    }
    assert_eq!(add(&["--tcp", "localhost"]), ErrorKind::ValueValidation);
    assert_eq!(add(&["--tcp", "localhost:0"]), ErrorKind::ValueValidation);
    assert_eq!(add(&["--tcp", "::1:22"]), ErrorKind::ValueValidation);
    assert_eq!(
        rejected(&["edit", "1", "--tls", "--no-tls"]),
        ErrorKind::ArgumentConflict
    );
}

#[test]
fn a_monitor_keeps_its_kind_and_a_plain_tcp_check_takes_no_tls_expiry() {
    let data = fixture("monitor-cli-tcp-kind");
    let no_tls = "a TCP check without --tls reads no certificate, so it takes no --tls-expiry";
    let plain = [
        "add",
        "shop",
        "db",
        "--tcp",
        "localhost:5432",
        "--tls-expiry",
        "3d",
    ];
    assert_eq!(refused(&data, &plain), no_tls);
    assert_eq!(count(&data), 0);
    on(&data, &plain[..5]).0.unwrap();
    on(&data, &["add", "shop", "api", "--url", URL]).0.unwrap();
    on(&data, &["add", "shop", "backup", "--heartbeat"])
        .0
        .unwrap();
    let tcp_kind = |what: &str, kind: &str| {
        format!(
            "monitor 1 is a TCP check, so it has {what}. \
             A monitor keeps its kind: add {kind} and remove this one"
        )
    };
    for (edit, error) in [
        (
            ["--url", URL].as_slice(),
            tcp_kind("no URL, request or keyword", "an HTTP check"),
        ),
        (
            &["--keyword", "ok"],
            tcp_kind("no URL, request or keyword", "an HTTP check"),
        ),
        (
            &["--method", "HEAD"],
            tcp_kind("no URL, request or keyword", "an HTTP check"),
        ),
        (
            &["--grace", "1m"],
            tcp_kind("no grace period or slug", "a heartbeat"),
        ),
        (&["--tls-expiry", "3d"], no_tls.to_owned()),
    ] {
        let args = [&["edit", "1"], edit].concat();
        assert_eq!(refused(&data, &args), error, "{edit:?}");
    }
    let other_kind = |id: i64, kind: &str| {
        format!(
            "monitor {id} is {kind}, so it takes no --tcp or --tls. \
             A monitor keeps its kind: add a TCP check and remove this one"
        )
    };
    let address = ["--tcp", "localhost:5433"];
    assert_eq!(
        refused(&data, &[&["edit", "2"], &address[..]].concat()),
        other_kind(2, "an HTTP check")
    );
    assert_eq!(
        refused(&data, &["edit", "2", "--tls"]),
        other_kind(2, "an HTTP check")
    );
    assert_eq!(
        refused(&data, &["edit", "3", "--no-tls"]),
        other_kind(3, "a heartbeat")
    );
    assert_eq!(
        refused(&data, &[&["edit", "3"], &address[..]].concat()),
        other_kind(3, "a heartbeat")
    );
    assert_eq!(
        columns(&data)[0],
        (Some("localhost".into()), Some(5432), Some(false), None)
    );
}

/// A tls column of the wrong type, or a host not in the form `add`
/// stores, holds no value an edit can keep, as the check reads such a row
/// as unreadable. The edit names the flag that replaces it.
#[test]
fn an_edit_replaces_a_stored_tls_or_host_it_cannot_read_only_when_it_names_it() {
    let data = fixture("monitor-cli-tcp-unreadable");
    on(&data, &["add", "shop", "db", "--tcp", "localhost:5432"])
        .0
        .unwrap();
    sql(&data, "UPDATE monitors SET tls='yes' WHERE id=1");
    assert_eq!(
        refused(&data, &["edit", "1", "--every", "5m"]),
        "TCP monitor 1 has no valid tls. Give --tls or --no-tls to replace it"
    );
    on(&data, &["edit", "1", "--tls"]).0.unwrap();
    assert_eq!(
        columns(&data),
        [tcp("localhost", 5432, true, Some(1_209_600))]
    );
    for host in ["LOCALHOST", "[::1]", "localhost."] {
        sql(
            &data,
            &format!("UPDATE monitors SET host='{host}' WHERE id=1"),
        );
        assert_eq!(
            refused(&data, &["edit", "1", "--no-tls"]),
            "TCP monitor 1 has no valid host and port. Give --tcp to replace it",
            "{host}"
        );
    }
    on(&data, &["edit", "1", "--tcp", "[::1]:6379"]).0.unwrap();
    assert_eq!(columns(&data), [tcp("::1", 6379, true, Some(1_209_600))]);
}
