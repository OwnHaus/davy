//! What `davy status` prints: previews, drafts, pages and a page as the
//! public sees it. Stored text may come from an agent, so every piece of it
//! goes through `printable` before it reaches a terminal.

use super::public_url;
use crate::{
    status::{
        Kind, json,
        store::{self, Preview},
        view,
    },
    text::printable,
    time::rfc3339_ms,
};
use anyhow::{Context as _, Result, anyhow};
use rusqlite::Connection;
use serde::Serialize;
use std::{borrow::Cow, io::Write, path::Path};

fn safe(s: &str) -> Cow<'_, str> {
    printable(s, char::REPLACEMENT_CHARACTER)
}

/// Text of several lines, each indented, so a line of it cannot pass for
/// a line of the preview.
fn body(w: &mut impl Write, s: &str) -> Result<()> {
    for line in s.lines() {
        writeln!(w, "  {}", safe(line))?;
    }
    Ok(())
}

/// A draft as publishing would leave its notice, with its digest.
pub(super) fn preview(w: &mut impl Write, p: &Preview) -> Result<()> {
    writeln!(
        w,
        "draft {} of {} {} on status page {}, by {}",
        p.draft,
        p.kind.as_str(),
        p.notice,
        safe(&p.page),
        safe(p.author.name())
    )?;
    writeln!(w, "title: {}", safe(&p.title))?;
    if p.kind == Kind::Incident {
        writeln!(w, "impact: {}", p.impact.as_str())?;
    }
    writeln!(w, "state: {}", p.state.as_str())?;
    if let Some(at) = p.started {
        writeln!(w, "started: {}", rfc3339_ms(at))?;
    }
    if let Some((from, until)) = p.window {
        writeln!(w, "window: {} to {}", rfc3339_ms(from), rfc3339_ms(until))?;
    }
    for (id, name, effect) in &p.components {
        writeln!(w, "component {id} {}: {}", safe(name), effect.as_str())?;
    }
    writeln!(w, "message:")?;
    body(w, &p.body)?;
    if let Some(newer) = p.newer {
        writeln!(
            w,
            "update {newer} of notice {} was published after this draft",
            p.notice
        )?;
    }
    writeln!(w, "digest: {}", p.digest)?;
    Ok(())
}

/// Update `id` of notice `notice`, published after a stale draft.
pub(super) fn newer(w: &mut impl Write, c: &Connection, notice: i64, id: i64) -> Result<()> {
    let updates = store::updates(c, notice)?;
    let u = updates
        .iter()
        .find(|u| u.id == id)
        .with_context(|| format!("update {id} of notice {notice}"))?;
    writeln!(
        w,
        "update {id}, published {}: {}",
        u.published_at.map_or_else(String::new, rfc3339_ms),
        u.state.as_str()
    )?;
    body(w, u.body.as_str())
}

#[derive(Serialize)]
struct DraftJson<'a> {
    draft: i64,
    notice: i64,
    page: &'a str,
    kind: &'static str,
    title: &'a str,
    impact: &'static str,
    state: &'static str,
    body: &'a str,
    components: Vec<ComponentJson<'a>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    starts: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    ends: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    started: Option<String>,
    author_kind: &'static str,
    author: &'a str,
    created: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    newer: Option<i64>,
    digest: &'a str,
}

#[derive(Serialize)]
struct ComponentJson<'a> {
    id: i64,
    name: &'a str,
    effect: &'static str,
}

fn draft_json(p: &Preview) -> DraftJson<'_> {
    DraftJson {
        draft: p.draft,
        notice: p.notice,
        page: &p.page,
        kind: p.kind.as_str(),
        title: &p.title,
        impact: p.impact.as_str(),
        state: p.state.as_str(),
        body: &p.body,
        components: p
            .components
            .iter()
            .map(|(id, name, effect)| ComponentJson {
                id: *id,
                name,
                effect: effect.as_str(),
            })
            .collect(),
        starts: p.window.map(|(from, _)| rfc3339_ms(from)),
        ends: p.window.map(|(_, until)| rfc3339_ms(until)),
        started: p.started.map(rfc3339_ms),
        author_kind: p.author.kind(),
        author: p.author.name(),
        created: rfc3339_ms(p.created_at),
        newer: p.newer,
        digest: &p.digest,
    }
}

