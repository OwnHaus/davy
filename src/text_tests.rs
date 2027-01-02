use super::{invisible, json, printable, size};

#[test]
fn control_characters_and_marks_that_reorder_text_are_replaced() {
    let s = "a\u{202E}b\u{1b}c\u{9b}d\u{2066}e\u{200F}f\u{061C}g";
    assert_eq!(printable(s, '?'), "a?b?c?d?e?f?g");
    assert_eq!(printable("plain é", '?'), "plain é");
}

#[test]
fn a_line_or_paragraph_separator_is_replaced_as_a_newline_is() {
    assert_eq!(printable("a\u{2028}b\u{2029}c\nd", ' '), "a b c d");
}

#[test]
fn sizes_read_in_three_digits_and_powers_of_1000() {
    let cases = [
        (0, "0 B"),
        (999, "999 B"),
        (1000, "1.0 KB"),
        (1234, "1.2 KB"),
        (99_949, "99.9 KB"),
        (99_950, "100 KB"),
        (999_499, "999 KB"),
        (999_500, "1.0 MB"),
        (999_950, "1.0 MB"),
        (56_000_000, "56.0 MB"),
        (1_500_000_000_000, "1.5 TB"),
        (u64::MAX, "18447 PB"),
    ];
    for (bytes, shown) in cases {
        assert_eq!(size(bytes), shown, "{bytes}");
    }
}

#[test]
fn json_escapes_c1_controls_and_marks_and_reads_back_the_same() {
    let title = "a\u{9b}2J\u{202E}b\u{1b}c\u{7f}d\u{2066}é";
    let value = serde_json::json!({ "title": title, "n": [1, 2] });
    let line = json(&value, false).unwrap();
    assert_eq!(
        line,
        r#"{"n":[1,2],"title":"a\u009b2J\u202eb\u001bc\u007fd\u2066é"}"#
    );
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&line).unwrap(),
        value
    );
    assert_eq!(
        json(&value, true).unwrap(),
        "{\n  \"n\": [\n    1,\n    2\n  ],\n  \"title\": \"a\\u009b2J\\u202eb\\u001bc\\u007fd\\u2066é\"\n}"
    );
}

#[test]
fn blank_letters_and_spaces_of_other_widths_are_invisible() {
    for c in [
        '\u{115F}', '\u{1160}', '\u{2000}', '\u{2005}', '\u{200A}', '\u{2800}', '\u{3164}',
        '\u{FFA0}', '\u{00A0}', '\u{200B}', '\u{202E}', '\n',
    ] {
        assert!(invisible(c), "U+{:04X}", u32::from(c));
    }
    for c in [
        ' ', 'a', 'é', '\u{1100}', '\u{2801}', '\u{3131}', '\u{0915}', '\u{FFA1}',
    ] {
        assert!(!invisible(c), "U+{:04X}", u32::from(c));
    }
}

#[test]
fn json_escapes_line_separators_and_invisible_marks_and_reads_back_the_same() {
    let title = "a\u{2028}b\u{2029}c\u{200B}d\u{200C}e\u{200D}f\u{2060}g\u{FEFF}h\u{E0000}i\u{E0041}j\u{E007F}k";
    let value = serde_json::json!({ "title": title });
    let line = json(&value, false).unwrap();
    assert_eq!(
        line,
        r#"{"title":"a\u2028b\u2029c\u200bd\u200ce\u200df\u2060g\ufeffh\udb40\udc00i\udb40\udc41j\udb40\udc7fk"}"#
    );
    assert!(line.is_ascii(), "{line}");
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&line).unwrap(),
        value
    );
}

#[test]
fn json_leaves_characters_next_to_the_escaped_ones_as_they_are() {
    let title = "\u{200A}\u{2010}\u{2027}\u{202F}\u{205F}\u{2061}\u{FEFE}\u{FF00}\u{DFFFF}\u{E0080}👨\u{200D}👩";
    let line = json(&serde_json::json!(title), false).unwrap();
    assert_eq!(
        line,
        "\"\u{200A}\u{2010}\u{2027}\u{202F}\u{205F}\u{2061}\u{FEFE}\u{FF00}\u{DFFFF}\u{E0080}👨\\u200d👩\""
    );
}
