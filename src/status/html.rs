//! The public page and the page of one notice, as HTML built from the
//! view alone. Every stored string passes through [`escape`], the page
//! has no script, no image and no font, and its one style block is
//! [`STYLE`], which the CSP names by its hash. Update bodies are plain
//! text: blank lines make paragraphs, and nothing in them becomes a link.

use super::{
    ComponentState, DAY_MS, Day, Impact, Kind, NoticeState,
    json::Base,
    view::{Bar, Letter, Notice, Said, Shown, View},
};
use crate::time::rfc3339_ms;
use base64::{Engine as _, engine::general_purpose::STANDARD};
use sha2::{Digest as _, Sha256};
use std::{
    fmt::{self, Write as _},
    sync::LazyLock,
};

/// The page's one style block, byte for byte as it is served.
pub const STYLE: &str = include_str!("page.css");

static CSP: LazyLock<String> = LazyLock::new(|| {
    let hash = STANDARD.encode(Sha256::digest(STYLE.as_bytes()));
    format!(
        "default-src 'none'; style-src 'sha256-{hash}'; base-uri 'none'; \
         form-action 'none'; frame-ancestors 'none'"
    )
});

/// The `Content-Security-Policy` of every status page: nothing loads and
/// nothing runs but the one style block.
pub fn csp() -> &'static str {
    &CSP
}

/// Appends `s` to `out` as HTML text that is safe in an element and in a
/// double or single quoted attribute.
pub fn escape(out: &mut String, s: &str) {
    for ch in s.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            _ => out.push(ch),
        }
    }
}

/// The page of view `v`, with its links under `base`.
pub fn page(v: &View, base: &Base) -> Result<String, fmt::Error> {
    let mut out = String::with_capacity(16 * 1024 + v.components.len() * 6 * 1024);
    let title = format!("{} status", v.title);
    head(&mut out, &title, &base.page(), base)?;
    out.push_str("<header><h1>");
    escape(&mut out, &title);
    write!(
        out,
        "</h1><p class=\"sum {}\">{}</p>",
        class(v.state),
        v.state.words()
    )?;
    writeln!(
        out,
        "<p class=\"upd\">Updated {}. This page changes within a minute of an event.</p></header>",
        when(v.updated, true)
    )?;
    for n in v.notices.iter().filter(|n| !closed(n)) {
        notice(&mut out, v, n, base, Level::Page)?;
    }
    components(&mut out, v)?;
    out.push_str("<section><h2>Past 14 days</h2>\n");
    let mut past = v.notices.iter().filter(|n| closed(n)).peekable();
    if past.peek().is_none() {
        out.push_str("<p class=\"note\">Nothing to report.</p>\n");
    }
    for n in past {
        notice(&mut out, v, n, base, Level::Past)?;
    }
    out.push_str("</section>\n");
    footer(&mut out, base);
    Ok(out)
}

/// The page of notice `n` of view `v`, with every update it carries.
pub fn notice_page(v: &View, n: &Notice, base: &Base) -> Result<String, fmt::Error> {
    let mut out = String::with_capacity(4 * 1024 + n.updates.len() * 2 * 1024);
    let title = format!("{}: {}", v.title, n.title);
    head(
        &mut out,
        &title,
        &format!("{}/incidents/{}", base.url, n.id),
        base,
    )?;
    write!(out, "<p class=\"back\"><a href=\"")?;
    escape(&mut out, &base.page());
    out.push_str("\">");
    escape(&mut out, &v.title);
    out.push_str(" status</a></p>\n");
    notice(&mut out, v, n, base, Level::Own)?;
    footer(&mut out, base);
    Ok(out)
}

/// Everything before the first heading of a page whose own URL is `url`.
fn head(out: &mut String, title: &str, url: &str, base: &Base) -> fmt::Result {
    out.push_str(
        "<!doctype html>\n<html lang=\"en\">\n<head>\n<meta charset=\"utf-8\">\n\
         <meta name=\"viewport\" content=\"width=device-width, initial-scale=1\">\n<title>",
    );
    escape(out, title);
    out.push_str("</title>\n<link rel=\"canonical\" href=\"");
    escape(out, url);
    out.push_str("\">\n<link rel=\"alternate\" type=\"application/atom+xml\" href=\"");
    escape(out, &base.url);
    write!(
        out,
        "/feed.atom\">\n<style>{STYLE}</style>\n</head>\n<body>\n<main>\n"
    )
}

fn footer(out: &mut String, base: &Base) {
    out.push_str("<footer><a href=\"");
    escape(out, &base.url);
    out.push_str("/feed.atom\">Atom feed</a><a href=\"");
    escape(out, &base.url);
    out.push_str(
        "/status.json\">JSON</a><span>Times are UTC.</span></footer>\n</main>\n</body>\n</html>\n",
    );
}

