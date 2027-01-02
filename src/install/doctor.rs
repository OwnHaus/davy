//! `davy doctor` checks a running install. Each check that is not `ok` says
//! what fixes it. It reaches only the public URL and the SMTP server.

use super::{SMTP_FILE, Settings, TOKEN_FILE, encrypted_or_local, loopback, sh};
use crate::{
    alert::mail::Smtp,
    retention, secret, text,
    usage::{
        self,
        forecast::{Basis, Forecast, NoForecast},
    },
};
use serde::Serialize;
use std::path::{Path, PathBuf};
use std::time::Duration;
use std::{borrow::Cow, io::Write};
use url::Url;

const TIMEOUT: Duration = Duration::from_secs(5);
/// Davy's `initialize` reply is under 1 KiB.
const MAX_REPLY: usize = 64 * 1024;
const GIB: u64 = 1 << 30;

#[derive(clap::Args)]
pub struct Args {
    #[arg(long)]
    pub data: PathBuf,
    #[arg(long)]
    pub json: bool,
    /// The server's default log retention, as given to `davy serve`, which
    /// doctor cannot read from a running server. The disk forecast uses it
    /// for projects without a retention of their own.
    #[arg(long, default_value_t = retention::DEFAULT_LOG_DAYS)]
    pub log_retention_days: u32,
    /// The server's `--max-error-retention-days`. A project's own error
    /// retention above it counts as that maximum. Defaults to the one the
    /// last `davy serve` on this data started with.
    #[arg(long)]
    pub max_error_retention_days: Option<retention::Days>,
    /// The server's `--hot-days`, for the days the forecast takes as cold.
    #[arg(long, default_value_t = retention::HotDays::default())]
    pub hot_days: retention::HotDays,
    /// The server's `--reach`, which doctor cannot read from the server.
    /// With `public`, doctor names the checks and channels whose URL the
    /// server refuses, this host's own addresses included.
    #[arg(long, value_enum, default_value_t = crate::net::Reach::Any)]
    pub reach: crate::net::Reach,
    #[command(flatten)]
    pub traces: crate::traces::flags::Flags,
}

/// Ordered from the best to the worst.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Status {
    Ok,
    Warn,
    Fail,
}

#[derive(Debug, PartialEq, Serialize)]
pub struct Check {
    pub name: &'static str,
    pub status: Status,
    pub detail: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fix: Option<String>,
}

fn ok(name: &'static str, detail: impl Into<String>) -> Check {
    Check {
        name,
        status: Status::Ok,
        detail: printable(detail.into()),
        fix: None,
    }
}

/// An SMTP server or a path can put control characters into a check, and
/// they would move the cursor or retitle the terminal that prints it.
fn printable(s: String) -> String {
    match text::printable(&s, char::REPLACEMENT_CHARACTER) {
        Cow::Owned(clean) => clean,
        Cow::Borrowed(_) => s,
    }
}

fn not_ok(
    name: &'static str,
    status: Status,
    detail: impl Into<String>,
    fix: impl Into<String>,
) -> Check {
    Check {
        name,
        status,
        detail: printable(detail.into()),
        fix: Some(printable(fix.into())),
    }
}

impl Args {
    /// The server's retention: what the last `davy serve` on the data
    /// recorded, with the flags given in its place. A store that cannot be
    /// read gives the built-in defaults, so doctor still runs its checks,
    /// and the check of the store says what is wrong with it.
    fn defaults(&self) -> anyhow::Result<retention::Defaults> {
        crate::traces::flags::Server {
            logs: self.log_retention_days,
            max_errors: self.max_error_retention_days,
            hot_days: self.hot_days,
            traces: self.traces,
        }
        .defaults(retention::recorded::of(&self.data).unwrap_or_default())
    }
}

