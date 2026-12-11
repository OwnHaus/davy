//! `davy monitor` run as a person runs it, on a data directory with the
//! project `shop`: the flags of what an HTTP check sends, their refusals,
//! the gate `--unstable-uptime`, and the edits that repair a row.

use super::cli::{MonitorArgs, run};
use clap::{Parser, error::ErrorKind};
use serde_json::Value;
use std::path::{Path, PathBuf};

#[derive(Parser)]
struct Davy {
    #[command(subcommand)]
    command: Top,
}

#[derive(clap::Subcommand)]
enum Top {
    Monitor(MonitorArgs),
}

/// A data directory with the project `shop`.
pub(super) fn fixture(name: &str) -> PathBuf {
    let data = crate::test_support::scratch(name);
    let c = crate::store::open(&data).unwrap();
    crate::store::create_project(&c, "shop").unwrap();
    data
}

/// What `davy monitor` gives: the result, stdout and stderr.
pub(super) type Ran = (Result<(), String>, String, String);

/// Runs `davy monitor ARGS --data DATA` with `stdin` on standard input.
pub(super) fn davy(data: &Path, args: &[&str], stdin: &str) -> Ran {
    let mut line = vec!["davy", "monitor"];
    line.extend(args);
    line.extend(["--data", data.to_str().unwrap()]);
    let Top::Monitor(args) = Davy::try_parse_from(line).unwrap().command;
    let (mut out, mut err) = (Vec::new(), Vec::new());
    let result = run(&mut out, &mut err, &mut stdin.as_bytes(), args).map_err(|e| format!("{e:#}"));
    let text = |b: Vec<u8>| String::from_utf8(b).unwrap();
    (result, text(out), text(err))
}

/// As [`davy`] with `--unstable-uptime` and nothing on standard input.
pub(super) fn on(data: &Path, args: &[&str]) -> Ran {
    let mut args = args.to_vec();
    args.push("--unstable-uptime");
    davy(data, &args, "")
}

/// The error of [`on`], with nothing on stdout.
fn refused(data: &Path, args: &[&str]) -> String {
    let (r, out, _) = on(data, args);
    assert_eq!(out, "");
    r.unwrap_err()
}

/// The kind of error clap gives for `davy monitor ARGS`.
fn rejected(args: &[&str]) -> ErrorKind {
    let mut line = vec!["davy", "monitor", "--unstable-uptime"];
    line.extend(args);
    line.extend(["--data", "/nowhere"]);
    Davy::try_parse_from(line).err().unwrap().kind()
}

/// `method`, `headers`, `body`, `statuses` and `redirects` of monitor 1.
type Request = (
    Option<String>,
    Option<String>,
    Option<Vec<u8>>,
    Option<String>,
    Option<bool>,
);

fn request(data: &Path) -> Request {
    let c = crate::store::open(data).unwrap();
    c.query_row(
        "SELECT method,headers,body,statuses,redirects FROM monitors WHERE id=1",
        [],
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
    )
    .unwrap()
}

fn sql(data: &Path, sql: &str) {
    crate::store::open(data)
        .unwrap()
        .execute_batch(sql)
        .unwrap();
}

fn count(data: &Path) -> i64 {
    let c = crate::store::open(data).unwrap();
    c.query_row("SELECT count(*) FROM monitors", [], |r| r.get(0))
        .unwrap()
}

const URL: &str = "https://shop.example/health";
const POST_NOTE: &str = "note: a POST check sends its request again every interval, so its \
    effect repeats. It follows no redirect, so a redirect is down unless --expect-status names \
    its code\n";

/// Adds monitor 1, `api`, an HTTP check of [`URL`] with `flags`.
fn added(data: &Path, flags: &[&str]) {
    let mut args = vec!["add", "shop", "api", "--url", URL];
    args.extend(flags);
    let (r, out, _) = on(data, &args);
    r.unwrap();
    assert_eq!(out, format!("1\t{URL}\n"));
}

