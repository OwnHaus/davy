use super::*;

fn strings(values: &[&str]) -> Vec<String> {
    values.iter().map(|v| (*v).to_owned()).collect()
}

#[test]
fn dimension_parses_the_five_forms() {
    let cases = [
        ("release", Dimension::Release),
        ("environment", Dimension::Environment),
        ("project", Dimension::Project),
        ("service", Dimension::Service),
        (
            "attributes.resource.cloud.region",
            Dimension::Attribute("resource.cloud.region".to_owned()),
        ),
        (
            "attributes.sentry\\.release",
            Dimension::Attribute("sentry.release".to_owned()),
        ),
    ];
    for (text, expected) in cases {
        assert_eq!(Dimension::parse(text), Ok(expected), "{text}");
    }
}

#[test]
fn dimension_prints_as_a_caller_names_it() {
    let printed: Vec<String> = [
        Dimension::Release,
        Dimension::Environment,
        Dimension::Project,
        Dimension::Service,
        Dimension::Attribute("resource.cloud.region".to_owned()),
    ]
    .iter()
    .map(ToString::to_string)
    .collect();
    assert_eq!(
        printed,
        [
            "release",
            "environment",
            "project",
            "service",
            "attributes.resource.cloud.region"
        ]
    );
}

#[test]
fn dimension_refuses_what_is_not_one_of_the_five_forms() {
    let bad = |s: &str| {
        format!(
            "cannot compare by {s:?}: dimension takes release, environment, project, service or attributes.<path>, such as attributes.resource.cloud.region"
        )
    };
    for text in [
        "",
        "Release",
        "name",
        "op",
        "attributes",
        "attributes.",
        "attributes.a..b",
        "attributes.a.",
    ] {
        assert_eq!(Dimension::parse(text), Err(bad(text)), "{text}");
    }
}

#[test]
fn dimension_refuses_an_attribute_path_over_the_span_stats_limits() {
    let parts = format!("attributes.{}", ["a"; 17].join("."));
    let bytes = format!("attributes.{}", "a".repeat(257));
    assert_eq!(
        Dimension::parse(&parts),
        Err("cannot compare by an attribute path of 17 parts and 33 bytes: a path has at most 16 parts and 256 bytes".to_owned())
    );
    assert_eq!(
        Dimension::parse(&bytes),
        Err("cannot compare by an attribute path of 1 parts and 257 bytes: a path has at most 16 parts and 256 bytes".to_owned())
    );
    assert_eq!(
        Dimension::parse(&format!("attributes.{}", "é".repeat(129))),
        Err("cannot compare by an attribute path of 1 parts and 258 bytes: a path has at most 16 parts and 256 bytes".to_owned())
    );
    let most = format!("attributes.{}", ["a"; 16].join("."));
    assert!(Dimension::parse(&most).is_ok());
    assert!(Dimension::parse(&format!("attributes.{}", "a".repeat(256))).is_ok());
}

#[test]
fn dimension_refuses_a_path_a_span_query_cannot_name() {
    let refusal = |c: char| {
        format!(
            "cannot compare by an attribute path holding {c:?}: a span query takes none of + ^ ` : {{ }} \" ' [ ] ( ) ! \\ * or a space in a field name"
        )
    };
    for c in PATH_REFUSED {
        assert_eq!(
            Dimension::parse(&format!("attributes.http.ro{c}ute")),
            Err(refusal(*c)),
            "{c:?}"
        );
    }
    assert_eq!(Dimension::parse("attributes.a\\b"), Err(refusal('\\')));
    for path in ["http.route", "k8s.pod-name", "a/b@c#d", "região"] {
        assert_eq!(
            Dimension::parse(&format!("attributes.{path}")),
            Ok(Dimension::Attribute(path.to_owned())),
            "{path:?}"
        );
    }
}

