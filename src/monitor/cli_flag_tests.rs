//! The values of the request flags of `davy monitor add` and `edit`:
//! what `--help` shows of them, the files and standard input they read,
//! their limits, the notes a method prints and the redirects a list shows.

use super::{Davy, POST_NOTE, URL, added, count, davy, fixture, on, refused, request};
use clap::Parser;
use std::path::Path;

/// What `davy monitor COMMAND --help` prints.
fn help(command: &str) -> String {
    let e = Davy::try_parse_from(["davy", "monitor", command, "--help"])
        .err()
        .unwrap();
    assert_eq!(e.kind(), clap::error::ErrorKind::DisplayHelp);
    e.render().to_string()
}

#[test]
fn help_shows_no_request_flag_until_they_are_finished() {
    let add = help("add");
    let edit = help("edit");
    for flag in [
        "--bearer",
        "--method",
        "--header",
        "--basic-auth",
        "--body",
        "--expect-status",
    ] {
        assert!(!add.contains(flag), "{flag} in {add}");
        assert!(!edit.contains(flag), "{flag} in {edit}");
    }
    for flag in [
        "--no-headers",
        "--no-body",
        "--no-expect-status",
        "--redirects",
    ] {
        assert!(!edit.contains(flag), "{flag} in {edit}");
    }
    assert!(
        add.contains(
            "--url <URL>                The URL to GET. A status of 400 or more is down. Its \
             host and path show in lists, the web UI and to agents: put a secret in a header, \
             not in the URL\n"
        ),
        "{add}"
    );
    assert!(
        edit.contains(
            "--url <URL>                The URL an HTTP check GETs. Its host and path show: put \
             a secret in a header\n"
        ),
        "{edit}"
    );
    assert!(
        edit.contains(
            "Usage: davy monitor edit [OPTIONS] --data <DATA> <--project <PROJECT>|--name <NAME>|\
             --every <EVERY>|--url <URL>|--keyword <KEYWORD>|--no-keyword <NO_KEYWORD>|\
             --status-only|--timeout <TIMEOUT>|--grace <GRACE>|--slug <SLUG>|--no-slug> <ID>\n"
        ),
        "{edit}"
    );
}

