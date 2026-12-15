//! `davy monitor`: uptime checks of a URL and heartbeats from cron jobs.
//! Writes from its own process, like the other commands that change the
//! database.

use super::{
    CheckUrl, Expect, NewMonitor, Target,
    checkin::MonitorSlug,
    cli_dns::{DnsEditFlags, DnsFlags},
    cli_domain::{DomainEditFlags, DomainFlags},
    cli_request::{self, RequestFlags},
    domain_store::ListedDomain,
    edit::Edit,
    http::{HttpTarget, Method},
    name::Host,
    store::{self, Listed, Request},
};
use crate::{text, time};
use clap::{ArgGroup, Args, Subcommand};
use std::{
    borrow::Cow,
    io::{Read, Write},
    path::{Path, PathBuf},
    time::Duration,
};

#[derive(Args)]
pub struct MonitorArgs {
    /// Turns on the parts of uptime checks that are not finished.
    #[arg(long, global = true, hide = true)]
    pub unstable_uptime: bool,
    #[command(subcommand)]
    pub command: Monitor,
}

#[derive(Subcommand)]
pub enum Monitor {
    /// Adds an HTTP check with --url, or a heartbeat with --heartbeat. Prints
    /// the monitor's ID and its URL or ping path.
    Add(Add),
    /// Prints each monitor with its state, last check and open incident.
    List {
        #[arg(long)]
        data: PathBuf,
        #[arg(long)]
        json: bool,
    },
    /// Changes a monitor in place: only the given flags change, and it keeps
    /// its ID, checks, incidents and heartbeat token. Prints what add prints.
    Edit(EditArgs),
    /// Deletes a monitor with its checks and incidents, and names each
    /// status page that loses its component.
    Remove {
        /// The ID that `davy monitor list` prints.
        id: i64,
        #[arg(long)]
        data: PathBuf,
    },
}

#[derive(Args)]
#[command(group(ArgGroup::new("target").required(true).args(["url", "heartbeat", "tcp", "dns"])))]
// As for edit below: the usage line names only the targets --help shows.
#[command(
    override_usage = "davy monitor add [OPTIONS] --data <DATA> <--url <URL>|--heartbeat> \
<PROJECT> <NAME>"
)]
#[command(group(ArgGroup::new("request").multiple(true).conflicts_with_all(["heartbeat", "tcp", "dns"]).args([
    "method", "header", "basic_auth", "bearer", "body", "expect_status", "no_redirects",
])))]
pub struct Add {
    /// The project slug whose channels get the alerts.
    project: String,
    /// A name for alerts and lists, such as `api health`.
    name: String,
    #[arg(long)]
    data: PathBuf,
    /// The URL to GET. A status of 400 or more is down. Its host and path show in lists, the
    /// web UI and to agents: put a secret in a header, not in the URL.
    #[arg(long)]
    url: Option<String>,
    #[command(flatten)]
    request: RequestFlags,
    /// Up only when the first 1 MiB of the body contains this text.
    #[arg(long, conflicts_with_all = ["no_keyword", "heartbeat", "tcp", "dns"])]
    keyword: Option<String>,
    /// Up only when the first 1 MiB of the body does not contain this text.
    #[arg(long, conflicts_with_all = ["heartbeat", "tcp", "dns"])]
    no_keyword: Option<String>,
    /// Expect a ping to /api/heartbeat/<token> every --every.
    #[arg(long)]
    heartbeat: bool,
    /// Connect to HOST:PORT, an IPv6 address in brackets. Up when the
    /// connection is made within the timeout.
    #[arg(long, hide = true, value_parser = Host::parse_with_port)]
    tcp: Option<(Host, u16)>,
    /// With --tcp, up only when a TLS handshake verifies the certificate
    /// for the host too. The target group takes one target, so refusing
    /// the others leaves only --tcp.
    #[arg(long, hide = true, conflicts_with_all = ["url", "heartbeat", "dns"])]
    tls: bool,
    #[command(flatten)]
    dns: DnsFlags,
    #[command(flatten)]
    domain: DomainFlags,
    /// Default 60s for --url, 1h for --heartbeat.
    #[arg(long, value_parser = duration)]
    every: Option<Duration>,
    /// Default 10s.
    #[arg(long, value_parser = duration, conflicts_with = "heartbeat")]
    timeout: Option<Duration>,
    /// How late a ping may be before the monitor is down. Default 5m.
    #[arg(long, value_parser = duration, conflicts_with_all = ["url", "tcp", "dns"])]
    grace: Option<Duration>,
    /// Also take Sentry SDK check-ins for this monitor slug. They ping the
    /// monitor but never change its --every or --grace. Anyone with the
    /// public project DSN can ping a guessable slug; keep it unset for token-only access.
    #[arg(long, conflicts_with_all = ["url", "tcp", "dns"])]
    slug: Option<String>,
    /// Warn this long before the certificate expires, 1d to 90d, or `off`.
    /// Default 14d, or a quarter of the certificate's lifetime when that
    /// is shorter.
    #[arg(long, hide = true, value_parser = tls_expiry, conflicts_with = "heartbeat")]
    tls_expiry: Option<Threshold>,
}

