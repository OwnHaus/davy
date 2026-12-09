//! The Status page: each status page as its readers see it, and the
//! drafts a person publishes or discards. The routes are there only with
//! `--unstable-status`; without it they answer as any unknown route. Each
//! write goes to the writer with its ledger row, and the page cache is
//! refreshed after it. See "Status pages" in docs/design.md.

use super::{Refusal, issues::Reads, json};
use crate::{
    accounts::Person,
    http::{self, body},
    ledger::{What, Who},
    status::{
        StatusHost,
        cache::{Served, StatusCache},
        job::{Change, Job as StatusJob},
        json::{self as public, Base},
        report::{self, Report},
        store::{self, Preview},
        view::{Notice, View},
    },
    store::{self as writer, Job},
    time,
};
use anyhow::anyhow;
use axum::{
    Extension, Router,
    body::Body,
    extract::{Path, State},
    http::{StatusCode, Uri, header},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use rusqlite::Connection;
use serde::{Deserialize, Serialize};
use std::{
    collections::HashMap,
    sync::{Arc, OnceLock},
    time::Duration,
};

/// A publish names one digest, far below this.
const MAX_BODY: usize = 256;

/// What the routes read and write through: the store, the page cache
/// they refresh, and the public URL pages without a host are linked under.
struct Pages {
    reads: Arc<Reads>,
    cache: Arc<StatusCache>,
    public_url: url::Url,
}

pub fn routes(reads: Arc<Reads>, cache: Arc<StatusCache>, public_url: &url::Url) -> Router {
    let pages = Pages {
        reads,
        cache,
        public_url: public_url.clone(),
    };
    Router::new()
        .route("/ui/api/status", get(list))
        .route("/ui/api/status/drafts/{id}/publish", post(publish))
        .route("/ui/api/status/drafts/{id}/discard", post(discard))
        .with_state(Arc::new(pages))
}

/// Every status page, by slug.
#[derive(Serialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct StatusPages<'a> {
    pub pages: Vec<StatusPage<'a>>,
}

/// A page as its readers see it now, with its drafts, which they do not.
#[derive(Serialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct StatusPage<'a> {
    pub slug: &'a str,
    pub title: &'a str,
    /// Where readers find it.
    pub url: String,
    /// The worst state of its components, as `StatusComponent.state`,
    /// null while the page is not built.
    pub state: Option<&'static str>,
    /// The words the page shows for `state`.
    pub words: Option<&'static str>,
    pub updated: Option<String>,
    /// False while the page is not built and its readers get no page. Its
    /// state, components and notices are then empty.
    pub served: bool,
    /// The page's host when it is the web UI's own host, which keeps the
    /// web UI, so the page is served at `url` instead.
    pub host_taken: Option<&'a str>,
    pub components: Vec<StatusComponent<'a>>,
    /// Open notices first, then those closed in the last 14 days.
    pub notices: Vec<StatusNotice<'a>>,
    pub drafts: Vec<Report<'a>>,
    /// The published notices that drafts here update. A draft of any
    /// other notice makes a new one.
    pub updates: Vec<i64>,
    /// The drafts could not be read, so none are listed. Davy's own log
    /// says why.
    pub unread: bool,
}

#[derive(Serialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct StatusComponent<'a> {
    pub id: i64,
    pub name: &'a str,
    pub group: Option<&'a str>,
    /// The monitor behind it.
    pub monitor: Option<i64>,
    /// operational, degraded_performance, partial_outage, major_outage,
    /// under_maintenance or no_data.
    pub state: &'static str,
    /// Percent over the days the page shows, when anything was seen.
    pub uptime_90d: Option<f64>,
}

/// A published notice, as the page lists it.
#[derive(Serialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct StatusNotice<'a> {
    pub id: i64,
    pub kind: &'static str,
    pub title: &'a str,
    pub state: &'static str,
    pub words: &'static str,
    pub url: String,
}

/// What a publish sends: the digest of the preview the person read.
#[derive(Debug, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[serde(deny_unknown_fields)]
pub struct StatusPublish {
    pub digest: String,
}

