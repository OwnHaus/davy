//! The Rules pages' routes, on a server started with `--unstable-rules`
//! only: the rules and one rule with its firings, read within 1 s on a
//! connection of their own, and a person's changes, each with its ledger
//! row: making a rule live with the channels it tells, pausing and
//! resuming it, and opening or forgetting an issue's ticket by hand.
//! Without the flag none of these routes exist. See "Web UI" under "Alert
//! rules and integrations" in docs/design.md.

use super::{Refusal, issues::Query, issues::Reads, json};
use crate::{
    accounts::Person,
    http::{self, body},
    ledger::What,
    rules::{
        State as RuleState, Targets,
        person::{Change, Job as PersonJob, Said},
        read::{self, RULE_FIRINGS},
        view::RuleView,
    },
    store::Job,
    time,
};
use axum::{
    Extension, Router,
    body::Body,
    extract::{Path, State},
    http::{StatusCode, Uri},
    response::Response,
    routing::{get, post},
};
use serde::{Deserialize, Serialize};
use std::{
    sync::{Arc, OnceLock},
    time::Duration,
};

/// The largest body a change takes: a state and five channel ids.
const MAX_BODY: usize = 512;

/// What the routes read and write through, the public URL a ticket links
/// its issue under, and how long a read may take.
struct Rules {
    reads: Arc<Reads>,
    base: String,
    budget: Duration,
}

pub(super) fn routes(reads: Arc<Reads>, public_url: &url::Url) -> Router {
    routes_within(reads, public_url, crate::compare::sqlite::BUDGET)
}

/// [`routes`] whose reads stop at `budget`; a test gives zero to see the
/// `503` of a slow read.
pub(super) fn routes_within(reads: Arc<Reads>, public_url: &url::Url, budget: Duration) -> Router {
    let rules = Rules {
        reads,
        base: public_url.as_str().trim_end_matches('/').to_owned(),
        budget,
    };
    Router::new()
        .route("/ui/api/rules", get(list))
        .route("/ui/api/rules/{id}", get(one))
        .route("/ui/api/rules/{id}/state", post(state))
        .route("/ui/api/issues/{id}/links", post(open))
        .route("/ui/api/issues/{id}/links/remove", post(unlink))
        .with_state(Arc::new(rules))
}

/// At most 100 rules, by id, and whether there were more.
#[derive(Debug, Serialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct RuleList {
    pub rules: Vec<RuleView>,
    pub more: bool,
}

/// The rules of `project`, or of every project, in `state`, or in any.
async fn list(State(s): State<Arc<Rules>>, uri: Uri) -> Result<Response, Refusal> {
    let q = Query::parse(&uri, &["project", "state"])?;
    let state = q
        .get("state")
        .map(RuleState::parse)
        .transpose()
        .map_err(Refusal::bad)?;
    let slug = q.owned("project");
    let found = bounded(&s, move |c| {
        let project = match &slug {
            Some(slug) => match crate::store::project_id(c, slug)? {
                Some(id) => Some(id),
                None => return Ok(Err(format!("no project {slug}"))),
            },
            None => None,
        };
        Ok(Ok(read::some(c, (project, state), time::now_ms())?))
    })
    .await?
    .map_err(|why| Refusal::new(StatusCode::NOT_FOUND, why))?;
    let (rules, more) = found;
    json(&RuleList { rules, more })
}

/// Rule `id` with its newest [`RULE_FIRINGS`] firings.
async fn one(
    State(s): State<Arc<Rules>>,
    Path(id): Path<String>,
    uri: Uri,
) -> Result<Response, Refusal> {
    Query::parse(&uri, &[])?;
    let id = positive(&id, "rule")?;
    let found = bounded(&s, move |c| {
        read::detail(c, id, time::now_ms(), RULE_FIRINGS)
    })
    .await?
    .ok_or_else(|| Refusal::new(StatusCode::NOT_FOUND, format!("no rule {id}")))?;
    json(&found)
}

/// What [`read::bounded_by`] reads off the async threads; a read past its
/// budget is a `503` that says to narrow it.
async fn bounded<T: Send + 'static>(
    s: &Rules,
    f: impl FnOnce(&rusqlite::Connection) -> anyhow::Result<T> + Send + 'static,
) -> Result<T, Refusal> {
    let data = s.reads.data().to_owned();
    let budget = s.budget;
    let read = tokio::task::spawn_blocking(move || read::bounded_by(&data, budget, f))
        .await
        .map_err(http::internal)?;
    match read {
        Ok(read) => Ok(read),
        Err(e) if e.is::<read::Slow>() => {
            Err(Refusal::new(StatusCode::SERVICE_UNAVAILABLE, read::SLOW))
        }
        Err(e) => Err(http::internal(e).into()),
    }
}

/// The state a person asks a rule to be in.
#[derive(Clone, Copy, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS), ts(rename = "RuleWanted"))]
#[serde(rename_all = "lowercase")]
pub enum Wanted {
    Live,
    Paused,
}

