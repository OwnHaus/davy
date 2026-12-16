//! The reads of the compare page: a comparison as `compare_cohorts`
//! answers it, with its distribution, and the values the builder offers.
//! Both answer only with `--unstable-compare`. See "Comparing cohorts" in
//! docs/design.md.

use super::{
    Refusal,
    issues::{Query, Reads},
    json,
};
use crate::{
    compare::{
        Dimension, Question, Refused, Window,
        values::{self, Ask},
        view::{self, Budget, Call, CompareView},
    },
    http::internal,
    retention::Defaults,
    time,
    traces::view::Missing,
};
use axum::{
    Router,
    extract::State,
    http::{StatusCode, Uri},
    response::Response,
    routing::get,
};
use serde::Serialize;
use std::sync::Arc;

/// A comparison as `compare_cohorts` answers it, and the states its notes
/// put in words as fields, so the page never reads the words.
#[derive(Serialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct ComparePage {
    #[serde(flatten)]
    #[cfg_attr(test, ts(flatten))]
    pub view: CompareView,
    /// Users are left out of every cohort, as their read ran out of time.
    pub users_cut: bool,
    /// No source read keeps any of the window, so nothing could match.
    pub none_kept: bool,
}

impl From<CompareView> for ComparePage {
    fn from(view: CompareView) -> Self {
        let read = view.read;
        Self {
            view,
            users_cut: read.users_cut,
            none_kept: read.none_kept,
        }
    }
}

/// The compare routes, none when `reads` has them off, so both answer
/// `404` as an unknown route does. Projects without a retention of their
/// own keep what `defaults` says.
pub fn routes(reads: Arc<Reads>, defaults: Defaults) -> Router {
    if !reads.compare() {
        return Router::new();
    }
    Router::new()
        .route("/ui/api/compare", get(compare))
        .route("/ui/api/compare/values", get(values))
        .with_state(Arc::new(Compare { reads, defaults }))
}

struct Compare {
    reads: Arc<Reads>,
    defaults: Defaults,
}

const REQUIRED: &str = "dimension is required: release, environment, project, service or attributes.<path>, such as attributes.resource.cloud.region";

async fn compare(State(c): State<Arc<Compare>>, uri: Uri) -> Result<Response, Refusal> {
    let known = ["project", "dimension", "value", "since", "until", "segment"];
    let (q, given) = Query::parse_many(&uri, &known, "value")?;
    let dimension = q.get("dimension").ok_or_else(|| Refusal::bad(REQUIRED))?;
    let values = (!given.is_empty()).then_some(given);
    let question = Question::parse(dimension, q.owned("project"), values).map_err(Refusal::bad)?;
    let segment = match q.get("segment") {
        None | Some("true") => true,
        Some("false") => false,
        Some(_) => return Err(Refusal::bad("segment is true or false")),
    };
    let now = time::now_ns();
    let window = window(&q, now)?;
    let defaults = c.defaults;
    let page = c
        .read("comparisons", move |data| {
            let call = Call {
                question: &question,
                window,
                segment,
                distribution: true,
            };
            view::build(data, &call, defaults, now, Budget::SERVED)
        })
        .await?;
    json(&ComparePage::from(page))
}

async fn values(State(c): State<Arc<Compare>>, uri: Uri) -> Result<Response, Refusal> {
    let q = Query::parse(&uri, &["project", "dimension", "since", "until"])?;
    let dimension = q.get("dimension").ok_or_else(|| Refusal::bad(REQUIRED))?;
    let dimension = Dimension::parse(dimension).map_err(Refusal::bad)?;
    let project = q.owned("project");
    dimension
        .takes_project(project.is_some())
        .map_err(Refusal::bad)?;
    let now = time::now_ns();
    let window = window(&q, now)?;
    let defaults = c.defaults;
    let list = c
        .read("comparisons", move |data| {
            let ask = Ask {
                dimension: &dimension,
                project: project.as_deref(),
                window: &window,
            };
            values::list(data, &ask, defaults, now, values::SERVED)
        })
        .await?;
    json(&list)
}

/// The window of `since` and `until` at `now`, unix nanoseconds, refused
/// as the tool refuses it.
fn window(q: &Query, now: i64) -> Result<Window, Refusal> {
    Window::parse(q.get("since"), q.get("until"), now).map_err(Refusal::bad)
}

impl Compare {
    /// Runs `f` on the data directory off the async threads, holding one
    /// of the search places, which `what` names in the refusal. A project
    /// unknown or being removed answers `404`, a refusal of the tool `400`.
    async fn read<T: Send + 'static>(
        &self,
        what: &str,
        f: impl FnOnce(&std::path::Path) -> anyhow::Result<T> + Send + 'static,
    ) -> Result<T, Refusal> {
        let permit = self.reads.search_permit(what)?;
        let data = self.reads.data().to_owned();
        let task = move || {
            let _permit = permit;
            f(&data)
        };
        let done = tokio::task::spawn_blocking(task).await.map_err(internal)?;
        done.map_err(|e| {
            if let Some(m) = e.downcast_ref::<Missing>() {
                return Refusal::new(StatusCode::NOT_FOUND, m.0.clone());
            }
            match e.downcast_ref::<Refused>() {
                Some(r) => Refusal::bad(r.0.clone()),
                None => e.into(),
            }
        })
    }
}