#[test]
fn the_new_flags_are_off_without_unstable_uptime() {
    let data = fixture("monitor-cli-gate");
    let add = |flags: &[&str]| {
        let mut args = vec!["add", "shop", "api", "--url", URL];
        args.extend(flags);
        davy(&data, &args, "").0.unwrap_err()
    };
    let off = |flag: &str| format!("{flag} is not finished, so it is off in this release");
    assert_eq!(add(&["--method", "post"]), off("--method"));
    assert_eq!(add(&["--header", "Accept: */*"]), off("--header"));
    assert_eq!(add(&["--basic-auth", "a:b"]), off("--basic-auth"));
    assert_eq!(add(&["--bearer", "t"]), off("--bearer"));
    assert_eq!(add(&["--body", "x"]), off("--body"));
    assert_eq!(add(&["--expect-status", "200"]), off("--expect-status"));
    assert_eq!(add(&["--no-redirects"]), off("--no-redirects"));
    assert_eq!(count(&data), 0);
    davy(&data, &["add", "shop", "api", "--url", URL], "")
        .0
        .unwrap();
    let edit = |flags: &[&str]| {
        let mut args = vec!["edit", "1"];
        args.extend(flags);
        davy(&data, &args, "").0.unwrap_err()
    };
    let flags: [&[&str]; 11] = [
        &["--method", "post"],
        &["--header", "Accept: */*"],
        &["--basic-auth", "a:b"],
        &["--bearer", "t"],
        &["--body", "x"],
        &["--expect-status", "200"],
        &["--no-redirects"],
        &["--no-headers"],
        &["--no-body"],
        &["--no-expect-status"],
        &["--redirects"],
    ];
    for flags in flags {
        assert_eq!(edit(flags), off(flags[0]));
    }
    assert_eq!(request(&data), (None, None, None, None, None));
}

#[test]
fn add_stores_what_an_http_check_sends() {
    let data = fixture("monitor-cli-add-request");
    std::fs::write(data.join("token"), "sk_test_1\n").unwrap();
    let token = format!("@{}", data.join("token").display());
    let (r, out, err) = davy(
        &data,
        &[
            "add",
            "shop",
            "api",
            "--url",
            URL,
            "--method",
            "post",
            "--header",
            "Content-Type: application/json",
            "--bearer",
            &token,
            "--body",
            "@-",
            "--expect-status",
            "200-299,301",
            "--no-redirects",
            "--unstable-uptime",
        ],
        "{\"ping\":true}",
    );
    r.unwrap();
    assert_eq!(
        (out.as_str(), err.as_str()),
        ("1\thttps://shop.example/health\n", POST_NOTE)
    );
    assert_eq!(
        request(&data),
        (
            Some("POST".into()),
            Some(
                r#"[["Content-Type","application/json"],["Authorization","Bearer sk_test_1"]]"#
                    .into()
            ),
            Some(b"{\"ping\":true}".to_vec()),
            Some("200-299,301".into()),
            Some(false),
        )
    );
    let (r, out, _) = on(&data, &["list"]);
    r.unwrap();
    assert_eq!(
        out,
        "1\tshop\tapi\tpending\thttps://shop.example/health\t-\t-\t\
         POST headers Content-Type,Authorization body 13 bytes expect 200-299,301 redirects none\t-\n"
    );
}

#[test]
fn a_header_file_reads_crlf_lines_as_lf_and_basic_auth_is_a_header() {
    let data = fixture("monitor-cli-header-file");
    let file = data.join("headers.txt");
    std::fs::write(&file, "Accept: text/html\r\nX-Api-Key: k1\r\n\r\n").unwrap();
    let file = format!("@{}", file.display());
    added(&data, &["--header", &file, "--basic-auth", "ops:pa ss"]);
    let headers = request(&data).1.unwrap();
    assert_eq!(
        headers,
        r#"[["Accept","text/html"],["X-Api-Key","k1"],["Authorization","Basic b3BzOnBhIHNz"]]"#
    );
}

