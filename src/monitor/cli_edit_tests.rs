//! `davy monitor edit` on what an HTTP check sends: a header or body kept
//! to its origin, the headers a replacing flag drops, the redirects a
//! method allows, and the edits that repair a row.

use super::{URL, added, fixture, on, refused, request, sql};
use serde_json::{Value, json};
use std::path::Path;

/// The headers of monitor 1 as stored.
fn headers(data: &Path) -> Option<String> {
    request(data).1
}

/// The body of monitor 1 as stored, with its SQLite type.
fn body(data: &Path) -> (String, Option<Vec<u8>>) {
    let c = crate::store::open(data).unwrap();
    c.query_row(
        "SELECT typeof(body),CAST(body AS BLOB) FROM monitors WHERE id=1",
        [],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )
    .unwrap()
}

/// Runs `edit 1 FLAGS` and gives its stderr.
fn edited(data: &Path, flags: &[&str]) -> String {
    let mut args = vec!["edit", "1"];
    args.extend(flags);
    let (r, out, err) = on(data, &args);
    r.unwrap();
    assert!(out.starts_with("1\t"), "{out}");
    err
}

/// [`refused`] for `edit 1 FLAGS`.
fn edit_refused(data: &Path, flags: &[&str]) -> String {
    let mut args = vec!["edit", "1"];
    args.extend(flags);
    refused(data, &args)
}

