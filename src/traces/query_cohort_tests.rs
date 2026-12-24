use super::{super::stats::By, analyzer, cohort, phrase, projects, terms, tree};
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

#[test]
fn a_release_or_environment_cohort_is_a_set_of_its_whole_values() {
    // A hash and an array have no tree, the set finds them by term.
    let hash = "0123456789abcdef0123456789abcdef01234567";
    let values = texts(&["1.5", hash, r#"["a",1]"#, "a b"]);
    let text = format!(r#"release: IN ["1.5" {hash} "[\"a\",1]" "a b"]"#);
    assert_eq!(terms(&By::Release, &values), Some(grammar(&text).unwrap()));
    let text = r#"environment: IN ["prod"]"#;
    let environment = cohort(&By::Environment, &texts(&["prod"]));
    assert_eq!(environment.tree, Some(grammar(text).unwrap()));
    let set = cohort(&By::Release, &values);
    assert_eq!(set.tree, terms(&By::Release, &values));
    // The attribute's path keeps the tree of its words.
    let words = cohort(&release(), &texts(&["1.5"])).tree;
    assert_eq!(words, tree(&release(), &texts(&["1.5"])));
}

#[test]
fn only_release_and_environment_with_values_have_a_set() {
    assert_eq!(terms(&release(), &texts(&["1.5"])), None);
    assert_eq!(terms(&By::Service, &texts(&["api"])), None);
    assert_eq!(terms(&By::Release, &[]), None);
    assert_eq!(terms(&By::Release, &[Key::Num(1)]), None);
}

#[test]
fn a_set_cuts_a_long_value_to_200_characters_as_the_writer_does() {
    let long = "é".repeat(214);
    let set = terms(&By::Release, &texts(&[&long])).unwrap();
    let cut = "é".repeat(200);
    let text = format!(r#"release: IN ["{cut}"]"#);
    assert_eq!(set, grammar(&text).unwrap());
}
