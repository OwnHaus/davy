use super::*;
use crate::scrub::{EMAIL, SENSITIVE};
use crate::traces::{SpanKind, SpanSource, SpanStatus};

fn span(attributes: Vec<(&str, AttrValue)>) -> Span {
    Span {
        project_id: 1,
        trace_id: [1; 16],
        span_id: [2; 8],
        parent_span_id: None,
        end: 1,
        duration: 1,
        name: "mail to me@example.org".into(),
        op: Some("http.server".into()),
        service: Some("shop at 203.0.113.9".into()),
        kind: SpanKind::Server,
        status: SpanStatus::Ok,
        segment: true,
        source: SpanSource::SpanV2,
        attributes: attributes
            .into_iter()
            .map(|(k, v)| (k.to_owned(), v))
            .collect(),
        resource: None,
    }
}

fn get<'a>(span: &'a Span, key: &str) -> &'a AttrValue {
    &span.attributes.iter().find(|(k, _)| k == key).unwrap().1
}

fn text(s: &str) -> AttrValue {
    AttrValue::Str(s.to_owned())
}

/// Every rule on: e-mail addresses and personal fields are off by default.
fn all() -> Policy {
    Policy {
        email: true,
        personal: true,
        ..Policy::default()
    }
}

#[test]
fn scrubs_names_services_and_attributes_by_key_and_pattern() {
    let mut spans = [span(vec![
        ("user.email", text("me@example.org")),
        ("user.id", text("42")),
        ("user.geo.city", text("Brno")),
        ("client.address", text("203.0.113.9")),
        ("user_agent.original", text("curl/8")),
        ("http.request.header.authorization", text("Bearer abc")),
        ("db.statement", text("select 1 where password='hidden'")),
        (
            "tags",
            AttrValue::Array(vec![text("me@example.org"), text("ok")]),
        ),
        ("order.card", AttrValue::Int(4_242_424_242_424_242)),
        ("http.status_code", AttrValue::Int(200)),
        ("sentry.release", text("shop@1.2.3")),
        ("me@example.org", AttrValue::Bool(true)),
    ])];
    all().spans(&mut spans, &mut Meter::unmetered());
    let span = &spans[0];
    assert_eq!(span.name, "mail to [Filtered: email]");
    assert_eq!(span.service.as_deref(), Some("shop at [Filtered: ip]"));
    assert_eq!(span.op.as_deref(), Some("http.server"));
    assert_eq!(get(span, "user.email"), &text(EMAIL));
    assert_eq!(get(span, "user.id"), &text(PERSONAL));
    assert_eq!(get(span, "user.geo.city"), &text("Brno"));
    assert_eq!(get(span, "client.address"), &text(PERSONAL));
    assert_eq!(get(span, "user_agent.original"), &text(PERSONAL));
    assert_eq!(
        get(span, "http.request.header.authorization"),
        &text(SENSITIVE)
    );
    let AttrValue::Str(statement) = get(span, "db.statement") else {
        panic!("not a string")
    };
    assert!(!statement.contains("hidden"), "{statement}");
    assert_eq!(
        get(span, "tags"),
        &AttrValue::Array(vec![text(EMAIL), text("ok")])
    );
    assert_eq!(get(span, "order.card"), &text(CARD));
    assert_eq!(get(span, "http.status_code"), &AttrValue::Int(200));
    assert_eq!(get(span, "sentry.release"), &text("shop@1.2.3"));
    assert_eq!(get(span, EMAIL), &AttrValue::Bool(true));
}

#[test]
fn personal_off_keeps_ids_and_clients_and_renames_count_up() {
    let policy = Policy {
        personal: false,
        ..all()
    };
    let mut spans = [span(vec![
        ("user.id", text("42")),
        ("client.address", text("example.org")),
        ("a@example.org", AttrValue::Int(1)),
        ("b@example.org", AttrValue::Int(2)),
    ])];
    policy.spans(&mut spans, &mut Meter::unmetered());
    let span = &spans[0];
    assert_eq!(get(span, "user.id"), &text("42"));
    assert_eq!(get(span, "client.address"), &text("example.org"));
    assert_eq!(get(span, EMAIL), &AttrValue::Int(1));
    assert_eq!(get(span, &format!("{EMAIL} 2")), &AttrValue::Int(2));
}

#[test]
fn resource_attributes_are_scrubbed_as_a_span_s() {
    let policy = all();
    let mut value = text("me@example.org");
    policy.unmetered("resource.user.email", &mut value);
    assert_eq!(value, text(EMAIL));
    let mut value = text("hidden");
    policy.unmetered("resource.api_key", &mut value);
    assert_eq!(value, text(SENSITIVE));
    let mut value = text("shop");
    policy.unmetered("resource.service.name", &mut value);
    assert_eq!(value, text("shop"));
}

#[test]
fn a_refused_payment_stops_the_scrub() {
    let mut spans = [span(vec![("user.email", text("x"))])];
    let mut pay = |_: usize| false;
    let mut meter = Meter::new(&mut pay);
    all().spans(&mut spans, &mut meter);
    assert!(meter.refused());
}

#[test]
fn ops_enduser_and_older_client_keys_are_scrubbed() {
    let mut one = span(vec![
        ("enduser.id", text("42")),
        ("enduser.pseudo.id", text("p-1")),
        ("user.hash", text("ab12")),
        ("user.roles", AttrValue::Array(vec![text("admin")])),
        ("http.user_agent", text("curl/8")),
        ("http.client_ip", text("example.org")),
    ]);
    one.op = Some("db from 203.0.113.9".into());
    let mut spans = [one];
    all().spans(&mut spans, &mut Meter::unmetered());
    let span = &spans[0];
    assert_eq!(span.op.as_deref(), Some("db from [Filtered: ip]"));
    assert_eq!(get(span, "enduser.id"), &text(PERSONAL));
    assert_eq!(get(span, "http.user_agent"), &text(PERSONAL));
    assert_eq!(get(span, "http.client_ip"), &text(PERSONAL));
    // Pseudonyms and roles, which the conventions give for these, stay.
    assert_eq!(get(span, "enduser.pseudo.id"), &text("p-1"));
    assert_eq!(get(span, "user.hash"), &text("ab12"));
    assert_eq!(
        get(span, "user.roles"),
        &AttrValue::Array(vec![text("admin")])
    );
}
