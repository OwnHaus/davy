//! Drafts as JSON, for `davy status drafts --json` and the MCP tools.
//! No public route serves a draft or its author.

use super::store::Preview;
use crate::time::rfc3339_ms;
use serde::Serialize;

/// A draft as publishing would leave its notice, with its author and the
/// digest a publish carries.
#[derive(Serialize)]
#[cfg_attr(test, derive(ts_rs::TS), ts(rename = "StatusDraft"))]
pub struct Report<'a> {
    draft: i64,
    notice: i64,
    page: &'a str,
    kind: &'static str,
    title: &'a str,
    impact: &'static str,
    state: &'static str,
    body: &'a str,
    components: Vec<DraftComponent<'a>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    starts: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    ends: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    started: Option<String>,
    author_kind: &'static str,
    author: &'a str,
    created: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    newer: Option<i64>,
    digest: &'a str,
}

#[derive(Serialize)]
#[cfg_attr(test, derive(ts_rs::TS), ts(rename = "StatusDraftComponent"))]
pub struct DraftComponent<'a> {
    id: i64,
    name: &'a str,
    effect: &'static str,
}

pub fn draft(p: &Preview) -> Report<'_> {
    Report {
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
            .map(|(id, name, effect)| DraftComponent {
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
