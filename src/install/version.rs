//! `davy version`: what this binary is, for a script that checks what runs
//! before a restore or an upgrade. `davy --version` prints the version
//! alone; this adds the database schema it writes and how it was built.

use crate::store::SCHEMA_VERSION;
use serde::Serialize;
use std::io::Write;

#[derive(clap::Args)]
pub struct Args {
    #[arg(long)]
    pub json: bool,
}

/// What `davy version` prints.
#[derive(Debug, PartialEq, Eq, Serialize)]
pub struct Version {
    pub version: &'static str,
    /// The schema version of the database this binary migrates to. A
    /// backup taken at a higher one restores only with a newer Davy.
    pub schema: u32,
    pub build: Build,
}

/// How the binary was built, as `build.rs` saw it.
#[derive(Debug, PartialEq, Eq, Serialize)]
pub struct Build {
    /// The target triple, such as `x86_64-unknown-linux-musl`.
    pub target: &'static str,
    /// `release`, or `debug` for a build without optimizations.
    pub profile: &'static str,
    /// Whether the web UI is in the binary. Without it, `/ui/` says so.
    pub ui: bool,
}

/// This binary's version, schema and build.
#[must_use]
pub fn this() -> Version {
    Version {
        version: env!("CARGO_PKG_VERSION"),
        schema: SCHEMA_VERSION,
        build: Build {
            target: env!("DAVY_TARGET"),
            profile: env!("DAVY_PROFILE"),
            ui: crate::ui::embedded(),
        },
    }
}

pub fn run(out: &mut impl Write, args: &Args) -> anyhow::Result<()> {
    let v = this();
    if args.json {
        writeln!(out, "{}", crate::text::json(&v, true)?)?;
        return Ok(());
    }
    let ui = if v.build.ui { "with" } else { "without" };
    writeln!(
        out,
        "davy {}, database schema {}, built for {} ({}) {ui} the web UI",
        v.version, v.schema, v.build.target, v.build.profile
    )?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_version_names_the_schema_and_the_build() {
        let mut out = Vec::new();
        run(&mut out, &Args { json: true }).unwrap();
        let v: serde_json::Value = serde_json::from_slice(&out).unwrap();
        assert_eq!(v["version"], env!("CARGO_PKG_VERSION"));
        assert_eq!(v["schema"], SCHEMA_VERSION);
        // The tests build for the host, without optimizations.
        let target = v["build"]["target"].as_str().unwrap();
        assert!(target.contains(std::env::consts::ARCH), "{target}");
        // A triple: macOS is `darwin` in it, so the OS is not compared.
        assert!(target.split('-').count() >= 3, "{target}");
        assert_eq!(v["build"]["profile"], "debug");
        assert_eq!(v["build"]["ui"], crate::ui::embedded());
        let mut text = Vec::new();
        run(&mut text, &Args { json: false }).unwrap();
        let text = String::from_utf8(text).unwrap();
        let schema = format!("database schema {SCHEMA_VERSION}, built for {target} (debug)");
        assert!(text.contains(&schema), "{text}");
    }
}
