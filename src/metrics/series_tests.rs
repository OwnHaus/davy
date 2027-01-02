use super::*;

/// `sentry_item()`'s id in project 3 under the key of 32 sevens.
const ID_PINNED: u128 = 327_541_955_391_450_574_781_654_573_999_633_914_535;

fn s(key: &str, value: &str) -> (String, AttrValue) {
    (key.to_owned(), AttrValue::Str(value.to_owned()))
}

fn i(key: &str, value: i64) -> (String, AttrValue) {
    (key.to_owned(), AttrValue::Int(value))
}

fn value<'a>(attrs: &'a Attrs, key: &str) -> Option<&'a AttrValue> {
    attrs
        .as_slice()
        .iter()
        .find(|(k, _)| k == key)
        .map(|(_, v)| v)
}

fn keys(attrs: &Attrs) -> Vec<&str> {
    attrs.as_slice().iter().map(|(k, _)| k.as_str()).collect()
}

fn sentry_item() -> SeriesKey {
    let attrs = sentry_attributes(vec![
        s("sentry.release", "shop@1.2.0"),
        s("sentry.environment", "production"),
        s("sentry.sdk.name", "sentry.javascript.browser"),
        s("sentry.sdk.version", "9.1.0"),
        s("sentry.timestamp.sequence", "4"),
        s("sentry.replay_id", "a1b2c3d4e5f6a7b8c9d0e1f2a3b4c5d6"),
        ("sentry.is_localhost".to_owned(), AttrValue::Bool(false)),
        s("sentry._internal.replay_is_buffering", "true"),
        s("browser.version", "131.0"),
        s("user.email", "jane@example.com"),
        s("user.id", "42"),
        s("route", "/cart"),
        i("http.status_code", 200),
        ("cached".to_owned(), AttrValue::Bool(false)),
    ])
    .expect("attributes");
    SeriesKey::new("checkout.duration", Kind::Histogram, "millisecond", attrs).expect("key")
}

#[test]
fn a_sentry_item_keys_byte_for_byte() {
    let key = sentry_item();
    let want: Vec<u8> = [
        &[2u8, 17][..],
        b"checkout.duration",
        &[11],
        b"millisecond",
        &[5],
        &[6],
        b"cached",
        &[1, 0],
        &[11],
        b"environment",
        &[0, 10],
        b"production",
        &[16],
        b"http.status_code",
        &[2, 200, 0, 0, 0, 0, 0, 0, 0],
        &[7],
        b"release",
        &[0, 10],
        b"shop@1.2.0",
        &[5],
        b"route",
        &[0, 5],
        b"/cart",
    ]
    .concat();
    assert_eq!(key.encode(), want);
}

fn otlp_point(resource: Vec<(String, AttrValue)>) -> SeriesKey {
    let attrs = otlp_attributes(
        resource,
        vec![
            s("http.request.method", "GET"),
            s("http.route", "/orders/:id"),
            i("http.response.status_code", 200),
            i("server.port", 8080),
        ],
    )
    .expect("attributes");
    SeriesKey::new("http.server.request.duration", Kind::Histogram, "s", attrs).expect("key")
}

fn resource() -> Vec<(String, AttrValue)> {
    vec![
        s("service.name", "shop"),
        s("service.version", "1.4.0+3f9c2a7b5e1d4c08"),
        s(
            "service.instance.id",
            "550e8400-e29b-41d4-a716-446655440000",
        ),
        i("process.pid", 4242),
        s("host.name", "node-7"),
        s("deployment.environment.name", "prod"),
        s("telemetry.sdk.language", "go"),
    ]
}

#[test]
fn an_otlp_point_keys_byte_for_byte() {
    let key = otlp_point(resource());
    let want: Vec<u8> = [
        &[2u8, 28][..],
        b"http.server.request.duration",
        &[1],
        b"s",
        &[8],
        &[11],
        b"environment",
        &[0, 4],
        b"prod",
        &[9],
        b"host.name",
        &[0, 6],
        b"node-7",
        &[19],
        b"http.request.method",
        &[0, 3],
        b"GET",
        &[25],
        b"http.response.status_code",
        &[2, 200, 0, 0, 0, 0, 0, 0, 0],
        &[10],
        b"http.route",
        &[0, 11],
        b"/orders/:id",
        &[7],
        b"release",
        &[0, 22],
        b"1.4.0+3f9c2a7b5e1d4c08",
        &[11],
        b"server.port",
        &[2, 0x90, 0x1f, 0, 0, 0, 0, 0, 0],
        &[12],
        b"service.name",
        &[0, 4],
        b"shop",
    ]
    .concat();
    assert_eq!(key.encode(), want);
}

