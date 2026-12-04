use super::*;

const TRACE: [u8; 16] = [
    0x4b, 0xf9, 0x2f, 0x35, 0x77, 0xb3, 0x4d, 0xa6, 0xa3, 0xce, 0x92, 0x9d, 0x0e, 0x0e, 0x47, 0x36,
];
const SPAN: [u8; 8] = [0x00, 0xf0, 0x67, 0xaa, 0x0b, 0xa9, 0x02, 0xb7];

fn draft(start: i64, end: i64) -> Draft {
    Draft {
        trace_id: TRACE,
        span_id: SPAN,
        parent_span_id: None,
        start,
        end,
        name: "GET /cart".into(),
        op: Some("http.server".into()),
        service: None,
        kind: SpanKind::Server,
        status: SpanStatus::Ok,
        segment: true,
        source: SpanSource::SpanV2,
        attributes: Attrs::new(),
        resource: None,
    }
}

#[test]
fn ids_read_from_hex_in_either_case() {
    assert_eq!(trace_id("4bf92f3577b34da6a3ce929d0e0e4736"), Some(TRACE));
    assert_eq!(trace_id("4BF92F3577B34DA6A3CE929D0E0E4736"), Some(TRACE));
    assert_eq!(span_id("00f067aa0ba902b7"), Some(SPAN));
    assert_eq!(hex(&TRACE), "4bf92f3577b34da6a3ce929d0e0e4736");
    assert_eq!(hex(&SPAN), "00f067aa0ba902b7");
}

#[test]
fn ids_of_another_length_not_hex_or_all_zeros_are_refused() {
    for bad in [
        "",
        "4bf92f3577b34da6a3ce929d0e0e473",
        "4bf92f3577b34da6a3ce929d0e0e47360",
        "4bf92f3577b34da6a3ce929d0e0e473g",
        "4bf92f35-7b34da6a3ce929d0e0e4736",
        "00000000000000000000000000000000",
        "+bf92f3577b34da6a3ce929d0e0e4736",
    ] {
        assert_eq!(trace_id(bad), None, "{bad:?}");
    }
    for bad in [
        "00f067aa0ba902b",
        "0000000000000000",
        "00f067aa0ba902bz",
        "é0f067aa0ba902b",
    ] {
        assert_eq!(span_id(bad), None, "{bad:?}");
    }
    assert_eq!(from_bytes::<8>(&[0; 8]), None);
    assert_eq!(from_bytes::<8>(&SPAN[..7]), None);
    assert_eq!(from_bytes::<8>(&SPAN), Some(SPAN));
}

#[test]
fn timestamps_round_to_the_microsecond() {
    let cases = [
        (
            WireTime::Seconds(1_795_162_412.123_456_7),
            Some(1_795_162_412_123_457_000),
        ),
        (WireTime::Seconds(0.0), Some(0)),
        (WireTime::Seconds(-1.0), None),
        (WireTime::Seconds(f64::NAN), None),
        (WireTime::Seconds(1e300), None),
        (
            WireTime::Text("2026-11-20T08:42:01.054Z"),
            Some(1_795_164_121_054_000_000),
        ),
        (
            WireTime::Text("2026-11-20T08:42:01.0540005Z"),
            Some(1_795_164_121_054_001_000),
        ),
        (
            WireTime::Text("2026-11-20T09:42:01.054+01:00"),
            Some(1_795_164_121_054_000_000),
        ),
        (WireTime::Text("1969-12-31T23:59:59Z"), None),
        (WireTime::Text("yesterday"), None),
    ];
    for (t, want) in cases {
        assert_eq!(timestamp(t), want, "{t:?}");
    }
}

#[test]
fn a_span_that_ends_before_it_starts_is_refused() {
    assert_eq!(draft(10, 9).finish(1), None);
    let span = draft(10, 10).finish(1).unwrap();
    assert_eq!((span.end, span.duration), (10, 0));
}

#[test]
fn a_finished_span_keeps_what_the_draft_held() {
    let mut d = draft(1_000, 3_500);
    d.parent_span_id = Some([1; 8]);
    d.attributes.put("http.route", "/cart".into());
    assert_eq!(
        d.finish(7),
        Some(Span {
            project_id: 7,
            trace_id: TRACE,
            span_id: SPAN,
            parent_span_id: Some([1; 8]),
            end: 3_500,
            duration: 2_500,
            name: "GET /cart".into(),
            op: Some("http.server".into()),
            service: None,
            kind: SpanKind::Server,
            status: SpanStatus::Ok,
            segment: true,
            source: SpanSource::SpanV2,
            attributes: vec![("http.route".into(), "/cart".into())],
            resource: None,
        })
    );
}

