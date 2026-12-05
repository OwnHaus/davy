//! `davy serve`. A flag that is not given comes from what `davy setup` wrote
//! into the data directory, so a service file needs no more than `--data`
//! and holds nothing a less trusted user could have chosen.

use crate::{
    alert, http,
    install::{self, SMTP_FILE, Settings, TOKEN_FILE},
    retention, secret,
    token::Token,
};
use std::path::{Path, PathBuf};
use url::Url;

#[derive(clap::Args)]
pub struct Args {
    #[arg(long)]
    pub data: PathBuf,
    /// Defaults to the address in DATA/setup.json.
    #[arg(long)]
    pub listen: Option<String>,
    /// Defaults to the public URL in DATA/setup.json.
    #[arg(long)]
    pub public_url: Option<Url>,
    /// Days of logs a project keeps unless it has a setting of its own, 1 to
    /// 36,500. Change one project with `davy project retention`. Lowering
    /// it deletes the older logs of every project without a setting of its
    /// own, within a minute and for good.
    #[arg(long, default_value_t = retention::DEFAULT_LOG_DAYS)]
    pub log_retention_days: u32,
    /// Days of errors a project keeps unless it has a setting of its own, 1
    /// to 36,500, by when Davy received them. The default keeps them all.
    /// Lowering it deletes the older errors of every project without a
    /// setting of its own, within 10 s and for good.
    #[arg(long, default_value_t = retention::DEFAULT_ERROR_DAYS)]
    pub error_retention_days: u32,
    /// The most days of errors any project keeps, 1 to 36,500, whatever
    /// its own setting or --error-retention-days says. A setting above it
    /// stays stored and shows the days kept. Without it a project may keep
    /// errors 36,500 days. Lowering it deletes the older errors within 10 s
    /// and for good.
    #[arg(long)]
    pub max_error_retention_days: Option<retention::Days>,
    /// The most new issues a project opens in an hour, at least 1. An
    /// event that would open another is counted in client_reports as
    /// davy_issue_cap and not stored; events of issues that exist are
    /// stored whatever the cap.
    #[arg(long, default_value_t = crate::store::new_issues::DEFAULT_PER_HOUR,
          value_parser = clap::value_parser!(u32).range(1..))]
    pub max_new_issues_per_hour: u32,
    /// A new e-mail channel gets no alert until its recipient opens the
    /// link the server mails it once. Off by default, as on a server
    /// whose channels only its operator adds; then new e-mail channels
    /// are confirmed by the server itself.
    #[arg(long)]
    pub confirm_email_recipients: bool,
    /// Closed days of logs kept as day indexes, searched fastest, 1 to
    /// 36,500, or `off`. An older day turns into compressed cold files of
    /// a tenth of its size or less, which the same searches read, slower.
    #[arg(long, default_value_t = retention::HotDays::default())]
    pub hot_days: retention::HotDays,
    /// The sender of alert e-mail, required when there is an SMTP URL.
    /// Defaults to the sender in DATA/setup.json.
    #[arg(long)]
    pub mail_from: Option<String>,
    /// Move cold files to this S3-compatible bucket and prefix,
    /// `s3://BUCKET/PREFIX`, where searches read them by range. The key is
    /// `ACCESS_KEY_ID:SECRET` in DAVY_COLD_STORE_KEY or DATA/cold-store-key.
    #[arg(long, requires_all = ["cold_store_endpoint", "cold_store_region"])]
    pub cold_store: Option<String>,
    /// The store's endpoint, `https://HOST[:PORT]`.
    #[arg(long, requires = "cold_store")]
    pub cold_store_endpoint: Option<String>,
    /// The store's region: `auto` on R2, `fsn1` on Hetzner.
    #[arg(long, requires = "cold_store")]
    pub cold_store_region: Option<String>,
    /// How requests name the bucket: `path` (`HOST/BUCKET`) or `virtual`
    /// (`BUCKET.HOST`).
    #[arg(long, value_enum, default_value_t = crate::cold_store::Style::Path)]
    pub cold_store_style: crate::cold_store::Style,
    /// Do not record Davy's own warnings, errors and crashes in Davy's own
    /// project. They still go to stderr.
    #[arg(long)]
    pub no_self_report: bool,
    /// A reverse proxy whose X-Forwarded-For names the client, by address
    /// or network, such as 127.0.0.1 or 10.0.0.0/8; repeat it for each.
    /// Without one, a request's client is the peer of its connection.
    /// Replaces the proxies in DATA/setup.json, which are used without
    /// the flag when the file is read: when --listen or --public-url is
    /// missing.
    #[arg(long = "trusted-proxy", value_name = "CIDR", value_parser = http::client::proxy)]
    pub trusted_proxy: Vec<ipnet::IpNet>,
    /// The addresses HTTP checks, webhooks and Slack channels may connect
    /// to. `public` refuses loopback, private, link-local and the other
    /// addresses that are not public, and every address of this host,
    /// also behind a name or a redirect, for a server where people you
    /// do not fully trust add checks and channels. The SMTP server, the cold store and the OIDC issuer are
    /// the operator's and may be at any address.
    #[arg(long, value_enum, default_value_t = crate::net::Reach::Any)]
    pub reach: crate::net::Reach,
    /// Takes spans: transactions and spans in envelopes, and OTLP on
    /// /v1/traces, into DATA/traces. Unfinished, and hidden until traces
    /// can be read.
    #[arg(long, hide = true)]
    pub unstable_traces: bool,
    /// Spans a project without a quota of its own may store a UTC day, or
    /// `off` for none; 5000000 when absent. Hidden with --unstable-traces.
    #[arg(long, value_name = "N", value_parser = crate::quota::cli::count, hide = true)]
    pub span_quota_default: Option<crate::quota::cli::Limit>,
    /// Days of spans a project keeps unless it has a setting of its own, 1
    /// to 36,500. Hidden with --unstable-traces, and spans an earlier run
    /// stored are cut by it without the flag too.
    #[arg(long, value_name = "N", default_value_t = retention::DEFAULT_TRACE_DAYS, hide = true)]
    pub trace_retention_days: u32,
}

