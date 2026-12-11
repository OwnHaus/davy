//! `--domain`, `--domain-expiry` and `--no-domain` of `davy monitor add`
//! and `edit`: hidden and off without `--unstable-uptime`, stored with a
//! `pending` row, refused where the monitor's host has no such parent, and
//! the hint `add` prints for a host of two labels.

use super::{count, davy, fixture, on, refused, rejected};
use clap::error::ErrorKind;
use serde_json::Value;
use std::path::Path;

const API: &str = "https://api.example.com/health";

/// `domain` and `domain_expiry_s` of each monitor.
fn domains(data: &Path) -> Vec<(Option<String>, Option<i64>)> {
    let c = crate::store::open(data).unwrap();
    c.prepare("SELECT domain,domain_expiry_s FROM monitors ORDER BY id")
        .unwrap()
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap()
}

/// Each row of `rdap_domains` as `name state next_at`.
fn rows(data: &Path) -> Vec<String> {
    let c = crate::store::open(data).unwrap();
    c.prepare("SELECT name||' '||state||' '||next_at FROM rdap_domains ORDER BY name")
        .unwrap()
        .query_map([], |r| r.get(0))
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap()
}

fn named(name: &str, secs: Option<i64>) -> (Option<String>, Option<i64>) {
    (Some(name.to_owned()), secs)
}

/// The last column of each line `list --unstable-uptime` prints.
fn listed(data: &Path) -> Vec<String> {
    let (r, out, _) = on(data, &["list"]);
    r.unwrap();
    out.lines()
        .map(|l| l.rsplit('\t').next().unwrap().to_owned())
        .collect()
}

fn hint(name: &str) -> String {
    format!("note: add --domain {name} to warn 30 days before the registration of {name} ends\n")
}

#[test]
fn domain_flags_are_off_without_unstable_uptime() {
    let data = fixture("monitor-cli-domain-gate");
    let off = |flag: &str| format!("{flag} is not finished, so it is off in this release");
    let add = ["add", "shop", "api", "--url", API];
    for (flag, extra) in [
        ("--domain", ["--domain", "example.com"]),
        ("--domain-expiry", ["--domain-expiry", "7d"]),
    ] {
        let args = [add.as_slice(), &extra].concat();
        assert_eq!(davy(&data, &args, "").0.unwrap_err(), off(flag));
    }
    assert_eq!(count(&data), 0);
    on(
        &data,
        &[add.as_slice(), &["--domain", "example.com"]].concat(),
    )
    .0
    .unwrap();
    for (flag, edit) in [
        (
            "--domain",
            ["edit", "1", "--domain", "api.example.com"].as_slice(),
        ),
        ("--domain-expiry", &["edit", "1", "--domain-expiry", "off"]),
        ("--no-domain", &["edit", "1", "--no-domain"]),
    ] {
        assert_eq!(davy(&data, edit, "").0.unwrap_err(), off(flag));
    }
    assert_eq!(domains(&data), [named("example.com", Some(2_592_000))]);
    // Without the flag, list shows no domain, in text or in JSON.
    let (r, out, _) = davy(&data, &["list"], "");
    r.unwrap();
    assert!(!out.contains("example.com pending"), "{out}");
    let (r, out, _) = davy(&data, &["list", "--json"], "");
    r.unwrap();
    let json: Value = serde_json::from_str(&out).unwrap();
    assert_eq!(json[0].get("domain"), None, "{out}");
}

/// The note for `--domain api.example.com`.
const API_NOTE: &str = "note: api.example.com may not be a registered domain such as example.com \
    or example.co.uk, and a registry may not know a name below the registered domain\n";

/// `tls_expiry_s` of each monitor in `data`, by id.
fn tls_expiry(data: &Path) -> Vec<Option<i64>> {
    crate::store::open(data)
        .unwrap()
        .prepare("SELECT tls_expiry_s FROM monitors ORDER BY id")
        .unwrap()
        .query_map([], |r| r.get(0))
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap()
}

