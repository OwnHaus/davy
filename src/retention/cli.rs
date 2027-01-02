//! `davy project retention`: a person's change of a project's retention,
//! made while the server's writers hold off the cuts it replaces.

use super::{Change, Days, Lock, Setting};
use crate::{ledger, store};
use anyhow::Result;
use std::{io::Write, path::PathBuf};

#[derive(clap::Args)]
pub struct Args {
    /// The project's slug.
    pub slug: String,
    #[arg(long)]
    pub data: PathBuf,
    /// Days of logs to keep, 1 to 36500, or `default` for the server's.
    #[arg(long, value_parser = Setting::parse)]
    pub logs: Option<Setting>,
    /// Days of errors to keep, by when Davy received them: events,
    /// their issues and user feedback. 1 to 36500, or `default`.
    #[arg(long, value_parser = Setting::parse)]
    pub errors: Option<Setting>,
    /// Days of spans to keep, by when they ended, 1 to 36500, or
    /// `default`.
    #[arg(long, value_parser = Setting::parse)]
    pub traces: Option<Setting>,
    /// Days of metrics to keep, 1 to 36500, or `default`, hidden until
    /// metrics are done ("Metrics" in docs/design.md).
    #[arg(long, hide = true, value_parser = Setting::parse)]
    pub metrics: Option<Setting>,
    /// The server's --max-error-retention-days, if it has one. The
    /// output then adds errors_kept_days: the days the server keeps
    /// the project's errors, null where it follows the server default.
    #[arg(long)]
    pub max_error_retention_days: Option<Days>,
}

/// Stores the change `args` asks for, or only reads the settings without
/// one, and prints the project's own settings as JSON.
pub fn run(out: &mut impl Write, args: &Args) -> Result<()> {
    let c = store::open(&args.data)?;
    let change = Change {
        project: args.slug.clone(),
        logs_days: args.logs,
        errors_days: args.errors,
        traces_days: args.traces,
        metrics_days: args.metrics,
    };
    let stored = if change.is_empty() {
        super::stored(&c, &change.project)?.ok_or_else(|| super::unknown(&change.project))
    } else {
        // A server's log, trace and metric writers may be deleting by the
        // settings this replaces, so the change waits for them.
        let lock = |dir: &std::path::Path| Lock::default().with_dir(dir).waiting(super::CLI_WAIT);
        let data_lock = lock(&args.data);
        let _held = data_lock.hold_all()?;
        // Only the trace writer takes the trace retention lock, and only
        // on a trace directory: without one no cut runs by the setting
        // this replaces. One a 0.5.x server or a restore left has no lock
        // directory yet, made here as the writer makes it. Metrics alike.
        let spans = crate::traces::store::dir(&args.data);
        let metrics = crate::metrics::writer::dir(&args.data);
        let trace_dir = crate::traces::store::lock_dir(&spans);
        let metric_dir = crate::metrics::retention::lock_dir(&metrics);
        let (trace_lock, metric_lock) = (lock(&trace_dir), lock(&metric_dir));
        let _traces = held(args.traces.is_some(), &spans, &trace_dir, &trace_lock)?;
        let _metrics = held(args.metrics.is_some(), &metrics, &metric_dir, &metric_lock)?;
        let what = ledger::describe::retention(&change);
        let entry = ledger::Entry::of(ledger::Who::Cli, "set_retention", what);
        ledger::recorded(&c, entry, |c| super::set(c, &change, super::By::Person))?
    };
    let stored = stored.map_err(anyhow::Error::msg)?;
    let mut shown = serde_json::json!({
        "project": change.project,
        "logs_days": stored.logs_days,
        "errors_days": stored.errors_days,
        "traces_days": stored.traces_days,
    });
    if let Some(days) = stored.metrics_days {
        shown["metrics_days"] = serde_json::json!(days);
    }
    if let Some(max) = args.max_error_retention_days {
        shown["errors_kept_days"] = serde_json::json!(stored.errors_days.map(|d| d.min(max)));
    }
    writeln!(out, "{shown}")?;
    Ok(())
}

/// `lock` held on `dir`, the lock directory of a writer's `root`, when
/// `changed` and the writer has a directory.
fn held<'a>(
    changed: bool,
    root: &std::path::Path,
    dir: &std::path::Path,
    lock: &'a Lock,
) -> Result<Option<super::Held<'a>>> {
    if !changed || !root.is_dir() {
        return Ok(None);
    }
    std::fs::create_dir_all(dir)?;
    Ok(Some(lock.hold_all()?))
}