#[derive(Args)]
#[command(group(ArgGroup::new("change").required(true).multiple(true).args([
    "project", "name", "every", "url", "keyword", "no_keyword", "status_only", "timeout", "grace",
    "slug", "no_slug", "method", "header", "basic_auth", "bearer", "no_headers", "body", "no_body",
    "expect_status", "no_expect_status", "no_redirects", "redirects", "tls_expiry", "tcp", "tls",
    "no_tls", "dns", "record", "expect", "no_expect", "resolver", "no_resolver", "domain",
    "domain_expiry", "no_domain",
])))]
#[command(group(ArgGroup::new("search").args(["keyword", "no_keyword", "status_only"])))]
// clap lists every member of a required group in the usage line, hidden
// ones too, so this names the flags --help shows until step 17 unhides the rest.
// The error for a missing group lists them too, and has no override: it
// comes only when no target or change is given, and each flag it names
// says that it is off when given without --unstable-uptime.
#[command(
    override_usage = "davy monitor edit [OPTIONS] --data <DATA> <--project <PROJECT>|\
--name <NAME>|--every <EVERY>|--url <URL>|--keyword <KEYWORD>|--no-keyword <NO_KEYWORD>|\
--status-only|--timeout <TIMEOUT>|--grace <GRACE>|--slug <SLUG>|--no-slug> <ID>"
)]
#[expect(
    clippy::struct_excessive_bools,
    reason = "each bool is a flag of davy monitor edit that clap fills"
)]
pub struct EditArgs {
    /// The ID that `davy monitor list` prints.
    id: i64,
    #[arg(long)]
    data: PathBuf,
    /// Moves the monitor, with its checks and incidents, to this project slug.
    #[arg(long)]
    project: Option<String>,
    /// A name for alerts and lists, such as `api health`.
    #[arg(long)]
    name: Option<String>,
    /// How often an HTTP check runs, or a heartbeat expects a ping.
    #[arg(long, value_parser = duration)]
    every: Option<Duration>,
    /// The URL an HTTP check GETs. Its host and path show: put a secret in a header.
    #[arg(long)]
    url: Option<String>,
    #[command(flatten)]
    request: RequestFlags,
    /// Send no header.
    #[arg(long, hide = true, conflicts_with_all = ["header", "basic_auth", "bearer"])]
    no_headers: bool,
    /// Send no body.
    #[arg(long, hide = true, conflicts_with = "body")]
    no_body: bool,
    /// Up on every status below 400 again.
    #[arg(long, hide = true, conflicts_with = "expect_status")]
    no_expect_status: bool,
    /// Follow redirects again, for a GET, HEAD or OPTIONS check.
    #[arg(long, hide = true, conflicts_with = "no_redirects")]
    redirects: bool,
    /// Up only when the first 1 MiB of the body contains this text.
    #[arg(long)]
    keyword: Option<String>,
    /// Up only when the first 1 MiB of the body does not contain this text.
    #[arg(long)]
    no_keyword: Option<String>,
    /// Up on the status alone, without a keyword.
    #[arg(long)]
    status_only: bool,
    /// How long an HTTP check may take.
    #[arg(long, value_parser = duration)]
    timeout: Option<Duration>,
    /// How late a heartbeat's ping may be before the monitor is down.
    #[arg(long, value_parser = duration)]
    grace: Option<Duration>,
    /// Also take Sentry SDK check-ins for this monitor slug, as add --slug.
    #[arg(long, conflicts_with = "no_slug")]
    slug: Option<String>,
    /// Stop taking check-ins, so only the heartbeat token pings the monitor.
    #[arg(long)]
    no_slug: bool,
    /// Warn this long before the certificate expires, as add --tls-expiry.
    #[arg(long, hide = true, value_parser = tls_expiry)]
    tls_expiry: Option<Threshold>,
    /// The HOST:PORT a TCP check connects to.
    #[arg(long, hide = true, value_parser = Host::parse_with_port)]
    tcp: Option<(Host, u16)>,
    /// Make a TCP check verify a TLS handshake too.
    #[arg(long, hide = true, conflicts_with = "no_tls")]
    tls: bool,
    /// Make a TCP check stop at the connection, without TLS.
    #[arg(long, hide = true)]
    no_tls: bool,
    #[command(flatten)]
    dns: DnsEditFlags,
    #[command(flatten)]
    domain: DomainEditFlags,
    #[arg(long)]
    json: bool,
}

