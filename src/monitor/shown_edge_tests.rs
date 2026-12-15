//! The edges of the `monitors` MCP tool's reader: one key per field, a
//! cell Davy cannot read, the ends of a warning point, the newest open
//! incident, a window Davy cannot read, the pages and a project being
//! removed.

use super::checkin_store_tests::ms;
use super::cli_tests::fixture;
use super::maintenance::Scope;
use super::maintenance_store;
use super::maintenance_store_tests::{NOW, once};
use super::shown::{self, Parts, Pick};
use super::shown_tests::{add, open, read, sql};
use crate::time::rfc3339_ms;
use serde::de::{Deserialize, Deserializer, IgnoredAny, MapAccess, Visitor};
use serde_json::{Value, json};
use std::collections::BTreeSet;
use std::fmt;
use std::path::Path;

/// The keys of a JSON object in the order they come, each as often as
/// it comes, which a map of `serde_json` cannot tell.
struct Keys(Vec<String>);

impl<'de> Deserialize<'de> for Keys {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        struct Each;
        impl<'de> Visitor<'de> for Each {
            type Value = Keys;
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("an object")
            }
            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Keys, A::Error> {
                let mut keys = Vec::new();
                while let Some(k) = map.next_key::<String>()? {
                    map.next_value::<IgnoredAny>()?;
                    keys.push(k);
                }
                Ok(Keys(keys))
            }
        }
        d.deserialize_map(Each)
    }
}

#[test]
fn no_field_of_a_monitor_shares_a_key_with_the_fields_of_its_kind() {
    let data = fixture("shown-keys");
    let url = "https://shop.example/";
    let post = [
        "--method",
        "post",
        "--header",
        "Content-Type: application/json",
        "--body",
        "{}",
        "--expect-status",
        "200",
    ];
    add(
        &data,
        &[&["add", "shop", "a", "--url", url][..], &post].concat(),
    );
    add(&data, &["add", "shop", "b", "--heartbeat", "--slug", "b"]);
    add(&data, &["add", "shop", "c", "--tcp", "db.example:5432"]);
    add(&data, &["add", "shop", "d", "--dns", "example.com"]);
    add(&data, &["add", "shop", "e", "--url", url]);
    sql(&data, "UPDATE monitors SET headers='not json' WHERE id=5");
    let pick = Pick {
        checks: Some(1),
        ..Pick::default()
    };
    let mut c = open(&data);
    let tx = c.transaction().unwrap();
    let read = shown::read(&tx, pick, ms(NOW)).unwrap();
    let mut kinds = BTreeSet::new();
    for m in &read.monitors {
        kinds.insert(match m.parts {
            Parts::Http(_) => "http",
            Parts::Heartbeat { .. } => "heartbeat",
            Parts::Tcp { .. } => "tcp",
            Parts::Dns { .. } => "dns",
            Parts::Unreadable { .. } => "unreadable",
        });
        let text = serde_json::to_string(m).unwrap();
        let Keys(keys) = serde_json::from_str(&text).unwrap();
        let once: BTreeSet<&String> = keys.iter().collect();
        assert_eq!(once.len(), keys.len(), "{text}");
        assert!(keys.contains(&"checks".to_owned()), "{text}");
    }
    assert_eq!(kinds.len(), 5, "{kinds:?}");
}

/// Monitor `id` of `shown`, which [`read`] lists by id from 1.
fn of(shown: &[Value], id: usize) -> &Value {
    &shown[id - 1]
}