#[test]
fn names_ops_and_services_are_cut_on_a_char_boundary() {
    let mut d = draft(0, 1);
    d.name = format!("{}é", "a".repeat(MAX_NAME - 1));
    d.op = Some("b".repeat(MAX_NAME + 5));
    d.service = Some("c".repeat(MAX_NAME));
    let span = d.finish(1).unwrap();
    assert_eq!(span.name, "a".repeat(MAX_NAME - 1));
    assert_eq!(span.op.as_deref(), Some("b".repeat(MAX_NAME).as_str()));
    assert_eq!(span.service.as_deref(), Some("c".repeat(MAX_NAME).as_str()));
    assert_eq!(span.attributes, [(TRUNCATED.into(), AttrValue::Bool(true))]);
}

#[test]
fn a_name_at_the_limit_is_not_marked() {
    let mut d = draft(0, 1);
    d.name = "a".repeat(MAX_NAME);
    assert_eq!(d.finish(1).unwrap().attributes, []);
}

#[test]
fn a_span_of_over_seven_days_is_kept_and_marked() {
    let week = i64::try_from(MAX_DURATION).unwrap();
    assert_eq!(draft(0, week).finish(1).unwrap().attributes, []);
    assert_eq!(
        draft(0, week + 1).finish(1).unwrap().attributes,
        [(LONG_SPAN.into(), AttrValue::Bool(true))]
    );
}

#[test]
fn attributes_past_the_count_are_dropped_and_counted() {
    let mut a = Attrs::new();
    for i in 0..MAX_ATTRIBUTES + 3 {
        a.put(format!("k{i}"), AttrValue::Int(1));
    }
    let entries = a.finish(false);
    assert_eq!(entries.len(), MAX_ATTRIBUTES + 1);
    assert_eq!(entries[MAX_ATTRIBUTES - 1].0, "k127");
    assert_eq!(
        entries[MAX_ATTRIBUTES],
        (DROPPED_ATTRIBUTES.into(), AttrValue::Int(3))
    );
}

#[test]
fn the_first_value_of_a_key_wins() {
    let mut a = Attrs::new();
    a.put("sentry.release", "a@1".into());
    a.put("sentry.release", "a@2".into());
    assert_eq!(a.finish(false), [("sentry.release".into(), "a@1".into())]);
}

#[test]
fn keys_davy_writes_itself_are_dropped_and_counted() {
    let mut a = Attrs::new();
    for key in ["events", "links", TRUNCATED, "davy.mine", ""] {
        a.put(key, "mine".into());
    }
    a.put("k".repeat(MAX_NAME + 1), AttrValue::Int(1));
    a.put("k".repeat(MAX_NAME), AttrValue::Int(1));
    a.put_list(List::Events, ["{}".into()]);
    a.put("x", AttrValue::Str("x".repeat(MAX_TEXT + 1)));
    let entries = a.finish(false);
    let keys: Vec<_> = entries.iter().map(|(k, _)| k.as_str()).collect();
    let name = "k".repeat(MAX_NAME);
    assert_eq!(
        keys,
        [name.as_str(), "events", "x", DROPPED_ATTRIBUTES, TRUNCATED]
    );
    assert_eq!(entries[1].1, AttrValue::Array(vec!["{}".into()]));
    assert_eq!(entries[3].1, AttrValue::Int(6));
    assert_eq!(entries[4].1, AttrValue::Bool(true));
}

#[test]
fn a_sample_rate_is_a_number_above_zero_and_at_most_one() {
    let kept = |value: AttrValue| {
        let mut a = Attrs::new();
        a.put(SAMPLE_RATE, value);
        a.get(SAMPLE_RATE).cloned()
    };
    assert_eq!(kept(AttrValue::Float(0.25)), Some(AttrValue::Float(0.25)));
    assert_eq!(kept(AttrValue::Int(1)), Some(AttrValue::Float(1.0)));
    for refused in [
        AttrValue::Float(0.0),
        AttrValue::Int(0),
        AttrValue::Float(-5.0),
        AttrValue::Float(1.5),
        AttrValue::Float(f64::NAN),
        "lots".into(),
        AttrValue::Bool(true),
    ] {
        assert_eq!(kept(refused.clone()), None, "{refused:?}");
    }
}