/// The drafts of page `page`, or of every page, by id.
pub(super) fn drafts(
    out: &mut impl Write,
    c: &Connection,
    page: Option<&str>,
    json: bool,
) -> Result<()> {
    let id = match page {
        None => None,
        Some(slug) => Some(page_id(c, slug)?),
    };
    let drafts = store::drafts(c, id)?;
    if json {
        let all: Vec<_> = drafts.iter().map(draft_json).collect();
        writeln!(out, "{}", crate::text::json(&all, false)?)?;
        return Ok(());
    }
    if drafts.is_empty() {
        writeln!(out, "no drafts")?;
    }
    for (i, p) in drafts.iter().enumerate() {
        if i > 0 {
            writeln!(out)?;
        }
        preview(out, p)?;
    }
    Ok(())
}

fn page_id(c: &Connection, slug: &str) -> Result<i64> {
    store::pages(c)?
        .into_iter()
        .find(|p| p.slug.as_str() == slug)
        .map(|p| p.id)
        .ok_or_else(|| anyhow!("no status page {}", safe(slug)))
}

#[derive(Serialize)]
struct PageJson<'a> {
    id: i64,
    slug: &'a str,
    title: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    host: Option<&'a str>,
    components: usize,
}

/// The pages, by slug.
pub(super) fn pages(out: &mut impl Write, c: &Connection, json: bool) -> Result<()> {
    let pages = store::pages(c)?;
    let mut all = Vec::with_capacity(pages.len());
    for p in &pages {
        all.push(PageJson {
            id: p.id,
            slug: p.slug.as_str(),
            title: p.title.as_str(),
            host: p.host.as_ref().map(crate::status::StatusHost::as_str),
            components: store::components(c, p.id)?.len(),
        });
    }
    if json {
        writeln!(out, "{}", crate::text::json(&all, false)?)?;
        return Ok(());
    }
    if all.is_empty() {
        writeln!(out, "no status pages")?;
    }
    for p in &all {
        writeln!(
            out,
            "{} {} \"{}\" on {}, {} components",
            p.id,
            p.slug,
            safe(p.title),
            p.host.unwrap_or("the public URL"),
            p.components
        )?;
    }
    Ok(())
}

/// `99.95%`, from hundredths of a percent.
fn percent(hundredths: i64) -> String {
    format!("{}.{:02}%", hundredths / 100, hundredths % 100)
}

/// Page `slug` as the public sees it at `now`. With `json`, what its
/// status.json serves, with links from its host or the stored public URL.
pub(super) fn show(
    out: &mut impl Write,
    data: &Path,
    slug: &str,
    json: bool,
    now: i64,
) -> Result<()> {
    let c = crate::store::open(data)?;
    let v = view::view(&c, page_id(&c, slug)?, now)?.context("the page just read")?;
    if json {
        // The public URL is read for a page with a host too, as a host
        // that has since become the public URL's host links under it.
        let public = public_url(data)?;
        let base =
            json::base(v.host.as_deref(), &v.slug, Some(&public)).map_err(|why| anyhow!(why))?;
        writeln!(out, "{}", json::render(&v, &base)?)?;
        return Ok(());
    }
    writeln!(
        out,
        "{}: {}, updated {}",
        safe(&v.title),
        v.state.words(),
        rfc3339_ms(v.updated)
    )?;
    for s in &v.components {
        let group = s.group.as_deref().map(|g| format!(" in {}", safe(g)));
        let uptime = s.uptime.map_or_else(
            || "no uptime yet".to_owned(),
            |u| format!("{} up in {} days", percent(u), view::DAYS),
        );
        writeln!(
            out,
            "component {} {}{}: {}, {uptime}",
            s.id,
            safe(&s.name),
            group.unwrap_or_default(),
            s.state.as_str()
        )?;
    }
    for n in &v.notices {
        writeln!(
            out,
            "{} {} {}: {}, from {}{}",
            n.kind.as_str(),
            n.id,
            safe(&n.title),
            n.state.as_str(),
            rfc3339_ms(n.starts_at),
            n.ends_at
                .map(|end| format!(" to {}", rfc3339_ms(end)))
                .unwrap_or_default()
        )?;
    }
    Ok(())
}