#[test]
fn a_cell_davy_cannot_read_names_its_column_and_leaves_the_rest_shown() {
    let data = fixture("shown-cells");
    let url = "https://shop.example/";
    for name in ["ok", "name", "state", "every", "timeout"] {
        add(&data, &["add", "shop", name, "--url", url]);
    }
    add(
        &data,
        &["add", "shop", "slug", "--heartbeat", "--slug", "s"],
    );
    add(&data, &["add", "shop", "url", "--url", url]);
    add(&data, &["add", "shop", "tcp", "--tcp", "db.example:5432"]);
    add(&data, &["add", "shop", "tls", "--url", url]);
    add(&data, &["add", "shop", "reason", "--url", url]);
    let domain = [
        "add",
        "shop",
        "rdap",
        "--url",
        url,
        "--domain",
        "shop.example",
    ];
    add(&data, &domain);
    add(&data, &["add", "shop", "both", "--url", url]);
    sql(
        &data,
        "UPDATE monitors SET name=x'00' WHERE id IN (2, 8);
         UPDATE monitors SET state='weird' WHERE id=3;
         UPDATE monitors SET every_s='often' WHERE id=4;
         UPDATE monitors SET timeout_s='soon' WHERE id=5;
         UPDATE monitors SET slug=x'00' WHERE id=6;
         UPDATE monitors SET url=x'00' WHERE id=7;
         UPDATE monitors SET tls_host=x'00',tls_not_after=5 WHERE id=9;
         INSERT INTO incidents(monitor_id, started_at, reason) VALUES (10, 5, x'00');
         UPDATE rdap_domains SET error=x'00' WHERE name='shop.example';
         UPDATE monitors SET name=x'00',timeout_s='soon' WHERE id=12;",
    );
    let shown = read(&data, Pick::default(), NOW);
    let columns = [
        (2, "name"),
        (3, "state"),
        (4, "every_s"),
        (5, "timeout_s"),
        (6, "slug"),
        (7, "url"),
        (8, "name"),
        (9, "tls_host"),
        (10, "incidents.reason"),
        (11, "rdap_domains.error"),
        // The first column that cannot be read, of two.
        (12, "name"),
    ];
    for (id, column) in columns {
        let m = of(&shown, id);
        let why = format!("monitor {id}: the column {column} holds no valid value");
        assert_eq!(m["unreadable"], why, "{m}");
        assert_eq!(m["target"], Value::Null, "{m}");
        assert_eq!(m["id"], id, "{m}");
    }
    let ok = of(&shown, 1);
    assert!(ok.get("unreadable").is_none(), "{ok}");
    assert_eq!(ok["target"], url);
    assert_eq!(of(&shown, 2)["name"], Value::Null);
    assert_eq!(of(&shown, 3)["name"], "state");
    assert_eq!(of(&shown, 3)["state"], Value::Null);
    assert_eq!(of(&shown, 4)["every_s"], Value::Null);
    assert_eq!(of(&shown, 5)["timeout_s"], Value::Null);
    assert_eq!(of(&shown, 5)["every_s"], 60);
    assert_eq!(of(&shown, 8)["kind"], "tcp");
    assert_eq!(of(&shown, 10)["incident"]["reason"], Value::Null);
    assert_eq!(of(&shown, 11)["domain"], Value::Null);
}

/// Stores a certificate of monitor `id` valid `from` to 2027-03-01 that
/// warns `secs` ahead.
fn certificate(data: &Path, id: i64, secs: i64, from: Option<i64>) {
    let set = "UPDATE monitors SET tls_expiry_s=?2,tls_valid_from=?3,tls_not_after=?4 WHERE id=?1";
    let to = ms("2027-03-01T00:00:00Z");
    open(data)
        .execute(set, rusqlite::params![id, secs, from, to])
        .unwrap();
}

#[test]
fn a_certificate_without_a_start_or_with_a_negative_threshold_never_warns() {
    let data = fixture("shown-cert-edges");
    for name in ["a", "b", "c"] {
        add(
            &data,
            &["add", "shop", name, "--url", "https://shop.example/"],
        );
    }
    let from = Some(ms("2026-12-01T00:00:00Z"));
    certificate(&data, 1, 14 * 86_400, None);
    certificate(&data, 2, -14 * 86_400, from);
    certificate(&data, 3, 0, from);
    let shown = read(&data, Pick::default(), NOW);
    let cert = |id| of(&shown, id)["certificate"].clone();
    assert_eq!(cert(1)["expires_at"], "2027-03-01T00:00:00Z");
    assert_eq!(cert(1)["warns_at"], Value::Null);
    assert_eq!(cert(2)["warns_at"], Value::Null);
    assert_eq!(cert(3)["warns_at"], "2027-03-01T00:00:00Z");
}

#[test]
fn a_domain_warns_only_above_zero_and_its_warning_point_stops_at_the_ends() {
    let data = fixture("shown-domain-edges");
    let expiry = [0, -5, 1, i64::MAX, 86_400];
    for (i, secs) in expiry.iter().enumerate() {
        let name = format!("d{i}.example");
        let url = format!("https://{name}/");
        add(
            &data,
            &["add", "shop", &name, "--url", &url, "--domain", &name],
        );
        let set = "UPDATE monitors SET domain_expiry_s=?2 WHERE domain=?1";
        open(&data)
            .execute(set, rusqlite::params![name, secs])
            .unwrap();
    }
    let expires = ms("2027-01-31T00:00:00Z");
    let set = "UPDATE rdap_domains SET state='ok',expires_at=?1";
    open(&data).execute(set, [expires]).unwrap();
    let early = "UPDATE rdap_domains SET expires_at=?1 WHERE name='d4.example'";
    open(&data).execute(early, [i64::MIN + 1]).unwrap();
    let warns: Vec<Value> = read(&data, Pick::default(), NOW)
        .iter()
        .map(|m| m["domain"]["warns_at"].clone())
        .collect();
    let first = json!(rfc3339_ms(i64::MIN));
    assert_eq!(
        warns,
        [
            Value::Null,
            Value::Null,
            json!("2027-01-30T23:59:59Z"),
            first.clone(),
            first,
        ]
    );
}