#[test]
fn add_stores_the_domain_and_lists_it_pending() {
    let data = fixture("monitor-cli-domain-add");
    let cases: [&[&str]; 4] = [
        &["--url", API, "--domain", "example.com"],
        &[
            "--url",
            API,
            "--domain",
            "api.example.com",
            "--domain-expiry",
            "7d",
        ],
        &["--tcp", "db.example.com:5432", "--domain", "example.com"],
        &[
            "--dns",
            "example.org",
            "--resolver",
            "9.9.9.9",
            "--domain",
            "example.org",
            "--domain-expiry",
            "off",
        ],
    ];
    for (i, flags) in cases.into_iter().enumerate() {
        let name = format!("m{i}");
        let args = [["add", "shop", name.as_str()].as_slice(), flags].concat();
        let (r, _, err) = on(&data, &args);
        r.unwrap();
        // A monitor given --domain gets no hint, and a name below a
        // registered domain a note.
        assert_eq!(err, if i == 1 { API_NOTE } else { "" }, "{flags:?}");
    }
    // An HTTP monitor naming a domain keeps its certificate warning.
    assert_eq!(
        tls_expiry(&data),
        [Some(1_209_600), Some(1_209_600), None, None]
    );
    assert_eq!(
        domains(&data),
        [
            named("example.com", Some(2_592_000)),
            named("api.example.com", Some(604_800)),
            named("example.com", Some(2_592_000)),
            named("example.org", None),
        ]
    );
    // One row per domain, shared, due when it was added.
    let due = |s: &str| s.rsplit(' ').next().unwrap().parse::<i64>().unwrap() > 0;
    let rows = rows(&data);
    assert!(rows.iter().all(|r| due(r)), "{rows:?}");
    let names: Vec<&str> = rows.iter().map(|r| r.rsplit_once(' ').unwrap().0).collect();
    assert_eq!(
        names,
        [
            "api.example.com pending",
            "example.com pending",
            "example.org pending"
        ]
    );
    assert_eq!(
        listed(&data),
        [
            "example.com pending",
            "api.example.com pending",
            "example.com pending",
            "example.org pending (warning off)",
        ]
    );
    let (r, out, _) = on(&data, &["list", "--json"]);
    r.unwrap();
    let json: Value = serde_json::from_str(&out).unwrap();
    assert_eq!(
        json[0]["domain"],
        serde_json::json!({
            "name": "example.com",
            "expiry_s": 2_592_000,
            "state": "pending",
            "expires_at": null,
            "error": null,
        })
    );
    assert_eq!(json[3]["domain"]["expiry_s"], Value::Null);
}

#[test]
fn add_refuses_a_domain_the_monitor_has_no_part_of() {
    let data = fixture("monitor-cli-domain-refused");
    let add = |url: &str, flags: &[&str]| {
        let args = [["add", "shop", "api", "--url", url].as_slice(), flags].concat();
        refused(&data, &args)
    };
    assert_eq!(
        add(API, &["--domain", "example.org"]),
        "example.org is not api.example.com or a parent of it"
    );
    // `xample.com` ends in the characters of the host, not on a label.
    assert_eq!(
        add("https://api.example.com/", &["--domain", "xample.com"]),
        "xample.com is not api.example.com or a parent of it"
    );
    assert_eq!(
        add("https://192.0.2.1/", &["--domain", "example.com"]),
        "the host 192.0.2.1 is an IP address, which has no domain"
    );
    assert_eq!(
        add(API, &["--domain", "example.com", "--domain-expiry", "91d"]),
        "the domain expiry warning is 1 to 90 days ahead"
    );
    assert_eq!(
        add(API, &["--domain-expiry", "7d"]),
        "--domain-expiry needs --domain"
    );
    assert_eq!(count(&data), 0);
    assert_eq!(rows(&data), Vec::<String>::new());
    // clap refuses a name no registry holds, a threshold it cannot read,
    // and a heartbeat, which has no host.
    let base = ["add", "shop", "api", "--url", API];
    for (flags, kind) in [
        (["--domain", "com"].as_slice(), ErrorKind::ValueValidation),
        (&["--domain", "my_shop.example"], ErrorKind::ValueValidation),
        (
            &["--domain", "example.com", "--domain-expiry", "soon"],
            ErrorKind::ValueValidation,
        ),
    ] {
        assert_eq!(
            rejected(&[base.as_slice(), flags].concat()),
            kind,
            "{flags:?}"
        );
    }
    assert_eq!(
        rejected(&[
            "add",
            "shop",
            "cron",
            "--heartbeat",
            "--domain",
            "example.com"
        ]),
        ErrorKind::ArgumentConflict
    );
}