#[test]
fn a_value_may_start_with_a_hyphen() {
    let data = fixture("monitor-cli-hyphen");
    added(&data, &["--bearer", "-abc"]);
    assert_eq!(
        request(&data).1.as_deref(),
        Some(r#"[["Authorization","Bearer -abc"]]"#)
    );
    let (r, _, err) = on(
        &data,
        &[
            "edit",
            "1",
            "--method",
            "post",
            "--header",
            "-X-Trace: 1",
            "--header",
            "Content-Type: text/plain",
            "--body",
            "-1",
        ],
    );
    r.unwrap();
    assert_eq!(
        err,
        format!("note: this edit dropped the header Authorization\n{POST_NOTE}")
    );
    assert_eq!(
        request(&data),
        (
            Some("POST".into()),
            Some(r#"[["-X-Trace","1"],["Content-Type","text/plain"]]"#.into()),
            Some(b"-1".to_vec()),
            None,
            None,
        )
    );
}

#[test]
fn a_basic_auth_login_holds_no_control_character() {
    let data = fixture("monitor-cli-basic-control");
    let file = data.join("login");
    std::fs::write(&file, "ops:pa\nss\n").unwrap();
    let file = format!("@{}", file.display());
    let error = "--basic-auth holds a line break or another control character";
    let add = |login: &str| {
        refused(
            &data,
            &["add", "shop", "api", "--url", URL, "--basic-auth", login],
        )
    };
    assert_eq!(add("ops:pa\nss"), error);
    assert_eq!(add("ops:pa\u{7f}ss"), error);
    assert_eq!(add(&file), error);
    std::fs::write(data.join("login"), "ops:pass\r\n").unwrap();
    added(&data, &["--basic-auth", &file]);
    assert_eq!(
        request(&data).1.as_deref(),
        Some(r#"[["Authorization","Basic b3BzOnBhc3M="]]"#)
    );
}

#[test]
fn a_header_file_may_have_a_bom_and_blank_lines_and_names_a_bad_line() {
    let data = fixture("monitor-cli-header-lines");
    let file = data.join("headers");
    let at = format!("@{}", file.display());
    std::fs::write(
        &file,
        "\u{feff}Accept: text/html\n   \n\t\r\nX-Api-Key: k1\n",
    )
    .unwrap();
    added(&data, &["--header", &at]);
    assert_eq!(
        request(&data).1.as_deref(),
        Some(r#"[["Accept","text/html"],["X-Api-Key","k1"]]"#)
    );
    let edit = |content: &str| {
        std::fs::write(&file, content).unwrap();
        refused(&data, &["edit", "1", "--header", &at])
    };
    assert_eq!(
        edit("Accept: a\n\nX-Api-Key sk_live_9\n"),
        format!("--header {at} line 3: a header is written as Name: value")
    );
    assert_eq!(
        edit("X-Api-Key: sk_live_9\u{1}\n"),
        format!(
            "--header {at} line 1: X-Api-Key: a header value holds only visible ASCII, spaces and tabs, no \
             line break"
        )
    );
    assert_eq!(
        edit("\u{feff}\n \n"),
        format!("--header {at} holds no header. Give --no-headers to send none")
    );
    assert_eq!(
        request(&data).1.as_deref(),
        Some(r#"[["Accept","text/html"],["X-Api-Key","k1"]]"#)
    );
}

#[test]
fn headers_on_standard_input_are_read_once() {
    let data = fixture("monitor-cli-header-stdin");
    let add = [
        "add",
        "shop",
        "api",
        "--url",
        URL,
        "--header",
        "@-",
        "--unstable-uptime",
    ];
    assert_eq!(
        davy(&data, &add, "").0.unwrap_err(),
        "--header @- holds no header. Leave --header out to send none"
    );
    let (r, _, _) = davy(&data, &add, "Accept: text/html\r\nX-Api-Key: k1\n");
    r.unwrap();
    assert_eq!(
        request(&data).1.as_deref(),
        Some(r#"[["Accept","text/html"],["X-Api-Key","k1"]]"#)
    );
    let edit = ["edit", "1", "--header", "@-", "--unstable-uptime"];
    assert_eq!(
        davy(&data, &edit, "\n\n").0.unwrap_err(),
        "--header @- holds no header. Give --no-headers to send none"
    );
    let (r, _, err) = davy(&data, &edit, "Accept: */*\n");
    r.unwrap();
    assert_eq!(err, "note: this edit dropped the header X-Api-Key\n");
    assert_eq!(request(&data).1.as_deref(), Some(r#"[["Accept","*/*"]]"#));
}

#[test]
fn a_file_over_its_limit_is_refused_with_the_limit() {
    let data = fixture("monitor-cli-limits");
    let write = |name: &str, bytes: usize| {
        std::fs::write(data.join(name), vec![b'a'; bytes]).unwrap();
        format!("@{}", data.join(name).display())
    };
    let (token, headers, body) = (
        write("token", 4099),
        write("headers", 16 * 1024 + 1),
        write("body", 16 * 1024 + 1),
    );
    let add = |flags: &[&str]| {
        let mut args = vec!["add", "shop", "api", "--url", URL];
        args.extend(flags);
        refused(&data, &args)
    };
    let json = "Content-Type: application/json";
    assert_eq!(
        add(&["--bearer", &token]),
        format!("--bearer {token} holds more than 4 KiB")
    );
    assert_eq!(
        add(&["--basic-auth", &token]),
        format!("--basic-auth {token} holds more than 4 KiB")
    );
    assert_eq!(
        add(&["--header", &headers]),
        format!("--header {headers} holds more than 16 KiB")
    );
    assert_eq!(
        add(&["--method", "post", "--header", json, "--body", &body]),
        format!("--body {body} holds more than 16 KiB")
    );
    let long = "a".repeat(4096);
    assert_eq!(
        add(&["--bearer", &long]),
        "Authorization: a header value holds at most 4096 bytes"
    );
    let (r, _, _) = davy(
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
            json,
            "--body",
            "@-",
            "--unstable-uptime",
        ],
        &"a".repeat(16 * 1024 + 1),
    );
    assert_eq!(r.unwrap_err(), "--body @- holds more than 16 KiB");
    assert_eq!(count(&data), 0);
}

#[test]
fn a_method_with_effects_prints_a_note_and_a_safe_one_none() {
    let data = fixture("monitor-cli-notes");
    for (method, note) in [
        ("patch", POST_NOTE.replace("POST", "PATCH")),
        ("delete", POST_NOTE.replace("POST", "DELETE")),
        ("head", String::new()),
        ("options", String::new()),
    ] {
        let (r, _, err) = on(
            &data,
            &["add", "shop", method, "--url", URL, "--method", method],
        );
        r.unwrap();
        assert_eq!(err, note, "{method}");
    }
    let (r, _, err) = on(&data, &["edit", "1", "--method", "head"]);
    r.unwrap();
    assert_eq!(err, "");
}

/// The text column and the JSON field `redirects` of each monitor.
fn redirects(data: &Path) -> (Vec<String>, Vec<serde_json::Value>) {
    let (r, out, _) = on(data, &["list"]);
    r.unwrap();
    let text = out
        .lines()
        .map(|l| l.split('\t').nth(7).unwrap().to_owned())
        .collect();
    let (r, out, _) = on(data, &["list", "--json"]);
    r.unwrap();
    let listed: Vec<serde_json::Value> = serde_json::from_str(&out).unwrap();
    (
        text,
        listed.iter().map(|m| m["redirects"].clone()).collect(),
    )
}

#[test]
fn a_list_shows_which_redirects_a_check_follows() {
    let data = fixture("monitor-cli-redirects");
    for flags in [
        &[][..],
        &["--bearer", "t"],
        &[
            "--header",
            "Accept: text/html",
            "--header",
            "User-Agent: probe",
        ],
        &["--method", "head", "--header", "X-Api-Key: k"],
        &["--no-redirects"],
        &["--method", "post"],
        &["--method", "delete"],
    ] {
        let mut args = vec!["add", "shop", "api", "--url", URL];
        args.extend(flags);
        on(&data, &args).0.unwrap();
    }
    let (text, json) = redirects(&data);
    assert_eq!(
        text,
        [
            "GET redirects all",
            "GET headers Authorization redirects same_origin",
            "GET headers Accept,User-Agent redirects all",
            "HEAD headers X-Api-Key redirects same_origin",
            "GET redirects none",
            "POST redirects none",
            "DELETE redirects none",
        ]
    );
    assert_eq!(
        serde_json::to_string(&json).unwrap(),
        r#"["all","same_origin","all","same_origin","none","none","none"]"#
    );
    let (r, out, _) = on(&data, &["edit", "2", "--json", "--no-redirects"]);
    r.unwrap();
    assert!(
        out.ends_with(r#""method":"GET","headers":["Authorization"],"body_bytes":null,"statuses":null,"redirects":"none"}
"#),
        "{out}"
    );
}
