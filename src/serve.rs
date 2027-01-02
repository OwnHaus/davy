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
    /// Closed days of logs and spans kept as day indexes, searched
    /// fastest, 1 to 36,500, or `off`. An older day turns into compressed
    /// cold files, a tenth of its size or less for logs, which the same
    /// searches read, slower.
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
    /// The addresses that checks of a URL or a port, webhooks and Slack
    /// channels may connect to. `public` refuses loopback, private, link-local and the other
    /// addresses that are not public, and every address of this host,
    /// also behind a name or a redirect, for a server where people you
    /// do not fully trust add checks and channels. The SMTP server, the cold store and the OIDC issuer are
    /// the operator's and may be at any address.
    #[arg(long, value_enum, default_value_t = crate::net::Reach::Any)]
    pub reach: crate::net::Reach,
    /// Spans a project without a quota of its own may store a UTC day, or
    /// `off` for none; 5000000 when absent.
    #[arg(long, value_name = "N", value_parser = crate::quota::cli::count)]
    pub span_quota_default: Option<crate::quota::cli::Limit>,
    /// Days of spans a project keeps unless it has a setting of its own, 1
    /// to 36,500.
    #[arg(long, value_name = "N", default_value_t = retention::DEFAULT_TRACE_DAYS)]
    pub trace_retention_days: u32,
    /// Takes Sentry `trace_metric` items, hidden until metrics are done
    /// ("Metrics" in docs/design.md).
    #[arg(long, hide = true)]
    pub unstable_metrics: bool,
    /// New metric series a project without a cap of its own may start a
    /// UTC day, 100 to 100,000, with `--unstable-metrics`.
    #[arg(
        long,
        hide = true,
        value_name = "N",
        default_value_t = crate::metrics::cap::DEFAULT_SERIES,
        value_parser = crate::metrics::cap::parse_series,
    )]
    pub metric_series: u32,
    /// Metric points a project without a quota of its own may send a UTC
    /// day, or `off` for none; 20000000 when absent. With
    /// `--unstable-metrics`.
    #[arg(long, hide = true, value_name = "N", value_parser = crate::quota::cli::count)]
    pub metric_quota_default: Option<crate::quota::cli::Limit>,
    /// Days of metrics a project keeps unless it has a setting of its own,
    /// 1 to 36,500, with `--unstable-metrics`, and kept without it on a
    /// server that stored metrics once. Minute rows go after 30 days or
    /// these, whichever is shorter.
    #[arg(long, hide = true, value_name = "N", default_value_t = retention::DEFAULT_METRIC_DAYS)]
    pub metric_retention_days: u32,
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
/// the most days any keeps its errors.
fn retention_defaults(args: &Args) -> anyhow::Result<retention::Defaults> {
    Ok(retention::Defaults {
        logs: days("log-retention-days", args.log_retention_days)?,
        errors: days("error-retention-days", args.error_retention_days)?,
        max_errors: args.max_error_retention_days,
        hot_days: args.hot_days,
        traces: days("trace-retention-days", args.trace_retention_days)?,
        metrics: args
            .unstable_metrics
            .then(|| days("metric-retention-days", args.metric_retention_days))
            .transpose()?,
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
    trace_dir(&args.data)?;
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
        span_quota_default: args
            .span_quota_default
            .map_or(Some(crate::quota::DEFAULT_SPAN_QUOTA), |l| l.0),
        metrics: args.unstable_metrics,
        metric_series: args.metric_series,
        metric_days: days("metric-retention-days", args.metric_retention_days)?,
        metric_quota_default: args
            .metric_quota_default
            .map_or(Some(crate::quota::DEFAULT_METRIC_QUOTA), |l| l.0),
    })
}

/// Refuses a trace directory the server could not use, by its name and with
/// the fix, before the cold store reads its record. A missing one is fine:
/// the trace writer makes it. A flagged 0.5 run or a restore as root can
/// leave one owned by another user.
fn trace_dir(data: &Path) -> anyhow::Result<()> {
    let dir = crate::traces::store::dir(data);
    let why = match std::fs::metadata(&dir) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => e.to_string(),
        Ok(meta) if !meta.is_dir() => "it is not a directory".to_owned(),
        Ok(_) => match unusable(&dir) {
            None => return Ok(()),
            Some(why) => why,
        },
    };
    anyhow::bail!(
        "{} holds the spans and must be a directory the user running davy serve can read and write ({why}): change its owner or mode, or move it away",
        dir.display()
    )
}

/// Why the server's user may not list, enter or write `dir`, if it may not.
#[cfg(unix)]
fn unusable(dir: &Path) -> Option<String> {
    use nix::unistd::{AccessFlags, access};
    let all = AccessFlags::R_OK | AccessFlags::W_OK | AccessFlags::X_OK;
    access(dir, all).err().map(|e| e.desc().to_owned())
}

#[cfg(not(unix))]
fn unusable(_: &Path) -> Option<String> {
    None
}

/// Settles the cold store of the flags and registers it for the log,
/// trace and metric writers, or refuses a data directory whose cold files are in a store
/// the flags do not name.
fn cold_store(args: &Args, env: impl Fn(&str) -> Option<String>) -> anyhow::Result<()> {
    use crate::{
        cold_store,
        logs::store::cold::{Kind, remote},
    };
    let metrics = crate::metrics::writer::dir(&args.data);
    let mut roots = vec![
        (crate::logs::dir(&args.data), Kind::Logs),
        (crate::traces::store::dir(&args.data), Kind::Spans),
        (metrics.clone(), Kind::MetricHours),
        (
            crate::metrics::cold::minutes_root(&metrics),
            Kind::MetricMinutes,
        ),
    ];
    let Some(store) = &args.cold_store else {
        for (root, _) in &roots {
            remote::refuse(root, remote::Record::read(root)?.as_ref())?;
        }
        return Ok(());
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
    if !args.unstable_metrics && !metrics.is_dir() {
        roots.truncate(2);
    }
    for (root, kind) in roots {
        let store_id = remote::settle(&root, &config)?;
        let remote = remote::Remote::new(config.clone(), key.clone(), kind, store_id)?;
        remote::register(&root, std::sync::Arc::new(remote));
    }
    Ok(())
}

#[cfg(test)]
#[path = "serve_tests.rs"]
mod tests;