#[test]
fn a_cut_value_that_is_dropped_does_not_mark_the_span() {
    let mut a = Attrs::new();
    for i in 0..MAX_ATTRIBUTES {
        a.put(format!("k{i}"), AttrValue::Int(1));
    }
    a.put("long", AttrValue::Str("x".repeat(MAX_TEXT + 1)));
    let entries = a.finish(false);
    assert_eq!(
        entries.last(),
        Some(&(DROPPED_ATTRIBUTES.into(), AttrValue::Int(1)))
    );
    assert!(!entries.iter().any(|(k, _)| k == TRUNCATED));
}

#[test]
fn strings_are_cut_at_eight_kib_and_marked() {
    let mut a = Attrs::new();
    a.put("db.statement", AttrValue::Str("x".repeat(MAX_TEXT + 1)));
    a.put(
        "tags",
        AttrValue::Array(vec!["ok".into(), AttrValue::Str("€".repeat(MAX_TEXT))]),
    );
    let entries = a.finish(false);
    assert_eq!(entries[0].1, AttrValue::Str("x".repeat(MAX_TEXT)));
    // The euro sign is three bytes, so the cut falls short of the limit.
    assert_eq!(
        entries[1].1,
        AttrValue::Array(vec!["ok".into(), AttrValue::Str("€".repeat(MAX_TEXT / 3))])
    );
    assert_eq!(entries[2], (TRUNCATED.into(), AttrValue::Bool(true)));
}

#[test]
fn attributes_past_sixty_four_kib_are_dropped_and_counted() {
    let mut a = Attrs::new();
    // Each weighs its key of 3 bytes and its 8 KiB of text.
    for i in 0..8 {
        a.put(format!("k{i:02}"), AttrValue::Str("x".repeat(MAX_TEXT)));
    }
    a.put("small", AttrValue::Bool(true));
    let entries = a.finish(false);
    let keys: Vec<&str> = entries.iter().map(|(k, _)| k.as_str()).collect();
    assert_eq!(
        keys,
        [
            "k00",
            "k01",
            "k02",
            "k03",
            "k04",
            "k05",
            "k06",
            "small",
            DROPPED_ATTRIBUTES
        ]
    );
    assert_eq!(entries[8].1, AttrValue::Int(1));
}

#[test]
fn events_and_links_past_their_count_are_dropped_and_counted() {
    let mut a = Attrs::new();
    a.put_list(
        List::Events,
        (0..MAX_EVENTS + 2).map(|i| AttrValue::Int(i64::try_from(i).unwrap())),
    );
    a.put_list(List::Links, (0..=MAX_LINKS).map(|_| AttrValue::Bool(true)));
    let entries = a.finish(false);
    let AttrValue::Array(events) = &entries[0].1 else {
        panic!("events are not an array: {:?}", entries[0]);
    };
    assert_eq!(
        (entries[0].0.as_str(), events.len()),
        ("events", MAX_EVENTS)
    );
    assert_eq!(events[MAX_EVENTS - 1], AttrValue::Int(127));
    let AttrValue::Array(links) = &entries[1].1 else {
        panic!("links are not an array: {:?}", entries[1]);
    };
    assert_eq!((entries[1].0.as_str(), links.len()), ("links", MAX_LINKS));
    assert_eq!(entries[2], (DROPPED_EVENTS.into(), AttrValue::Int(2)));
    assert_eq!(entries[3], (DROPPED_LINKS.into(), AttrValue::Int(1)));
}

#[test]
fn events_count_against_the_bytes_of_the_attributes() {
    let mut a = Attrs::new();
    for i in 0..7 {
        a.put(format!("k{i:02}"), AttrValue::Str("x".repeat(MAX_TEXT)));
    }
    let event = || AttrValue::Str("e".repeat(MAX_TEXT / 2));
    a.put_list(List::Events, [event(), event(), event()]);
    let entries = a.finish(false);
    let AttrValue::Array(events) = &entries[7].1 else {
        panic!("events are not an array: {:?}", entries[7]);
    };
    assert_eq!(events.len(), 1);
    assert_eq!(entries[8], (DROPPED_EVENTS.into(), AttrValue::Int(2)));
}

#[test]
fn spans_outside_retention_or_a_day_ahead_are_out_of_window() {
    let now = 100 * time::DAY_NS;
    let oldest = 70 * time::DAY_NS;
    assert!(in_window(oldest, oldest, now));
    assert!(in_window(now + MAX_AHEAD, oldest, now));
    assert!(!in_window(oldest - 1, oldest, now));
    assert!(!in_window(now + MAX_AHEAD + 1, oldest, now));
    assert!(in_window(i64::MAX, 0, i64::MAX));
}

