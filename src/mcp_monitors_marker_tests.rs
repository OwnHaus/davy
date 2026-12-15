//! The marker test of the `monitors` tool: every value the design keeps
//! out never shows, every value it shows does, and no tool source reaches
//! a writer of monitors or windows.

use super::super::access::tests::{ADMIN, server_with};
use super::tests::{monitor, open, window};
use crate::{access::Level, monitor::shown::MAX_CHECKS};
use base64::Engine as _;
use serde_json::json;
use std::path::Path;

const MARKERS: [&str; 14] = [
    "MARK-header-1",
    "MARK-bearer-2",
    "MARK-body-3",
    "MARK-basic-4",
    "MARK-query-5",
    "MARK-fragment-6",
    "MARK-userinfo-7",
    "MARK-keyword-8",
    "MARK-hname-9",
    "MARK-statuses-10",
    "MARK-method-11",
    "MARK-kind-12",
    "mark-host-13",
    "MARK-expect-14",
];

/// What the design shows: the URL's path, a window's note, an incident's
/// and a check's reason and a domain's error.
const SHOWN: [&str; 5] = [
    "https://api.example/MARK-path/hook\"",
    "MARK-note",
    "MARK-incident",
    "MARK-check",
    "MARK-domain",
];

/// Adds monitors 1 to 4 of project `api`: a `POST` with a header, a body
/// and a keyword whose URL holds a path, a query string and a fragment, a
/// bearer token, a basic-auth login and a heartbeat with its token.
fn sends(data: &Path) {
    let hook = "https://api.example/MARK-path/hook?key=MARK-query-5#MARK-fragment-6";
    let mut args = vec!["add", "api", "hook", "--url", hook, "--method", "post"];
    args.extend(["--header", "X-Api-Key: MARK-header-1"]);
    args.extend(["--body", "MARK-body-3"]);
    args.extend(["--header", "Content-Type: text/plain"]);
    args.extend(["--keyword", "MARK-keyword-8", "--domain", "api.example"]);
    monitor(data, &args);
    let bearer = "https://api.example/b";
    monitor(
        data,
        &[
            "add",
            "api",
            "bearer",
            "--url",
            bearer,
            "--bearer",
            "MARK-bearer-2",
        ],
    );
    let basic = "https://api.example/c";
    monitor(
        data,
        &[
            "add",
            "api",
            "basic",
            "--url",
            basic,
            "--basic-auth",
            "ops:MARK-basic-4",
        ],
    );
    monitor(
        data,
        &["add", "api", "beat", "--heartbeat", "--every", "1h"],
    );
}