#[test]
fn the_id_is_the_keyed_hash_of_project_and_encoding() {
    let key = sentry_item();
    let hash_key = HashKey::new([7u8; 32]);
    assert_eq!(key.id(3, &hash_key), ID_PINNED);
    assert_ne!(key.id(4, &hash_key), key.id(3, &hash_key));
    assert_ne!(key.id(3, &HashKey::new([8; 32])), key.id(3, &hash_key));
    assert_eq!(format!("{hash_key:?}"), "HashKey(..)");
}

#[test]
fn host_name_goes_when_the_resource_is_in_a_cluster() {
    let outside = otlp_point(resource());
    assert_eq!(
        value(outside.attrs(), "host.name"),
        Some(&AttrValue::Str("node-7".into()))
    );

    let mut cluster = resource();
    cluster.push(s("k8s.pod.name", "shop-7d9f8b6c5-x2x4q"));
    cluster.push(s("k8s.namespace.name", "default"));
    cluster.push(s("k8s.deployment.name", "shop"));
    let inside = otlp_point(cluster);
    assert_eq!(value(inside.attrs(), "host.name"), None);
    assert_eq!(
        keys(inside.attrs()),
        [
            "environment",
            "http.request.method",
            "http.response.status_code",
            "http.route",
            "k8s.deployment.name",
            "k8s.namespace.name",
            "release",
            "server.port",
            "service.name",
        ]
    );
}

#[test]
fn a_point_attribute_wins_over_the_resource() {
    let attrs = otlp_attributes(
        vec![s("service.name", "shop")],
        vec![s("service.name", "cart")],
    )
    .expect("attributes");
    assert_eq!(
        value(&attrs, "service.name"),
        Some(&AttrValue::Str("cart".into()))
    );

    // At every level of renaming: two points under one resource stay two
    // series, and an older key of the point beats a newer one of the
    // resource.
    let prod = || vec![s("deployment.environment.name", "prod")];
    let env = |point| {
        let attrs = otlp_attributes(prod(), vec![point]).expect("attributes");
        value(&attrs, "environment").cloned()
    };
    assert_eq!(env(s("environment", "a")), Some(AttrValue::Str("a".into())));
    assert_eq!(env(s("environment", "b")), Some(AttrValue::Str("b".into())));
    assert_eq!(
        env(s("deployment.environment", "canary")),
        Some(AttrValue::Str("canary".into()))
    );

    // A point's release beats the resource's service.version.
    let attrs = otlp_attributes(
        vec![s("service.version", "1.4.0")],
        vec![s("sentry.release", "1.5.0")],
    )
    .expect("attributes");
    assert_eq!(keys(&attrs), ["release"]);
    assert_eq!(
        value(&attrs, "release"),
        Some(&AttrValue::Str("1.5.0".into()))
    );
}

#[test]
fn release_and_environment_are_renamed_not_copied() {
    let attrs = sentry_attributes(vec![
        s("environment", "literal"),
        s("sentry.environment", "production"),
        s("release", "literal"),
        s("sentry.release", "shop@1.2.0"),
    ])
    .expect("attributes");
    assert_eq!(keys(&attrs), ["environment", "release"]);
    assert_eq!(
        value(&attrs, "environment"),
        Some(&AttrValue::Str("production".into()))
    );
    assert_eq!(
        value(&attrs, "release"),
        Some(&AttrValue::Str("shop@1.2.0".into()))
    );

    // deployment.environment.name outranks the older deployment.environment.
    let attrs = otlp_attributes(
        vec![
            s("deployment.environment", "staging"),
            s("deployment.environment.name", "prod"),
        ],
        vec![],
    )
    .expect("attributes");
    assert_eq!(keys(&attrs), ["environment"]);
    assert_eq!(
        value(&attrs, "environment"),
        Some(&AttrValue::Str("prod".into()))
    );
}