/// What the server listens on and where it is reached.
#[derive(Debug, PartialEq)]
pub struct Resolved {
    pub listen: String,
    pub public_url: Url,
    pub mail_from: Option<String>,
    pub trusted_proxies: Vec<ipnet::IpNet>,
}

/// Fills the flags that are not given from DATA/setup.json. The file is read
/// only when a flag is missing.
pub fn resolve(args: &Args) -> anyhow::Result<Resolved> {
    let saved = match (&args.listen, &args.public_url) {
        (Some(_), Some(_)) => None,
        _ => Some(Settings::load(&args.data)?),
    };
    let (listen, public_url, mail_from, proxies) = match saved {
        None => (args.listen.clone(), args.public_url.clone(), None, vec![]),
        Some(s) => (
            Some(args.listen.clone().unwrap_or(s.listen.clone())),
            Some(match &args.public_url {
                Some(url) => url.clone(),
                None => s.public_url()?,
            }),
            s.mail_from.clone(),
            // The flag replaces them, so a saved one it replaces is not
            // checked.
            if args.trusted_proxy.is_empty() {
                s.trusted_proxies()?
            } else {
                vec![]
            },
        ),
    };
    let (Some(listen), Some(public_url)) = (listen, public_url) else {
        anyhow::bail!("pass --listen and --public-url, or run davy setup first");
    };
    install::check_public_url(&public_url)?;
    Ok(Resolved {
        listen,
        public_url,
        mail_from: args.mail_from.clone().or(mail_from),
        trusted_proxies: if args.trusted_proxy.is_empty() {
            proxies
        } else {
            args.trusted_proxy.clone()
        },
    })
}

/// The environment, where `DAVY_TOKEN_FILE`, `DAVY_SMTP_URL_FILE`,
/// `DAVY_COLD_STORE_KEY_FILE` and `DAVY_OIDC_CLIENT_SECRET_FILE` default to
/// the files in `data` when they exist and neither the variable nor its
/// `_FILE` form is set.
pub fn env(data: &Path, var: impl Fn(&str) -> Option<String>) -> impl Fn(&str) -> Option<String> {
    let defaults = [
        ("DAVY_TOKEN", data.join(TOKEN_FILE)),
        ("DAVY_SMTP_URL", data.join(SMTP_FILE)),
        (
            crate::cold_store::KEY_VAR,
            data.join(crate::cold_store::KEY_FILE),
        ),
        (
            crate::oidc::config::SECRET_VAR,
            data.join(crate::oidc::config::SECRET_FILE),
        ),
    ];
    move |key: &str| {
        let set = |k: &str| var(k).filter(|v| !v.is_empty());
        set(key).or_else(|| {
            let (name, path) = defaults
                .iter()
                .find(|(name, _)| key.strip_suffix("_FILE") == Some(*name))?;
            (set(name).is_none() && path.exists()).then(|| path.to_string_lossy().into_owned())
        })
    }
}

/// `n` days of the flag `--flag`, or why it is refused.
fn days(flag: &str, n: u32) -> anyhow::Result<retention::Days> {
    retention::Days::new(n).map_err(|e| anyhow::anyhow!("--{flag}: {e}"))
}

/// The retention every project without a setting of its own keeps, and
/// the most days any keeps its errors. `--trace-retention-days` is checked
/// without `--unstable-traces` too, as the trace writer cuts spans an
/// earlier run stored by it either way: a 0 is refused, not taken as a
/// cut of every span.
fn retention_defaults(args: &Args) -> anyhow::Result<retention::Defaults> {
    let traces = days("trace-retention-days", args.trace_retention_days)?;
    Ok(retention::Defaults {
        logs: days("log-retention-days", args.log_retention_days)?,
        errors: days("error-retention-days", args.error_retention_days)?,
        max_errors: args.max_error_retention_days,
        hot_days: args.hot_days,
        traces: args.unstable_traces.then_some(traces),
    })
}