/// Monitors of project `api` that hold every marker: monitors 1 to 4 of
/// [`sends`], then rows the CLI refuses and an older or damaged row may
/// hold, each of which cannot be read: 5 a login in the URL, 6 a bad
/// header name, 7 bad statuses, 8 a bad method, 9 an unknown kind, 10 a
/// TCP host with port 0 and 11 an unknown expect. Then a window note, an
/// incident and a check reason and a domain error. Gives what must never
/// show: the markers, the login as base64 and the heartbeat token.
fn marked(data: &Path) -> Vec<String> {
    sends(data);
    for name in ["login", "hname", "statuses", "method", "kind"] {
        monitor(
            data,
            &["add", "api", name, "--url", "https://api.example/u"],
        );
    }
    monitor(
        data,
        &["add", "api", "tcp", "--tcp", "mark-host-13.example:5432"],
    );
    monitor(
        data,
        &["add", "api", "expect", "--url", "https://api.example/e"],
    );
    window(data, "MARK-note");
    let c = open(data);
    c.execute_batch(
        "UPDATE monitors SET url='https://ops:MARK-userinfo-7@api.example/u?t=MARK-query-5' WHERE id=5;
         UPDATE monitors SET headers='[[\"MARK-hname-9 x\",\"v\"]]' WHERE id=6;
         UPDATE monitors SET statuses='MARK-statuses-10' WHERE id=7;
         UPDATE monitors SET method='MARK-method-11' WHERE id=8;
         UPDATE monitors SET kind='MARK-kind-12' WHERE id=9;
         UPDATE monitors SET port=0 WHERE id=10;
         UPDATE monitors SET expect='MARK-expect-14' WHERE id=11;
         INSERT INTO incidents(monitor_id,started_at,reason) VALUES(1,1000,'MARK-incident');
         INSERT INTO checks(monitor_id,at,ok,status,ms,reason) VALUES(1,1000,0,503,40,'MARK-check');
         UPDATE rdap_domains SET state='failed',error='MARK-domain' WHERE name='api.example';",
    )
    .unwrap();
    let token: String = c
        .query_row(
            "SELECT heartbeat_token FROM monitors WHERE name='beat'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    let stored: String = c
        .query_row(
            "SELECT group_concat(kind||coalesce(url,'')||coalesce(method,'')||CAST(coalesce(headers,'') AS TEXT)||CAST(coalesce(body,'') AS TEXT)||coalesce(keyword,'')||coalesce(statuses,'')||coalesce(host,'')||coalesce(expect,'')) FROM monitors",
            [],
            |r| r.get(0),
        )
        .unwrap();
    let base64 = base64::engine::general_purpose::STANDARD.encode("ops:MARK-basic-4");
    let secrets: Vec<String> = MARKERS
        .iter()
        .filter(|m| **m != "MARK-basic-4")
        .map(|m| (*m).to_owned())
        .chain([base64])
        .collect();
    for s in &secrets {
        assert!(stored.contains(s), "{s} is not stored: {stored}");
    }
    secrets
        .into_iter()
        .chain([
            "MARK-basic-4".to_owned(),
            token.clone(),
            format!("/api/heartbeat/{token}"),
        ])
        .collect()
}

#[tokio::test]
async fn no_answer_of_the_tool_shows_a_header_value_body_login_query_or_heartbeat_token() {
    let s = server_with(Some(ADMIN), true);
    let read = s.token("reader", Level::Read, false);
    let secrets = marked(&s.data);
    let mut calls = vec![
        json!({}),
        json!({"project": "api"}),
        json!({"monitor": 99}),
        json!({"limit": 3}),
        json!({"after": 3, "limit": 4}),
    ];
    for id in 1..=11 {
        calls.push(json!({"monitor": id, "checks": MAX_CHECKS}));
        calls.push(json!({"project": "api", "monitor": id}));
    }
    let mut seen = String::new();
    for args in calls {
        let (text, _) = s.call(&read, "monitors", args).await;
        seen.push_str(&text);
    }
    for secret in &secrets {
        assert!(!seen.contains(secret.as_str()), "{secret} shows: {seen}");
    }
    // The rows were read: their header names, schedule, stripped URLs and
    // what the design shows, and each damaged row names its column.
    let unreadable = [
        "HTTP monitor 5: the column url holds",
        "HTTP monitor 6: the column headers holds",
        "HTTP monitor 7: the column statuses holds",
        "HTTP monitor 8: the column method holds",
        "monitor 9: the column kind holds",
        "TCP monitor 10: the column port holds",
        "HTTP monitor 11: the column expect holds",
    ];
    for shown in [
        "\"X-Api-Key\"",
        "\"Content-Type\"",
        "\"Authorization\"",
        "\"body_bytes\":11",
        "https://api.example/b\"",
        "every 1h",
    ]
    .iter()
    .chain(&SHOWN)
    .chain(&unreadable)
    {
        assert!(seen.contains(shown), "{shown} is missing: {seen}");
    }
}
/// The source of every MCP tool, tests left out.
const SOURCES: [(&str, &str); 7] = [
    ("mcp.rs", include_str!("mcp.rs")),
    ("mcp_access.rs", include_str!("mcp_access.rs")),
    ("mcp_drops.rs", include_str!("mcp_drops.rs")),
    ("mcp_ledger.rs", include_str!("mcp_ledger.rs")),
    ("mcp_monitors.rs", include_str!("mcp_monitors.rs")),
    ("mcp_status.rs", include_str!("mcp_status.rs")),
    ("mcp_traces.rs", include_str!("mcp_traces.rs")),
];

/// The code the `monitors` tool builds its answer with, which reads the
/// tables the tools above must not name.
const READERS: [(&str, &str); 2] = [
    ("monitor/shown.rs", include_str!("monitor/shown.rs")),
    (
        "monitor/maintenance_list.rs",
        include_str!("monitor/maintenance_list.rs"),
    ),
];

/// The tables of monitors, windows, incidents and checks.
const TABLES: [&str; 5] = [
    "monitors",
    "maintenance",
    "maintenance_monitors",
    "incidents",
    "checks",
];

/// What no tool source holds: a job, module or statement that writes
/// monitors or windows, and any statement on their tables.
fn banned() -> Vec<String> {
    let mut banned: Vec<String> = ["Ping", "Sweep", "Check", "CheckIn", "Rdap"]
        .iter()
        .map(|j| format!("Job::{j}"))
        .collect();
    banned.extend(
        [
            "maintenance_store",
            "monitor::edit",
            "monitor::store",
            "hold::",
        ]
        .map(String::from),
    );
    for t in TABLES {
        let t = t.to_uppercase();
        banned.extend([
            format!("INTO {t}"),
            format!("UPDATE {t}"),
            format!("FROM {t}"),
        ]);
    }
    banned
}

/// Whether `source` holds `b`: as written for a path, and in any case for
/// SQL, with every run of whitespace read as one space.
fn holds(source: &str, b: &str) -> bool {
    if b.contains("::") || b.starts_with('.') {
        return source.contains(b);
    }
    let words: Vec<&str> = source.split_whitespace().collect();
    words.join(" ").to_uppercase().contains(b)
}

#[test]
fn no_tool_reaches_a_writer_of_monitors_or_windows() {
    let banned = banned();
    for (file, source) in SOURCES {
        for b in &banned {
            assert!(!holds(source, b), "{file} holds {b}");
        }
    }
    let monitors = SOURCES[4].1;
    assert!(monitors.contains("crate::query::open(data)"));
    assert!(!monitors.contains("store::open"));
    let mut jobs: Vec<&str> = SOURCES
        .iter()
        .chain(&READERS)
        .flat_map(|(_, s)| s.match_indices("Job::").map(|(i, _)| &s[i + 5..]))
        .map(|rest| rest.split(|c: char| !c.is_alphanumeric()).next().unwrap())
        .collect();
    jobs.sort_unstable();
    jobs.dedup();
    let known = [
        "Drop",
        "Feedback",
        "First",
        "Recorded",
        "SetRetention",
        "SetStatus",
        "Status",
        "Token",
    ];
    assert_eq!(
        jobs, known,
        "a new job from a tool: check it never touches a monitor or a window"
    );
}

/// The code that builds the answer of `monitors` writes nothing and calls
/// only the readers of the stores.
#[test]
fn the_answer_is_built_by_readers_only() {
    let mut writes: Vec<String> = ["INSERT ", "UPDATE ", "DELETE ", "REPLACE ", "UPSERT "]
        .map(String::from)
        .to_vec();
    writes.extend([".execute", "execute_batch", "Job::", "hold::", "edit::"].map(String::from));
    let readers = [
        "maintenance_store::{Stored, project_of, stored}",
        "http_store::{Raw, ReadError}",
        "store::Request",
        "checkin_store::schedule_at",
        "domain_store::listed_at",
        "dns_store::read",
        "dns_store::written",
        "tcp_store::read",
        "tcp_store::written",
    ];
    for (file, source) in READERS {
        for w in &writes {
            assert!(!holds(source, w), "{file} holds {w}");
        }
        for (i, _) in source.match_indices("store::") {
            let start = source[..i]
                .rfind(|c: char| !(c.is_alphanumeric() || c == '_'))
                .map_or(0, |s| s + 1);
            let call = &source[start..];
            assert!(
                readers.iter().any(|r| call.starts_with(r)),
                "{file} calls {}",
                &call[..call.len().min(60)]
            );
        }
    }
}
