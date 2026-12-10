//! `--tls-expiry` of `davy monitor add` and `edit`: hidden and off without
//! `--unstable-uptime`, stored in seconds or as off, refused out of range
//! and for a heartbeat.

use super::{Davy, URL, added, count, davy, fixture, on, refused};
use clap::{Parser, error::ErrorKind};
use std::path::Path;

fn tls_expiry(data: &Path) -> Vec<Option<i64>> {
    let c = crate::store::open(data).unwrap();
    c.prepare("SELECT tls_expiry_s FROM monitors ORDER BY id")
        .unwrap()
        .query_map([], |r| r.get(0))
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap()
}

#[test]
fn tls_expiry_is_hidden_and_off_without_unstable_uptime() {
    for command in ["add", "edit"] {
        let help = Davy::try_parse_from(["davy", "monitor", command, "--help"])
            .err()
            .unwrap()
            .render()
            .to_string();
        assert!(!help.contains("--tls-expiry"), "{help}");
    }
    let data = fixture("monitor-cli-tls-gate");
    let off = "--tls-expiry is not finished, so it is off in this release";
    let add = ["add", "shop", "api", "--url", URL, "--tls-expiry", "3d"];
    assert_eq!(davy(&data, &add, "").0.unwrap_err(), off);
    assert_eq!(count(&data), 0);
    davy(&data, &add[..5], "").0.unwrap();
    let edit = ["edit", "1", "--tls-expiry", "off"];
    assert_eq!(davy(&data, &edit, "").0.unwrap_err(), off);
    assert_eq!(tls_expiry(&data), [Some(1_209_600)]);
}

#[test]
fn add_and_edit_store_the_threshold_or_off() {
    let data = fixture("monitor-cli-tls-store");
    added(&data, &["--tls-expiry", "3d"]);
    let (r, out, _) = on(
        &data,
        &["add", "shop", "web", "--url", URL, "--tls-expiry", "off"],
    );
    r.unwrap();
    assert_eq!(out, format!("2\t{URL}\n"));
    assert_eq!(tls_expiry(&data), [Some(259_200), None]);
    on(&data, &["edit", "1", "--tls-expiry", "off"]).0.unwrap();
    on(&data, &["edit", "2", "--tls-expiry", "90d"]).0.unwrap();
    assert_eq!(tls_expiry(&data), [None, Some(7_776_000)]);
    on(&data, &["edit", "2", "--every", "5m"]).0.unwrap();
    assert_eq!(tls_expiry(&data), [None, Some(7_776_000)]);
}

#[test]
fn a_threshold_out_of_range_or_for_a_heartbeat_is_refused() {
    let data = fixture("monitor-cli-tls-refused");
    let add = |value: &str| {
        let args = ["add", "shop", "api", "--url", URL, "--tls-expiry", value];
        refused(&data, &args)
    };
    let range = "the TLS expiry warning is 1 to 90 days ahead";
    assert_eq!(add("91d"), range);
    assert_eq!(add("12h"), range);
    assert_eq!(count(&data), 0);
    let clap = |args: &[&str]| {
        let mut line = vec!["davy", "monitor", "--unstable-uptime"];
        line.extend(args);
        let e = Davy::try_parse_from(line).err().unwrap();
        (e.kind(), e.to_string().lines().next().unwrap().to_owned())
    };
    assert_eq!(
        clap(&["add", "shop", "api", "--url", URL, "--tls-expiry", "soon"]),
        (
            ErrorKind::ValueValidation,
            r#"error: invalid value 'soon' for '--tls-expiry <TLS_EXPIRY>': expected 14d or off, got "soon""#.into()
        )
    );
    let heartbeat = ["add", "shop", "backup", "--heartbeat", "--tls-expiry", "3d"];
    assert_eq!(clap(&heartbeat).0, ErrorKind::ArgumentConflict);
    davy(&data, &heartbeat[..4], "").0.unwrap();
    assert_eq!(
        refused(&data, &["edit", "1", "--tls-expiry", "3d"]),
        "monitor 1 is a heartbeat, which reads no certificate, so it takes no --tls-expiry"
    );
}