pub async fn run(out: &mut impl Write, args: &Args) -> anyhow::Result<()> {
    let mut checks = checks(&args.data, args.defaults()?, args.reach).await;
    let (d, now) = (sh(&args.data.to_string_lossy()), crate::time::now_ms());
    checks.push(expiry::expiry(&args.data, &d, now));
    checks.push(maintenance::maintenance(&args.data, &d, now));
    if args.json {
        #[derive(Serialize)]
        struct Report<'a> {
            checks: &'a [Check],
        }
        serde_json::to_writer_pretty(&mut *out, &Report { checks: &checks })?;
        writeln!(out)?;
    } else {
        // 13 fits the longest name, `status rollup`, so every detail starts
        // in the same column.
        for c in &checks {
            let status = format!("{:?}", c.status).to_lowercase();
            writeln!(out, "{status:<5} {:<13} {}", c.name, c.detail)?;
            if let Some(fix) = &c.fix {
                writeln!(out, "{:20}fix: {fix}", "")?;
            }
        }
    }
    let failed = checks.iter().filter(|c| c.status == Status::Fail).count();
    anyhow::ensure!(
        failed == 0,
        "{failed} of {} checks failed, run the fix under each",
        checks.len()
    );
    Ok(())
}

/// Runs every check against the data directory `data`, with `defaults`
/// the retention and `reach` the reach of the server that serves it.
pub async fn checks(
    data: &Path,
    defaults: retention::Defaults,
    reach: crate::net::Reach,
) -> Vec<Check> {
    let d = sh(&data.to_string_lossy());
    let mut checks = vec![data_dir(data, &d, current_user())];
    let token = std::fs::read_to_string(data.join(TOKEN_FILE)).ok();
    checks.push(token::file(&data.join(TOKEN_FILE), token.as_deref(), &d));
    match Settings::load(data) {
        Err(e) => checks.push(not_ok(
            "settings",
            Status::Fail,
            format!("{e:#}"),
            format!("davy setup --data {d} --public-url URL"),
        )),
        Ok(settings) => match settings.public_url() {
            Err(e) => checks.push(not_ok(
                "settings",
                Status::Fail,
                format!("{e:#}"),
                format!("davy setup --data {d} --public-url https://HOST"),
            )),
            Ok(url) => {
                checks.push(tls(&url, &settings.listen, &d));
                checks.extend(server(&url, token.as_deref(), &d).await);
                checks.push(smtp(data, &settings, &d).await);
                let env = crate::serve::env(data, |key| std::env::var(key).ok());
                checks.extend(oidc::oidc(data, &url, env, &d).await);
            }
        },
    }
    checks.push(logs(&crate::logs::dir(data)));
    let today = crate::time::day_of(crate::time::now_ns());
    checks.push(cold::cold(data, &d, today));
    checks.push(traces::traces(data, &d, today));
    checks.push(metrics::metrics(data, &d, today));
    let (dir, shown) = (data.to_path_buf(), d.clone());
    match tokio::task::spawn_blocking(move || store::store(&dir, &shown)).await {
        Ok(check) => checks.extend(check),
        Err(e) => checks.push(not_ok(
            "cold store",
            Status::Fail,
            e.to_string(),
            "run doctor again",
        )),
    }
    checks.push(davy::davy(data, &d, crate::time::now_ms()));
    checks.push(quota::quotas(data, &d, crate::time::now_ns()));
    checks.push(backup::backup(data, &d, crate::time::now_ms()));
    checks.push(channels::channels(data, &d));
    checks.push(reach::reach(data, reach, &d));
    checks.extend(status::status(data, crate::time::now_ms()));
    let (forecast, assumed) = forecast(data, defaults, crate::time::now_ns()).unzip();
    let errors_only = matches!(&forecast, Some(Ok(f)) if f.errors_only());
    let space = crate::traces::store::floor::statvfs(data).ok();
    let disk = disk(data, space.map(|(free, _)| free), forecast);
    let disk = assuming(disk, assumed.flatten(), errors_only);
    checks.push(traces::span_floor(disk, space));
    checks
}

/// Entries of the log directory `root` named like a day that Davy does not
/// search, write or delete, such as a day moved to another disk and linked
/// back. Logs of such a day fail to write.
fn logs(root: &Path) -> Check {
    let r = sh(&root.to_string_lossy());
    match crate::logs::store::strays(root) {
        Err(e) => not_ok(
            "logs",
            Status::Warn,
            format!("{e:#}"),
            format!("make {r} readable by the user Davy runs as"),
        ),
        Ok(strays) if strays.is_empty() => {
            ok("logs", "every day of logs is a directory of its own")
        }
        Ok(strays) => {
            let each: Vec<String> = strays
                .iter()
                .map(|s| format!("{:?} {}", s.name, s.why))
                .collect();
            not_ok(
                "logs",
                Status::Warn,
                format!("not searched, written or deleted: {}", each.join("; ")),
                format!("move each out of {r}, or put the day's own directory in its place"),
            )
        }
    }
}