/// A publish that landed.
#[derive(Serialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct StatusPublished {
    pub draft: i64,
    pub notice: i64,
    /// The notice's page, when it could be read again after the publish.
    pub url: Option<String>,
}

/// A refused publish, `409`, with what it needs read: the update
/// published after the draft, if one was, and the draft's preview when it
/// is no longer the one the digest names.
#[derive(Serialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct StatusConflict<'a> {
    pub error: String,
    pub newer: Option<StatusNewer<'a>>,
    pub preview: Option<Report<'a>>,
}

/// An update published after a draft.
#[derive(Serialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct StatusNewer<'a> {
    pub id: i64,
    pub state: &'static str,
    pub words: &'static str,
    pub body: &'a str,
    pub published: Option<String>,
}

/// Every page as its readers see it now, from the views the page cache
/// keeps, with its drafts. Only the drafts and the monitor behind each
/// component are read from the store, so a poll costs a few rows however
/// many checks the pages fold.
async fn list(State(s): State<Arc<Pages>>, uri: Uri) -> Result<Response, Refusal> {
    super::issues::Query::parse(&uri, &[])?;
    let stored = s.reads.run(stored).await?;
    for p in &stored {
        if let Err(e) = &p.rows {
            let slug = p.page.slug.as_str();
            s.cache.warn(format_args!(
                "the drafts of page {slug} could not be read: {e:#}"
            ));
        }
    }
    let built: Vec<_> = stored
        .iter()
        .map(|p| s.cache.on_slug(p.page.slug.as_str()).flatten())
        .collect();
    let pages = stored
        .iter()
        .zip(&built)
        .map(|(p, b)| page(p, b.as_deref(), &s.public_url))
        .collect::<anyhow::Result<_>>()
        .map_err(http::internal)?;
    json(&StatusPages { pages })
}

/// What the list reads of one page from the store.
struct Stored {
    page: crate::status::Page,
    rows: anyhow::Result<Rows>,
}

/// A page's drafts, and the monitor behind each of its components, by
/// component.
struct Rows {
    monitors: HashMap<i64, i64>,
    drafts: Vec<Preview>,
}

/// Every page with its rows, read in one transaction, so a page removed
/// meanwhile is read whole or not at all. A page whose rows fail keeps
/// the error, and the others are still read.
fn stored(c: &Connection) -> anyhow::Result<Vec<Stored>> {
    let tx = c.unchecked_transaction()?;
    let pages = store::pages(&tx)?
        .into_iter()
        .map(|page| {
            let rows = rows(&tx, page.id);
            Stored { page, rows }
        })
        .collect();
    tx.commit()?;
    Ok(pages)
}

fn rows(c: &Connection, page: i64) -> anyhow::Result<Rows> {
    let monitors = store::components(c, page)?
        .into_iter()
        .map(|s| (s.id, s.monitor))
        .collect();
    let drafts = store::drafts(c, Some(page))?;
    Ok(Rows { monitors, drafts })
}

fn json_bytes(status: StatusCode, body: Vec<u8>) -> Response {
    let mut response = ([(header::CONTENT_TYPE, "application/json")], body).into_response();
    *response.status_mut() = status;
    response
}

/// Page `p` with what the cache built of it, `built`, which is `None`
/// while the cache has no build and readers get no page.
fn page<'a>(
    p: &'a Stored,
    built: Option<&'a Served>,
    public_url: &url::Url,
) -> anyhow::Result<StatusPage<'a>> {
    let base = base(&p.page, public_url)?;
    let v = built.map(|b| &*b.view);
    let (monitors, drafts) = match &p.rows {
        Ok(r) => (Some(&r.monitors), r.drafts.as_slice()),
        Err(_) => (None, &[][..]),
    };
    let mut updates: Vec<i64> = drafts
        .iter()
        .filter(|d| d.update)
        .map(|d| d.notice)
        .collect();
    updates.sort_unstable();
    updates.dedup();
    Ok(StatusPage {
        slug: p.page.slug.as_str(),
        title: p.page.title.as_str(),
        url: base.page(),
        state: v.map(|v| v.state.as_str()),
        words: v.map(|v| v.state.words()),
        updated: v.map(|v| time::rfc3339_ms(v.updated)),
        served: v.is_some(),
        host_taken: p
            .page
            .host
            .as_ref()
            .map(StatusHost::as_str)
            .filter(|_| !base.root),
        components: v.map(|v| components(v, monitors)).unwrap_or_default(),
        notices: v
            .map(|v| v.notices.iter().map(|n| notice(n, &base)).collect())
            .unwrap_or_default(),
        drafts: drafts.iter().map(report::draft).collect(),
        updates,
        unread: p.rows.is_err(),
    })
}

