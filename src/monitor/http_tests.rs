use super::http::*;
use super::{CheckUrl, Expect};
use std::time::Duration;

#[test]
fn a_method_is_one_of_seven_in_any_case() {
    let cases = [
        ("GET", Method::Get, "GET"),
        ("head", Method::Head, "HEAD"),
        ("Post", Method::Post, "POST"),
        ("PUT", Method::Put, "PUT"),
        ("patch", Method::Patch, "PATCH"),
        ("DELETE", Method::Delete, "DELETE"),
        ("options", Method::Options, "OPTIONS"),
    ];
    for (given, method, shown) in cases {
        assert_eq!(Method::parse(given), Ok(method), "{given}");
        assert_eq!(method.as_str(), shown);
    }
    for refused in ["CONNECT", "TRACE", "PURGE", "", "GET "] {
        assert_eq!(
            Method::parse(refused),
            Err("the method is one of GET, HEAD, POST, PUT, PATCH, DELETE and OPTIONS".into()),
            "{refused:?}"
        );
    }
}

#[test]
fn only_post_put_patch_and_delete_take_a_body() {
    use Method::*;
    let takes: Vec<_> = [Get, Head, Post, Put, Patch, Delete, Options]
        .into_iter()
        .filter(|m| m.takes_body())
        .collect();
    assert_eq!(takes, [Post, Put, Patch, Delete]);
}

#[test]
fn headers_keep_their_names_as_given_and_trim_their_values() {
    let headers =
        Headers::parse(&["X-Api-Key: abc", "Accept:application/json  ", "X-Empty:"]).unwrap();
    assert_eq!(
        headers.names().collect::<Vec<_>>(),
        ["X-Api-Key", "Accept", "X-Empty"]
    );
    assert!(headers.has("x-api-key"));
    assert!(!headers.has("content-type"));
    assert_eq!(Headers::parse(&[]).unwrap(), Headers::default());
}

#[test]
fn the_checker_reads_values_and_body_as_given() {
    assert_eq!(HeaderValue::parse(" a\tb  ").unwrap().as_str(), "a\tb");
    let headers =
        Headers::parse(&["X-Api-Key: abc", "Accept:application/json  ", "X-Empty:"]).unwrap();
    assert_eq!(
        headers.reveal().collect::<Vec<_>>(),
        [
            ("X-Api-Key", "abc"),
            ("Accept", "application/json"),
            ("X-Empty", "")
        ]
    );
    let body = Body::parse(b"{\"a\":1}\n".to_vec()).unwrap();
    assert_eq!(body.reveal(), b"{\"a\":1}\n");
    assert_eq!(body.size(), 8);
}