/// `me` is the user doctor runs as. Another user who owns the directory
/// can read and change everything in it, whatever its mode says.
fn data_dir(data: &Path, d: &str, me: u32) -> Check {
    if !data.is_dir() {
        return not_ok(
            "data",
            Status::Fail,
            format!("{d} does not exist"),
            format!("davy setup --data {d} --public-url URL"),
        );
    }
    if let Some(owner) = other_owner(data, me) {
        return not_ok(
            "data",
            Status::Warn,
            format!("{d} belongs to user {owner}, and doctor runs as user {me}"),
            "run Davy and doctor as the user that owns the data directory (docs/install.md)",
        );
    }
    match open_mode(data) {
        Some(mode) => not_ok(
            "data",
            Status::Warn,
            format!("{d} can be read by other users (mode {mode:o})"),
            format!("chmod 700 {d}"),
        ),
        None => ok("data", format!("{d} is readable by its owner only")),
    }
}

fn tls(url: &Url, listen: &str, d: &str) -> Check {
    if url.scheme() == "https" {
        return ok("tls", format!("{url} uses https"));
    }
    if loopback(url) {
        return ok("tls", format!("{url} is plain http on this machine only"));
    }
    not_ok(
        "tls",
        Status::Fail,
        format!("{url} is plain http, so the admin token and events cross the network unencrypted"),
        format!(
            "put a TLS proxy such as Caddy in front of {listen}, then davy setup --data {d} --public-url https://HOST"
        ),
    )
}

/// The `initialize` request an MCP client sends first.
const INITIALIZE: &str = r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"davy-doctor","version":"1"}}}"#;

/// Whether the server answers at `url`, and whether its `/mcp` is Davy's,
/// started with the token in the data directory. The token is sent only over
/// https or to this machine.
async fn server(url: &Url, token: Option<&str>, d: &str) -> Vec<Check> {
    let start = format!(
        "start the server (davy setup --data {d} printed how) and read its log; behind a proxy, check that the proxy forwards to it"
    );
    let mut builder = reqwest::Client::builder()
        .timeout(TIMEOUT)
        .redirect(reqwest::redirect::Policy::none());
    if loopback(url) {
        builder = builder.no_proxy();
    }
    let client = match builder.build() {
        Ok(client) => client,
        Err(e) => {
            return vec![not_ok(
                "server",
                Status::Fail,
                crate::net::error_text(e),
                start,
            )];
        }
    };
    let answered = match client.get(url.clone()).send().await {
        Ok(r) => ok(
            "server",
            format!("{url} answers (HTTP {})", r.status().as_u16()),
        ),
        Err(e) => {
            return vec![not_ok(
                "server",
                Status::Fail,
                format!("{url} does not answer: {}", crate::net::error_text(e)),
                start,
            )];
        }
    };
    let Some(token) = token else {
        return vec![answered];
    };
    vec![answered, mcp(&client, url, token, d).await]
}