#[test]
fn an_edit_keeps_a_credential_to_its_origin() {
    let data = fixture("monitor-cli-edit-origin");
    added(
        &data,
        &["--bearer", "sk_live_1", "--header", "X-Api-Key: k1"],
    );
    let stored = r#"[["X-Api-Key","k1"],["Authorization","Bearer sk_live_1"]]"#;
    let error = "monitor 1 sends the headers X-Api-Key, Authorization, and --url moves them to \
                 another origin, which would get them too. Give --header, --bearer or \
                 --basic-auth again for the new URL, or --no-headers";
    for elsewhere in [
        "https://other.example/health",
        "http://shop.example/health",
        "https://shop.example:8443/health",
        "https://shop.example./health",
    ] {
        assert_eq!(edit_refused(&data, &["--url", elsewhere]), error);
    }
    assert_eq!(headers(&data).as_deref(), Some(stored));
    for same in [
        "https://shop.example:443/v2",
        "HTTPS://SHOP.Example/v3",
        "https://shop.example/v4",
    ] {
        assert_eq!(edited(&data, &["--url", same]), "");
    }
    assert_eq!(request_url(&data), "https://shop.example/v4");
    assert_eq!(headers(&data).as_deref(), Some(stored));
    let moved = ["--url", "https://other.example/", "--bearer", "sk_other"];
    assert_eq!(
        edited(&data, &moved),
        "note: this edit dropped the header X-Api-Key\n"
    );
    let other = r#"[["Authorization","Bearer sk_other"]]"#;
    assert_eq!(headers(&data).as_deref(), Some(other));
    assert_eq!(
        edit_refused(&data, &["--url", URL]),
        "monitor 1 sends the header Authorization, and --url moves it to another origin, which \
         would get it too. Give --header, --bearer or --basic-auth again for the new URL, or \
         --no-headers"
    );
    edited(&data, &["--url", URL, "--basic-auth", "ops:pw"]);
    edited(&data, &["--url", "https://other.example/", "--no-headers"]);
    assert_eq!(headers(&data), None);
    edited(&data, &["--header", "Accept: text/html"]);
    edited(&data, &["--url", "https://www.shop.example/"]);
    assert_eq!(
        headers(&data).as_deref(),
        Some(r#"[["Accept","text/html"]]"#)
    );
}

fn request_url(data: &Path) -> String {
    let c = crate::store::open(data).unwrap();
    c.query_row("SELECT url FROM monitors WHERE id=1", [], |r| r.get(0))
        .unwrap()
}

#[test]
fn an_edit_keeps_a_body_to_its_origin() {
    let data = fixture("monitor-cli-edit-origin-body");
    let json = "Content-Type: application/json";
    added(
        &data,
        &["--method", "post", "--header", json, "--body", "{\"a\"}"],
    );
    let elsewhere = "https://other.example/hook";
    assert_eq!(
        edit_refused(&data, &["--url", elsewhere]),
        "monitor 1 sends the header Content-Type and a body of 5 bytes, and --url moves them to \
         another origin, which would get them too. Give --header, --bearer or --basic-auth again \
         for the new URL, or --no-headers. Give --body again for the new URL, or --no-body"
    );
    assert_eq!(
        edit_refused(&data, &["--url", elsewhere, "--no-headers"]),
        "monitor 1 sends a body of 5 bytes, and --url moves it to another origin, which would \
         get it too. Give --body again for the new URL, or --no-body"
    );
    edited(&data, &["--bearer", "t", "--header", json]);
    assert_eq!(
        edit_refused(&data, &["--url", elsewhere]),
        "monitor 1 sends the headers Content-Type, Authorization and a body of 5 bytes, and \
         --url moves them to another origin, which would get them too. Give --header, --bearer \
         or --basic-auth again for the new URL, or --no-headers. Give --body again for the new \
         URL, or --no-body"
    );
    assert_eq!(
        edit_refused(&data, &["--url", elsewhere, "--body", "x"]),
        "monitor 1 sends the headers Content-Type, Authorization, and --url moves them to \
         another origin, which would get them too. Give --header, --bearer or --basic-auth again \
         for the new URL, or --no-headers"
    );
    assert_eq!(
        edited(
            &data,
            &["--url", elsewhere, "--header", json, "--body", "{}"]
        ),
        "note: this edit dropped the header Authorization\n"
    );
    assert_eq!(body(&data), ("blob".into(), Some(b"{}".to_vec())));
    edited(&data, &["--url", URL, "--no-body", "--no-headers"]);
    assert_eq!(body(&data), ("null".into(), None));
}

#[test]
fn a_replacing_header_flag_names_the_headers_it_drops() {
    let data = fixture("monitor-cli-edit-dropped");
    added(
        &data,
        &["--header", "X-Api-Key: k1", "--header", "Accept: text/html"],
    );
    assert_eq!(
        edited(&data, &["--bearer", "t1"]),
        "note: this edit dropped the headers X-Api-Key, Accept\n"
    );
    assert_eq!(
        headers(&data).as_deref(),
        Some(r#"[["Authorization","Bearer t1"]]"#)
    );
    assert_eq!(edited(&data, &["--basic-auth", "ops:pw"]), "");
    assert_eq!(
        edited(&data, &["--header", "Accept: */*"]),
        "note: this edit dropped the header Authorization\n"
    );
    assert_eq!(edited(&data, &["--no-headers"]), "");
    let json = "Content-Type: application/json";
    edited(
        &data,
        &["--method", "post", "--header", json, "--body", "{}"],
    );
    assert_eq!(
        edit_refused(&data, &["--bearer", "t2"]),
        "monitor 1 keeps its body of 2 bytes, and the edit replaces every stored header, the \
         Content-Type the body needs among them. Give --header with a Content-Type as well, or \
         --no-body"
    );
    assert_eq!(
        edit_refused(&data, &["--no-headers"]),
        "monitor 1 keeps its body of 2 bytes, and the edit clears every stored header, the \
         Content-Type the body needs among them. Give --no-body as well"
    );
    assert_eq!(edited(&data, &["--bearer", "t2", "--header", json]), "");
    assert_eq!(
        headers(&data).as_deref(),
        Some(r#"[["Content-Type","application/json"],["Authorization","Bearer t2"]]"#)
    );
}

#[test]
fn redirects_is_refused_for_a_method_that_never_follows_one() {
    let data = fixture("monitor-cli-edit-redirects");
    added(&data, &["--method", "post", "--no-redirects"]);
    let never = |m: &str| {
        format!(
            "a {m} check never follows a redirect, so --redirects has nothing to turn on. Give \
             --method GET, HEAD or OPTIONS with it"
        )
    };
    assert_eq!(edit_refused(&data, &["--redirects"]), never("POST"));
    assert_eq!(
        edit_refused(&data, &["--redirects", "--method", "patch"]),
        never("PATCH")
    );
    edited(&data, &["--redirects", "--method", "options"]);
    assert_eq!(
        request(&data),
        (Some("OPTIONS".into()), None, None, None, None)
    );
    assert_eq!(
        edit_refused(&data, &["--redirects", "--method", "delete"]),
        never("DELETE")
    );
}

#[test]
fn an_edit_repairs_a_column_that_no_longer_parses() {
    let data = fixture("monitor-cli-edit-repair");
    added(&data, &["--header", "X-Api-Key: k1"]);
    let refused_header = r#"UPDATE monitors SET headers='[["Host","evil.example"]]'"#;
    let host = "HTTP monitor 1: the header Host is set from the URL and the body, so a check \
                does not send it";
    sql(&data, refused_header);
    assert_eq!(
        edit_refused(&data, &["--name", "shop api"]),
        format!("{host}. Give --header or --no-headers to replace it")
    );
    let (r, out, _) = on(&data, &["list"]);
    r.unwrap();
    assert_eq!(
        out,
        format!("1\tshop\tapi\tpending\t{URL}\t-\t-\tunreadable: {host}\t-\n")
    );
    let (r, out, _) = on(&data, &["list", "--json"]);
    r.unwrap();
    let listed: Value = serde_json::from_str(&out).unwrap();
    assert_eq!(listed[0]["unreadable"], json!(host));
    assert_eq!(edited(&data, &["--header", "X-Api-Key: k2"]), "");
    assert_eq!(headers(&data).as_deref(), Some(r#"[["X-Api-Key","k2"]]"#));
    sql(&data, refused_header);
    edited(&data, &["--no-headers"]);
    assert_eq!(headers(&data), None);
    // The URL does not parse, so it has no origin to keep a header to.
    sql(
        &data,
        "UPDATE monitors SET url='ftp://shop.example/', headers='[[\"X-Api-Key\",\"k\"]]'",
    );
    assert_eq!(
        edit_refused(&data, &["--name", "shop api"]),
        "HTTP monitor 1: the URL must be http or https. Give --url to replace it"
    );
    assert_eq!(
        edit_refused(&data, &["--url", URL]),
        "monitor 1 sends the header X-Api-Key, and --url moves it to another origin, which \
         would get it too. Give --header, --bearer or --basic-auth again for the new URL, or \
         --no-headers"
    );
    edited(&data, &["--url", URL, "--header", "X-Api-Key: k3"]);
    assert_eq!(headers(&data).as_deref(), Some(r#"[["X-Api-Key","k3"]]"#));
}

#[test]
fn an_edit_repairs_a_column_of_the_wrong_type() {
    let data = fixture("monitor-cli-edit-type");
    let text = "Content-Type: text/plain";
    added(
        &data,
        &["--method", "put", "--header", text, "--body", "hi"],
    );
    let wrong = |column: &str, flags: &str| {
        format!(
            "HTTP monitor 1: the column {column} holds a value of the wrong type. Give {flags} to \
             replace it"
        )
    };
    sql(&data, "UPDATE monitors SET body='hello'");
    assert_eq!(body(&data), ("text".into(), Some(b"hello".to_vec())));
    let body_error = wrong("body", "--body or --no-body");
    assert_eq!(edit_refused(&data, &["--name", "x"]), body_error);
    edited(&data, &["--no-body"]);
    assert_eq!(body(&data), ("null".into(), None));
    sql(&data, "UPDATE monitors SET body='hello'");
    edited(&data, &["--body", "x"]);
    assert_eq!(body(&data), ("blob".into(), Some(b"x".to_vec())));
    sql(&data, "UPDATE monitors SET headers=x'5b5d'");
    let headers_error = wrong("headers", "--header or --no-headers");
    assert_eq!(edit_refused(&data, &["--name", "x"]), headers_error);
    let (r, out, _) = on(&data, &["list"]);
    r.unwrap();
    assert_eq!(
        out,
        format!(
            "1\tshop\tapi\tpending\t{URL}\t-\t-\tunreadable: HTTP monitor 1: the column headers \
             holds a value of the wrong type\t-\n"
        )
    );
    edited(&data, &["--no-headers", "--no-body"]);
    assert_eq!(headers(&data), None);
    sql(&data, "UPDATE monitors SET headers=x'5b5d'");
    assert_eq!(edited(&data, &["--header", text, "--body", "y"]), "");
    assert_eq!(
        request(&data),
        (
            Some("PUT".into()),
            Some(r#"[["Content-Type","text/plain"]]"#.into()),
            Some(b"y".to_vec()),
            None,
            None,
        )
    );
}

#[test]
fn an_edit_replaces_each_kept_column_that_no_longer_parses() {
    let data = fixture("monitor-cli-edit-columns");
    added(&data, &[]);
    let columns = [
        (
            "statuses='abc'",
            "HTTP monitor 1: \"abc\" is not a status code or a range such as 200-299. Give --expect-status or --no-expect-status to replace it",
        ),
        (
            "method='TRACE'",
            "HTTP monitor 1: the method is one of GET, HEAD, POST, PUT, PATCH, DELETE and OPTIONS. Give --method to replace it",
        ),
        (
            "body=x''",
            "HTTP monitor 1: the body holds 0 bytes, not 1 to 16384. Give --body or --no-body to replace it",
        ),
        (
            "expect='odd'",
            "HTTP monitor 1 has unknown expect odd. Give --keyword, --no-keyword or --status-only to replace it",
        ),
        (
            "timeout_s=NULL",
            "HTTP monitor 1 has no timeout. Give --timeout to replace it",
        ),
    ];
    let fixes: [&[&str]; 5] = [
        &["--no-expect-status"],
        &["--method", "head"],
        &["--no-body"],
        &["--status-only"],
        &["--timeout", "5s"],
    ];
    for ((column, error), fix) in columns.into_iter().zip(fixes) {
        sql(&data, &format!("UPDATE monitors SET {column}"));
        assert_eq!(edit_refused(&data, &["--name", "shop api"]), error);
        edited(&data, fix);
    }
    edited(&data, &["--name", "shop api"]);
    let c = crate::store::open(&data).unwrap();
    let stored: (String, String, Option<String>, i64) = c
        .query_row(
            "SELECT name,expect,keyword,timeout_s FROM monitors WHERE id=1",
            [],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        )
        .unwrap();
    assert_eq!(stored, ("shop api".into(), "status".into(), None, 5));
    assert_eq!(
        request(&data),
        (Some("HEAD".into()), None, None, None, None)
    );
}