#[test]
fn add_refuses_a_request_the_rules_refuse() {
    let data = fixture("monitor-cli-add-refusals");
    std::fs::write(data.join("big"), vec![b'a'; 16 * 1024 + 1]).unwrap();
    std::fs::write(data.join("binary"), [0xff, 0xfe]).unwrap();
    let at = |name: &str| format!("@{}", data.join(name).display());
    let (big, binary, missing) = (at("big"), at("binary"), at("missing"));
    let add = |flags: &[&str]| {
        let mut args = vec!["add", "shop", "api", "--url", URL];
        args.extend(flags);
        refused(&data, &args)
    };
    let json = "Content-Type: application/json";
    let cases: [(&[&str], String); 12] = [
        (
            &["--basic-auth", "ops"],
            "--basic-auth is USER:PASSWORD".into(),
        ),
        (&["--bearer", ""], "--bearer needs a token".into()),
        (
            &["--header", "authorization: Basic x", "--bearer", "t"],
            "the header Authorization is given twice".into(),
        ),
        (
            &["--header", "Host: shop.example"],
            "the header Host is set from the URL and the body, so a check does not send it".into(),
        ),
        (
            &["--header", "X-Api-Key"],
            "a header is written as Name: value".into(),
        ),
        (
            &["--method", "post", "--body", "{}"],
            "a body needs a Content-Type header with a value".into(),
        ),
        (
            &["--header", json, "--body", "{}"],
            "the method GET sends no body, only POST, PUT, PATCH and DELETE do".into(),
        ),
        (
            &["--method", "head", "--keyword", "ok"],
            "a HEAD check gets no body to search for a keyword".into(),
        ),
        (
            &["--header", "@-", "--body", "@-"],
            "only one of --header, --basic-auth, --bearer and --body can read @-".into(),
        ),
        (
            &["--method", "post", "--header", json, "--body", &missing],
            format!("--body cannot read {missing}: No such file or directory (os error 2)"),
        ),
        (
            &["--method", "post", "--header", json, "--body", &big],
            format!("--body {big} holds more than 16 KiB"),
        ),
        (
            &["--bearer", &binary],
            format!("--bearer {binary} is not UTF-8 text"),
        ),
    ];
    for (flags, error) in cases {
        assert_eq!(add(flags), error, "{flags:?}");
    }
    assert_eq!(count(&data), 0);
}

#[test]
fn clap_refuses_a_value_or_a_pair_of_flags() {
    let add = |flags: &[&str]| {
        let mut args = vec!["add", "shop", "api"];
        args.extend(flags);
        rejected(&args)
    };
    assert_eq!(
        add(&["--url", URL, "--method", "trace"]),
        ErrorKind::ValueValidation
    );
    assert_eq!(
        add(&["--url", URL, "--expect-status", "99"]),
        ErrorKind::ValueValidation
    );
    assert_eq!(
        add(&["--url", URL, "--bearer", "t", "--basic-auth", "a:b"]),
        ErrorKind::ArgumentConflict
    );
    assert_eq!(
        add(&["--heartbeat", "--method", "post"]),
        ErrorKind::ArgumentConflict
    );
    assert_eq!(
        add(&["--heartbeat", "--no-redirects"]),
        ErrorKind::ArgumentConflict
    );
}