fn duration(s: &str) -> Result<Duration, String> {
    time::duration(s).ok_or_else(|| format!("expected 30s, 15m, 1h or 2d, got {s:?}"))
}

/// How long before `notAfter` a certificate warns, `None` for `off`.
#[derive(Clone, Copy, Debug)]
struct Threshold(Option<Duration>);

fn tls_expiry(s: &str) -> Result<Threshold, String> {
    if s == "off" {
        return Ok(Threshold(None));
    }
    let d = time::duration(s).ok_or_else(|| format!("expected 14d or off, got {s:?}"))?;
    Ok(Threshold(Some(d)))
}

/// Text from ingest with every control character replaced by U+FFFD, so a
/// stored string cannot move the cursor, retitle the terminal or split a line.
fn safe(s: &str) -> Cow<'_, str> {
    text::printable(s, char::REPLACEMENT_CHARACTER)
}

/// Runs `args` with the process's standard error and input.
pub fn main(out: &mut impl Write, args: MonitorArgs) -> anyhow::Result<()> {
    run(
        out,
        &mut std::io::stderr(),
        &mut std::io::stdin().lock(),
        args,
    )
}

/// Runs `args`. Notes go to `err`, so `out` holds only what scripts read,
/// and `@-` reads `stdin`.
pub fn run(
    out: &mut impl Write,
    err: &mut impl Write,
    stdin: &mut dyn Read,
    args: MonitorArgs,
) -> anyhow::Result<()> {
    let unstable = args.unstable_uptime;
    match args.command {
        Monitor::Add(args) => {
            let tcp = args.tcp.as_ref().map(|_| "--tcp");
            let tls = args.tls_expiry.map(|_| "--tls-expiry");
            let flag = args.request.given().or(tcp).or(tls);
            let flag = flag.or_else(|| args.dns.given());
            gate(unstable, flag.or_else(|| args.domain.given()))?;
            add(out, err, stdin, &args, unstable)?;
        }
        Monitor::List { data, json } => list(out, &data, json, unstable)?,
        Monitor::Edit(args) => {
            gate(unstable, args.unstable_flag())?;
            edit(out, err, stdin, args, unstable)?;
        }
        Monitor::Remove { id, data } => remove(out, &data, id, time::now_ms())?,
    }
    Ok(())
}

/// Refuses a flag of the unfinished uptime checks without
/// `--unstable-uptime`.
fn gate(unstable: bool, flag: Option<&str>) -> anyhow::Result<()> {
    match flag {
        Some(flag) if !unstable => {
            anyhow::bail!("{flag} is not finished, so it is off in this release")
        }
        _ => Ok(()),
    }
}

/// Removes a monitor and names each status page that loses its component,
/// in one transaction, so the names are the pages the removal changed.
fn remove(out: &mut impl Write, data: &Path, id: i64, now: i64) -> anyhow::Result<()> {
    let mut c = crate::store::open(data)?;
    let tx = c.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    let pages = crate::status::store::monitor_removed(&tx, id, now)?;
    anyhow::ensure!(store::remove(&tx, id)?, "no monitor {id}");
    tx.commit()?;
    for page in pages {
        writeln!(
            out,
            "status page {page} lost the component of monitor {id}, with its history"
        )?;
    }
    Ok(())
}