#[test]
fn a_url_host_that_is_no_dns_name_keeps_its_tls_warning_and_takes_no_domain() {
    let data = fixture("monitor-cli-domain-odd-host");
    let url = "https://a*b.example/";
    let add = ["add", "shop", "api", "--url", url];
    assert_eq!(
        refused(
            &data,
            &[add.as_slice(), &["--domain", "b.example"]].concat()
        ),
        "the URL's host is not a DNS name, so it has no domain"
    );
    let (r, _, err) = on(&data, &add);
    r.unwrap();
    assert_eq!(err, "");
    let c = crate::store::open(&data).unwrap();
    let tls: Option<i64> = c
        .query_row("SELECT tls_expiry_s FROM monitors WHERE id=1", [], |r| {
            r.get(0)
        })
        .unwrap();
    assert_eq!(tls, Some(1_209_600));
    assert_eq!(domains(&data), [(None, None)]);
}

#[test]
fn edit_sets_keeps_and_clears_the_domain() {
    let data = fixture("monitor-cli-domain-edit");
    on(&data, &["add", "shop", "api", "--url", API]).0.unwrap();
    let edit = |flags: &[&str]| {
        let (r, _, _) = on(&data, &[["edit", "1"].as_slice(), flags].concat());
        r
    };
    assert_eq!(
        edit(&["--domain-expiry", "7d"]).unwrap_err(),
        "monitor 1 names no domain, so it takes no --domain-expiry. Give --domain with it"
    );
    edit(&["--domain", "example.com"]).unwrap();
    assert_eq!(domains(&data), [named("example.com", Some(2_592_000))]);
    edit(&["--domain-expiry", "off"]).unwrap();
    assert_eq!(domains(&data), [named("example.com", None)]);
    // A new name keeps the threshold, off included.
    edit(&["--domain", "api.example.com"]).unwrap();
    assert_eq!(domains(&data), [named("api.example.com", None)]);
    edit(&["--domain", "example.com", "--domain-expiry", "14d"]).unwrap();
    assert_eq!(domains(&data), [named("example.com", Some(1_209_600))]);
    // A new URL keeps the domain, so it must still cover the new host.
    assert_eq!(
        edit(&["--url", "https://api.example.org/"]).unwrap_err(),
        "example.com is not api.example.org or a parent of it. Drop example.com with \
         --no-domain"
    );
    assert_eq!(domains(&data), [named("example.com", Some(1_209_600))]);
    edit(&["--url", "https://shop.example.com/"]).unwrap();
    edit(&["--url", "https://api.example.org/", "--no-domain"]).unwrap();
    assert_eq!(domains(&data), [(None, None)]);
    // The row stays for the next monitor that names it.
    assert_eq!(
        rows(&data)
            .iter()
            .map(|r| r.rsplit_once(' ').unwrap().0)
            .collect::<Vec<_>>(),
        ["api.example.com pending", "example.com pending"]
    );
    assert_eq!(listed(&data), ["-"]);
    assert_eq!(
        rejected(&["edit", "1", "--domain", "example.org", "--no-domain"]),
        ErrorKind::ArgumentConflict
    );
    assert_eq!(
        rejected(&["edit", "1", "--domain-expiry", "7d", "--no-domain"]),
        ErrorKind::ArgumentConflict
    );
}

#[test]
fn a_heartbeat_takes_no_domain_on_edit() {
    let data = fixture("monitor-cli-domain-heartbeat");
    on(&data, &["add", "shop", "cron", "--heartbeat"])
        .0
        .unwrap();
    for flags in [
        ["--domain", "example.com"].as_slice(),
        &["--domain-expiry", "7d"],
        &["--no-domain"],
    ] {
        assert_eq!(
            on(&data, &[["edit", "1"].as_slice(), flags].concat())
                .0
                .unwrap_err(),
            "monitor 1 is a heartbeat, which has no host, so it takes no --domain, \
             --domain-expiry or --no-domain",
            "{flags:?}"
        );
    }
    assert_eq!(domains(&data), [(None, None)]);
}