async fn mcp(client: &reqwest::Client, url: &Url, token: &str, d: &str) -> Check {
    use reqwest::{StatusCode, header};
    let mcp = url.join("mcp").unwrap_or_else(|_| url.clone());
    if !encrypted_or_local(url) {
        return not_ok(
            "mcp",
            Status::Warn,
            format!("{mcp} was not checked, so the token does not cross the network unencrypted"),
            "serve Davy over https, see the tls check",
        );
    }
    let restart = format!("restart the server, it reads {d}/token when it starts");
    let post = || {
        client
            .post(mcp.clone())
            .header(header::CONTENT_TYPE, "application/json")
            .header(header::ACCEPT, "application/json, text/event-stream")
            .body(INITIALIZE)
    };
    match post().send().await {
        Ok(r) if r.status() == StatusCode::UNAUTHORIZED => {}
        Ok(r) if r.status() == StatusCode::NOT_FOUND => {
            return not_ok(
                "mcp",
                Status::Fail,
                format!("{mcp} is not served, so the server runs without an admin token"),
                restart,
            );
        }
        Ok(r) => {
            return not_ok(
                "mcp",
                Status::Fail,
                format!(
                    "{mcp} answers HTTP {} without a token, so something other than Davy serves it",
                    r.status().as_u16()
                ),
                "check that the proxy forwards /mcp to Davy unchanged",
            );
        }
        Err(e) => return not_ok("mcp", Status::Fail, crate::net::error_text(e), restart),
    }
    let reply = match post().bearer_auth(secret::line(token)).send().await {
        Ok(r) => (r.status(), initialized(r).await),
        Err(e) => return not_ok("mcp", Status::Fail, crate::net::error_text(e), restart),
    };
    match reply {
        (StatusCode::OK, true) => ok("mcp", format!("{mcp} accepts the token")),
        (StatusCode::UNAUTHORIZED, _) => not_ok(
            "mcp",
            Status::Fail,
            format!("{mcp} refuses the token in {d}/token, so the server has another or none"),
            restart,
        ),
        (status, _) => not_ok(
            "mcp",
            Status::Fail,
            format!(
                "{mcp} answers HTTP {} to the token without an MCP reply",
                status.as_u16()
            ),
            "check that the proxy forwards /mcp to Davy unchanged, then read the server log",
        ),
    }
}

async fn smtp(data: &Path, settings: &Settings, d: &str) -> Check {
    let Ok(url) = std::fs::read_to_string(data.join(SMTP_FILE)) else {
        return ok(
            "smtp",
            "no SMTP server set, alerts go to webhooks and Slack only",
        );
    };
    let fix = format!(
        "check the host, port and login in {d}/{SMTP_FILE}, then davy setup again and restart the server"
    );
    let Some(from) = &settings.mail_from else {
        return not_ok(
            "smtp",
            Status::Fail,
            format!("{d}/{SMTP_FILE} is set and --mail-from is not"),
            format!("davy setup --data {d} --public-url URL --mail-from ADDRESS"),
        );
    };
    let checked = match Smtp::new(secret::line(&url), from) {
        Ok(smtp) => smtp.check().await,
        Err(e) => Err(format!("{e:#}")),
    };
    match checked {
        Ok(()) => ok("smtp", "the SMTP server accepts a connection"),
        Err(e) => not_ok(
            "smtp",
            Status::Fail,
            format!("the SMTP server refused: {e}"),
            fix,
        ),
    }
}

/// Whether `r` is the JSON-RPC reply to [`INITIALIZE`], read up to
/// [`MAX_REPLY`] bytes.
async fn initialized(mut r: reqwest::Response) -> bool {
    let mut body = Vec::new();
    while let Ok(Some(chunk)) = r.chunk().await {
        if body.len() + chunk.len() > MAX_REPLY {
            return false;
        }
        body.extend_from_slice(&chunk);
    }
    serde_json::from_slice::<serde_json::Value>(&body).is_ok_and(|v| {
        v["jsonrpc"] == "2.0" && v["id"] == 1 && v["result"]["serverInfo"]["name"].is_string()
    })
}

/// The disk forecast at `now_ns`, `None` while the data directory has no
/// database to read, with the default log retention it assumed for a
/// project without its own.
fn forecast(
    data: &Path,
    defaults: retention::Defaults,
    now_ns: i64,
) -> Option<(Result<Forecast, NoForecast>, Option<u32>)> {
    if !data.join(crate::store::DB_FILE).exists() {
        return None;
    }
    let request = usage::Request {
        project: None,
        since: None,
        what_if: usage::forecast::WhatIf::default(),
        defaults,
    };
    let report = crate::query::open(data).and_then(|c| usage::report(&c, data, &request, now_ns));
    Some(match report {
        Ok(r) => (r.forecast, r.default_log_days),
        Err(e) => (Err(NoForecast::Failed(format!("{e:#}"))), None),
    })
}

/// `disk` with the default log retention its forecast assumed, which
/// doctor cannot read from a running server. A forecast on errors alone
/// takes no log retention.
fn assuming(mut disk: Check, days: Option<u32>, errors_only: bool) -> Check {
    if let Some(n) = days.filter(|_| !errors_only) {
        let note = format!(", assuming {n} days of logs for projects without their own");
        disk.detail.push_str(&note);
    }
    disk
}

