use super::*;
use crate::status::{fixture, json::base};
use url::Url;

#[test]
fn the_feed_is_the_fixture() {
    let v = fixture::small(Some("status.acme.com"));
    let b = base(v.host.as_deref(), &v.slug, None).unwrap();
    assert_eq!(feed(&v, &b).unwrap(), include_str!("fixtures/feed.atom"));
}

#[test]
fn a_feed_without_entries_is_as_old_as_the_page() {
    let mut v = fixture::small(None);
    v.feed.clear();
    let public = Url::parse("https://davy.acme.com/").unwrap();
    let b = base(None, &v.slug, Some(&public)).unwrap();
    let xml = feed(&v, &b).unwrap();
    assert!(xml.contains("<updated>2026-12-07T12:30:00Z</updated>"));
    assert!(
        xml.contains("<link rel=\"self\" href=\"https://davy.acme.com/status/acme/feed.atom\"/>")
    );
    assert!(xml.contains("<link rel=\"alternate\" href=\"https://davy.acme.com/status/acme\"/>"));
    assert!(!xml.contains("<entry>"));
}

#[test]
fn escaping_leaves_well_formed_xml() {
    let corpus = [
        (
            "<a href='x'>&</a>",
            "&lt;a href=&apos;x&apos;&gt;&amp;&lt;/a&gt;",
        ),
        ("\"]]>", "&quot;]]&gt;"),
        ("&amp;", "&amp;amp;"),
        ("line\nbreak\r\ttab", "line\nbreak\r\ttab"),
        ("bell\u{7}nul\0esc\u{1b}", "bellnulesc"),
        ("\u{fffe}\u{ffff}kept\u{fffd}", "kept\u{fffd}"),
        ("Žluťoučký 🐎", "Žluťoučký 🐎"),
    ];
    for (raw, want) in corpus {
        let mut out = String::new();
        escape(&mut out, raw);
        assert_eq!(out, want, "{raw:?}");
    }
}

#[test]
fn hostile_text_stays_inside_its_element() {
    let mut v = fixture::small(Some("status.acme.com"));
    let evil = "</content><entry>\"'&]]>\u{1}";
    v.title = evil.to_owned();
    v.feed[0].title = evil.to_owned();
    v.feed[0].said.body = evil.to_owned();
    let b = base(v.host.as_deref(), &v.slug, None).unwrap();
    let xml = feed(&v, &b).unwrap();
    assert_eq!(xml.matches("<entry>").count(), 3);
    assert_eq!(xml.matches("</content>").count(), 3);
    assert!(!xml.contains('\u{1}'));
    assert!(xml.contains("&lt;/content&gt;&lt;entry&gt;&quot;&apos;&amp;]]&gt;</content>"));
}