#[test]
fn statuses_map_from_each_source() {
    use SpanStatus::{Error, Ok, Unset};
    let sentry = [
        None,
        Some("ok"),
        Some("unknown"),
        Some("cancelled"),
        Some("internal_error"),
        Some("deadline_exceeded"),
        Some("not_found"),
        Some("error"),
    ]
    .map(SpanStatus::from_sentry);
    assert_eq!(
        sentry,
        [Unset, Ok, Unset, Unset, Error, Error, Error, Error]
    );
    let otlp: Vec<_> = (-1..4).map(SpanStatus::from_otlp).collect();
    assert_eq!(otlp, [Unset, Unset, Ok, Error, Unset]);
}

#[test]
fn kinds_map_from_each_source() {
    use SpanKind::*;
    let kinds: Vec<_> = (0..7).map(SpanKind::from_otlp).collect();
    assert_eq!(
        kinds,
        [
            Unspecified,
            Internal,
            Server,
            Client,
            Producer,
            Consumer,
            Unspecified
        ]
    );
    let named: Vec<_> = ["SERVER", "client", "Producer", "consumer", "internal", "x"]
        .map(SpanKind::from_name)
        .to_vec();
    assert_eq!(
        named,
        [Server, Client, Producer, Consumer, Internal, Unspecified]
    );
}

#[test]
fn the_heap_of_a_span_counts_its_strings_and_slot() {
    let bare = draft(0, 1).finish(1).unwrap();
    // "GET /cart" and "http.server" take 16 bytes each.
    assert_eq!(heap(&bare), SLOT + 16 + 16);
    let mut d = draft(0, 1);
    d.attributes.put("http.route", "/cart".into());
    let with = d.finish(1).unwrap();
    let entry = size_of::<(String, AttrValue)>().next_multiple_of(16);
    assert_eq!(heap(&with), SLOT + 32 + entry + 16 + 16);
}

#[test]
fn an_item_of_an_array_weighs_at_least_eight() {
    let mut attrs = Attrs::new();
    let empty = vec![AttrValue::Str(String::new()); MAX_ATTRIBUTE_BYTES / 8];
    attrs.put("a", AttrValue::Array(empty));
    assert!(
        attrs.is_empty(),
        "8 bytes an item and the key pass the limit"
    );
    attrs.put(
        "a",
        AttrValue::Array(vec![AttrValue::Str(String::new()); 10]),
    );
    assert_eq!(attrs.len(), 1);
}

#[test]
fn the_scanner_takes_json_and_nothing_else() {
    for good in [
        r#" {"a": [1, -0.5e+3, "xé\n", true, false, null, {}, []]} "#,
        "0",
        "-0",
        "1E9",
        r#""\"\\\/\b\f\n\r\t""#,
    ] {
        assert_eq!(
            raw::parse(good.as_bytes()).map(raw::Raw::get),
            Some(good.trim()),
            "{good}"
        );
    }
    for bad in [
        "",
        "{",
        "[1,]",
        "{\"a\":1,}",
        "{\"a\" 1}",
        "{a:1}",
        "01",
        "1.",
        ".5",
        "1e",
        "+1",
        "tru",
        "nul",
        "\"\x01\"",
        r#""\x""#,
        r#""\u12""#,
        "1 2",
        "[1] x",
        "'a'",
        "NaN",
        "\"a",
    ] {
        assert_eq!(raw::parse(bad.as_bytes()), None, "{bad:?}");
    }
    assert_eq!(raw::parse(b"\"\xff\""), None, "not UTF-8");
}

#[test]
fn the_scanner_nests_as_deep_as_serde_json() {
    let nested = |n: usize| format!("{}{}", "[".repeat(n), "]".repeat(n));
    assert!(raw::parse(nested(127).as_bytes()).is_some());
    assert!(serde_json::from_str::<serde_json::Value>(&nested(127)).is_ok());
    assert_eq!(raw::parse(nested(128).as_bytes()), None);
    assert!(serde_json::from_str::<serde_json::Value>(&nested(128)).is_err());
    // Deep enough to overflow a stack that has no limit.
    assert_eq!(raw::parse(nested(100_000).as_bytes()), None);
}

