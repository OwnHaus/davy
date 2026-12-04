//! `davy project traces`: shows or sets a project's keep rate, the share
//! of its traces Davy keeps. A running server reads the change within
//! [`crate::quota::RELOAD_EVERY`], with the quotas.

use super::keep::Keep;
use crate::store;
use anyhow::Result;
use clap::Parser;
use rusqlite::{Connection, params};
use serde_json::json;
use std::{io::Write, path::PathBuf};

#[derive(Parser)]
pub struct Args {
    /// Project slug.
    pub slug: String,
    #[arg(long)]
    pub data: PathBuf,
    /// The share of traces to keep, whole, from 0 to 1: 0.1 keeps a tenth,
    /// 1 every span the SDK sends (the default), and 0 turns traces off,
    /// which tells SDKs to send none for an hour at a time.
    #[arg(long, value_name = "RATE", value_parser = rate, allow_hyphen_values = true)]
    pub keep: Option<Rate>,
    /// Prints the same as JSON.
    #[arg(long)]
    pub json: bool,
}

/// A keep rate given on the command line, `None` for 1, every span.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Rate(pub Option<Keep>);

fn rate(s: &str) -> Result<Rate, String> {
    Keep::parse(s).map(Rate)
}

/// Applies `args` and prints the project's keep rate.
pub fn run(out: &mut impl Write, args: &Args) -> Result<()> {
    let c = store::open(&args.data)?;
    let id = store::project_by_slug(&c, &args.slug)?;
    if let Some(Rate(keep)) = args.keep {
        store_keep(&c, id, keep)?;
    }
    let keep = of(&c, id)?;
    if args.json {
        writeln!(out, "{}", json!({"keep": keep.map(Keep::rate)}))?;
    } else {
        let shown = match keep {
            None => "every span the SDK sends, the default".to_owned(),
            Some(k) if k.off() => "0, traces are off".to_owned(),
            Some(k) => format!("{} of traces, whole", k.rate()),
        };
        write!(
            out,
            "project: {}\nkeep: {shown}\nA running server applies a change within {} s.\n",
            args.slug,
            crate::quota::RELOAD_EVERY.as_secs(),
        )?;
    }
    Ok(())
}

/// The keep rate of `project`, `None` for every span.
pub fn of(c: &Connection, project: i64) -> Result<Option<Keep>> {
    let rate: Option<f64> = c.query_row(
        "SELECT traces_keep FROM projects WHERE id=?1",
        [project],
        |r| r.get(0),
    )?;
    Ok(Keep::of_column(rate))
}

/// Stores the keep rate of `project`, `NULL` for every span.
pub fn store_keep(c: &Connection, project: i64, keep: Option<Keep>) -> Result<()> {
    c.execute(
        "UPDATE projects SET traces_keep=?2 WHERE id=?1",
        params![project, keep.map(Keep::rate)],
    )?;
    Ok(())
}

#[cfg(test)]
#[path = "project_tests.rs"]
mod tests;
