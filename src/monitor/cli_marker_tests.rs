//! The marker test: a header value, a bearer token, a basic-auth login and
//! a body hold marker strings, and no output of a `davy monitor` command,
//! the `sql` tool or doctor shows one, nor any error, with the row as
//! stored, with a header Davy refuses, with headers that are not JSON and
//! with columns of the wrong type. `/ui/api` has its own in
//! `src/ui/uptime_tests.rs`.

use super::{Ran, davy, fixture, on, sql};
use base64::Engine as _;
use std::fmt::Write as _;
use std::path::Path;

const MARKERS: [&str; 4] = [
    "MARK-header-1",
    "MARK-bearer-2",
    "MARK-body-3",
    "MARK-basic-4",
];

/// The login of monitor 2, stored as base64 in its Authorization header.
const LOGIN: &str = "ops:MARK-basic-4";

/// Everything `ran` printed, its error included.
fn shown((r, out, err): Ran) -> String {
    format!("{}\n{out}\n{err}", r.err().unwrap_or_default())
}

/// The markers as stored: the login only as base64.
fn stored_markers() -> Vec<String> {
    let login = base64::engine::general_purpose::STANDARD.encode(LOGIN);
    MARKERS[..3]
        .iter()
        .map(|m| (*m).to_owned())
        .chain([login])
        .collect()
}

/// Each column that holds a marker, as text, joined.
fn stored(data: &Path) -> String {
    let c = crate::store::open(data).unwrap();
    let mut rows = c
        .prepare("SELECT CAST(headers AS TEXT)||'|'||coalesce(CAST(body AS TEXT),'') FROM monitors")
        .unwrap();
    let rows = rows.query_map([], |r| r.get::<_, String>(0)).unwrap();
    rows.map(Result::unwrap).collect::<Vec<_>>().join("\n")
}

/// Asserts each marker is still stored, so the commands ran on them.
fn still_stored(data: &Path) {
    let stored = stored(data);
    for marker in stored_markers() {
        assert!(stored.contains(&marker), "{marker} is not stored: {stored}");
    }
}

/// Runs every `davy monitor` command on monitor 1, which holds the
/// markers, the refusals among them, and gives all they printed.
fn every_command(data: &Path) -> String {
    let url = "https://shop.example/hook";
    let file = data.join("marked");
    std::fs::write(&file, "X-Api-Key MARK-header-1\nMARK-bearer-2\u{1}\n").unwrap();
    let at = format!("@{}", file.display());
    let mut seen = String::new();
    let mut run = |args: &[&str]| seen += &shown(on(data, args));
    run(&["edit", "1", "--name", "hook"]);
    run(&["edit", "1", "--every", "2m", "--json"]);
    run(&["edit", "1", "--url", "https://other.example/"]);
    run(&["edit", "2", "--url", "https://other.example/"]);
    run(&["edit", "1", "--method", "get"]);
    run(&["edit", "1", "--header", "X-Api-Key: MARK-header-1\u{1}"]);
    run(&["edit", "1", "--bearer", "MARK-bearer-2 MARK-bearer-2\nx"]);
    run(&["edit", "1", "--basic-auth", "MARK-basic-4"]);
    run(&["edit", "1", "--basic-auth", "ops:MARK-basic-4\n"]);
    run(&["edit", "1", "--header", "Bad Name: MARK-header-1"]);
    run(&["edit", "1", "--header", &at]);
    run(&["edit", "1", "--bearer", &at]);
    run(&["edit", "1", "--basic-auth", &at]);
    run(&["edit", "1", "--body", &at, "--method", "get"]);
    run(&["edit", "1", "--body", "MARK-body-3", "--no-headers"]);
    run(&[
        "add",
        "shop",
        "api",
        "--url",
        url,
        "--header",
        "X-Api-Key MARK-header-1",
    ]);
    run(&["add", "shop", "api", "--url", url, "--bearer", &at]);
    run(&["list"]);
    run(&["list", "--json"]);
    seen += &shown(davy(data, &["list", "--json"], ""));
    seen += &shown(davy(data, &["list"], ""));
    seen
}