/// A change of a rule's state: `live` with the channels it tells from
/// then on, or `paused`. `live` without `targets` resumes a paused rule
/// with the channels it told.
#[derive(Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[serde(deny_unknown_fields)]
pub struct RuleStateChange {
    pub state: Wanted,
    #[serde(default)]
    #[cfg_attr(test, ts(optional))]
    pub targets: Option<Vec<i64>>,
}

/// Makes rule `id` live, pauses it or resumes it.
async fn state(
    State(s): State<Arc<Rules>>,
    Extension(person): Extension<Person>,
    Path(id): Path<String>,
    body: Body,
) -> Result<Response, Refusal> {
    let id = positive(&id, "rule")?;
    let asked: RuleStateChange = parsed(body).await?;
    let change = match (asked.state, asked.targets) {
        (Wanted::Paused, None) => Change::Pause { id },
        (Wanted::Live, None) => Change::Resume { id },
        (Wanted::Live, Some(to)) if to.is_empty() => {
            return Err(Refusal::bad("name at least one channel the rule tells"));
        }
        (Wanted::Live, Some(to)) => Change::Live {
            id,
            to: Targets::parse(to).map_err(Refusal::bad)?,
        },
        (Wanted::Paused, Some(_)) => {
            return Err(Refusal::bad("a paused rule takes no targets"));
        }
    };
    json(&change_by(&s, &person, change, format!("no rule {id}")).await?)
}

/// The tracker channel a ticket is opened in or forgotten.
#[derive(Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[serde(deny_unknown_fields)]
pub struct IssueLinkChange {
    pub channel: i64,
}

/// Opens a ticket for issue `id` by hand.
async fn open(
    State(s): State<Arc<Rules>>,
    Extension(person): Extension<Person>,
    Path(id): Path<String>,
    body: Body,
) -> Result<Response, Refusal> {
    let issue = positive(&id, "issue")?;
    let asked: IssueLinkChange = parsed(body).await?;
    let change = Change::Open {
        issue,
        channel: asked.channel,
        base: s.base.clone(),
    };
    json(&change_by(&s, &person, change, format!("no issue {issue}")).await?)
}

/// Forgets the ticket of issue `id` in a channel.
async fn unlink(
    State(s): State<Arc<Rules>>,
    Extension(person): Extension<Person>,
    Path(id): Path<String>,
    body: Body,
) -> Result<Response, Refusal> {
    let issue = positive(&id, "issue")?;
    let asked: IssueLinkChange = parsed(body).await?;
    let change = Change::Unlink {
        issue,
        channel: asked.channel,
    };
    json(&change_by(&s, &person, change, format!("no issue {issue}")).await?)
}

/// What a change did, in the words of its ledger row.
#[derive(Debug, Serialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct RuleChanged {
    pub summary: String,
}

/// Hands `change` by `person` to the writer with its ledger row. A
/// refusal of the change is a `404` when it is `missing`, the rule or
/// issue of the path, and a `409` otherwise, its row written all the same.
async fn change_by(
    s: &Rules,
    person: &Person,
    change: Change,
    missing: String,
) -> Result<RuleChanged, Refusal> {
    let reply = Arc::new(OnceLock::new());
    let action = change.action();
    let job = Job::RulePerson(PersonJob {
        by: person.email.as_str().to_owned(),
        change,
        reply: Arc::clone(&reply),
    });
    let job = super::recorded(person, action, What::default(), job);
    let known = |why: &str| matches!(reply.get(), Some(Said { outcome: Err(e), .. }) if e == why);
    let ended = super::submit(s.reads.writes(), job, known).await?;
    match (ended, reply.get()) {
        (Ok(()), Some(said)) => Ok(RuleChanged {
            summary: said.what.summary.clone(),
        }),
        (Ok(()), None) => Err(http::internal(anyhow::anyhow!("the writer left no reply")).into()),
        (Err(why), _) if why == missing => Err(Refusal::new(StatusCode::NOT_FOUND, why)),
        (Err(why), _) => Err(Refusal::new(StatusCode::CONFLICT, why)),
    }
}

/// The JSON body of a change, of at most [`MAX_BODY`] bytes.
async fn parsed<T: for<'de> Deserialize<'de>>(body: Body) -> Result<T, Refusal> {
    let bytes = body::read_small(body, MAX_BODY, super::account::BODY_TIMEOUT).await?;
    serde_json::from_slice(&bytes).map_err(|e| Refusal::bad(e.to_string()))
}

/// `id` of a `what` from a path: digits only, the first not `0`. Anything
/// else is a `404` that does not repeat the path.
fn positive(id: &str, what: &str) -> Result<i64, Refusal> {
    Some(id)
        .filter(|id| id.bytes().all(|b| b.is_ascii_digit()) && !id.starts_with('0'))
        .and_then(|id| id.parse().ok())
        .ok_or_else(|| Refusal::new(StatusCode::NOT_FOUND, format!("no such {what}")))
}
