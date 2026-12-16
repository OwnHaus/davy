//! `compare_cohorts` on `/mcp`, behind `--unstable-compare` until the
//! feature opens: it answers what [`crate::compare::view::build`] builds.
//! See "Comparing cohorts" in docs/design.md.

use super::{Reply, Tools, json};
use crate::{
    compare::{
        Question, Window, spans, sqlite,
        view::{self, Budget, Call},
    },
    time,
};
use rmcp::{
    handler::server::{router::tool::ToolRouter, wrapper::Parameters},
    schemars::JsonSchema,
    tool, tool_router,
};
use serde::Deserialize;

/// What `schema` says of the comparison, with the flag only.
pub(super) const SCHEMA_NOTE: &str = "
compare_cohorts counts errors from event_hourly, sessions from release_sessions, users from release_users and latency from the spans. Its answer: dimension, project, since, until, hours, users_days {from, to}; cohorts, each with value, seen {from, to}, errors {events, errors, per_hour, per_1k_sessions, issues, top_issues [{id, title, events, only_here}]}, sessions {started, errored, crashed, abnormal, crash_free, errored_share}, users {users, errored_users, crashed_users, crash_free_users}, spans {count, errors, error_rate, p50_ms, p95_ms, p99_ms, max_ms} and bins; edges_ms; from and unscanned_to {errors, sessions, spans}; cold; sample_rate {low, high}; notes. A block left out was not measured; a zero was measured. only_here is left out for the dimension project and when a budget cut the errors, so its absence is not false.";

#[derive(Deserialize, JsonSchema)]
#[schemars(crate = "rmcp::schemars")]
#[serde(deny_unknown_fields)]
pub(super) struct CompareCohorts {
    /// release, environment, project, service or attributes.<path>, such as attributes.resource.cloud.region.
    dimension: String,
    /// The values compared, 2 to 6, each one cohort, matched byte for byte, case included: releases, environments, project slugs, services or attribute values. Leave out for release only, to compare the project's two newest releases.
    values: Option<Vec<String>>,
    /// Project slug. Required for every dimension but project, whose values are the slugs.
    project: Option<String>,
    /// RFC 3339 timestamp or a duration back from now: 1h, 2d, 30d. Default 7d. Floored to the start of its hour.
    since: Option<String>,
    /// RFC 3339 timestamp or a duration back from now. Default now. Raised to the end of its hour.
    until: Option<String>,
    /// true (the default) reads entry spans only, the root span of each service's part of a trace; false reads every span.
    segment: Option<bool>,
    /// true adds edges_ms and each cohort's bins, its spans between them. Default false.
    distribution: Option<bool>,
}

#[tool_router(router = compare_router, vis = "pub(super)")]
impl Tools {
    #[tool(
        description = "Compare 2 to 6 cohorts side by side over one window: whether a release made things worse, or whether one environment, project, service or region is slower or fails more than another. A cohort is one value of one dimension. release, environment and project read errors (the event_hourly rollup), sessions and users (release_sessions and release_users) and spans; service and attributes.<path>, such as attributes.resource.cloud.region, read spans only. values are 2 to 6, matched byte for byte, case included; release_health and span_stats list the values to compare. For release only, values may be left out: the call then compares the project's two newest releases first seen before until, in errors or in sessions, as a release with sessions and no error counts too, the newer first, and notes names them. project is the project's slug, required for every dimension but project, whose values are the slugs. since (default 7d) and until (default now) are taken to whole UTC hours, 1 to 2161 (90 days and the hour they start in). Returns dimension, project, since, until, hours, users_days (the UTC days users are counted over) and cohorts in the order given, each with value; seen {from, to}, the first and last hour with an event or a session; errors {events, errors (of level error or fatal), per_hour, per_1k_sessions, issues, top_issues [{id, title, events, only_here}]}, only_here left out for the dimension project, where two projects never share an issue, and when a budget cut the errors, so a missing only_here is not false; sessions {started, errored, crashed, abnormal, crash_free, errored_share}; users {users, errored_users, crashed_users, crash_free_users}; spans {count, errors, error_rate, p50_ms, p95_ms, p99_ms, max_ms} of entry spans, or of every span with segment false; and with distribution true, bins, the cohort's spans between the shared edges_ms. A block the dimension does not read is left out, so a missing block means not measured and a zero means measured, none; users is left out of a cohort without users, as server SDKs send none. from {errors, sessions, spans} says where a source starts later than since, as retention keeps no older data: errors, sessions and users are read over the same whole hours, from the later of where errors and sessions are kept, and users_days are the days those touch, left out with a from of until, when nothing of the window is kept and those count zero; unscanned_to {errors, sessions, spans} where a budget cut it (1 s for errors, sessions and users together, 5 s for spans): what ends before it may be missing. cold and sample_rate are as span_stats gives them. notes says which values matched nothing, why a percentile is left out, and when users were left out. Percentiles are within 1%, and counts are of what is stored, never scaled. An unknown project and one being removed are refused. Read-only."
    )]
    async fn compare_cohorts(&self, Parameters(req): Parameters<CompareCohorts>) -> Reply {
        let defaults = self.retention;
        self.blocking(move |data| {
            let question = Question::parse(&req.dimension, req.project, req.values)
                .map_err(anyhow::Error::msg)?;
            let now = time::now_ns();
            let window = Window::parse(req.since.as_deref(), req.until.as_deref(), now)
                .map_err(anyhow::Error::msg)?;
            let call = Call {
                question: &question,
                window,
                segment: req.segment.unwrap_or(true),
                distribution: req.distribution.unwrap_or(false),
            };
            json(&view::build(data, &call, defaults, now, budget())?)
        })
        .await
    }
}

/// `tools` with `compare_cohorts` when `on`, as `--unstable-compare`
/// asks.
pub(super) fn added(tools: ToolRouter<Tools>, on: bool) -> ToolRouter<Tools> {
    if on {
        tools + Tools::compare_router()
    } else {
        tools
    }
}

/// What `schema` adds of the comparison: [`SCHEMA_NOTE`] on a server
/// whose `tools` hold `compare_cohorts`, else nothing.
pub(super) fn schema_note(tools: &ToolRouter<Tools>) -> &'static str {
    if tools.has_route("compare_cohorts") {
        SCHEMA_NOTE
    } else {
        ""
    }
}

/// The budgets of the reads. In tests each has an hour, so a loaded
/// machine cuts no read of a fixture short.
fn budget() -> Budget {
    let hour = std::time::Duration::from_secs(3_600);
    let (sqlite, spans) = if cfg!(test) {
        (hour, hour)
    } else {
        (sqlite::BUDGET, spans::BUDGET)
    };
    Budget { sqlite, spans }
}

#[cfg(test)]
#[path = "mcp_compare_tests.rs"]
mod tests;