/// The field `query` names, when tantivy's grammar reads it as one term.
fn field_of(query: &str) -> Option<String> {
    use tantivy::query_grammar::{UserInputAst, UserInputLeaf, parse_query};
    match parse_query(query) {
        Ok(UserInputAst::Leaf(leaf)) => match *leaf {
            UserInputLeaf::Literal(l) => l.field_name,
            _ => None,
        },
        _ => None,
    }
}

#[test]
fn dimension_refuses_a_control_character_and_names_it_escaped() {
    for c in ['\t', '\n', '\x1b', '\x7f', '\u{85}'] {
        let refused = Dimension::parse(&format!("attributes.a{c}cb")).unwrap_err();
        assert_eq!(
            refused,
            format!(
                "cannot compare by an attribute path holding {c:?}: a path holds no control character"
            )
        );
        assert!(!refused.contains(c), "{refused:?}");
    }
    // Every refusal that names the dimension gets it from a parsed one.
    let refused = Question::parse("attributes.a\x1bcb", None, None).unwrap_err();
    assert!(
        refused.ends_with("a path holds no control character"),
        "{refused}"
    );
}

#[test]
fn dimension_takes_a_path_exactly_when_a_span_query_takes_it_as_a_field() {
    let mut chars: Vec<char> = (0..128_u8).map(char::from).collect();
    chars.extend(['é', '日', '\u{a0}', '\u{2028}', '\u{3000}', '\u{feff}']);
    for c in chars {
        let field = format!("attributes.a{c}b");
        let queried = field_of(&format!("{field}:\"x\"")).as_deref() == Some(field.as_str());
        // The grammar keeps a backslash before a letter, but before `:` it
        // escapes it, so a path that ends in one could not be written. A
        // control character is refused though the grammar takes some.
        let taken = queried && c != '\\' && !c.is_control();
        assert_eq!(Dimension::parse(&field).is_ok(), taken, "{c:?}");
    }
}

#[test]
fn only_release_environment_and_project_have_sessions() {
    let has: Vec<bool> = [
        "release",
        "environment",
        "project",
        "service",
        "attributes.a",
    ]
    .iter()
    .map(|d| Dimension::parse(d).unwrap().has_sessions())
    .collect();
    assert_eq!(has, [true, true, true, false, false]);
}

#[test]
fn cohorts_keep_2_to_6_values_in_the_order_given() {
    let two = Cohorts::parse(&Dimension::Release, strings(&["1.5.0", "1.4.2"])).unwrap();
    assert_eq!(two.values(), ["1.5.0", "1.4.2"]);
    let six = strings(&["a", "b", "c", "d", "e", "f"]);
    assert_eq!(
        Cohorts::parse(&Dimension::Service, six.clone())
            .unwrap()
            .values(),
        six
    );
}

#[test]
fn cohorts_refuse_fewer_than_2_or_more_than_6_values() {
    let cases: [(&[&str], &str); 3] = [
        (&[], "compare_cohorts takes 2 to 6 values and got 0"),
        (&["1.5.0"], "compare_cohorts takes 2 to 6 values and got 1"),
        (
            &["a", "b", "c", "d", "e", "f", "g"],
            "compare_cohorts takes 2 to 6 values and got 7",
        ),
    ];
    for (values, refusal) in cases {
        assert_eq!(
            Cohorts::parse(&Dimension::Release, strings(values)),
            Err(refusal.to_owned())
        );
    }
}

#[test]
fn cohorts_refuse_a_value_given_twice_byte_for_byte() {
    assert_eq!(
        Cohorts::parse(&Dimension::Release, strings(&["1.5.0", "1.4.2", "1.5.0"])),
        Err("the value \"1.5.0\" is given twice".to_owned())
    );
    let cased = strings(&["Production", "production", "production "]);
    assert!(Cohorts::parse(&Dimension::Environment, cased).is_ok());
}