fn components<'a>(v: &'a View, monitors: Option<&HashMap<i64, i64>>) -> Vec<StatusComponent<'a>> {
    v.components
        .iter()
        .map(|s| StatusComponent {
            id: s.id,
            name: &s.name,
            group: s.group.as_deref(),
            monitor: monitors.and_then(|m| m.get(&s.id)).copied(),
            state: s.state.as_str(),
            uptime_90d: s
                .uptime
                .and_then(|u| i32::try_from(u).ok())
                .map(|u| f64::from(u) / 100.0),
        })
        .collect()
}

fn notice<'a>(n: &'a Notice, base: &Base) -> StatusNotice<'a> {
    StatusNotice {
        id: n.id,
        kind: n.kind.as_str(),
        title: &n.title,
        state: n.state.as_str(),
        words: n.state.words(),
        url: notice_url(base, n.id),
    }
}

/// A notice's own page, as [`public::notice`] links it.
fn notice_url(base: &Base, id: i64) -> String {
    format!("{}/incidents/{id}", base.url)
}

fn base(page: &crate::status::Page, public_url: &url::Url) -> anyhow::Result<Base> {
    let host = page.host.as_ref().map(StatusHost::as_str);
    public::base(host, page.slug.as_str(), Some(public_url)).map_err(|why| anyhow!(why))
}

/// Publishes draft `id`, if it is still the text whose digest the person
/// read and no update of its notice was published after it.
async fn publish(
    State(s): State<Arc<Pages>>,
    Extension(person): Extension<Person>,
    Path(id): Path<String>,
    body: Body,
) -> Result<Response, Refusal> {
    let draft = draft_id(&id)?;
    let bytes = body::read_small(body, MAX_BODY, super::account::BODY_TIMEOUT).await?;
    let asked: StatusPublish =
        serde_json::from_slice(&bytes).map_err(|e| Refusal::bad(e.to_string()))?;
    let digest = asked.digest;
    let change = Change::Publish {
        draft,
        digest: digest.clone(),
        proof: None,
    };
    let what = store::about("draft", draft, "published");
    let p = match write(&s, &person, "status_publish", what, change).await? {
        Ok(p) => p.ok_or_else(|| Refusal::from(http::internal(anyhow!(NO_PREVIEW))))?,
        Err(why) if why == no_draft(draft) => return Err(Refusal::new(StatusCode::NOT_FOUND, why)),
        Err(why) => return conflict(&s.reads, why, draft, digest).await,
    };
    // The text is public and its row written: a failed read now still
    // answers that it was published, so no one publishes it again.
    let public_url = s.public_url.clone();
    let slug = p.page.clone();
    let url = s
        .reads
        .run(move |c| {
            let page = store::pages(c)?
                .into_iter()
                .find(|p| p.slug.as_str() == slug);
            page.map(|page| Ok(notice_url(&base(&page, &public_url)?, p.notice)))
                .transpose()
        })
        .await
        .ok()
        .flatten();
    json(&StatusPublished {
        draft,
        notice: p.notice,
        url,
    })
}

