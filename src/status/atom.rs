//! `feed.atom`: the newest published updates of a page as an Atom feed,
//! in the shape "Atom feed" in `docs/design.md` gives. Ids are `tag:`
//! URIs of the page's `feed_tag`, which never changes, and links come
//! from the page's host or the public URL, never from a request.

use super::{json::Base, view::View};
use crate::time::rfc3339_ms;
use std::fmt::{self, Write as _};

/// Appends `s` to `out` as XML 1.0 text, safe in an element and in a
/// double or single quoted attribute. A character XML 1.0 cannot hold is
/// dropped; stored text has none but a line break, which stays.
pub fn escape(out: &mut String, s: &str) {
    for ch in s.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            '\t' | '\n' | '\r' => out.push(ch),
            '\0'..='\u{1f}' | '\u{fffe}' | '\u{ffff}' => {}
            _ => out.push(ch),
        }
    }
}

/// The feed of view `v`, with its links under `base`.
pub fn feed(v: &View, base: &Base) -> Result<String, fmt::Error> {
    let mut out = String::with_capacity(1024 + v.feed.len() * 1024);
    let updated = v.feed.first().map_or(v.updated, super::view::FeedEntry::at);
    out.push_str(
        "<?xml version=\"1.0\" encoding=\"utf-8\"?>\n<feed xmlns=\"http://www.w3.org/2005/Atom\">\n  <id>tag:",
    );
    escape(&mut out, &v.feed_tag);
    out.push_str(":page</id>\n  <title>");
    escape(&mut out, &v.title);
    out.push_str(" status</title>\n  <author><name>");
    escape(&mut out, &v.title);
    write!(
        out,
        "</name></author>\n  <updated>{}</updated>\n  <link rel=\"self\" href=\"",
        rfc3339_ms(updated)
    )?;
    escape(&mut out, &base.url);
    out.push_str("/feed.atom\"/>\n  <link rel=\"alternate\" href=\"");
    escape(&mut out, &base.page());
    out.push_str("\"/>\n");
    for e in &v.feed {
        out.push_str("  <entry>\n    <id>tag:");
        escape(&mut out, &v.feed_tag);
        write!(out, ":update-{}</id>\n    <title>", e.said.id)?;
        escape(&mut out, &e.title);
        write!(
            out,
            ": {}</title>\n    <updated>{}</updated>\n    <link rel=\"alternate\" href=\"",
            e.said.state.words().to_lowercase(),
            rfc3339_ms(e.at())
        )?;
        escape(&mut out, &base.url);
        write!(
            out,
            "/incidents/{}\"/>\n    <content type=\"text\">",
            e.notice
        )?;
        escape(&mut out, &e.said.body);
        out.push_str("</content>\n  </entry>\n");
    }
    out.push_str("</feed>\n");
    Ok(out)
}

#[cfg(test)]
#[path = "atom_tests.rs"]
mod tests;