#[test]
fn releases_and_versions_are_kept_as_sent() {
    let commit = "3f9c2a7b5e1d4c08a1b2c3d4e5f6a7b8c9d0e1f2";
    let attrs = sentry_attributes(vec![
        s("sentry.release", commit),
        s("sentry.environment", "20261225"),
        s("build", commit),
    ])
    .expect("attributes");
    assert_eq!(
        value(&attrs, "release"),
        Some(&AttrValue::Str(commit.into()))
    );
    assert_eq!(
        value(&attrs, "environment"),
        Some(&AttrValue::Str("20261225".into()))
    );
    assert_eq!(
        value(&attrs, "build"),
        Some(&AttrValue::Str("<hex>".into()))
    );

    let attrs = otlp_attributes(
        vec![
            s("service.version", "build-9f86d081884c7d65"),
            i("deployment.environment.name", 20_261_225),
        ],
        vec![],
    )
    .expect("attributes");
    assert_eq!(
        value(&attrs, "release"),
        Some(&AttrValue::Str("build-9f86d081884c7d65".into()))
    );
    assert_eq!(value(&attrs, "service.version"), None);
    assert_eq!(
        value(&attrs, "environment"),
        Some(&AttrValue::Str("20261225".into()))
    );

    // A point's own service.version stays under its key, exempt too.
    let attrs = otlp_attributes(vec![], vec![s("service.version", "9f86d081884c7d65aa")])
        .expect("attributes");
    assert_eq!(keys(&attrs), ["service.version"]);
    assert_eq!(
        value(&attrs, "service.version"),
        Some(&AttrValue::Str("9f86d081884c7d65aa".into()))
    );
}

#[test]
fn identities_are_masked_in_every_other_value() {
    let attrs = sentry_attributes(vec![
        s("customer", "jane@example.com"),
        s("cart", "550e8400-e29b-41d4-a716-446655440000"),
        i("order", 98_765_432),
        i("refund", -1_234_567),
        i("delta", -503),
        i("status", 503),
        i("port", 8080),
        s("route", "/orders/:id"),
    ])
    .expect("attributes");
    assert_eq!(
        value(&attrs, "customer"),
        Some(&AttrValue::Str("<email>".into()))
    );
    assert_eq!(
        value(&attrs, "cart"),
        Some(&AttrValue::Str("<uuid>".into()))
    );
    assert_eq!(
        value(&attrs, "order"),
        Some(&AttrValue::Str("<number>".into()))
    );
    assert_eq!(
        value(&attrs, "refund"),
        Some(&AttrValue::Str("<number>".into()))
    );
    assert_eq!(value(&attrs, "delta"), Some(&AttrValue::Int(-503)));
    assert_eq!(value(&attrs, "status"), Some(&AttrValue::Int(503)));
    assert_eq!(value(&attrs, "port"), Some(&AttrValue::Int(8080)));
    assert_eq!(
        value(&attrs, "route"),
        Some(&AttrValue::Str("/orders/:id".into()))
    );
}

#[test]
fn doubles_are_canonical() {
    let attrs = sentry_attributes(vec![
        ("zero".to_owned(), AttrValue::Double(-0.0)),
        ("nan".to_owned(), AttrValue::Double(-f64::NAN)),
    ])
    .expect("attributes");
    assert_eq!(value(&attrs, "zero"), Some(&AttrValue::Double(0.0)));
    assert_eq!(value(&attrs, "nan"), Some(&AttrValue::Double(f64::NAN)));
}

#[test]
fn a_long_value_is_cut() {
    let attrs = sentry_attributes(vec![s("query", &"q".repeat(300))]).expect("attributes");
    let AttrValue::Str(cut) = value(&attrs, "query").expect("query") else {
        panic!("a string");
    };
    assert_eq!(cut.len(), 256);
    assert!(cut.ends_with('…'));
}