/// Adds a monitor, with the check that its project is live in the same
/// transaction, so a removal that commits in between cannot leave a
/// monitor the removal sweep has to find.
fn add(
    out: &mut impl Write,
    err: &mut impl Write,
    stdin: &mut dyn Read,
    args: &Add,
    unstable: bool,
) -> anyhow::Result<()> {
    let target = match (&args.url, &args.tcp, args.dns.target(args.timeout)?) {
        (_, _, Some(dns)) => dns,
        (Some(url), _, None) => Target::Http(http(url, args, stdin)?),
        (None, Some((host, port)), None) => Target::Tcp {
            host: host.clone(),
            port: *port,
            tls: args.tls,
            timeout: args.timeout.unwrap_or(super::DEFAULT_TIMEOUT),
        },
        (None, None, None) => Target::Heartbeat {
            grace: args.grace.unwrap_or(super::DEFAULT_GRACE),
            slug: args.slug.as_deref().map(slug).transpose()?,
        },
    };
    let mut m = NewMonitor::new(&args.name, target, args.every).map_err(anyhow::Error::msg)?;
    if let Some(Threshold(tls)) = args.tls_expiry {
        m = m.with_tls_expiry(tls).map_err(anyhow::Error::msg)?;
    }
    let m = args.domain.apply(m)?;
    let mut c = crate::store::open(&args.data)?;
    let tx = c.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    let project = crate::store::live_project(&tx, &args.project)?.map_err(anyhow::Error::msg)?;
    let added = store::add(&tx, project, &m, time::now_ms())?;
    tx.commit()?;
    writeln!(out, "{}\t{}", added.id, added.target)?;
    if let Some(note) = args.request.method.and_then(cli_request::note) {
        writeln!(err, "{note}")?;
    }
    if let Some(note) = args.dns.note(Path::new(super::dns_check::RESOLV_CONF)) {
        writeln!(err, "{note}")?;
    }
    // The hint names a flag that is off without --unstable-uptime.
    if let Some(hint) = args.domain.hint(&m).filter(|_| unstable) {
        writeln!(err, "{hint}")?;
    }
    if let Some(note) = args.domain.note() {
        writeln!(err, "{note}")?;
    }
    Ok(())
}

/// The HTTP check that `add` gives for `url`.
fn http(url: &str, args: &Add, stdin: &mut dyn Read) -> anyhow::Result<HttpTarget> {
    let r = &args.request;
    r.stdin_once()?;
    let expect = match (&args.keyword, &args.no_keyword) {
        (Some(k), _) => Expect::Keyword(k.clone()),
        (None, Some(k)) => Expect::NoKeyword(k.clone()),
        (None, None) => Expect::Status,
    };
    HttpTarget::new(
        CheckUrl::parse(url).map_err(anyhow::Error::msg)?,
        r.method.unwrap_or(Method::Get),
        r.headers(stdin, false)?.unwrap_or_default(),
        r.body(stdin)?,
        expect,
        r.expect_status.clone(),
        !r.no_redirects,
        args.timeout.unwrap_or(super::DEFAULT_TIMEOUT),
    )
    .map_err(anyhow::Error::msg)
}

impl EditArgs {
    /// The first flag given that `--unstable-uptime` turns on.
    fn unstable_flag(&self) -> Option<&'static str> {
        self.request.given().or_else(|| {
            [
                (self.no_headers, "--no-headers"),
                (self.no_body, "--no-body"),
                (self.no_expect_status, "--no-expect-status"),
                (self.redirects, "--redirects"),
                (self.tls_expiry.is_some(), "--tls-expiry"),
                (self.tcp.is_some(), "--tcp"),
                (self.tls, "--tls"),
                (self.no_tls, "--no-tls"),
            ]
            .into_iter()
            .find_map(|(given, flag)| given.then_some(flag))
            .or_else(|| self.dns.given())
            .or_else(|| self.domain.given())
        })
    }

    /// The change these flags make, without the project, which needs the
    /// store.
    fn change(&self, stdin: &mut dyn Read) -> anyhow::Result<Edit> {
        let r = &self.request;
        r.stdin_once()?;
        let expect = match (&self.keyword, &self.no_keyword, self.status_only) {
            (Some(k), _, _) => Some(Expect::Keyword(k.clone())),
            (None, Some(k), _) => Some(Expect::NoKeyword(k.clone())),
            (None, None, true) => Some(Expect::Status),
            (None, None, false) => None,
        };
        let slug = match (&self.slug, self.no_slug) {
            (Some(s), _) => Some(Some(slug(s)?)),
            (None, true) => Some(None),
            (None, false) => None,
        };
        let headers = if self.no_headers {
            Some(super::http::Headers::default())
        } else {
            r.headers(stdin, true)?
        };
        let body = if self.no_body {
            Some(None)
        } else {
            r.body(stdin)?.map(Some)
        };
        let statuses = if self.no_expect_status {
            Some(None)
        } else {
            r.expect_status.clone().map(Some)
        };
        let url = self.url.as_deref().map(CheckUrl::parse).transpose();
        Ok(self.domain.change(Edit {
            project: None,
            name: self.name.clone(),
            every: self.every,
            url: url.map_err(anyhow::Error::msg)?,
            expect,
            timeout: self.timeout,
            method: r.method,
            headers,
            body,
            statuses,
            redirects: (self.redirects || r.no_redirects).then_some(self.redirects),
            tls_expiry: self.tls_expiry.map(|Threshold(tls)| tls),
            grace: self.grace,
            slug,
            tcp: self.tcp.clone(),
            tls: (self.tls || self.no_tls).then_some(self.tls),
            ..self.dns.change()
        }))
    }
}

