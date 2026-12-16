use super::{super::stats::By, analyzer, phrase, projects, tree};
use crate::logs::store::{aggregate::Key, text_query::grammar};

fn texts(values: &[&str]) -> Vec<Key> {
    values.iter().map(|v| Key::Text((*v).into())).collect()
}

fn release() -> By {
    By::Attribute("sentry.release".into())
}

#[test]
fn a_tree_has_a_quoted_term_per_value_and_no_value_is_syntax() {
    // The last value is one phrase, quote and all, not a term of its own.
    let t = tree(&release(), &texts(&["1.5", "1.5.0", "a\" OR name:*"])).unwrap();
    assert_eq!(
        format!("{t:?}"),
        r#"(?"attributes.sentry.release":"1.5" ?"attributes.sentry.release":"1.5.0" ?"attributes.sentry.release":"a" OR name:*")"#
    );
}

#[test]
fn only_an_attribute_with_values_has_a_tree() {
    assert_eq!(tree(&By::Service, &texts(&["api"])), None);
    assert_eq!(tree(&By::Project, &[Key::Num(1)]), None);
    assert_eq!(tree(&release(), &[]), None);
    assert_eq!(tree(&release(), &[Key::Num(1)]), None);
}

#[test]
fn a_value_without_a_word_the_index_keeps_reads_every_span() {
    let hash = "0123456789abcdef0123456789abcdef01234567";
    for v in ["--", hash] {
        assert_eq!(tree(&release(), &texts(&["1.5", v])), None, "{v}");
    }
    assert!(tree(&release(), &texts(&["0123456"])).is_some());
}

#[test]
fn an_array_reads_every_span() {
    for v in [r#"["a","b"]"#, "[200]", "[true,false]"] {
        assert_eq!(tree(&release(), &texts(&["1.5", v])), None, "{v}");
    }
    assert!(tree(&release(), &texts(&["a [b]"])).is_some());
}

#[test]
fn a_value_as_long_as_the_cut_leaves_its_last_word_out() {
    let head = "a ".repeat(98);
    let (whole, cut) = (format!("{head}tai"), format!("{head}tail"));
    assert_eq!((whole.chars().count(), cut.chars().count()), (199, 200));
    let words = &mut analyzer().unwrap();
    assert_eq!(phrase(&whole, words), Some(whole.as_str()));
    assert_eq!(phrase(&cut, words), Some(head.as_str()));
    assert_eq!(phrase(&"x".repeat(200), words), None);
}

#[test]
fn a_tree_is_the_one_the_grammar_reads_from_the_text_of_its_values() {
    let text = r#"attributes.sentry.release:"1.5" OR attributes.sentry.release:"shop 1.5.0""#;
    assert_eq!(
        tree(&release(), &texts(&["1.5", "shop 1.5.0"])),
        Some(grammar(text).unwrap())
    );
}

#[test]
fn projects_are_the_values_of_a_project_read() {
    assert_eq!(projects(&By::Project, &[Key::Num(2), Key::Num(5)]), [2, 5]);
    assert_eq!(projects(&release(), &[Key::Num(2)]), Vec::<u64>::new());
}