#[test]
fn headers_print_their_names_and_hide_their_values() {
    let headers = Headers::parse(&["Authorization: Bearer marker-7f3a"]).unwrap();
    let shown = format!("{headers:?}");
    assert_eq!(shown, r#"Headers([(HeaderName("Authorization"), ***)])"#);
    assert!(!shown.contains("marker-7f3a"));
    let body = Body::parse(b"marker-7f3a".to_vec()).unwrap();
    assert_eq!(format!("{body:?}"), "Body(***)");
    assert_eq!(Hidden::new("marker-7f3a").to_string(), "***");
    assert_eq!(Hidden::new("marker-7f3a").reveal(), &"marker-7f3a");
}

#[test]
fn every_header_reqwest_sets_from_the_url_and_body_is_refused() {
    for name in [
        "Host",
        "Content-Length",
        "Transfer-Encoding",
        "Connection",
        "Keep-Alive",
        "TE",
        "Trailer",
        "Upgrade",
        "Expect",
        "Proxy-Authorization",
        "Proxy-Connection",
        "proxy-anything",
        "HOST",
    ] {
        assert_eq!(
            Headers::parse(&[&format!("{name}: x")]),
            Err(format!(
                "the header {name} is set from the URL and the body, so a check does not send it"
            ))
        );
    }
}

#[test]
fn accept_encoding_is_refused_as_answers_are_not_decompressed() {
    assert_eq!(
        Headers::parse(&["Accept-Encoding: gzip"]),
        Err(
            "the header Accept-Encoding is refused, as a check reads the answer without \
             decompressing it"
                .into()
        )
    );
}

#[test]
fn every_forwarding_header_is_refused() {
    for name in [
        "Forwarded",
        "Via",
        "X-Forwarded-For",
        "X-Forwarded-Host",
        "X-Forwarded-Proto",
        "x-forwarded-anything",
        "X-Real-IP",
        "X-Client-IP",
        "True-Client-IP",
        "CF-Connecting-IP",
        "X-Original-URL",
        "X-Original-Host",
        "X-Rewrite-URL",
    ] {
        assert_eq!(
            Headers::parse(&[&format!("{name}: 192.0.2.1")]),
            Err(format!(
                "the header {name} tells a proxy where a request came from, so a check does not send it"
            ))
        );
    }
}

#[test]
fn a_refused_name_written_with_underscores_is_refused() {
    let framing = |name: &str| {
        format!("the header {name} is set from the URL and the body, so a check does not send it")
    };
    let forwarding = |name: &str| {
        format!(
            "the header {name} tells a proxy where a request came from, so a check does not send it"
        )
    };
    let cases = [
        ("X_Forwarded_For", forwarding("X_Forwarded_For")),
        ("X_Real_IP", forwarding("X_Real_IP")),
        ("x_real-ip", forwarding("x_real-ip")),
        ("Content_Length", framing("Content_Length")),
        ("Transfer_Encoding", framing("Transfer_Encoding")),
        ("Proxy_Authorization", framing("Proxy_Authorization")),
        (
            "Accept_Encoding",
            "the header Accept_Encoding is refused, as a check reads the answer without \
             decompressing it"
                .into(),
        ),
    ];
    for (name, error) in cases {
        assert_eq!(
            Headers::parse(&[&format!("{name}: 1")]),
            Err(error),
            "{name}"
        );
    }
    assert_eq!(
        Headers::parse(&["X_Api_Key: k"])
            .unwrap()
            .names()
            .collect::<Vec<_>>(),
        ["X_Api_Key"]
    );
}

#[test]
fn a_value_with_a_line_break_is_refused_without_showing_it() {
    for line in [
        "X-Api-Key: marker\nEvil: 1",
        "X-Api-Key: marker\r\nEvil: 1",
        "X-Api-Key: marker\r",
        "X-Api-Key: marker\0",
        "X-Api-Key: markér",
    ] {
        assert_eq!(
            Headers::parse(&[line]),
            Err(
                "X-Api-Key: a header value holds only visible ASCII, spaces and tabs, \
                 no line break"
                    .into()
            ),
            "{line:?}"
        );
    }
    assert!(Headers::parse(&["X-A: a\tb c"]).is_ok());
}

#[test]
fn twenty_headers_pass_and_twenty_one_are_refused() {
    let lines: Vec<String> = (0..21).map(|i| format!("X-H{i}: v")).collect();
    let lines: Vec<&str> = lines.iter().map(String::as_str).collect();
    assert_eq!(Headers::parse(&lines[..20]).unwrap().names().count(), 20);
    assert_eq!(
        Headers::parse(&lines),
        Err("21 headers, a check sends at most 20".into())
    );
}

#[test]
fn a_header_name_is_a_token_of_at_most_64_bytes_given_once() {
    let names = "a header name holds 1 to 64 letters, digits and !#$%&'*+-.^_`|~";
    let long = format!("{}: v", "X".repeat(65));
    for line in [": v", "X A: v", "X(A): v", "Ä: v", "X-A : v", long.as_str()] {
        assert_eq!(Headers::parse(&[line]), Err(names.into()), "{line:?}");
    }
    assert!(Headers::parse(&[&format!("{}: v", "X".repeat(64))]).is_ok());
    assert_eq!(
        Headers::parse(&["no colon"]),
        Err("a header is written as Name: value".into())
    );
    assert_eq!(
        Headers::parse(&["X-Api-Key: a", "x-api-key: b"]),
        Err("the header x-api-key is given twice".into())
    );
}

#[test]
fn a_value_holds_4_kib_and_all_headers_8_kib() {
    let value = "v".repeat(4096);
    assert!(Headers::parse(&[&format!("X-A: {value}")]).is_ok());
    assert_eq!(
        Headers::parse(&[&format!("X-A: {value}v")]),
        Err("X-A: a header value holds at most 4096 bytes".into())
    );
    let two = [format!("X-A: {value}"), format!("X-B: {value}")];
    let two: Vec<&str> = two.iter().map(String::as_str).collect();
    assert_eq!(
        Headers::parse(&two),
        Err("the headers hold 8198 bytes, at most 8192".into())
    );
    let fits = [
        format!("X-A: {}", "v".repeat(4093)),
        format!("X-B: {}", "v".repeat(4093)),
    ];
    let fits: Vec<&str> = fits.iter().map(String::as_str).collect();
    assert_eq!(Headers::parse(&fits).unwrap().names().count(), 2);
    let over = [
        format!("X-A: {}", "v".repeat(4093)),
        format!("X-B: {}", "v".repeat(4094)),
    ];
    let over: Vec<&str> = over.iter().map(String::as_str).collect();
    assert_eq!(
        Headers::parse(&over),
        Err("the headers hold 8193 bytes, at most 8192".into())
    );
}

#[test]
fn a_body_holds_1_to_16_kib() {
    assert_eq!(Body::parse(vec![b'x'; 16 * 1024]).unwrap().size(), 16384);
    assert_eq!(
        Body::parse(vec![b'x'; 16 * 1024 + 1]),
        Err("the body holds 16385 bytes, not 1 to 16384".into())
    );
    assert_eq!(
        Body::parse(Vec::new()),
        Err("the body holds 0 bytes, not 1 to 16384".into())
    );
}

#[test]
fn expected_statuses_are_codes_and_ranges() {
    let statuses = Statuses::parse("200-299, 301,418").unwrap();
    assert_eq!(statuses.to_string(), "200-299,301,418");
    let up: Vec<u16> = [199, 200, 250, 299, 300, 301, 418, 500]
        .into_iter()
        .filter(|s| statuses.contains(*s))
        .collect();
    assert_eq!(up, [200, 250, 299, 301, 418]);
    assert_eq!(Statuses::parse("100-599").unwrap().to_string(), "100-599");
    assert_eq!(Statuses::parse("204-204").unwrap().to_string(), "204");
}

#[test]
fn expected_statuses_refuse_what_is_not_a_status_list() {
    let cases = [
        ("600", "600 is not a status code from 100 to 599"),
        ("200-600", "600 is not a status code from 100 to 599"),
        ("99", "99 is not a status code from 100 to 599"),
        ("299-200", "299-200 is turned around, write 200-299"),
        ("", r#""" is not a status code or a range such as 200-299"#),
        (
            "200,",
            r#""" is not a status code or a range such as 200-299"#,
        ),
        (
            "2xx",
            r#""2xx" is not a status code or a range such as 200-299"#,
        ),
        (
            "+200",
            r#""+200" is not a status code or a range such as 200-299"#,
        ),
        (
            "0200",
            r#""0200" is not a status code or a range such as 200-299"#,
        ),
        (
            "200-",
            r#""200-" is not a status code or a range such as 200-299"#,
        ),
        (
            "200-201-202",
            r#""200-201-202" is not a status code or a range such as 200-299"#,
        ),
        (
            "200,201,202,203,204,205,206,207,208,226,301",
            "11 expected statuses, at most 10",
        ),
    ];
    for (given, error) in cases {
        assert_eq!(Statuses::parse(given), Err(error.into()), "{given:?}");
    }
    assert!(Statuses::parse("200,201,202,203,204,205,206,207,208,226").is_ok());
}

fn target(
    method: Method,
    headers: &[&str],
    body: Option<&[u8]>,
    expect: Expect,
) -> Result<HttpTarget, String> {
    HttpTarget::new(
        CheckUrl::parse("https://api.example.com/health").unwrap(),
        method,
        Headers::parse(headers).unwrap(),
        body.map(|b| Body::parse(b.to_vec()).unwrap()),
        expect,
        None,
        true,
        Duration::from_secs(10),
    )
}

#[test]
fn a_target_keeps_what_it_was_built_with() {
    let target = HttpTarget::new(
        CheckUrl::parse("https://api.example.com/orders").unwrap(),
        Method::Post,
        Headers::parse(&["Content-Type: application/json"]).unwrap(),
        Some(Body::parse(b"{}".to_vec()).unwrap()),
        Expect::Keyword("ok".into()),
        Some(Statuses::parse("201").unwrap()),
        false,
        Duration::from_secs(5),
    )
    .unwrap();
    assert_eq!(target.url().as_str(), "https://api.example.com/orders");
    assert_eq!(target.method(), Method::Post);
    assert_eq!(
        target.headers().names().collect::<Vec<_>>(),
        ["Content-Type"]
    );
    assert_eq!(target.body().map(Body::reveal), Some(&b"{}"[..]));
    assert_eq!(target.expect(), &Expect::Keyword("ok".into()));
    assert_eq!(
        target.statuses().map(ToString::to_string),
        Some("201".into())
    );
    assert!(!target.redirects());
    assert_eq!(target.timeout(), Duration::from_secs(5));
}

#[test]
fn a_body_goes_only_with_a_method_that_takes_one_and_a_content_type() {
    let json = ["Content-Type: application/json"];
    for (method, error) in [
        (
            Method::Get,
            "the method GET sends no body, only POST, PUT, PATCH and DELETE do",
        ),
        (
            Method::Head,
            "the method HEAD sends no body, only POST, PUT, PATCH and DELETE do",
        ),
        (
            Method::Options,
            "the method OPTIONS sends no body, only POST, PUT, PATCH and DELETE do",
        ),
    ] {
        assert_eq!(
            target(method, &json, Some(b"{}"), Expect::Status),
            Err(error.into())
        );
    }
    for method in [Method::Post, Method::Put, Method::Patch, Method::Delete] {
        assert!(target(method, &json, Some(b"{}"), Expect::Status).is_ok());
        assert!(target(method, &[], None, Expect::Status).is_ok());
    }
    for headers in [
        &["X-Api-Key: k"][..],
        &["Content-Type:"],
        &["Content-Type:  "],
    ] {
        assert_eq!(
            target(Method::Post, headers, Some(b"{}"), Expect::Status),
            Err("a body needs a Content-Type header with a value".into()),
            "{headers:?}"
        );
    }
}

#[test]
fn a_head_check_takes_no_keyword() {
    for expect in [
        Expect::Keyword("ok".into()),
        Expect::NoKeyword("error".into()),
    ] {
        assert_eq!(
            target(Method::Head, &[], None, expect.clone()),
            Err("a HEAD check gets no body to search for a keyword".into())
        );
        assert!(target(Method::Get, &[], None, expect).is_ok());
    }
    assert!(target(Method::Head, &[], None, Expect::Status).is_ok());
}

#[test]
fn only_the_safe_headers_follow_to_another_origin_also_written_with_an_underscore() {
    let safe = |lines: &[&str]| Headers::parse(lines).unwrap().only_safe();
    let cases = [
        (&["Accept: text/html", "PRAGMA: no-cache"][..], true),
        (&["User_Agent: probe/1"][..], true),
        (&["accept_language: en"][..], true),
        (&["Accept: text/html", "X-Trace: 1"][..], false),
        (&["Authorization: Bearer sk_live_51secret"][..], false),
        (&[][..], true),
    ];
    for (lines, want) in cases {
        assert_eq!(safe(lines), want, "{lines:?}");
    }
}