/// What the `sql` tool gives for the whole table and for the columns that
/// hold the markers.
fn sql_tool(data: &Path) -> String {
    let c = crate::query::open(data).unwrap();
    let mut seen = String::new();
    for query in [
        "SELECT * FROM monitors",
        "SELECT headers,body FROM monitors",
        "SELECT CAST(body AS TEXT),headers||'',length(headers),hex(body) FROM monitors",
        "SELECT json_extract(headers,'$[0][1]') FROM monitors",
    ] {
        match crate::query::run(&c, query) {
            Ok(rows) => seen += &serde_json::to_string(&rows).unwrap(),
            Err(e) => write!(seen, "{e:#}").unwrap(),
        }
    }
    seen
}

/// What `davy doctor --unstable-uptime` gives, on a public and on any
/// network, with each monitor holding a certificate that expired in 2000,
/// so `expiry` names every one.
async fn doctor(data: &Path) -> String {
    sql(
        data,
        "UPDATE monitors SET tls_valid_from=946684800000,tls_not_after=949363200000",
    );
    let d = data.to_str().unwrap();
    let mut seen = String::new();
    for reach in ["public", "any"] {
        let line = ["--data", d, "--json", "--reach", reach, "--unstable-uptime"];
        let (r, out) = crate::test_support::doctor(&line).await;
        write!(seen, "{}\n{out}", r.err().unwrap_or_default()).unwrap();
    }
    seen
}

#[tokio::test]
async fn no_output_shows_a_header_value_a_token_a_login_or_a_body() {
    let data = fixture("monitor-cli-markers");
    let (r, out, err) = davy(
        &data,
        &[
            "add",
            "shop",
            "hook",
            "--url",
            "https://shop.example/hook",
            "--method",
            "post",
            "--header",
            "X-Api-Key: MARK-header-1",
            "--header",
            "Content-Type: text/plain",
            "--bearer",
            "@-",
            "--body",
            "MARK-body-3",
            "--unstable-uptime",
        ],
        "MARK-bearer-2\n",
    );
    r.unwrap();
    let mut seen = format!("{out}\n{err}\n");
    seen += &shown(on(
        &data,
        &[
            "add",
            "shop",
            "basic",
            "--url",
            "https://shop.example/basic",
            "--basic-auth",
            LOGIN,
        ],
    ));
    still_stored(&data);
    seen += &every_command(&data);
    still_stored(&data);
    seen += &sql_tool(&data);
    seen += &doctor(&data).await;
    // A row the checker cannot read shows the error of the read: a header
    // Davy refuses, headers that are not JSON, and columns of the wrong type.
    for broken in [
        r#"UPDATE monitors SET headers='[["X-Api-Key","MARK-header-1\u0001"],["A","MARK-bearer-2"]]'
           WHERE id=1"#,
        r#"UPDATE monitors SET headers='[["X-Api-Key","MARK-header-1"],["A","MARK-bearer-2"'
           WHERE id=1"#,
        r#"UPDATE monitors SET headers='{"X-Api-Key":"MARK-header-1","A":"MARK-bearer-2"}'
           WHERE id=1"#,
        r#"UPDATE monitors SET
           headers=CAST('[["X-Api-Key","MARK-header-1"],["A","MARK-bearer-2"]]' AS BLOB),
           body=CAST(body AS TEXT) WHERE id=1"#,
    ] {
        sql(&data, broken);
        still_stored(&data);
        seen += &every_command(&data);
        seen += &sql_tool(&data);
        seen += &doctor(&data).await;
        still_stored(&data);
    }
    seen += &shown(on(&data, &["remove", "1"]));
    seen += &shown(on(&data, &["remove", "2"]));
    assert!(seen.contains("hook"), "{seen}");
    assert!(seen.contains("(hook): certificate for "), "{seen}");
    assert!(
        seen.contains("the column headers holds a value of the wrong type"),
        "{seen}"
    );
    let markers = MARKERS
        .map(str::to_owned)
        .into_iter()
        .chain(stored_markers());
    for marker in markers {
        assert!(!seen.contains(&marker), "{marker} is shown: {seen}");
    }
}