#[test]
fn add_hints_at_the_domain_of_a_host_of_two_labels() {
    let data = fixture("monitor-cli-domain-hint");
    let add = |name: &str, url: &str| {
        let (r, _, err) = on(&data, &["add", "shop", name, "--url", url]);
        r.unwrap();
        err
    };
    assert_eq!(add("a", "https://example.com/"), hint("example.com"));
    assert_eq!(add("b", "https://Example.COM./x"), hint("example.com"));
    // A longer host may sit below a suffix such as co.uk, so it gets none,
    // as do an IP address and a name that is no registered domain.
    assert_eq!(add("c", API), "");
    assert_eq!(add("d", "https://bbc.co.uk/"), "");
    assert_eq!(add("e", "https://192.0.2.1/"), "");
    assert_eq!(add("f", "https://my_shop.example/"), "");
    assert_eq!(add("g", "https://localhost/"), "");
    // No registry holds a special-use name.
    assert_eq!(add("db", "https://db.internal/"), "");
    assert_eq!(add("dev", "https://foo.localhost/"), "");
    assert_eq!(add("stage", "https://shop.test/"), "");
    let (r, _, err) = on(
        &data,
        &["add", "shop", "h", "--tcp", "example.com:443", "--tls"],
    );
    r.unwrap();
    assert_eq!(err, hint("example.com"));
    // Without --unstable-uptime, add says nothing of domains.
    let (r, _, err) = davy(
        &data,
        &["add", "shop", "i", "--url", "https://example.com/"],
        "",
    );
    r.unwrap();
    assert_eq!(err, "");
    assert_eq!(domains(&data).iter().filter(|d| d.0.is_some()).count(), 0);
}

#[test]
fn an_edit_that_leaves_the_stored_domain_without_a_host_names_no_domain() {
    let data = fixture("monitor-cli-domain-lost-host");
    on(
        &data,
        &[
            "add",
            "shop",
            "api",
            "--url",
            API,
            "--domain",
            "example.com",
        ],
    )
    .0
    .unwrap();
    let edit = |url: &str| on(&data, &["edit", "1", "--url", url]).0.unwrap_err();
    assert_eq!(
        edit("https://192.0.2.1/"),
        "the host 192.0.2.1 is an IP address, which has no domain. Drop example.com with \
         --no-domain"
    );
    assert_eq!(
        edit("https://a*b.example/"),
        "the URL's host is not a DNS name, so it has no domain. Drop example.com with \
         --no-domain"
    );
    // A domain given in the same edit is the operator's, so only the
    // refusal of a stored one names the flag.
    assert_eq!(
        on(
            &data,
            &[
                "edit",
                "1",
                "--url",
                "https://192.0.2.1/",
                "--domain",
                "example.com"
            ]
        )
        .0
        .unwrap_err(),
        "the host 192.0.2.1 is an IP address, which has no domain"
    );
    assert_eq!(domains(&data), [named("example.com", Some(2_592_000))]);
}

#[test]
fn a_domain_that_may_not_be_registered_gets_a_note() {
    let data = fixture("monitor-cli-domain-note");
    let note = |name: &str| {
        format!(
            "note: {name} may not be a registered domain such as example.com or example.co.uk, \
             and a registry may not know a name below the registered domain\n"
        )
    };
    let add = |name: &str, url: &str, domain: &str| {
        let (r, _, err) = on(
            &data,
            &["add", "shop", name, "--url", url, "--domain", domain],
        );
        r.unwrap();
        err
    };
    // A name below a registered domain, and a public suffix.
    assert_eq!(
        add("a", "https://x.api.example.com/", "api.example.com"),
        note("api.example.com")
    );
    assert_eq!(add("b", API, "api.example.com"), note("api.example.com"));
    assert_eq!(add("c", "https://bbc.co.uk/", "co.uk"), note("co.uk"));
    // A registered domain, also below a suffix of two labels.
    assert_eq!(add("d", API, "example.com"), "");
    assert_eq!(add("e", "https://www.bbc.co.uk/", "bbc.co.uk"), "");
    assert_eq!(
        add("f", "https://shop.example.com.au/", "example.com.au"),
        ""
    );
    let (r, _, err) = on(&data, &["edit", "2", "--domain", "api.example.com"]);
    r.unwrap();
    assert_eq!(err, note("api.example.com"));
    let (r, _, err) = on(&data, &["edit", "2", "--domain", "example.com"]);
    r.unwrap();
    assert_eq!(err, "");
}
