use super::of_stored;
use serde_json::{Value, json};
use std::borrow::Cow;
use tantivy::{
    Index, IndexWriter, TantivyDocument, Term,
    collector::Count,
    query::TermQuery,
    schema::{FAST, IndexRecordOption, OwnedValue, STRING, Schema},
};

/// [`super::release`] of the object `v`.
fn release(v: &Value) -> Option<Cow<'_, str>> {
    super::release(v.as_object().unwrap())
}

/// [`super::environment`] of the object `v`.
fn environment(v: &Value) -> Option<Cow<'_, str>> {
    super::environment(v.as_object().unwrap())
}

#[test]
fn a_value_is_the_text_span_stats_groups_it_by() {
    let cases: [(&str, Value, Option<&str>); 10] = [
        (
            "a string",
            json!({"sentry.release": "shop@1.5.0"}),
            Some("shop@1.5.0"),
        ),
        ("a whole number", json!({"sentry.release": 42}), Some("42")),
        ("a fraction", json!({"sentry.release": 1.5}), Some("1.5")),
        ("a bool", json!({"sentry.release": true}), Some("true")),
        (
            "an array",
            json!({"sentry.release": ["a", 1]}),
            Some(r#"["a",1]"#),
        ),
        ("a null", json!({"sentry.release": null}), None),
        ("an absent key", json!({"other": "x"}), None),
        ("the empty string", json!({"sentry.release": ""}), Some("")),
        (
            "spaces kept",
            json!({"sentry.release": " 1.5.0 "}),
            Some(" 1.5.0 "),
        ),
        (
            "case kept",
            json!({"sentry.release": "Shop@1.5.0"}),
            Some("Shop@1.5.0"),
        ),
    ];
    for (case, attributes, want) in cases {
        assert_eq!(release(&attributes).as_deref(), want, "{case}");
    }
}

#[test]
fn a_resource_attribute_is_not_the_span_s_own() {
    let only = json!({"resource.sentry.release": "r@1", "resource.sentry.environment": "r"});
    assert_eq!(release(&only), None);
    assert_eq!(environment(&only), None);
    let both = json!({
        "sentry.release": "s@2",
        "resource.sentry.release": "r@1",
        "sentry.environment": "prod",
        "resource.sentry.environment": "r",
    });
    assert_eq!(release(&both).as_deref(), Some("s@2"));
    assert_eq!(environment(&both).as_deref(), Some("prod"));
}

#[test]
fn the_environment_is_read_from_its_own_key() {
    let attributes = json!({"sentry.release": "shop@1", "sentry.environment": "production"});
    assert_eq!(environment(&attributes).as_deref(), Some("production"));
    assert_eq!(
        environment(&json!({"sentry.environment": 7})).as_deref(),
        Some("7")
    );
    assert_eq!(environment(&json!({"sentry.release": "shop@1"})), None);
}

#[test]
fn a_long_value_is_cut_to_200_characters_on_a_character_boundary() {
    let long = "版".repeat(214);
    let attributes = json!({"sentry.release": long, "sentry.environment": long});
    let want = "版".repeat(200);
    assert_eq!(release(&attributes).as_deref(), Some(want.as_str()));
    assert_eq!(environment(&attributes).as_deref(), Some(want.as_str()));
    let array = json!({"sentry.release": ["版".repeat(214)]});
    let cut = release(&array).unwrap();
    assert_eq!(cut.chars().count(), 200);
    assert!(cut.starts_with("[\"版"));
}

#[test]
fn the_empty_string_is_indexed_and_found_as_the_empty_term() {
    let mut b = Schema::builder();
    let field = b.add_text_field("release", STRING | FAST);
    let index = Index::create_in_ram(b.build());
    let mut writer: IndexWriter = index.writer_with_num_threads(1, 15_000_000).unwrap();
    for value in ["", "1.5.0", ""] {
        let mut doc = TantivyDocument::default();
        doc.add_text(field, value);
        writer.add_document(doc).unwrap();
    }
    writer.commit().unwrap();
    let searcher = index.reader().unwrap().searcher();
    let count = |text: &str| {
        let term = Term::from_field_text(field, text);
        let query = TermQuery::new(term, IndexRecordOption::Basic);
        searcher.search(&query, &Count).unwrap()
    };
    assert_eq!(count(""), 2);
    assert_eq!(count("1.5.0"), 1);
    assert_eq!(count("1.5"), 0);
}

#[test]
fn a_value_the_writer_holds_reads_as_its_stored_attribute_does() {
    let long = "版".repeat(214);
    let values = [
        OwnedValue::Str("shop@1.5.0".to_owned()),
        OwnedValue::Str(long.clone()),
        OwnedValue::Str(String::new()),
        OwnedValue::I64(42),
        OwnedValue::U64(u64::MAX),
        OwnedValue::F64(1.5),
        OwnedValue::Bool(true),
        OwnedValue::Array(vec![OwnedValue::Str(long), OwnedValue::I64(1)]),
        OwnedValue::Null,
    ];
    for v in values {
        let attributes = json!({"sentry.release": serde_json::to_value(&v).unwrap()});
        assert_eq!(of_stored(&v), release(&attributes), "{v:?}");
    }
}