/// Free space, and when the forecast puts the disk full: a warning under
/// 14 days, a failure under 2. A worst case, which mixed log retentions
/// give, only warns until the disk is past its limit when the estimate
/// puts the disk full later: the disk may never fill on its day. So does
/// a first day, which rests on hours of logs.
/// Only low free space or few days left advise a shorter retention; a
/// forecast missing for another reason has a fix of its own.
fn disk(data: &Path, free: Option<u64>, forecast: Option<Result<Forecast, NoForecast>>) -> Check {
    let d = sh(&data.to_string_lossy());
    // Logs that add nothing leave error retention to shorten.
    let signal = match &forecast {
        Some(Ok(f)) if f.errors_only() => "errors",
        _ => "logs",
    };
    let retention = format!("davy project retention SLUG --data {d} --{signal} N");
    let (by_free, free) = match free {
        None => (Status::Warn, "free space is unknown".to_owned()),
        Some(b) if b < GIB => (Status::Fail, format!("{} MiB free", b >> 20)),
        Some(b) if b < 5 * GIB => (Status::Warn, format!("{} GiB free", b / GIB)),
        Some(b) => (Status::Ok, format!("{} GiB free", b / GIB)),
    };
    let mut space_fix = format!("shorten retention with {retention}, or add disk");
    let (days, said, missing) = match forecast {
        None => (Status::Ok, String::new(), (Status::Ok, None)),
        Some(Err(why)) => (
            Status::Ok,
            format!(", no forecast: {why}"),
            missing(data, &why),
        ),
        Some(Ok(f)) => {
            if let Some(hours) = first_day(&f) {
                space_fix = format!(
                    "the day rests on {hours:.1} hours of logs and the footprint benchmark; run doctor again once a whole day has closed before you shorten a retention with {retention}, or add disk"
                );
            } else if f.worst_case() {
                space_fix = format!(
                    "the day takes the logs of every project as kept {} days; watch free space over a few days before you shorten a retention with {retention}, or add disk",
                    f.longest_days
                );
            }
            let (status, said) = by_days(&f);
            (status, said + &by_estimate(&f), (Status::Ok, None))
        }
    };
    let space = worse(by_free, days);
    let fixes: Vec<String> = [(space != Status::Ok).then_some(space_fix), missing.1]
        .into_iter()
        .flatten()
        .collect();
    Check {
        name: "disk",
        status: worse(space, missing.0),
        detail: printable(free + &said),
        fix: (!fixes.is_empty()).then(|| printable(fixes.join("; "))),
    }
}

/// What a forecast missing for `why` says about the data directory
/// `data`, and what to do. Too little history is a new server. Anything
/// else hides a forecast that may say the disk fills, but a shorter
/// retention would not bring it back. A database or disk that cannot be
/// read has no fix beyond what its error says.
fn missing(data: &Path, why: &NoForecast) -> (Status, Option<String>) {
    let logs = sh(&data.join(crate::logs::DIR).to_string_lossy());
    match why {
        NoForecast::History(_) => (Status::Ok, None),
        NoForecast::Stopped(_) => (
            Status::Warn,
            Some(format!(
                "watch free space yourself: the forecast reads at most {} entries in {} s, files in {} that are not Davy's included",
                usage::disk::MAX_ENTRIES,
                usage::disk::MAX_TIME.as_secs(),
                sh(&data.to_string_lossy())
            )),
        ),
        NoForecast::LogsLeftOut(_) => (
            Status::Warn,
            Some(format!(
                "a forecast needs {logs} to be a directory on the filesystem of the data directory, not a link or a mount, that the user running doctor may read in full"
            )),
        ),
        NoForecast::Failed(_) => (Status::Warn, None),
    }
}

/// The hours of logs counted, when the forecast rests on them alone: a
/// new server without a whole closed day.
fn first_day(f: &Forecast) -> Option<f64> {
    let logs = f.logs.as_ref().filter(|l| l.basis == Basis::FirstDay)?;
    Some(usage::forecast::hours(logs.counted_ns.unwrap_or(0)))
}