#[test]
fn the_newest_open_incident_is_the_one_shown() {
    let data = fixture("shown-incidents");
    add(
        &data,
        &["add", "shop", "a", "--url", "https://shop.example/"],
    );
    sql(
        &data,
        "INSERT INTO incidents(monitor_id, started_at, reason) VALUES (1, 1000, 'older');
         INSERT INTO incidents(monitor_id, started_at, reason) VALUES (1, 2000, 'newer');
         INSERT INTO incidents(monitor_id, started_at, resolved_at, reason)
           VALUES (1, 3000, 4000, 'resolved');",
    );
    let incident = read(&data, Pick::default(), NOW)[0]["incident"].clone();
    assert_eq!(
        (&incident["id"], &incident["reason"]),
        (&json!(2), &json!("newer"))
    );
}

#[test]
fn a_window_davy_cannot_read_is_listed_and_covers_no_monitor() {
    let data = fixture("shown-odd-window");
    add(
        &data,
        &["add", "shop", "a", "--url", "https://shop.example/"],
    );
    let c = open(&data);
    let w = once(
        Scope::Project(1),
        "2026-12-11T10:00:00Z",
        "2026-12-11T11:00:00Z",
    );
    let id = maintenance_store::add(&c, ms(NOW), &w).unwrap().unwrap();
    c.execute("UPDATE maintenance SET ends_at='later' WHERE id=?1", [id])
        .unwrap();
    let mut c = open(&data);
    let tx = c.transaction().unwrap();
    let read = shown::read(&tx, Pick::default(), ms(NOW)).unwrap();
    let listed: Vec<(i64, bool)> = read
        .windows
        .iter()
        .map(|l| (l.id, l.shown.is_some()))
        .collect();
    assert_eq!(listed, [(id, false)]);
    assert_eq!(read.monitors[0].windows, Vec::<i64>::new());
}

#[test]
fn the_pick_pages_by_id_and_says_when_more_follow() {
    let data = fixture("shown-pages");
    for name in ["a", "b", "c"] {
        add(
            &data,
            &["add", "shop", name, "--url", "https://shop.example/"],
        );
    }
    let page = |after, limit| {
        let pick = Pick {
            after,
            limit,
            ..Pick::default()
        };
        let mut c = open(&data);
        let tx = c.transaction().unwrap();
        let read = shown::read(&tx, pick, ms(NOW)).unwrap();
        let ids: Vec<i64> = read.monitors.iter().map(|m| m.id).collect();
        (ids, read.more)
    };
    assert_eq!(page(None, 2), (vec![1, 2], true));
    assert_eq!(page(None, 3), (vec![1, 2, 3], false));
    assert_eq!(page(None, usize::MAX), (vec![1, 2, 3], false));
    assert_eq!(page(Some(1), 1), (vec![2], true));
    assert_eq!(page(Some(2), 1), (vec![3], false));
    assert_eq!(page(Some(3), 5), (vec![], false));
    assert_eq!(page(Some(i64::MIN), 1), (vec![1], true));
}

#[test]
fn a_project_being_removed_has_no_id_and_no_windows_and_windows_reads_alike() {
    let data = fixture("shown-removed");
    let c = open(&data);
    crate::store::create_project(&c, "blog").unwrap();
    add(
        &data,
        &["add", "shop", "a", "--url", "https://shop.example/"],
    );
    let (from, until) = ("2026-12-11T10:00:00Z", "2026-12-11T11:00:00Z");
    let blog = once(Scope::Project(2), from, until);
    let shop = once(Scope::Project(1), from, until);
    let blog = maintenance_store::add(&c, ms(NOW), &blog).unwrap().unwrap();
    let shop = maintenance_store::add(&c, ms(NOW), &shop).unwrap().unwrap();
    let windows = || -> Vec<i64> {
        let mut c = open(&data);
        let tx = c.transaction().unwrap();
        let read = shown::read(&tx, Pick::default(), ms(NOW)).unwrap();
        let alone = shown::windows(&tx, ms(NOW)).unwrap();
        let ids: Vec<i64> = read.windows.iter().map(|l| l.id).collect();
        assert_eq!(alone.iter().map(|l| l.id).collect::<Vec<_>>(), ids);
        assert_eq!(
            serde_json::to_value(&alone).unwrap(),
            serde_json::to_value(&read.windows).unwrap()
        );
        ids
    };
    assert_eq!(windows(), [blog, shop]);
    assert_eq!(shown::project(&c, "blog").unwrap(), Some(2));
    c.execute_batch("INSERT INTO removed_projects(id, slug, removed_at) VALUES (2, 'blog', 5)")
        .unwrap();
    assert_eq!(windows(), [shop]);
    assert_eq!(shown::project(&c, "blog").unwrap(), None);
    assert_eq!(shown::project(&c, "shop").unwrap(), Some(1));
    assert_eq!(shown::project(&c, "nope").unwrap(), None);
}