#[test]
fn cohorts_refuse_an_empty_value() {
    assert_eq!(
        Cohorts::parse(&Dimension::Release, strings(&["1.5.0", ""])),
        Err("a value has at least 1 character, and one is empty".to_owned())
    );
}

#[test]
fn cohorts_refuse_a_value_longer_than_its_dimension_takes() {
    let cases = [
        (
            Dimension::Release,
            "é".repeat(214),
            "a release has at most 200 characters, and this one has 214",
        ),
        (
            Dimension::Environment,
            "e".repeat(65),
            "an environment has at most 64 characters, and this one has 65",
        ),
        (
            Dimension::Project,
            "p".repeat(1_001),
            "a project's slug has at most 1000 characters, and this one has 1001",
        ),
        (
            Dimension::Service,
            "s".repeat(201),
            "a service has at most 200 characters, and this one has 201",
        ),
        (
            Dimension::Attribute("resource.cloud.region".to_owned()),
            "é".repeat(201),
            "an attribute value has at most 200 characters, and this one has 201",
        ),
    ];
    for (dimension, long, refusal) in cases {
        assert_eq!(
            Cohorts::parse(&dimension, vec!["a".to_owned(), long]),
            Err(refusal.to_owned()),
            "{dimension}"
        );
    }
}

#[test]
fn cohorts_take_a_value_of_the_longest_length_in_characters() {
    let cases = [
        (Dimension::Release, "é".repeat(200)),
        (Dimension::Environment, "é".repeat(64)),
        (Dimension::Project, "é".repeat(1_000)),
        (Dimension::Service, "é".repeat(200)),
        (Dimension::Attribute("a".to_owned()), "é".repeat(200)),
    ];
    for (dimension, longest) in cases {
        assert!(
            Cohorts::parse(&dimension, vec!["a".to_owned(), longest]).is_ok(),
            "{dimension}"
        );
    }
}

#[test]
fn question_without_values_compares_the_newest_releases() {
    let q = Question::parse("release", Some("shop".to_owned()), None).unwrap();
    assert_eq!(
        (q.dimension(), q.project(), q.cohorts()),
        (&Dimension::Release, Some("shop"), None)
    );
}

#[test]
fn question_of_projects_takes_slugs_as_values_and_no_project() {
    let q = Question::parse("project", None, Some(strings(&["shop", "billing"]))).unwrap();
    assert_eq!(q.project(), None);
    assert_eq!(
        q.cohorts().map(Cohorts::values),
        Some(&strings(&["shop", "billing"])[..])
    );
}

#[test]
fn question_refuses_a_missing_or_extra_project_and_missing_values() {
    let shop = || Some("shop".to_owned());
    let two = || Some(strings(&["a", "b"]));
    let cases = [
        (
            Question::parse("release", None, two()),
            "project is required for the dimension release: give the project's slug, or compare projects with dimension project",
        ),
        (
            Question::parse("attributes.resource.cloud.region", None, two()),
            "project is required for the dimension attributes.resource.cloud.region: give the project's slug, or compare projects with dimension project",
        ),
        (
            Question::parse("project", shop(), two()),
            "the dimension project takes the projects as values, so leave project out",
        ),
        (
            Question::parse("environment", shop(), None),
            "compare_cohorts takes 2 to 6 values for the dimension environment: only release may leave them out, and release_health and span_stats list the values to compare",
        ),
        (
            Question::parse("project", None, None),
            "compare_cohorts takes 2 to 6 values for the dimension project: only release may leave them out, and release_health and span_stats list the values to compare",
        ),
        (
            Question::parse("region", shop(), two()),
            "cannot compare by \"region\": dimension takes release, environment, project, service or attributes.<path>, such as attributes.resource.cloud.region",
        ),
        (
            Question::parse("service", shop(), Some(strings(&["api"]))),
            "compare_cohorts takes 2 to 6 values and got 1",
        ),
    ];
    for (got, refusal) in cases {
        assert_eq!(got, Err(refusal.to_owned()));
    }
}