/// What the forecast's days left say, which alone decide its status. A
/// worst case that may fill later, or a first day, only warns until the
/// disk is past its limit: the one may never fill on its day, the other
/// rests on hours of logs.
fn by_days(f: &Forecast) -> (Status, String) {
    let Some(n) = f.days_left else {
        let said = match f.errors {
            _ if f.beyond_10_years => ", forecast full beyond 10 years at the current rate",
            Some(_) if f.errors_only() => ", errors never fill it at the current rate",
            Some(_) => ", logs and errors never fill it at the current rate",
            None => ", logs never fill it at the current rate",
        };
        return (Status::Ok, said.to_owned());
    };
    let unit = if n == 1 { "day" } else { "days" };
    let status = match n {
        0..2 if n > 0 && (may_fill_later(f) || first_day(f).is_some()) => Status::Warn,
        0..2 => Status::Fail,
        2..14 => Status::Warn,
        _ => Status::Ok,
    };
    let on = f.full_on.map(|on| format!("on {on}, ")).unwrap_or_default();
    let earliest = if f.worst_case() && n > 0 {
        format!(
            " at the earliest at the current rate, if every project kept logs {} days",
            f.longest_days
        )
    } else {
        String::new()
    };
    let thin = first_day(f)
        .filter(|_| n > 0)
        .map(|h| format!(", a first day forecast from {h:.1} hours of logs, low confidence"))
        .unwrap_or_default();
    (
        status,
        format!(", forecast full {on}in {n} {unit}{earliest}{thin}"),
    )
}

/// Whether a worst case may fill later than its day: the estimate puts
/// the disk full later, or never, or there is none. Where the estimate
/// lands on the bound's day, the projects' own retentions do not save it.
fn may_fill_later(f: &Forecast) -> bool {
    f.worst_case()
        && f.estimate.is_none_or(|e| {
            e.fill
                .days_left
                .is_none_or(|n| f.days_left.is_some_and(|b| n > b))
        })
}

/// The estimate's day where it differs from the bound's. It never raises
/// the status, as it assumes every project's logs pack alike and the
/// forecast never puts it before the bound. It only lets a worst case
/// under 2 days that it puts later warn instead of fail, see
/// [`may_fill_later`].
fn by_estimate(f: &Forecast) -> String {
    let Some(e) = f.estimate else {
        return String::new();
    };
    let fill = e.fill;
    if fill.days_left == f.days_left && fill.beyond_10_years == f.beyond_10_years {
        return String::new();
    }
    let when = match (fill.days_left, fill.full_on) {
        (Some(n), Some(on)) => format!(
            "full on {on}, in {n} {}",
            if n == 1 { "day" } else { "days" }
        ),
        _ if fill.beyond_10_years => "full beyond 10 years".to_owned(),
        _ => "never full".to_owned(),
    };
    format!("; {}, the estimate is {when}", f.estimate_takes())
}

fn worse(a: Status, b: Status) -> Status {
    a.max(b)
}

#[path = "doctor_backup.rs"]
mod backup;
#[path = "doctor_channels.rs"]
mod channels;
#[path = "doctor_cold.rs"]
mod cold;
#[path = "doctor_davy.rs"]
mod davy;
#[path = "doctor_expiry.rs"]
mod expiry;
#[path = "doctor_maintenance.rs"]
mod maintenance;
#[path = "doctor_metrics.rs"]
mod metrics;
#[path = "doctor_oidc.rs"]
mod oidc;
#[path = "doctor_owner.rs"]
mod owner;
#[path = "doctor_status.rs"]
mod status;
#[path = "doctor_store.rs"]
mod store;
use owner::{current_user, open_mode, other_owner};
#[cfg(test)]
#[path = "doctor_disk_tests.rs"]
mod disk_tests;
#[cfg(test)]
#[path = "doctor_forecast_tests.rs"]
mod forecast_tests;
#[path = "doctor_quota.rs"]
mod quota;
#[path = "doctor_reach.rs"]
mod reach;
#[cfg(test)]
#[path = "doctor_tests.rs"]
mod tests;
#[path = "doctor_token.rs"]
mod token;
#[path = "doctor_traces.rs"]
mod traces;