/// The components, in their order, under a heading per group.
fn components(out: &mut String, v: &View) -> fmt::Result {
    out.push_str(
        "<section><h2>Components</h2><p class=\"note\">90 days of uptime, as this server measured it.</p>\n",
    );
    if v.components.is_empty() {
        out.push_str("<p class=\"note\">No components yet.</p>\n");
    }
    let mut group: Option<Option<&str>> = None;
    for s in &v.components {
        if group != Some(s.group.as_deref()) {
            if group.is_some() {
                out.push_str("</ul>\n");
            }
            if let Some(g) = &s.group {
                out.push_str("<h3 class=\"g\">");
                escape(out, g);
                out.push_str("</h3>\n");
            }
            out.push_str("<ul class=\"cs\">\n");
            group = Some(s.group.as_deref());
        }
        component(out, s)?;
    }
    if group.is_some() {
        out.push_str("</ul>\n");
    }
    out.push_str("</section>\n");
    Ok(())
}

fn component(out: &mut String, s: &Shown) -> fmt::Result {
    out.push_str("<li class=\"c\"><div class=\"ch\"><strong>");
    escape(out, &s.name);
    write!(
        out,
        "</strong><span class=\"k {}\">{}</span></div>",
        class(s.state),
        words(s.state)
    )?;
    if let Some(d) = &s.description {
        out.push_str("<p class=\"cd\">");
        escape(out, d);
        out.push_str("</p>");
    }
    out.push_str("<div class=\"bars\">");
    for b in &s.bars {
        bar(out, b)?;
    }
    out.push_str("</div><p class=\"cf\"><span>90 days ago</span><span>");
    match s.uptime {
        Some(u) => write!(out, "{}.{:02}% uptime", u / 100, u % 100)?,
        None => out.push_str("No data"),
    }
    out.push_str("</span><span>Today</span></p></li>\n");
    Ok(())
}

/// One day's bar, with its text alternative inside it.
fn bar(out: &mut String, b: &Bar) -> fmt::Result {
    let (class, word) = match b.letter {
        Letter::Nothing => ("", "nothing seen"),
        Letter::Up => (" class=\"u\"", "up"),
        Letter::Maintenance => (" class=\"w\"", "maintenance"),
        Letter::Minor => (" class=\"m\"", "degraded"),
        Letter::Major => (" class=\"M\"", "outage"),
    };
    write!(out, "<i{class}><b>{}: ", day(b.day))?;
    let maint = if b.letter == Letter::Nothing {
        0
    } else {
        (b.parts.maint_ms + 59_999).div_euclid(60_000)
    };
    match (b.down_min(), maint) {
        (0, 0) => out.push_str(word),
        (down, 0) => write!(out, "down {}", minutes(down))?,
        (0, maint) => write!(out, "maintenance {}", minutes(maint))?,
        (down, maint) => write!(
            out,
            "down {}, maintenance {}",
            minutes(down),
            minutes(maint)
        )?,
    }
    out.push_str("</b></i>");
    Ok(())
}

/// Where a notice is drawn: open on the page, closed on the page, or on
/// its own page.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Level {
    Page,
    Past,
    Own,
}

fn notice(out: &mut String, v: &View, n: &Notice, base: &Base, level: Level) -> fmt::Result {
    let tag = match level {
        Level::Page => "h2",
        Level::Past => "h3",
        Level::Own => "h1",
    };
    let url = format!("{}/incidents/{}", base.url, n.id);
    write!(out, "<article class=\"nt\"><{tag}>")?;
    if level == Level::Own {
        escape(out, &n.title);
    } else {
        out.push_str("<a href=\"");
        escape(out, &url);
        out.push_str("\">");
        escape(out, &n.title);
        out.push_str("</a>");
    }
    write!(out, "</{tag}><p class=\"meta\">")?;
    meta(out, v, n);
    out.push_str("</p><ol class=\"ups\">\n");
    for u in &n.updates {
        update(out, u)?;
    }
    out.push_str("</ol>");
    let shown = i64::try_from(n.updates.len()).unwrap_or(i64::MAX);
    if level != Level::Own && n.updates_total > shown {
        out.push_str("<p class=\"note\"><a href=\"");
        escape(out, &url);
        write!(out, "\">All {} updates</a></p>", n.updates_total)?;
    }
    out.push_str("</article>\n");
    Ok(())
}