/// Runs the server on `inherited`, the socket systemd passed, if any,
/// else on the listen address.
pub async fn run(args: Args, inherited: Option<std::net::TcpListener>) -> anyhow::Result<()> {
    // Before anything reads the data directory: a restore stopped halfway
    // finishes here, so the settings and token below are the restored ones.
    let claim = crate::backup::swap::Claim::serve(&args.data)?;
    if !args.no_self_report {
        crate::self_report::crash::install_hook(&args.data);
    }
    let settings = resolve(&args)?;
    let retention = retention_defaults(&args)?;
    let env = env(&args.data, |key| std::env::var(key).ok());
    let token = secret::admin_token(&env)?;
    cold_store(&args, &env)?;
    let smtp = match (secret::read("DAVY_SMTP_URL", &env)?, &settings.mail_from) {
        (Some(url), Some(from)) => Some(alert::mail::Smtp::new(&url, from)?),
        (Some(_), None) => anyhow::bail!("the SMTP URL needs --mail-from"),
        (None, Some(_)) => anyhow::bail!("--mail-from needs DAVY_SMTP_URL or DATA/smtp-url"),
        (None, None) => None,
    };
    let oidc = crate::oidc::load(&args.data, &env, &settings.public_url)?;
    let secrets = http::Secrets {
        token: token.as_deref().map(Token::new),
        smtp,
        oidc,
    };
    let listen = match inherited {
        Some(socket) => http::Listen::Inherited(socket),
        None => http::Listen::Bind(settings.listen),
    };
    http::serve(
        &claim,
        listen,
        &settings.public_url,
        retention,
        secrets,
        options(&args, settings.trusted_proxies)?,
    )
    .await
}

/// How the server runs, from the flags and the proxies `resolve` settled.
fn options(args: &Args, trusted_proxies: Vec<ipnet::IpNet>) -> anyhow::Result<http::Options> {
    Ok(http::Options {
        self_report: !args.no_self_report,
        new_issues_per_hour: args.max_new_issues_per_hour,
        confirm_email_recipients: args.confirm_email_recipients,
        trusted_proxies: http::client::TrustedProxies::new(trusted_proxies),
        reach: args.reach,
        traces: args.unstable_traces,
        trace_retention_days: days("trace-retention-days", args.trace_retention_days)?,
        span_quota_default: args
            .span_quota_default
            .map_or(Some(crate::quota::DEFAULT_SPAN_QUOTA), |l| l.0),
    })
}

/// Settles the cold store of the flags and registers it for the log
/// writer, or refuses a data directory whose cold files are in a store
/// the flags do not name.
fn cold_store(args: &Args, env: impl Fn(&str) -> Option<String>) -> anyhow::Result<()> {
    use crate::{
        cold_store,
        logs::store::cold::{Kind, remote},
    };
    let root = crate::logs::dir(&args.data);
    let traces = crate::traces::store::dir(&args.data);
    // Cold span files go to the store only with `--unstable-traces`; a
    // record from a server that once took spans keeps its stubs readable
    // and their objects deleted when retention cuts them.
    let record = trace_record(&traces, args.unstable_traces)?;
    let spans = args.unstable_traces || record.is_some();
    let Some(store) = &args.cold_store else {
        remote::refuse_without(&root)?;
        return remote::refuse(&traces, record.as_ref());
    };
    let config = cold_store::Config::new(
        store,
        args.cold_store_endpoint.as_deref().unwrap_or_default(),
        args.cold_store_region.as_deref().unwrap_or_default(),
        args.cold_store_style,
    )?;
    let Some(key) = cold_store::key(env)? else {
        anyhow::bail!(
            "--cold-store needs its key: set {} or put it in {}",
            cold_store::KEY_VAR,
            args.data.join(cold_store::KEY_FILE).display()
        );
    };
    let mut roots = vec![(root, Kind::Logs)];
    if spans {
        roots.push((traces, Kind::Spans));
    }
    for (root, kind) in roots {
        let store_id = remote::settle(&root, &config)?;
        let remote = remote::Remote::new(config.clone(), key.clone(), kind, store_id)?;
        remote::register(&root, std::sync::Arc::new(remote));
    }
    Ok(())
}

/// The record of the trace directory `traces`. Without `--unstable-traces`
/// a trace directory the server may not enter, or a file in its place,
/// holds none and is warned of: a server before traces never looked into
/// it, and started.
fn trace_record(
    traces: &Path,
    unstable_traces: bool,
) -> anyhow::Result<Option<crate::logs::store::cold::remote::Record>> {
    use crate::logs::store::cold::remote;
    match remote::Record::read(traces) {
        Err(e) if !unstable_traces && remote::unreachable(&e) => {
            crate::self_report::warn(
                "trace writer",
                format_args!(
                    "cold store, {e:#}: started without the cold store of the spans, so a cut leaves their objects in it"
                ),
            );
            Ok(None)
        }
        read => read,
    }
}

#[cfg(test)]
#[path = "serve_tests.rs"]
mod tests;
