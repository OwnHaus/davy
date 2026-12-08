use super::*;
use crate::status::{fixture, json::base};
use url::Url;

fn hosted() -> (View, Base) {
    let v = fixture::small(Some("status.acme.com"));
    let b = base(v.host.as_deref(), &v.slug, None).unwrap();
    (v, b)
}

#[test]
fn the_page_is_the_fixture() {
    let (v, b) = hosted();
    assert_eq!(page(&v, &b).unwrap(), include_str!("fixtures/page.html"));
}

#[test]
fn a_notice_page_is_the_fixture() {
    let (v, b) = hosted();
    let n = &v.notices[0];
    assert_eq!(
        notice_page(&v, n, &b).unwrap(),
        include_str!("fixtures/notice.html")
    );
}

#[test]
fn a_page_without_a_host_links_under_the_public_url() {
    let v = fixture::small(None);
    let public = Url::parse("https://davy.acme.com").unwrap();
    let b = base(None, &v.slug, Some(&public)).unwrap();
    let html = page(&v, &b).unwrap();
    for link in [
        "<link rel=\"canonical\" href=\"https://davy.acme.com/status/acme\">",
        "href=\"https://davy.acme.com/status/acme/feed.atom\"",
        "href=\"https://davy.acme.com/status/acme/status.json\"",
        "href=\"https://davy.acme.com/status/acme/incidents/7\"",
    ] {
        assert!(html.contains(link), "{link}");
    }
    assert!(!html.contains("status.acme.com"));
    let notice = notice_page(&v, &v.notices[0], &b).unwrap();
    assert!(notice.contains("<p class=\"back\"><a href=\"https://davy.acme.com/status/acme\">"));
}

#[test]
fn escaping_leaves_no_markup() {
    let corpus = [
        (
            "<script>alert(1)</script>",
            "&lt;script&gt;alert(1)&lt;/script&gt;",
        ),
        (
            "\"><img src=x onerror=y>",
            "&quot;&gt;&lt;img src=x onerror=y&gt;",
        ),
        ("' onmouseover='x", "&#39; onmouseover=&#39;x"),
        ("&amp; &lt;", "&amp;amp; &amp;lt;"),
        ("</style><style>*{}", "&lt;/style&gt;&lt;style&gt;*{}"),
        ("]]><!-- -->", "]]&gt;&lt;!-- --&gt;"),
        ("a\nb\tc", "a\nb\tc"),
        ("Žluťoučký 🐎", "Žluťoučký 🐎"),
    ];
    for (raw, want) in corpus {
        let mut out = String::new();
        escape(&mut out, raw);
        assert_eq!(out, want, "{raw}");
    }
}

#[test]
fn hostile_text_stays_text_on_every_page() {
    let (mut v, b) = hosted();
    let evil = "<script>x</script>\"'&</style>";
    v.title = evil.to_owned();
    v.components[0].name = evil.to_owned();
    v.components[0].group = Some(evil.to_owned());
    v.components[0].description = Some(evil.to_owned());
    v.notices[0].title = evil.to_owned();
    v.notices[0].updates[0].body = format!("{evil}\n\n{evil}");
    let bodies = [
        page(&v, &b).unwrap(),
        notice_page(&v, &v.notices[0], &b).unwrap(),
    ];
    for html in &bodies {
        assert!(!html.contains("<script"));
        assert!(!html.contains("x\"'"));
        assert_eq!(html.matches("</style>").count(), 1);
        assert!(html.contains("&lt;script&gt;x&lt;/script&gt;&quot;&#39;&amp;&lt;/style&gt;"));
    }
}

#[test]
fn bodies_split_into_trimmed_paragraphs() {
    assert_eq!(
        paragraphs(fixture::BODY),
        [
            "A bad deploy.\nWe roll it back.",
            "Next update in 30 minutes."
        ]
    );
    assert_eq!(paragraphs("one\n\n\n \n two \n"), ["one", "two"]);
    assert_eq!(paragraphs("one\r\n\r\ntwo"), ["one", "two"]);
    assert_eq!(paragraphs("\n \n"), Vec::<String>::new());
}

#[test]
fn the_style_block_is_small_and_cannot_close_itself() {
    assert!(STYLE.len() < 4 * 1024, "{}", STYLE.len());
    assert!(!STYLE.contains('<'));
    assert!(!STYLE.contains("url("), "the page loads nothing");
    assert!(!STYLE.contains("@import"));
}

#[test]
fn the_csp_hashes_the_served_style_and_allows_nothing_else() {
    let (v, b) = hosted();
    let html = page(&v, &b).unwrap();
    let (_, rest) = html.split_once("<style>").unwrap();
    let (served, _) = rest.split_once("</style>").unwrap();
    let hash = STANDARD.encode(Sha256::digest(served.as_bytes()));
    assert_eq!(
        csp(),
        format!(
            "default-src 'none'; style-src 'sha256-{hash}'; base-uri 'none'; \
             form-action 'none'; frame-ancestors 'none'"
        )
    );
    assert!(!html.contains("<script"));
    assert!(!html.contains(" style=\""));
}

#[test]
fn a_bar_says_its_day_in_words() {
    let (v, b) = hosted();
    let html = page(&v, &b).unwrap();
    for text in [
        "<i><b>4 Dec 2026: nothing seen</b></i>",
        "<i class=\"u\"><b>5 Dec 2026: up</b></i>",
        "<i class=\"w\"><b>6 Dec 2026: down 12 min, maintenance 30 min</b></i>",
        "<i class=\"M\"><b>7 Dec 2026: down 1 h 35 min</b></i>",
    ] {
        assert!(html.contains(text), "{text}");
    }
}
