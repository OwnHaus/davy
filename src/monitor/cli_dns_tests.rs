//! `--dns`, `--type`, `--expect` and `--resolver` of `davy monitor add`
//! and `edit`: hidden and off without `--unstable-uptime`, stored as name,
//! type, values and resolver, refused beside the flags of another kind,
//! and the note `add` prints about the system resolver.

use super::super::cli_dns::resolver_note;
use super::{Davy, URL, count, davy, fixture, on, refused, rejected, sql};
use clap::{Parser, error::ErrorKind};
use std::path::Path;

/// `host`, `dns_type`, `dns_expect` and `resolver` of each monitor.
type Columns = (
    Option<String>,
    Option<String>,
    Option<String>,
    Option<String>,
);

fn columns(data: &Path) -> Vec<Columns> {
    let c = crate::store::open(data).unwrap();
    c.prepare("SELECT host,dns_type,dns_expect,resolver FROM monitors ORDER BY id")
        .unwrap()
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap()
}

fn dns(name: &str, record: &str, expect: &str, resolver: Option<&str>) -> Columns {
    (
        Some(name.into()),
        Some(record.into()),
        Some(expect.into()),
        resolver.map(Into::into),
    )
}

/// The flags of TCP and DNS checks and of domains, none of which `--help`
/// or a clap error shows before step 17.
const HIDDEN: [&str; 13] = [
    "--tcp",
    "--tls",
    "--no-tls",
    "--dns",
    "--type",
    "--expect",
    "--no-expect",
    "--resolver",
    "--no-resolver",
    "RECORD",
    "--domain",
    "--domain-expiry",
    "--no-domain",
];

/// The hint `add` prints for a monitor whose host is `example.com`.
const EXAMPLE_HINT: &str =
    "note: add --domain example.com to warn 30 days before the registration of example.com ends\n";

#[test]
fn dns_flags_are_hidden_and_off_without_unstable_uptime() {
    let shown = |args: &[&str]| {
        Davy::try_parse_from([["davy", "monitor"].as_slice(), args].concat())
            .err()
            .unwrap()
            .render()
            .to_string()
    };
    let conflict = shown(&[
        "add",
        "shop",
        "x",
        "--data",
        "d",
        "--url",
        URL,
        "--heartbeat",
    ]);
    assert!(conflict.contains("cannot be used with"), "{conflict}");
    for text in [
        shown(&["add", "--help"]),
        shown(&["edit", "--help"]),
        conflict,
    ] {
        for flag in HIDDEN {
            assert!(!text.contains(flag), "{flag} in {text}");
        }
    }
    let data = fixture("monitor-cli-dns-gate");
    let add = [
        "add",
        "shop",
        "mx",
        "--dns",
        "example.com",
        "--resolver",
        "9.9.9.9",
    ];
    assert_eq!(
        davy(&data, &add, "").0.unwrap_err(),
        "--dns is not finished, so it is off in this release"
    );
    assert_eq!(count(&data), 0);
    on(&data, &add).0.unwrap();
    for (flag, edit) in [
        ("--dns", ["edit", "1", "--dns", "example.org"].as_slice()),
        ("--type", &["edit", "1", "--type", "MX"]),
        ("--expect", &["edit", "1", "--expect", "192.0.2.1"]),
        ("--no-expect", &["edit", "1", "--no-expect"]),
        ("--resolver", &["edit", "1", "--resolver", "1.1.1.1"]),
        ("--no-resolver", &["edit", "1", "--no-resolver"]),
    ] {
        assert_eq!(
            davy(&data, edit, "").0.unwrap_err(),
            format!("{flag} is not finished, so it is off in this release")
        );
    }
    assert_eq!(
        columns(&data),
        [dns("example.com", "A", "[]", Some("9.9.9.9:53"))]
    );
}