fn edit(
    out: &mut impl Write,
    err: &mut impl Write,
    stdin: &mut dyn Read,
    args: EditArgs,
    unstable: bool,
) -> anyhow::Result<()> {
    let mut change = args.change(stdin)?;
    let mut c = crate::store::open(&args.data)?;
    let tx = c.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    change.project = args
        .project
        .map(|slug| crate::store::live_project(&tx, &slug)?.map_err(anyhow::Error::msg))
        .transpose()?;
    // The sweep deletes a monitor of a project being removed, so an edit
    // would be lost, and moving the monitor out would keep it alive.
    let removing: bool = tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM monitors m JOIN removed_projects r ON r.id=m.project_id WHERE m.id=?1)",
        [args.id],
        |r| r.get(0),
    )?;
    if removing {
        anyhow::bail!("monitor {} belongs to a project being removed", args.id);
    }
    let edited = super::edit::edit(&tx, args.id, &change, time::now_ms())?;
    let row = args
        .json
        .then(|| store::one(&tx, args.id))
        .transpose()?
        .flatten();
    tx.commit()?;
    match row {
        Some(row) => writeln!(out, "{}", serde_json::to_string(&shown(row, unstable))?)?,
        None => writeln!(out, "{}\t{}", edited.monitor.id, edited.monitor.target)?,
    }
    match edited.dropped.as_slice() {
        [] => {}
        [one] => writeln!(err, "note: this edit dropped the header {}", safe(one))?,
        many => writeln!(
            err,
            "note: this edit dropped the headers {}",
            safe(&many.join(", "))
        )?,
    }
    if let Some(note) = change.method.and_then(cli_request::note) {
        writeln!(err, "{note}")?;
    }
    if let Some(note) = args.domain.note() {
        writeln!(err, "{note}")?;
    }
    Ok(())
}

fn slug(s: &str) -> anyhow::Result<MonitorSlug> {
    MonitorSlug::parse(s)
        .ok_or_else(|| anyhow::anyhow!("a slug is 1 to 50 characters of A-Z a-z 0-9 _ -"))
}

/// `m` without what `--unstable-uptime` turns on, unless it is given.
fn shown(mut m: Listed, unstable: bool) -> Listed {
    if !unstable {
        m.request = None;
        m.domain = None;
    }
    m
}

fn list(out: &mut impl Write, data: &Path, json: bool, unstable: bool) -> anyhow::Result<()> {
    let monitors: Vec<Listed> = store::list(&crate::store::open(data)?)?
        .into_iter()
        .map(|m| shown(m, unstable))
        .collect();
    if json {
        writeln!(out, "{}", serde_json::to_string(&monitors)?)?;
        return Ok(());
    }
    let at = |ms: Option<i64>| ms.map_or_else(|| "-".to_owned(), time::rfc3339_ms);
    for m in monitors {
        write!(
            out,
            "{}\t{}\t{}\t{}\t{}\t{}\t{}",
            m.id,
            safe(&m.project),
            safe(&m.name),
            m.state.as_str(),
            safe(&m.target),
            at(m.last_check_at),
            at(m.open_since)
        )?;
        if unstable {
            write!(
                out,
                "\t{}\t{}",
                m.request.as_ref().map_or_else(|| "-".into(), sends),
                m.domain.as_ref().map_or_else(|| "-".into(), domain)
            )?;
        }
        writeln!(out)?;
    }
    Ok(())
}

/// A monitor's domain in one column: its name, what Davy knows of its
/// registration and, when off, that it warns of nothing.
fn domain(d: &ListedDomain) -> String {
    let off = if d.expiry_s.is_none() {
        " (warning off)"
    } else {
        ""
    };
    format!(
        "{} {}{off}",
        safe(&d.name),
        safe(&d.registration.to_string())
    )
}

/// What an HTTP check sends, in one column: its method, header names, the
/// size of its body, its expected statuses and which redirects it follows.
fn sends(r: &Request) -> String {
    match r {
        Request::Sends {
            method,
            headers,
            body_bytes,
            statuses,
            redirects,
        } => {
            let mut s = vec![(*method).to_owned()];
            if !headers.is_empty() {
                s.push(format!("headers {}", safe(&headers.join(","))));
            }
            if let Some(n) = body_bytes {
                s.push(format!("body {n} bytes"));
            }
            if let Some(statuses) = statuses {
                s.push(format!("expect {statuses}"));
            }
            s.push(format!("redirects {}", redirects.as_str()));
            s.join(" ")
        }
        Request::Unreadable { unreadable } => format!("unreadable: {}", safe(unreadable)),
    }
}
