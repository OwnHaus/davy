//! Scrubbing a series' attributes: their keys, the values the identity
//! rule keeps as sent, and the bytes scrubbing reads.

use super::*;

fn s(key: &str, value: &str) -> (String, AttrValue) {
    (key.to_owned(), AttrValue::Str(value.to_owned()))
}

fn pairs(attrs: &Attrs) -> Vec<(&str, String)> {
    attrs
        .as_slice()
        .iter()
        .map(|(k, v)| {
            let v = match v {
                AttrValue::Str(s) => s.clone(),
                other => format!("{other:?}"),
            };
            (k.as_str(), v)
        })
        .collect()
}

#[test]
fn a_huge_value_is_cut_before_it_is_scrubbed() {
    let policy = Policy::default();
    let huge = format!("{} password=hunter2", "a".repeat(1 << 20));
    let (AttrValue::Str(out), true) = scrubbed(Some(&policy), "note", AttrValue::Str(huge)) else {
        panic!("a string stays a string, and a long one");
    };
    assert_eq!(out.len(), HEAD);
    assert!(out.bytes().all(|b| b == b'a'));

    // A release is cut too, though it is scrubbed as a structural field.
    let huge = "7".repeat(1 << 20);
    let (AttrValue::Str(out), true) = scrubbed(Some(&policy), "release", AttrValue::Str(huge))
    else {
        panic!("a string stays a string, and a long one");
    };
    assert_eq!(out.len(), HEAD);

    // The head ends on a character boundary and still reads as past the
    // window, so masking sees the value as a long one.
    let huge = "é".repeat(1 << 19);
    let cut = head(&huge);
    assert!(cut.len() > identity::WINDOW && cut.len() <= HEAD);
}

#[test]
fn keys_holding_a_secret_or_an_address_are_renamed() {
    let policy = Policy {
        email: true,
        ..Policy::default()
    };
    let attrs = sentry_scrubbed(
        vec![
            s("ghp_0123456789abcdefghijABCDEFGHIJ012345", "1"),
            s("jane@example.com", "2"),
            s("john@example.com", "3"),
            s("route", "/cart"),
        ],
        Some(&policy),
    )
    .expect("attributes");
    assert_eq!(
        pairs(&attrs),
        [
            ("[Filtered: credential]", "1".to_owned()),
            ("[Filtered: email]", "2".to_owned()),
            ("[Filtered: email] 2", "3".to_owned()),
            ("route", "/cart".to_owned()),
        ]
    );

    // The same attributes in another order make the same key.
    let again = sentry_scrubbed(
        vec![
            s("route", "/cart"),
            s("john@example.com", "3"),
            s("jane@example.com", "2"),
            s("ghp_0123456789abcdefghijABCDEFGHIJ012345", "1"),
        ],
        Some(&policy),
    )
    .expect("attributes");
    assert_eq!(pairs(&again), pairs(&attrs));

    // Without the email class an address stays a key; without a policy
    // nothing is renamed.
    let attrs = sentry_scrubbed(vec![s("jane@example.com", "2")], Some(&Policy::default()))
        .expect("attributes");
    assert_eq!(pairs(&attrs), [("jane@example.com", "2".to_owned())]);
    let attrs = sentry_attributes(vec![s("ghp_0123456789abcdefghijABCDEFGHIJ012345", "1")])
        .expect("attributes");
    assert_eq!(
        pairs(&attrs),
        [("ghp_0123456789abcdefghijABCDEFGHIJ012345", "1".to_owned())]
    );
}

#[test]
fn an_exempt_value_is_scrubbed_of_secrets_only() {
    let policy = Policy {
        email: true,
        ..Policy::default()
    };
    let token = "ghp_0123456789abcdefghijABCDEFGHIJ012345";
    let attrs = otlp_scrubbed(
        vec![
            s("service.version", &format!("build {token}")),
            s("host.name", "https://deploy:hunter2@db.internal"),
        ],
        vec![s("environment", "prod password=hunter2")],
        Some(&policy),
    )
    .expect("attributes");
    assert_eq!(
        pairs(&attrs),
        [
            (
                "environment",
                "prod password=[Filtered: sensitive]".to_owned()
            ),
            ("host.name", "[Filtered: credential]db.internal".to_owned()),
            ("release", "build [Filtered: credential]".to_owned()),
        ]
    );

    // An operator's extra key names an exempt key too.
    let policy = Policy {
        extra_keys: ["hostname".to_owned()].into(),
        ..Policy::default()
    };
    let attrs =
        otlp_scrubbed(vec![s("host.name", "web-1")], vec![], Some(&policy)).expect("attributes");
    assert_eq!(
        pairs(&attrs),
        [("host.name", "[Filtered: sensitive]".to_owned())]
    );
}