#[test]
fn the_scanner_reads_the_first_of_a_key_and_unescapes_keys() {
    let json = raw::parse(br#"{"a":1,"b!":"x\ty","a":2}"#).unwrap();
    let [a, b, c] = raw::pick(json, ["a", "b!", "c"]).unwrap();
    assert_eq!(a.map(raw::Raw::get), Some("1"));
    assert_eq!(b.and_then(raw::text).as_deref(), Some("x\ty"));
    assert_eq!(c, None);
    assert_eq!(raw::pick(raw::parse(b"[1]").unwrap(), ["a"]), None);
    let items: Vec<_> = raw::elements(raw::parse(b"[ 1 , {\"a\":[]} ]").unwrap())
        .map(raw::Raw::get)
        .collect();
    assert_eq!(items, ["1", r#"{"a":[]}"#]);
}

#[test]
fn a_long_escaped_text_is_unescaped_only_as_far_as_it_is_kept() {
    let long = format!("\"{}\"", "\\n".repeat(1 << 20));
    let text = raw::text(raw::parse(long.as_bytes()).unwrap())
        .unwrap()
        .into_owned();
    assert_eq!(
        text,
        "\n".repeat(MAX_TEXT + 1),
        "one past the limit, so it is seen to be cut"
    );
    assert!(text.capacity() <= MAX_TEXT + 4, "{}", text.capacity());
    let plain = format!("\"{}\\t\"", "é".repeat(MAX_TEXT));
    let text = raw::text(raw::parse(plain.as_bytes()).unwrap()).unwrap();
    assert!(text.len() > MAX_TEXT && text.len() <= MAX_TEXT + 2);
    assert!(text.chars().all(|c| c == 'é'));
}

#[test]
fn a_lone_surrogate_is_unescaped_as_a_replacement_char() {
    for (json, want) in [
        (r#""caf\ud83d""#, "caf\u{fffd}"),
        (r#""\udc00x""#, "\u{fffd}x"),
        (r#""\ud83d\u0041""#, "\u{fffd}A"),
        (r#""\ud83d\ude00""#, "\u{1f600}"),
        (r#""\u00e9\/""#, "é/"),
    ] {
        let raw = raw::parse(json.as_bytes()).unwrap();
        assert_eq!(raw::text(raw).as_deref(), Some(want), "{json}");
    }
    assert!(serde_json::from_str::<String>(r#""caf\ud83d""#).is_err());
}

#[test]
fn a_number_past_f64_is_no_value() {
    let value =
        |json: &str| raw::value(raw::parse(json.as_bytes()).unwrap(), MAX_ATTRIBUTE_BYTES).unwrap();
    assert_eq!(value("1e400"), None);
    assert_eq!(value("1e300"), Some(AttrValue::Float(1e300)));
    assert_eq!(
        value("9223372036854775808"),
        Some(AttrValue::Float(9.223_372_036_854_776e18))
    );
    assert_eq!(value("-7"), Some(AttrValue::Int(-7)));
}

#[test]
fn an_array_is_read_only_as_heavy_as_the_span_has_left() {
    let zeros = |n: usize| format!("[{}]", vec!["0"; n].join(","));
    let read = |json: &str, left| raw::value(raw::parse(json.as_bytes()).unwrap(), left);
    // Room for the items kept is taken once, so it is never grown past them.
    let items = match read(&zeros(2049), MAX_ATTRIBUTE_BYTES) {
        Ok(Some(AttrValue::Array(items))) => items,
        _ => Vec::new(),
    };
    assert_eq!((items.len(), items.capacity()), (2049, 2049));
    assert!(read(&zeros(2048), 2048 * 8).is_ok());
    assert!(read(&zeros(2049), 2048 * 8).is_err());
    // A span reads no array heavier than what its attributes have left,
    // and no key it has: the first value is kept, the second never read.
    let data = format!(
        r#"{{"a":{0},"b":{0},"c":{0},"d":{1},"a":{1}}}"#,
        zeros(2049),
        zeros(8000)
    );
    let span = format!(
        r#"{{"trace_id":"4bf92f3577b34da6a3ce929d0e0e4736","span_id":"00f067aa0ba902b7","start_timestamp":1,"timestamp":2,"data":{data}}}"#
    );
    let cx = sentry::Context {
        project_id: 1,
        sample_rate: None,
    };
    let mut out = Batch::new();
    sentry::span(span.as_bytes(), &cx, &mut out);
    let get = |key: &str| {
        let span = out.spans.first();
        span.and_then(|s| s.attributes.iter().find(|(k, _)| k == key))
            .map(|(_, v)| v.clone())
    };
    let a = match get("a") {
        Some(AttrValue::Array(items)) => items.len(),
        _ => 0,
    };
    assert_eq!(a, 2049);
    assert_eq!(get("d"), None);
    assert_eq!(get(DROPPED_ATTRIBUTES), Some(AttrValue::Int(1)));
}