#[test]
fn edit_replaces_and_clears_what_a_check_sends() {
    let data = fixture("monitor-cli-edit-request");
    added(&data, &[]);
    let (r, out, err) = on(
        &data,
        &[
            "edit",
            "1",
            "--method",
            "put",
            "--header",
            "Content-Type: text/plain",
            "--body",
            "hi",
            "--expect-status",
            "204",
            "--no-redirects",
        ],
    );
    r.unwrap();
    assert_eq!(out, format!("1\t{URL}\n"));
    assert_eq!(err, POST_NOTE.replace("POST", "PUT"));
    assert_eq!(
        request(&data),
        (
            Some("PUT".into()),
            Some(r#"[["Content-Type","text/plain"]]"#.into()),
            Some(b"hi".to_vec()),
            Some("204".into()),
            Some(false),
        )
    );
    let clear = [
        "edit",
        "1",
        "--method",
        "get",
        "--no-body",
        "--no-expect-status",
        "--redirects",
    ];
    let (r, _, err) = on(&data, &clear);
    r.unwrap();
    assert_eq!(err, "");
    let kept = r#"[["Content-Type","text/plain"]]"#.to_owned();
    assert_eq!(request(&data), (None, Some(kept), None, None, None));
    on(&data, &["edit", "1", "--no-headers"]).0.unwrap();
    assert_eq!(request(&data), (None, None, None, None, None));
    let edit = |flags: &[&str]| {
        let mut args = vec!["edit", "1"];
        args.extend(flags);
        rejected(&args)
    };
    assert_eq!(
        edit(&["--no-headers", "--bearer", "t"]),
        ErrorKind::ArgumentConflict
    );
    assert_eq!(
        edit(&["--no-body", "--body", "x"]),
        ErrorKind::ArgumentConflict
    );
    assert_eq!(
        edit(&["--redirects", "--no-redirects"]),
        ErrorKind::ArgumentConflict
    );
    assert_eq!(
        edit(&["--no-expect-status", "--expect-status", "200"]),
        ErrorKind::ArgumentConflict
    );
}

#[test]
fn a_heartbeat_takes_no_request() {
    let data = fixture("monitor-cli-heartbeat-request");
    davy(&data, &["add", "shop", "backup", "--heartbeat"], "")
        .0
        .unwrap();
    assert_eq!(
        refused(&data, &["edit", "1", "--method", "post"]),
        "monitor 1 is a heartbeat, so it has no URL, request, keyword or timeout. A monitor keeps \
         its kind: add an HTTP check and remove this one"
    );
}

#[test]
fn the_old_json_fields_are_unchanged() {
    let data = fixture("monitor-cli-old-json");
    added(&data, &[]);
    let old = r#"{"id":1,"project":"shop","name":"api","target":"https://shop.example/health","slug":null,"source":"cli","config_changes":0,"schedule":null,"state":"pending","last_check_at":null,"open_since":null"#;
    let sends =
        r#","method":"GET","headers":[],"body_bytes":null,"statuses":null,"redirects":"all""#;
    let listed = |args: &[&str], unstable: bool| -> String {
        let (r, out, _) = if unstable {
            on(&data, args)
        } else {
            davy(&data, args, "")
        };
        r.unwrap();
        out
    };
    assert_eq!(listed(&["list", "--json"], false), format!("[{old}}}]\n"));
    assert_eq!(
        listed(&["list", "--json"], true),
        format!("[{old}{sends}}}]\n")
    );
    let (r, out, _) = davy(&data, &["list"], "");
    r.unwrap();
    assert_eq!(out, format!("1\tshop\tapi\tpending\t{URL}\t-\t-\n"));
    let edited = listed(&["edit", "1", "--every", "2m", "--json"], false);
    assert_eq!(edited, format!("{old}}}\n"));
    davy(&data, &["add", "shop", "backup", "--heartbeat"], "")
        .0
        .unwrap();
    let both: Value = serde_json::from_str(&listed(&["list", "--json"], true)).unwrap();
    assert_eq!(both[1].get("method"), None);
    let (r, out, _) = on(&data, &["list"]);
    r.unwrap();
    assert!(out.lines().nth(1).unwrap().ends_with("\t-\t-\t-"), "{out}");
}

#[path = "cli_dns_tests.rs"]
mod dns;
#[path = "cli_domain_tests.rs"]
mod domain;
#[path = "cli_edit_tests.rs"]
mod edit;
#[path = "cli_flag_tests.rs"]
mod flag;
#[path = "cli_marker_tests.rs"]
mod marker;
#[path = "cli_tcp_tests.rs"]
mod tcp;
#[path = "cli_tls_tests.rs"]
mod tls;
