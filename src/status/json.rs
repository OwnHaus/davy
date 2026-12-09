//! `status.json`: a page's view in the shape "JSON" in `docs/design.md`
//! gives. It is built from the view alone, so it holds nothing the view
//! leaves out, and its links are absolute, from the page's host or the
//! public URL in the stored settings, never from a request.

use super::{
    Kind,
    view::{Notice, Shown, View},
};
use crate::time::rfc3339_ms;
use serde::Serialize;
use url::Url;

/// Where a page's links start, without a trailing slash.
#[derive(Debug, PartialEq, Eq)]
pub struct Base {
    pub url: String,
    /// Whether `url` is the root of a host of the page's own.
    pub root: bool,
}

impl Base {
    /// The page's own URL. A host's page is its root, `/`; a page under
    /// the public URL has no trailing slash, which answers 404.
    #[must_use]
    pub fn page(&self) -> String {
        if self.root {
            format!("{}/", self.url)
        } else {
            self.url.clone()
        }
    }
}

/// Where a page's links start: `https://HOST` for a page with a host,
/// else the public URL with `/status/SLUG`. A host that has since become
/// the public URL's host is served as the web UI, so such a page links
/// under the public URL too.
pub fn base(host: Option<&str>, slug: &str, public: Option<&Url>) -> Result<Base, String> {
    let public_host = public.and_then(crate::http::public_host);
    match (host, public) {
        (Some(host), _) if !public_host.is_some_and(|p| p.eq_ignore_ascii_case(host)) => Ok(Base {
            url: format!("https://{host}"),
            root: true,
        }),
        (_, Some(url)) => Ok(Base {
            url: format!("{}/status/{slug}", url.as_str().trim_end_matches('/')),
            root: false,
        }),
        (_, None) => Err(format!(
            "status page {slug} has no host and no public URL is stored, \
             so its links have nowhere to point: run davy setup --public-url URL"
        )),
    }
}

#[derive(Serialize)]
struct Doc<'a> {
    page: Head<'a>,
    status: State,
    components: Vec<Component<'a>>,
    incidents: Vec<Item<'a>>,
    maintenance: Vec<Item<'a>>,
}

#[derive(Serialize)]
struct Head<'a> {
    title: &'a str,
    url: String,
    updated: String,
}

#[derive(Serialize)]
struct State {
    indicator: &'static str,
    description: &'static str,
}

#[derive(Serialize)]
struct Component<'a> {
    id: i64,
    name: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    group: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    description: Option<&'a str>,
    status: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    uptime_90d: Option<f64>,
    history: History,
}

#[derive(Serialize)]
struct History {
    from: String,
    days: String,
    down_min: Vec<i64>,
}

/// A notice. An incident has `impact` and `started`, a maintenance
/// `starts` and `ends`. Both have `url`, `updates_total` and `updates`,
/// as both have a page of their own.
#[derive(Serialize)]
struct Item<'a> {
    id: i64,
    title: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    impact: Option<&'static str>,
    status: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    started: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    starts: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    ends: Option<String>,
    url: String,
    updates_total: i64,
    components: Vec<i64>,
    updates: Vec<Said<'a>>,
}

#[derive(Serialize)]
struct Said<'a> {
    status: &'static str,
    body: &'a str,
    at: String,
}

/// The JSON of view `v`, with links under `base` (see [`base`]).
pub fn render(v: &View, base: &Base) -> serde_json::Result<String> {
    let url = base.page();
    let base = base.url.as_str();
    let notices = |kind: Kind| -> Vec<Item<'_>> {
        v.notices
            .iter()
            .filter(|n| n.kind == kind)
            .map(|n| item(n, base))
            .collect()
    };
    serde_json::to_string(&Doc {
        page: Head {
            title: &v.title,
            url,
            updated: rfc3339_ms(v.updated),
        },
        status: State {
            indicator: v.state.indicator(),
            description: v.state.words(),
        },
        components: v.components.iter().map(component).collect(),
        incidents: notices(Kind::Incident),
        maintenance: notices(Kind::Maintenance),
    })
}

/// Notice `n` as [`render`] shows it, with its link under `base`.
pub fn notice(n: &Notice, base: &Base) -> serde_json::Result<serde_json::Value> {
    serde_json::to_value(item(n, &base.url))
}

fn component(s: &Shown) -> Component<'_> {
    Component {
        id: s.id,
        name: &s.name,
        group: s.group.as_deref(),
        description: s.description.as_deref(),
        status: s.state.as_str(),
        uptime_90d: s
            .uptime
            .and_then(|u| i32::try_from(u).ok())
            .map(|u| f64::from(u) / 100.0),
        history: History {
            from: s.bars.first().map(|b| b.day.date()).unwrap_or_default(),
            days: s.bars.iter().map(|b| b.letter.as_char()).collect(),
            down_min: s.bars.iter().map(super::view::Bar::down_min).collect(),
        },
    }
}

fn item<'a>(n: &'a Notice, base: &str) -> Item<'a> {
    let incident = n.kind == Kind::Incident;
    let at = |t: i64| Some(rfc3339_ms(t));
    Item {
        id: n.id,
        title: &n.title,
        impact: incident.then(|| n.impact.as_str()),
        status: n.state.as_str(),
        started: if incident { at(n.starts_at) } else { None },
        starts: if incident { None } else { at(n.starts_at) },
        ends: if incident {
            None
        } else {
            n.ends_at.map(rfc3339_ms)
        },
        url: format!("{base}/incidents/{}", n.id),
        updates_total: n.updates_total,
        components: n.components.iter().map(|(id, _)| *id).collect(),
        updates: n
            .updates
            .iter()
            .map(|u| Said {
                status: u.state.as_str(),
                body: &u.body,
                at: rfc3339_ms(u.at),
            })
            .collect(),
    }
}

#[cfg(test)]
#[path = "json_tests.rs"]
mod tests;