/// The line under a notice's title: its kind and state, its time and the
/// components it names.
fn meta(out: &mut String, v: &View, n: &Notice) {
    let state = n.state.words().to_lowercase();
    match n.kind {
        Kind::Incident => {
            out.push_str(impact_words(n.impact));
            out.push_str(" impact, ");
            out.push_str(&state);
            out.push_str(". ");
            if let Some(end) = n.ends_at.filter(|_| n.state == NoticeState::Resolved) {
                out.push_str(&span(n.starts_at, end));
            } else {
                out.push_str("Since ");
                out.push_str(&when(n.starts_at, false));
            }
        }
        Kind::Maintenance => {
            out.push_str("Maintenance, ");
            out.push_str(&state);
            out.push_str(". ");
            out.push_str(&span(n.starts_at, n.ends_at.unwrap_or(n.starts_at)));
        }
    }
    out.push('.');
    let names: Vec<&str> = n
        .components
        .iter()
        .filter_map(|(id, _)| v.components.iter().find(|s| s.id == *id))
        .map(|s| s.name.as_str())
        .collect();
    if let Some((last, rest)) = names.split_last() {
        out.push_str(if closed(n) { " Affected " } else { " Affects " });
        for name in rest {
            escape(out, name);
            out.push_str(", ");
        }
        escape(out, last);
        out.push('.');
    }
}

fn update(out: &mut String, u: &Said) -> fmt::Result {
    write!(
        out,
        "<li><time datetime=\"{}\">{}</time><div><b>{}</b>",
        rfc3339_ms(u.at),
        when(u.at, false),
        u.state.words()
    )?;
    for p in paragraphs(&u.body) {
        out.push_str("<p>");
        escape(out, &p);
        out.push_str("</p>");
    }
    out.push_str("</div></li>\n");
    Ok(())
}

/// The paragraphs of a plain text body: runs of lines between blank
/// lines, each trimmed. A single line break stays in its paragraph.
fn paragraphs(body: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur: Vec<&str> = Vec::new();
    for line in body.lines() {
        if line.trim().is_empty() {
            if !cur.is_empty() {
                out.push(cur.join("\n").trim().to_owned());
                cur.clear();
            }
        } else {
            cur.push(line);
        }
    }
    if !cur.is_empty() {
        out.push(cur.join("\n").trim().to_owned());
    }
    out
}

fn closed(n: &Notice) -> bool {
    matches!(n.state, NoticeState::Resolved | NoticeState::Completed)
}

/// The class of a state's color key.
fn class(s: ComponentState) -> &'static str {
    match s {
        ComponentState::Operational => "s-o",
        ComponentState::DegradedPerformance => "s-d",
        ComponentState::PartialOutage => "s-p",
        ComponentState::MajorOutage => "s-M",
        ComponentState::UnderMaintenance => "s-w",
        ComponentState::NoData => "s-n",
    }
}

/// The words of one component's state.
fn words(s: ComponentState) -> &'static str {
    match s {
        ComponentState::Operational => "Operational",
        ComponentState::NoData => "No data",
        s => s.words(),
    }
}

fn impact_words(i: Impact) -> &'static str {
    match i {
        Impact::None => "No",
        Impact::Minor => "Minor",
        Impact::Major => "Major",
        Impact::Critical => "Critical",
    }
}

const MONTHS: [&str; 12] = [
    "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
];

/// A day as `7 Dec 2026`.
fn day(d: Day) -> String {
    let date = crate::time::day_of(d.start().saturating_mul(1_000_000));
    let month = usize::try_from(date.month() - 1).map_or("", |m| MONTHS[m % 12]);
    format!("{} {month} {}", date.day(), date.year())
}

/// A time as `7 Dec 2026, 12:30`, with ` UTC` when `utc`.
fn when(ms: i64, utc: bool) -> String {
    let of_day = ms.rem_euclid(DAY_MS) / 60_000;
    format!(
        "{}, {:02}:{:02}{}",
        day(Day::of(ms)),
        of_day / 60,
        of_day % 60,
        if utc { " UTC" } else { "" }
    )
}

/// The time from `from` to `to`, the day said once when both share it.
fn span(from: i64, to: i64) -> String {
    if Day::of(from) == Day::of(to) {
        let of_day = to.rem_euclid(DAY_MS) / 60_000;
        format!(
            "{} to {:02}:{:02}",
            when(from, false),
            of_day / 60,
            of_day % 60
        )
    } else {
        format!("{} to {}", when(from, false), when(to, false))
    }
}

/// Minutes as `12 min` or `2 h 5 min`.
fn minutes(m: i64) -> String {
    match (m / 60, m % 60) {
        (0, m) => format!("{m} min"),
        (h, 0) => format!("{h} h"),
        (h, m) => format!("{h} h {m} min"),
    }
}

#[cfg(test)]
#[path = "html_tests.rs"]
mod tests;