#[test]
fn attributes_past_their_limits_are_refused() {
    let many: Vec<_> = (0..33).map(|n| s(&format!("k{n:02}"), "v")).collect();
    assert_eq!(
        sentry_attributes(many).expect_err("33").0,
        "33 attributes, at most 32"
    );
    // Dropped attributes do not count.
    let mut kept: Vec<_> = (0..32).map(|n| s(&format!("k{n:02}"), "v")).collect();
    kept.push(s("user.email", "jane@example.com"));
    kept.push(s("sentry.sdk.name", "sentry.python"));
    assert_eq!(sentry_attributes(kept).map(|a| a.as_slice().len()), Ok(32));

    assert_eq!(
        sentry_attributes(vec![s("", "v")]).expect_err("empty").0,
        "attribute key is empty"
    );
    assert_eq!(
        sentry_attributes(vec![s(&"k".repeat(129), "v")])
            .expect_err("long")
            .0,
        "attribute key is 129 bytes, at most 128"
    );
}

#[test]
fn a_key_past_4_kib_is_refused() {
    // 20 values of 256 bytes, each with a 3-byte key, pass 4,096 bytes.
    let big: Vec<_> = (0..20)
        .map(|n| s(&format!("k{n:02}"), &"v".repeat(256)))
        .collect();
    let attrs = sentry_attributes(big).expect("attributes");
    let err = SeriesKey::new("m", Kind::Counter, "", attrs).expect_err("too big");
    assert_eq!(err.0, "series key is 5265 bytes, at most 4096");

    let attrs = sentry_attributes(vec![]).expect("attributes");
    assert_eq!(
        SeriesKey::new("", Kind::Gauge, "", attrs.clone())
            .expect_err("name")
            .0,
        "metric name is empty"
    );
    assert_eq!(
        SeriesKey::new("m", Kind::Gauge, "µs", attrs)
            .expect_err("unit")
            .0,
        "unit must be printable ASCII"
    );
}

#[test]
fn kinds_name_themselves() {
    assert_eq!(Kind::Counter.as_str(), "counter");
    assert_eq!(Kind::Gauge.as_str(), "gauge");
    assert_eq!(Kind::Histogram.as_str(), "histogram");
    let key = SeriesKey::new("m", Kind::Gauge, "", Attrs::default()).expect("key");
    assert_eq!(key.encode(), [1, 1, b'm', 0, 0]);
    assert_eq!((key.name(), key.kind(), key.unit()), ("m", Kind::Gauge, ""));
}

#[test]
fn a_virtual_machine_keeps_its_host_name() {
    for host in ["i-0a1b2c3d4e5f67890", "db-123456.internal"] {
        let attrs = otlp_attributes(vec![s("host.name", host)], vec![]).expect("attributes");
        assert_eq!(
            value(&attrs, "host.name"),
            Some(&AttrValue::Str(host.into()))
        );
    }
}

/// A release or an environment sent as an int, a bool or a double is the
/// same series as its text.
#[test]
fn a_release_and_an_environment_are_strings() {
    let typed = sentry_attributes(vec![
        i("sentry.release", 42),
        ("sentry.environment".to_owned(), AttrValue::Bool(true)),
    ])
    .expect("typed");
    let text = sentry_attributes(vec![
        s("sentry.release", "42"),
        s("sentry.environment", "true"),
    ])
    .expect("text");
    assert_eq!(typed, text);
    let attrs = otlp_attributes(
        vec![("service.version".to_owned(), AttrValue::Double(-0.0))],
        vec![i("release", 1_234_567)],
    )
    .expect("otlp");
    assert_eq!(
        value(&attrs, "release"),
        Some(&AttrValue::Str("1234567".into()))
    );
    let attrs = otlp_attributes(
        vec![("service.version".to_owned(), AttrValue::Double(-0.0))],
        vec![],
    )
    .expect("double");
    assert_eq!(value(&attrs, "release"), Some(&AttrValue::Str("0".into())));
}