/// Discards draft `id`. A person discards any draft, a token's too.
async fn discard(
    State(s): State<Arc<Pages>>,
    Extension(person): Extension<Person>,
    Path(id): Path<String>,
) -> Result<Response, Refusal> {
    let draft = draft_id(&id)?;
    let what = store::about("draft", draft, "discarded");
    match write(
        &s,
        &person,
        "status_discard",
        what,
        Change::Discard { draft },
    )
    .await?
    {
        Ok(_) => Ok(StatusCode::NO_CONTENT.into_response()),
        Err(why) if why == no_draft(draft) => Err(Refusal::new(StatusCode::NOT_FOUND, why)),
        Err(why) => Err(Refusal::new(StatusCode::CONFLICT, why)),
    }
}

/// A publish the writer applied left no preview: a bug.
const NO_PREVIEW: &str = "the writer left no preview";

fn no_draft(draft: i64) -> String {
    format!("no draft {draft}")
}

fn draft_id(id: &str) -> Result<i64, Refusal> {
    id.parse()
        .ok()
        .filter(|id| *id > 0)
        .ok_or_else(|| Refusal::new(StatusCode::NOT_FOUND, format!("no draft {id}")))
}

/// Hands `change` by `person` to the writer with its ledger row, then
/// refreshes the page cache when it landed. The inner error is the
/// change's own refusal. The writer fails a change it could not apply
/// (busy, stopped, or a database that failed), and that rolls back both
/// the change and its row, so the same request may pass later: it is a
/// `503` to try again, never a refusal.
async fn write(
    s: &Pages,
    person: &Person,
    action: &str,
    what: What,
    change: Change,
) -> Result<Result<Option<Preview>, String>, Refusal> {
    let reply = Arc::new(OnceLock::new());
    let job = Job::Status(StatusJob {
        who: Who::Person(person.email.as_str().to_owned()),
        at: time::now_ms(),
        change,
        reply: Arc::clone(&reply),
    });
    let job = super::recorded(person, action, what, job);
    match writer::submit(s.reads.writes(), job).await {
        Ok(()) => {
            refresh(&s.cache).await;
            match reply.get() {
                Some(Ok(p)) => Ok(Ok(p.clone())),
                _ => Err(http::internal(anyhow!(NO_PREVIEW)).into()),
            }
        }
        Err(writer::Refused::Failed(e)) if matches!(reply.get(), Some(Err(why)) if *why == e) => {
            Ok(Err(e))
        }
        Err(e) => {
            if !matches!(e, writer::Refused::Full) {
                super::report(&format!("a status write failed: {e}"));
            }
            Err(Refusal {
                retry_after: Some(Duration::from_secs(1)),
                ..Refusal::new(
                    StatusCode::SERVICE_UNAVAILABLE,
                    "the server could not make the change now, so nothing changed: try again",
                )
            })
        }
    }
}

/// Rebuilds the pages a write changed, so readers see a publish at once.
/// A failure warns, at most once a minute, and the cache's own pass tries
/// again within a second.
async fn refresh(cache: &Arc<StatusCache>) {
    if let Err(e) = cache.refresh().await {
        cache.warn(format_args!("not refreshed after a web UI write: {e:#}"));
    }
}

/// The `409` of a refused publish, with the newer update and the new
/// preview as [`StatusConflict`] says.
async fn conflict(
    reads: &Arc<Reads>,
    why: String,
    draft: i64,
    digest: String,
) -> Result<Response, Refusal> {
    let body = reads
        .run(move |c| {
            let fresh = store::preview(c, draft)?;
            let updates = match &fresh {
                Some(Preview {
                    notice,
                    newer: Some(_),
                    ..
                }) => store::updates(c, *notice)?,
                _ => Vec::new(),
            };
            let newer = fresh.as_ref().and_then(|f| f.newer).and_then(|id| {
                updates.iter().find(|u| u.id == id).map(|u| StatusNewer {
                    id: u.id,
                    state: u.state.as_str(),
                    words: u.state.words(),
                    body: u.body.as_str(),
                    published: u.published_at.map(time::rfc3339_ms),
                })
            });
            let preview = fresh
                .as_ref()
                .filter(|f| f.digest != digest)
                .map(report::draft);
            Ok(serde_json::to_vec(&StatusConflict {
                error: why,
                newer,
                preview,
            })?)
        })
        .await?;
    Ok(json_bytes(StatusCode::CONFLICT, body))
}