#[test]
fn add_stores_a_dns_check_and_edit_changes_it() {
    let data = fixture("monitor-cli-dns-store");
    let spf = [
        "add",
        "shop",
        "spf",
        "--dns",
        "Example.com.",
        "--type",
        "txt",
        "--expect",
        "v=spf1 -all",
        "--resolver",
        "9.9.9.9",
    ];
    let (r, out, err) = on(&data, &spf);
    r.unwrap();
    assert_eq!(
        (out.as_str(), err.as_str()),
        ("1\texample.com TXT\n", EXAMPLE_HINT)
    );
    let edits: [(&[&str], Columns); 5] = [
        (
            &["--expect", "a\"b", "--expect", "c\\065"],
            dns("example.com", "TXT", r#"["a\"b","cA"]"#, Some("9.9.9.9:53")),
        ),
        (
            &["--resolver", "[2001:db8::53]:5353"],
            dns(
                "example.com",
                "TXT",
                r#"["a\"b","cA"]"#,
                Some("[2001:db8::53]:5353"),
            ),
        ),
        (
            &["--no-expect", "--no-resolver"],
            dns("example.com", "TXT", "[]", None),
        ),
        (
            &["--type", "MX", "--expect", "10 MX.example.com."],
            dns("example.com", "MX", r#"["10 mx.example.com"]"#, None),
        ),
        (
            &["--dns", "www.example.com"],
            dns("www.example.com", "MX", r#"["10 mx.example.com"]"#, None),
        ),
    ];
    for (edit, want) in edits {
        on(&data, &[&["edit", "1"], edit].concat()).0.unwrap();
        assert_eq!(columns(&data), [want], "{edit:?}");
    }
    assert_eq!(
        refused(&data, &["edit", "1", "--type", "A"]),
        "monitor 1 expects values of another record type. Give --expect with --type, or --no-expect"
    );
    on(&data, &["edit", "1", "--type", "A", "--no-expect"])
        .0
        .unwrap();
    assert_eq!(
        refused(&data, &["edit", "1", "--expect", "mx.example.com"]),
        "an A record holds an IPv4 address: invalid IPv4 address syntax"
    );
    let (r, out, _) = on(&data, &["list"]);
    r.unwrap();
    assert!(out.contains("www.example.com A"), "{out}");
}

#[test]
fn clap_refuses_dns_beside_the_flags_of_another_kind_and_values_it_cannot_read() {
    let add = |flags: &[&str]| {
        let mut args = vec!["add", "shop", "mx"];
        args.extend(flags);
        rejected(&args)
    };
    let name = ["--dns", "example.com"];
    for other in [
        ["--url", URL].as_slice(),
        &["--heartbeat"],
        &["--tcp", "localhost:5432"],
        &["--tls"],
        &["--keyword", "ok"],
        &["--method", "POST"],
        &["--grace", "1m"],
        &["--slug", "nightly"],
    ] {
        let flags = [&name[..], other].concat();
        assert_eq!(add(&flags), ErrorKind::ArgumentConflict, "{other:?}");
    }
    for flag in [
        ["--type", "A"],
        ["--expect", "192.0.2.1"],
        ["--resolver", "9.9.9.9"],
    ] {
        assert_eq!(add(&flag), ErrorKind::MissingRequiredArgument, "{flag:?}");
        for other in [
            ["--url", URL].as_slice(),
            &["--heartbeat"],
            &["--tcp", "db:5432"],
        ] {
            let flags = [other, &flag[..]].concat();
            assert_eq!(add(&flags), ErrorKind::ArgumentConflict, "{flags:?}");
        }
    }
    for bad in [
        ["--dns", "exa mple.com"].as_slice(),
        &["--dns", "192.0.2.1"],
        &["--dns", "example.com", "--type", "SRV"],
        &["--dns", "example.com", "--resolver", "dns.example"],
        &["--dns", "example.com", "--resolver", "9.9.9.9:0"],
    ] {
        assert_eq!(add(bad), ErrorKind::ValueValidation, "{bad:?}");
    }
    for pair in [
        ["--expect", "x", "--no-expect"],
        ["--resolver", "9.9.9.9", "--no-resolver"],
    ] {
        let edit = [&["edit", "1"][..], &pair[..]].concat();
        assert_eq!(rejected(&edit), ErrorKind::ArgumentConflict, "{pair:?}");
    }
}

const NO_TLS: &str = "a DNS check reads no certificate, so it takes no --tls-expiry";

/// A data directory with a DNS, an HTTP, a heartbeat and a TCP monitor,
/// ids 1 to 4, after `add` refused a DNS check with `--tls-expiry` or a
/// value not of its type.
fn four_kinds(name: &str) -> std::path::PathBuf {
    let data = fixture(name);
    let add = [
        "add",
        "shop",
        "mx",
        "--dns",
        "example.com",
        "--resolver",
        "9.9.9.9",
    ];
    assert_eq!(
        refused(&data, &[&add[..], &["--tls-expiry", "3d"]].concat()),
        NO_TLS
    );
    assert_eq!(
        refused(&data, &[&add[..], &["--expect", "not-an-ip"]].concat()),
        "an A record holds an IPv4 address: invalid IPv4 address syntax"
    );
    assert_eq!(count(&data), 0);
    on(&data, &add).0.unwrap();
    on(&data, &["add", "shop", "api", "--url", URL]).0.unwrap();
    on(&data, &["add", "shop", "backup", "--heartbeat"])
        .0
        .unwrap();
    on(&data, &["add", "shop", "db", "--tcp", "localhost:5432"])
        .0
        .unwrap();
    data
}

#[test]
fn a_dns_check_keeps_its_kind_and_takes_no_tls_expiry() {
    let data = four_kinds("monitor-cli-dns-kind");
    let dns_kind = |what: &str, kind: &str| {
        format!(
            "monitor 1 is a DNS check, so it {what}. \
             A monitor keeps its kind: add {kind} and remove this one"
        )
    };
    for (edit, error) in [
        (
            ["--url", URL].as_slice(),
            dns_kind("has no URL, request or keyword", "an HTTP check"),
        ),
        (
            &["--keyword", "ok"],
            dns_kind("has no URL, request or keyword", "an HTTP check"),
        ),
        (
            &["--grace", "1m"],
            dns_kind("has no grace period or slug", "a heartbeat"),
        ),
        (
            &["--tcp", "localhost:5432"],
            dns_kind("takes no --tcp or --tls", "a TCP check"),
        ),
        (
            &["--tls"],
            dns_kind("takes no --tcp or --tls", "a TCP check"),
        ),
        (&["--tls-expiry", "3d"], NO_TLS.to_owned()),
    ] {
        let args = [&["edit", "1"], edit].concat();
        assert_eq!(refused(&data, &args), error, "{edit:?}");
    }
    assert_eq!(
        columns(&data)[0],
        dns("example.com", "A", "[]", Some("9.9.9.9:53"))
    );
}

#[test]
fn a_monitor_of_another_kind_takes_no_dns_flag() {
    let data = four_kinds("monitor-cli-dns-other-kinds");
    for (id, kind) in [(2, "an HTTP check"), (3, "a heartbeat"), (4, "a TCP check")] {
        let id = id.to_string();
        for flag in [
            ["--dns", "example.org"],
            ["--type", "MX"],
            ["--resolver", "1.1.1.1"],
        ] {
            let args = [&["edit", id.as_str()][..], &flag[..]].concat();
            assert_eq!(
                refused(&data, &args),
                format!(
                    "monitor {id} is {kind}, so it takes no --dns, --type, --expect or \
                     --resolver. A monitor keeps its kind: add a DNS check and remove this one"
                ),
                "{args:?}"
            );
        }
    }
    let c = crate::store::open(&data).unwrap();
    let kinds: Vec<String> = c
        .prepare("SELECT kind FROM monitors ORDER BY id")
        .unwrap()
        .query_map([], |r| r.get(0))
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap();
    assert_eq!(kinds, ["dns", "http", "heartbeat", "tcp"]);
}

/// A row an edit cannot read is kept only when the edit names the flag
/// that replaces it, as the check reads such a row as unreadable.
#[test]
fn an_edit_replaces_a_stored_column_it_cannot_read_only_when_it_names_it() {
    let data = fixture("monitor-cli-dns-unreadable");
    let add = [
        "add",
        "shop",
        "mx",
        "--dns",
        "example.com",
        "--resolver",
        "9.9.9.9",
    ];
    on(&data, &add).0.unwrap();
    for (set, error, fix) in [
        (
            "resolver='nine'",
            "has no valid resolver. Give --resolver or --no-resolver",
            ["--no-resolver"].as_slice(),
        ),
        (
            "dns_expect=x'00'",
            "has no valid expected values. Give --expect or --no-expect",
            &["--no-expect"],
        ),
        (
            "dns_type='SRV'",
            "has no valid record type. Give --type",
            &["--type", "A"],
        ),
        (
            "host='Example.com'",
            "has no valid name. Give --dns",
            &["--dns", "example.com"],
        ),
    ] {
        sql(&data, &format!("UPDATE monitors SET {set} WHERE id=1"));
        assert_eq!(
            refused(&data, &["edit", "1", "--every", "5m"]),
            format!("DNS monitor 1 {error} to replace it"),
            "{set}"
        );
        on(&data, &[&["edit", "1"][..], fix].concat()).0.unwrap();
    }
    assert_eq!(columns(&data), [dns("example.com", "A", "[]", None)]);
}

/// The note `add` prints for a check without `--resolver`, which asks the
/// first nameserver of resolv.conf: none for a public one. A resolver given
/// on port 53 gets none, one on another port does.
#[test]
fn add_warns_when_the_resolver_is_not_public_or_off_port_53() {
    let dir = crate::test_support::scratch("monitor-cli-dns-note");
    std::fs::create_dir_all(&dir).unwrap();
    let conf = dir.join("resolv.conf");
    std::fs::write(&conf, "nameserver 127.0.0.53\nnameserver 9.9.9.9\n").unwrap();
    assert_eq!(
        resolver_note(&conf).as_deref(),
        Some(
            "note: without --resolver this check asks the first nameserver of /etc/resolv.conf, \
             here 127.0.0.53, which is not public. A server run with --reach public fails the \
             check as \"address is not public\". Give --resolver 9.9.9.9 to ask a public resolver"
        )
    );
    std::fs::write(&conf, "search lan\n").unwrap();
    assert_eq!(
        resolver_note(&conf).as_deref(),
        Some(
            "note: without --resolver this check asks the first nameserver of /etc/resolv.conf, \
             and it names none, so the check fails. Give --resolver 9.9.9.9 to ask a public \
             resolver"
        )
    );
    std::fs::write(&conf, "nameserver 9.9.9.9\nnameserver 127.0.0.53\n").unwrap();
    assert_eq!(resolver_note(&conf), None);
    assert!(resolver_note(&dir.join("missing")).is_some());
    let data = fixture("monitor-cli-dns-no-note");
    let add = [
        "add",
        "shop",
        "mx",
        "--dns",
        "example.com",
        "--resolver",
        "127.0.0.53",
    ];
    let (r, _, err) = on(&data, &add);
    r.unwrap();
    assert_eq!(err, EXAMPLE_HINT);
    let other_port = [
        "add",
        "shop",
        "mx",
        "--dns",
        "example.com",
        "--resolver",
        "9.9.9.9:5353",
    ];
    let (r, _, err) = on(&data, &other_port);
    r.unwrap();
    assert_eq!(
        err,
        format!(
            "note: a server run with --reach public asks a resolver only on port 53, so it \
             fails this check as \"address is not public\". Give --resolver 9.9.9.9 to ask a \
             public resolver\n{EXAMPLE_HINT}"
        )
    );
}