/// A double release reads as its text: 1.0 as the int 1 and the string
/// "1" do, the string "1.0" apart, and a huge or tiny one with an
/// exponent rather than hundreds of digits.
#[test]
fn a_double_release_is_its_shortest_text() {
    let release = |d: f64| {
        let attrs = sentry_attributes(vec![("sentry.release".to_owned(), AttrValue::Double(d))])
            .expect("double");
        value(&attrs, "release").cloned()
    };
    let text = |t: &str| Some(AttrValue::Str(t.to_owned()));
    assert_eq!(release(1.0), text("1"));
    assert_eq!(release(1.5), text("1.5"));
    assert_eq!(release(f64::NAN), text("NaN"));
    assert_eq!(release(-0.0), text("0"));
    assert_eq!(release(1e21), text("1e21"));
    assert_eq!(release(1e300), text("1e300"));
    assert_eq!(release(-1.5e-8), text("-1.5e-8"));
    assert_eq!(release(f64::INFINITY), text("inf"));
    assert_eq!(release(1e20), text("100000000000000000000"));
    assert_eq!(release(1e-7), text("0.0000001"));
    let one = sentry_attributes(vec![i("sentry.release", 1)]).expect("int");
    assert_eq!(value(&one, "release"), text("1").as_ref());
    let string = sentry_attributes(vec![s("sentry.release", "1.0")]).expect("string");
    assert_eq!(value(&string, "release"), text("1.0").as_ref());
}

/// 1 MiB of addresses: only the window is masked, and the value is still
/// masked as far as it is kept.
#[test]
fn a_long_value_is_masked_over_its_window() {
    let attrs = sentry_attributes(vec![s("to", &"a@b.c:".repeat(174_762))]).expect("to");
    let AttrValue::Str(cut) = value(&attrs, "to").expect("to") else {
        panic!("a string");
    };
    assert!(cut.starts_with("<email>:<email>:"), "{cut}");
    assert!(!cut.contains("a@b"), "{cut}");
    assert!(cut.len() <= 256);
}

/// A value longer than its window ends in the ellipsis even when it masks
/// short, and a token the window cut through goes, so no part of an
/// address split at the cut shows.
#[test]
fn a_value_read_over_its_window_never_looks_whole() {
    let hex = "0123456789abcdef".repeat(129);
    let long = format!("{hex}/{hex}");
    assert!(long.len() > identity::WINDOW);
    let attrs = sentry_attributes(vec![s("path", &long)]).expect("path");
    let AttrValue::Str(cut) = value(&attrs, "path").expect("path") else {
        panic!("a string");
    };
    assert!(cut.ends_with('…'), "{cut}");
    let split = format!(
        "{} {}/john.smith@example.com",
        "0123456789abcdef".repeat(4),
        "0123456789abcdef".repeat(254)
    );
    assert!(split.len() > identity::WINDOW);
    let attrs = sentry_attributes(vec![s("to", &split)]).expect("to");
    let AttrValue::Str(cut) = value(&attrs, "to").expect("to") else {
        panic!("a string");
    };
    assert!(!cut.contains("john"), "{cut}");
    assert_eq!(cut, "<hex>…");
}

#[test]
fn decode_refuses_bytes_no_key_encodes_to() {
    let attrs = sentry_attributes(vec![
        s("a", "x"),
        s("b", "y"),
        ("c".to_owned(), AttrValue::Bool(true)),
        ("d".to_owned(), AttrValue::Double(1.5)),
    ])
    .expect("attrs");
    let key = SeriesKey::new("m", Kind::Gauge, "", attrs).expect("key");
    let good = key.encode();
    assert_eq!(SeriesKey::decode(&good), Some(key));
    let at = |b: u8| good.iter().rposition(|x| *x == b).expect("in it");
    let mut swapped = good.clone();
    swapped.swap(at(b'a'), at(b'b'));
    assert_eq!(SeriesKey::decode(&swapped), None, "keys out of order");
    let mut twice = good.clone();
    twice[at(b'b')] = b'a';
    assert_eq!(SeriesKey::decode(&twice), None, "a key twice");
    let double = good.len() - 8;
    let mut bool_byte = good.clone();
    bool_byte[double - 4] = 2;
    assert_eq!(SeriesKey::decode(&bool_byte), None, "a bool byte of 2");
    for bits in [(-0.0f64).to_bits(), f64::NAN.to_bits() | 1] {
        let mut d = good.clone();
        d[double..].copy_from_slice(&bits.to_le_bytes());
        assert_eq!(SeriesKey::decode(&d), None, "double bits {bits:x}");
    }
}