#[test]
fn releases_versions_and_hosts_stay_as_sent_under_every_class() {
    let policy = Policy {
        keys: true,
        credentials: true,
        cards: true,
        email: true,
        personal: true,
        ip: true,
        extra_keys: std::collections::HashSet::new(),
    };
    let sent = [
        ("release", "3f9c2a7b5e1d4c08a1b2c3d4e5f6a7b8c9d0e1f2"),
        ("release", "1.2.3"),
        ("release", "shop@1.2.3"),
        ("release", "4111111111111111"),
        ("environment", "20261225"),
        ("environment", "10.1.2.3"),
        ("service.version", "9f86d081884c7d65aa"),
        ("host.name", "i-0a1b2c3d4e5f67890"),
        ("host.name", "db-123456.internal"),
        ("host.name", "sk-prod-database-01"),
        ("host.name", "sk-prod-eu-central-1a"),
        ("host.name", "node-sk-west-node-pool-17"),
        ("release", "auth-service:1.4.2"),
        ("release", "registry.example/team/auth-service:1.4.2"),
        ("service.version", "auth:9f86d08"),
        ("release", "session:abc123"),
        ("environment", "secret-santa:prod"),
    ];
    for (key, value) in sent {
        let attrs = sentry_scrubbed(vec![s(key, value)], Some(&policy)).expect("attributes");
        assert_eq!(pairs(&attrs), [(key, value.to_owned())], "{key}={value}");
    }

    // What no release or host looks like is still scrubbed.
    let scrubbed = [
        ("release", "auth=s3cret", "auth=[Filtered: sensitive]"),
        (
            "host.name",
            "https://deploy:hunter2@db.internal",
            "[Filtered: credential]db.internal",
        ),
        ("release", "Bearer abc.def", "[Filtered: credential]"),
        (
            "release",
            "sk-proj-0123456789abcdefghij",
            "[Filtered: credential]",
        ),
        (
            "host.name",
            "ghp_0123456789abcdefghijABCDEFGHIJ012345",
            "[Filtered: credential]",
        ),
    ];
    for (key, value, out) in scrubbed {
        let attrs = sentry_scrubbed(vec![s(key, value)], Some(&policy)).expect("attributes");
        assert_eq!(pairs(&attrs), [(key, out.to_owned())], "{key}={value}");
    }

    // An operator's extra key is a secret in either form.
    let policy = Policy {
        extra_keys: ["build".to_owned()].into(),
        ..policy
    };
    let attrs = sentry_scrubbed(vec![s("release", "build:42")], Some(&policy)).expect("attributes");
    assert_eq!(
        pairs(&attrs),
        [("release", "build=[Filtered: sensitive]".to_owned())]
    );
}

/// A value past the window whose head scrubbing shrinks below the limit
/// still ends as a cut one: the token split at the cut goes, and the
/// ellipsis shows, for an exempt key too.
#[test]
fn a_cut_value_scrubbing_shrinks_still_ends_cut() {
    let policy = Policy::default();
    // The head of 4100 bytes ends inside the address.
    let email = format!(
        "password={}; user alice.smith@example.com",
        "x".repeat(4069)
    );
    // It ends inside a second credential, too short to be scrubbed.
    let token = format!(
        "Bearer {} then glpat-Xq7vRk2LmNpQrStUvWxYz",
        "a".repeat(4071)
    );
    for (value, out) in [
        (&email, "password=[Filtered: sensitive]; user…"),
        (&token, "[Filtered: credential] then…"),
    ] {
        assert!(value.len() > identity::WINDOW);
        for key in ["note", "release"] {
            let attrs = sentry_scrubbed(vec![s(key, value)], Some(&policy)).expect("attributes");
            assert_eq!(pairs(&attrs), [(key, out.to_owned())], "{key}");
        }
    }
}
