//! Starts the writers, the background tasks and the HTTP server, and stops
//! them in order on shutdown.

use super::{App, Keys, body, router};
use crate::status::cache::StatusCache;
use crate::{
    alert,
    logs::{
        self,
        store::{LogWriter, Overrides},
    },
    mcp, monitor, net, self_report, sourcemaps, store,
    token::Token,
    traces::store::TraceWriter,
    upload,
};
use axum::Router;
use std::{sync::Arc, time::Duration};

/// How late a missed heartbeat can be noticed.
const SWEEP_EVERY: Duration = Duration::from_secs(10);
/// How late a due notification can be sent.
const NOTIFY_EVERY: Duration = Duration::from_secs(1);
/// How late a due HTTP check can start.
const CHECK_EVERY: Duration = Duration::from_secs(1);

/// Starts the log writer, which reads the projects' log retention under `lock`.
fn log_writer(
    data: &std::path::Path,
    retention: crate::retention::Defaults,
    lock: crate::retention::Lock,
) -> anyhow::Result<LogWriter> {
    let projects = store::open(data)?;
    let overrides = Overrides::new(move || crate::retention::log_days(&projects), lock);
    let root = logs::dir(data);
    let remote = logs::store::cold::remote::of(&root, logs::store::cold::Kind::Logs)?;
    LogWriter::start_with(
        root,
        retention.logs.get(),
        overrides,
        retention.hot_days.get(),
        remote,
    )
}

/// Waits for each thread to end, and names the first that panicked.
fn join<const N: usize>(threads: [(&str, std::thread::JoinHandle<()>); N]) -> anyhow::Result<()> {
    for (name, thread) in threads {
        thread.join().map_err(|panic| {
            let why = panic
                .downcast_ref::<&str>()
                .copied()
                .or_else(|| panic.downcast_ref::<String>().map(String::as_str))
                .unwrap_or("no message");
            anyhow::anyhow!("{name} panicked: {why}")
        })?;
    }
    Ok(())
}

#[expect(clippy::too_many_arguments, reason = "each is one part of the server")]
fn admin_routes(
    data: &std::path::Path,
    app: &App,
    token: Option<Token>,
    public_url: &url::Url,
    retention: crate::retention::Defaults,
    shared: crate::usage::Shared,
    status: Arc<StatusCache>,
    monitors: bool,
) -> anyhow::Result<Router> {
    // `/mcp` answers agent tokens without an admin token too; the scrub
    // settings and the upload answer the admin token only.
    let mcp = mcp::router(
        data.to_owned(),
        app.sender.clone(),
        token.clone(),
        public_url,
        retention,
        shared,
        status,
        monitors,
    )?;
    let admin = match token {
        Some(token) => mcp
            .merge(crate::scrub::settings::router(
                store::open(data)?,
                app.sender.clone(),
                token.clone(),
                app.keys.policies(),
            ))
            .merge(upload::router(
                Arc::clone(&app.sourcemaps),
                token,
                public_url,
            )),
        None => mcp,
    };
    Ok(admin)
}

/// `/healthz`, on a connection of its own, watching the three writers.
fn health(
    data: &std::path::Path,
    writer: &store::Writer,
    log_writer: &LogWriter,
    traces: &TraceWriter,
) -> anyhow::Result<Router> {
    let health = super::health::Health::new(
        store::open(data)?,
        writer.beat.clone(),
        log_writer.beat.clone(),
        traces.beat.clone(),
    );
    Ok(super::health::routes(health))
}

type Tasks = [(&'static str, tokio::task::JoinHandle<()>); 8];

/// The usage flusher, stopped between two sends rather than aborted, so a
/// job it sent is never left without an answer.
struct Flusher {
    stop: tokio::sync::oneshot::Sender<()>,
    task: tokio::task::JoinHandle<()>,
}

impl Flusher {
    async fn stop(self) -> anyhow::Result<()> {
        drop(self.stop);
        self.task
            .await
            .map_err(|e| anyhow::anyhow!("usage flusher: {e}"))
    }
}

/// What the timed tasks send through: the mail of confirmations and
/// alerts, the addresses checks and deliveries may connect to, and whether
/// checks send `monitor.expiring`.
struct Outbound {
    mailing: alert::confirm_task::Mailing,
    reach: net::Reach,
    warns: bool,
}

impl Outbound {
    fn new(mailing: alert::confirm_task::Mailing, options: &Options) -> Self {
        Self {
            mailing,
            reach: options.reach,
            warns: options.unstable_uptime,
        }
    }
}

/// Spawns the tasks that queue jobs for the writer on a timer.
fn tasks(
    data: &std::path::Path,
    sender: &store::Sender,
    retention: crate::retention::Defaults,
    Outbound {
        mailing,
        reach,
        warns,
    }: Outbound,
    public_url: &url::Url,
    usage: &crate::usage::Counter,
    (log_writer, traces, status): (&LogWriter, &TraceWriter, Arc<StatusCache>),
) -> anyhow::Result<(Tasks, Flusher)> {
    let sweeper = store::sweep_every(sender.clone(), SWEEP_EVERY, retention.error_days());
    self_report::info(
        "serve",
        match reach {
            net::Reach::Any => {
                "--reach any: checks, webhooks and Slack channels may connect to any address"
            }
            net::Reach::Public => {
                "--reach public: checks, webhooks and Slack channels connect only to public addresses that are not this host's own"
            }
        },
    );
    let checker = monitor::check::run(
        store::open(data)?,
        monitor::check::readers(data)?,
        monitor::check::Clients::new(reach)?,
        (sender.clone(), warns),
        CHECK_EVERY,
    );
    let notifier = alert::deliver::run(
        store::open(data)?,
        alert::deliver::Transports::new(reach, mailing.smtp.clone())?,
        sender.clone(),
        NOTIFY_EVERY,
        public_url.clone(),
    );
    let confirmations = alert::confirm_task::run(
        store::open(data)?,
        mailing,
        sender.clone(),
        NOTIFY_EVERY,
        public_url.clone(),
    );
    let drops = crate::drops::reload_every(
        store::open(data)?,
        log_writer.drops.clone(),
        crate::drops::RELOAD_EVERY,
    );
    let quotas = crate::quota::reload_every(
        store::open(data)?,
        Arc::clone(usage.gate()),
        crate::quota::RELOAD_EVERY,
    );
    let (stop, stopped) = tokio::sync::oneshot::channel();
    let flusher = crate::usage::flush_every(
        usage.clone(),
        crate::usage::IndexDays {
            logs: log_writer.log_days.clone(),
            traces: traces.days.clone(),
        },
        sender.clone(),
        crate::usage::FLUSH_EVERY,
        stopped,
    );
    Ok((
        [
            ("sweeper", tokio::spawn(sweeper)),
            ("checker", tokio::spawn(checker)),
            ("notifier", tokio::spawn(notifier)),
            ("confirmations", tokio::spawn(confirmations)),
            ("drop rules", tokio::spawn(drops)),
            ("quotas", tokio::spawn(quotas)),
            ("status pages", tokio::spawn(super::status::keep(status))),
            ("rdap", rdap(data, sender, warns)?),
        ],
        Flusher {
            stop,
            task: tokio::spawn(flusher),
        },
    ))
}

/// The RDAP task, which asks registries when domains expire, under
/// `--unstable-uptime`, and without it, or without a task to run, a task
/// that does nothing, so no RDAP request goes out.
fn rdap(
    data: &std::path::Path,
    sender: &store::Sender,
    unstable: bool,
) -> anyhow::Result<tokio::task::JoinHandle<()>> {
    let Some(task) = rdap_task(unstable, monitor::rdap_task::Task::new) else {
        return Ok(tokio::spawn(std::future::pending()));
    };
    Ok(tokio::spawn(monitor::rdap_task::run(
        store::open(data)?,
        sender.clone(),
        task,
    )))
}

/// The RDAP task `new` builds, under `--unstable-uptime` only. A task that
/// cannot be built, as where the addresses of this host cannot be read,
/// is reported and left out, so the server still starts.
fn rdap_task<T>(unstable: bool, new: impl FnOnce() -> anyhow::Result<T>) -> Option<T> {
    if !unstable {
        return None;
    }
    new()
        .inspect_err(|e| {
            self_report::warn(
                "monitor",
                format!("domain expiry is off, as the RDAP task cannot start: {e:#}"),
            );
        })
        .ok()
}

/// Stops the tasks. They hold senders, and the writer thread ends only when
/// every sender is gone. A notice in flight is sent again on the next start.
async fn stop(tasks: Tasks) -> anyhow::Result<()> {
    for (name, task) in tasks {
        task.abort();
        if let Err(e) = task.await
            && e.is_panic()
        {
            anyhow::bail!("{name} panicked");
        }
    }
    Ok(())
}

/// Davy's own lines on their way to Davy's own project, and the thread
/// that records them.
struct SelfReport {
    installed: Option<self_report::Installed>,
    thread: Option<std::thread::JoinHandle<()>>,
}

/// Davy's own lines, queued from before the store and log writers start,
/// so what their first pass reports, such as a stray day of logs, is
/// recorded too. The queue holds [`self_report::QUEUE`] lines and drops and
/// counts the rest until the forwarder starts.
struct Early {
    installed: self_report::Installed,
    lines: std::sync::mpsc::Receiver<self_report::Line>,
    /// Davy's own project and the forwarder's connection, None when the
    /// project could not be opened.
    own: Option<(self_report::own::Own, rusqlite::Connection)>,
}

impl Early {
    /// Queues Davy's own lines from now on, and finds or makes Davy's own
    /// project in `data`. It runs before the writers start, so the store
    /// has one writer at a time.
    fn install(data: &std::path::Path) -> Self {
        let (sink, lines) = self_report::Sink::new(self_report::QUEUE);
        let installed = self_report::install(&sink);
        let own = self_report::own::open(data);
        Self {
            installed,
            lines,
            own,
        }
    }

    /// Sends the lines queued and to come to a new forwarder. Without the
    /// project, or when the forwarder does not start, which is reported,
    /// the lines go to stderr only.
    fn start(self, data: &std::path::Path, app: &App) -> SelfReport {
        let Self {
            installed,
            lines,
            own,
        } = self;
        let Some((own, db)) = own else {
            drop(installed);
            return SelfReport {
                installed: None,
                thread: None,
            };
        };
        let forwarder = self_report::Forwarder {
            data: data.to_owned(),
            own,
            db: std::sync::Mutex::new(db),
            logs: app.logs.clone(),
            usage: app.usage.clone(),
            policies: app.keys.policies(),
            sender: app.sender.clone(),
            budget: app.budget.clone(),
        };
        let thread = forwarder
            .start(lines)
            .inspect_err(|e| self_report::stderr("self report", format_args!("not started: {e}")))
            .ok();
        SelfReport {
            installed: Some(installed),
            thread,
        }
    }
}

impl SelfReport {
    /// Records what is queued and stops. Lines from now on go to stderr
    /// only. A forwarder that panicked is reported and does not fail the
    /// shutdown.
    async fn stop(self) {
        drop(self.installed);
        let Some(thread) = self.thread else {
            return;
        };
        let joined = tokio::task::spawn_blocking(move || join([("self report", thread)])).await;
        match joined {
            Ok(Ok(())) => {}
            Ok(Err(e)) => self_report::stderr("self report", e),
            Err(e) => self_report::stderr("self report", e),
        }
    }
}

/// What `davy serve` read from its secrets: the admin token, the mail
/// server, and the OpenID Connect provider with its client secret.
pub struct Secrets {
    pub token: Option<Token>,
    pub smtp: Option<alert::mail::Smtp>,
    pub oidc: Option<crate::oidc::Provider>,
}

/// Where `davy serve` takes connections.
pub enum Listen {
    /// The address of `--listen` or `setup.json`, to bind.
    Bind(String),
    /// The listening socket systemd passed, see src/activation.rs.
    Inherited(std::net::TcpListener),
}

impl Listen {
    async fn listener(self) -> anyhow::Result<tokio::net::TcpListener> {
        match self {
            Self::Bind(addr) => Ok(tokio::net::TcpListener::bind(addr).await?),
            Self::Inherited(socket) => {
                let listener = tokio::net::TcpListener::from_std(socket)?;
                let addr = listener.local_addr()?;
                self_report::info(
                    "serve",
                    format_args!(
                        "serving on {addr}, the socket systemd passed; --listen is not used"
                    ),
                );
                Ok(listener)
            }
        }
    }
}

/// How `davy serve` runs, past where it listens and what it keeps.
pub struct Options {
    /// Whether Davy records its own warnings, errors and crashes.
    pub self_report: bool,
    /// The new issues a project may open in an hour, see
    /// src/store/new_issues.rs.
    pub new_issues_per_hour: u32,
    /// Whether a new e-mail channel waits until its recipient confirms,
    /// see src/alert/confirm.rs.
    pub confirm_email_recipients: bool,
    /// The proxies whose X-Forwarded-For names the client, see
    /// src/http/client.rs.
    pub trusted_proxies: super::client::TrustedProxies,
    /// The addresses HTTP and TCP checks and webhook and Slack deliveries
    /// may connect to, see src/net.rs and src/net/connect.rs.
    pub reach: net::Reach,
    /// The span quota of a project without one of its own, `None` for
    /// none, see `--span-quota-default`.
    pub span_quota_default: Option<u64>,
    /// Whether checks send `monitor.expiring` and `/mcp` lists the
    /// `monitors` tool, from the hidden `--unstable-uptime`.
    pub unstable_uptime: bool,
}

/// Serves ingest, and with a token `/mcp` and the source map upload.
/// `public_url` is where clients reach this server. It serves the data
/// directory of `claim`, which the caller holds until this returns, so no
/// restore runs under it.
pub async fn serve(
    claim: &crate::backup::swap::Claim,
    listen: Listen,
    public_url: &url::Url,
    retention: crate::retention::Defaults,
    secrets: Secrets,
    options: Options,
) -> anyhow::Result<()> {
    let Secrets { token, smtp, oidc } = secrets;
    let data = claim.data();
    let early = options.self_report.then(|| Early::install(data));
    let issues = store::new_issues::NewIssues::new(options.new_issues_per_hour);
    // Before the writer starts, so this write is alone; status and the
    // doctor read it in their own processes.
    crate::quota::settings::record_span_default(&store::open(data)?, options.span_quota_default)?;
    let writer = store::Writer::start_with(store::open(data)?, 1024, issues);
    let log_writer = log_writer(data, retention, writer.retention.clone().with_dir(data))?;
    crate::drops::reload(&store::open(data)?, &log_writer.drops)?;
    let trace_writer = trace_writer(data, retention, writer.traces.clone())?;
    let app = app(data, &writer, &log_writer, &trace_writer)?;
    let usage = app.usage.clone();
    usage.gate().set_span_default(options.span_quota_default);
    crate::quota::start(&store::open(data)?, usage.gate(), crate::time::now_ns())?;
    let reporter = early.map(|early| early.start(data, &app));
    // One disk walk a minute and one limit on usage reads, for the MCP
    // tool and the web UI together, and the gate the MCP tool asks what
    // it refuses now.
    let shared = crate::usage::Shared::with_gate(Arc::clone(usage.gate()));
    let status = super::status::cache(data, public_url)?;
    let reached = reached(
        data,
        &app,
        writer.ui.clone(),
        token,
        oidc,
        public_url,
        retention,
        shared,
        status.clone(),
        &options,
    )?;
    let health = health(data, &writer, &log_writer, &trace_writer)?;
    let routes = super::status::layer(router(app, reached.merge(health)), status.clone());
    let mailing = alert::confirm_task::Mailing {
        smtp,
        confirm: options.confirm_email_recipients,
    };
    alert::confirm_task::start(&writer.sender, &mailing).await?;
    let listener = listen.listener().await?;
    let (tasks, flusher) = tasks(
        data,
        &writer.sender,
        retention,
        Outbound::new(mailing, &options),
        public_url,
        &usage,
        (&log_writer, &trace_writer, status.clone()),
    )?;
    super::status::warm(&status).await;
    // After the tasks: building their clients can still fail, as under
    // `--reach public` without the host's addresses, and systemd must not
    // hear READY from a server that then exits.
    crate::ready::notify()?;
    #[cfg(unix)]
    let mut term = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
    let routes = super::client::service(routes, options.trusted_proxies);
    let result = axum::serve(listener, routes)
        .with_graceful_shutdown(async move {
            #[cfg(unix)]
            tokio::select! { _ = tokio::signal::ctrl_c() => {}, _ = term.recv() => {} }
            #[cfg(not(unix))]
            if tokio::signal::ctrl_c().await.is_err() {
                std::future::pending::<()>().await;
            }
        })
        .await;
    stop(tasks).await?;
    if let Some(reporter) = reporter {
        reporter.stop().await;
    }
    flusher.stop().await?;
    shut_down(log_writer, trace_writer, &usage, writer).await?;
    result?;
    Ok(())
}

/// The routes a token or a session reaches: `/mcp`, the scrub settings,
/// the source map upload and the web UI, each told of `--unstable-uptime`.
#[expect(clippy::too_many_arguments, reason = "each is one part of the server")]
fn reached(
    data: &std::path::Path,
    app: &App,
    ui_writes: store::Sender,
    token: Option<Token>,
    oidc: Option<crate::oidc::Provider>,
    public_url: &url::Url,
    retention: crate::retention::Defaults,
    shared: crate::usage::Shared,
    status: Arc<StatusCache>,
    options: &Options,
) -> anyhow::Result<Router> {
    let ui = crate::ui::serve(
        data,
        ui_writes,
        app.budget.clone(),
        public_url,
        retention,
        shared.clone(),
        oidc,
        status.clone(),
        options.unstable_uptime,
    )?;
    let admin = admin_routes(
        data,
        app,
        token,
        public_url,
        retention,
        shared,
        status,
        options.unstable_uptime,
    )?;
    Ok(admin.merge(ui))
}

/// The ingest routes' state. Spans go to `traces`.
fn app(
    data: &std::path::Path,
    writer: &store::Writer,
    log_writer: &LogWriter,
    traces: &TraceWriter,
) -> anyhow::Result<App> {
    Ok(App {
        keys: Arc::new(Keys::new(store::open(data)?)),
        sender: writer.sender.clone(),
        logs: log_writer.queue.clone(),
        sourcemaps: Arc::new(sourcemaps::Store::open(data)),
        budget: body::Budget::new(body::MEMORY),
        usage: crate::usage::Counter::default(),
        traces: super::Traces::new(traces.queue.clone()),
    })
}

/// The trace writer of `data`, which reads the projects' trace retention
/// under `lock` and turns days older than the hot days cold.
fn trace_writer(
    data: &std::path::Path,
    defaults: crate::retention::Defaults,
    lock: crate::retention::TraceLock,
) -> anyhow::Result<TraceWriter> {
    use logs::store::cold::{Kind, remote};
    let root = crate::traces::store::dir(data);
    let projects = store::open(data)?;
    let retention = crate::traces::store::Retention::new(
        defaults.traces.get(),
        move || crate::retention::trace_days(&projects),
        lock.with_dir(&crate::traces::store::lock_dir(&root)),
    )
    .with_hot_days(defaults.hot_days.get());
    remote::Record::read(&root)?;
    let remote = remote::of(&root, Kind::Spans)?;
    TraceWriter::start(root, retention, remote)
}

/// Stops the log and trace writers, then the writer, once the tasks and
/// the server are stopped, which held the other ends of their queues. The
/// counts go out before the log and trace writers stop, as their stops
/// commit, settle and wait for merges and can take longer than a
/// supervisor waits before a kill. They go out once more after them, with
/// their last counts and cut marks.
async fn shut_down(
    log_writer: LogWriter,
    trace_writer: TraceWriter,
    usage: &crate::usage::Counter,
    writer: store::Writer,
) -> anyhow::Result<()> {
    let log_days = crate::usage::IndexDays {
        logs: log_writer.log_days,
        traces: trace_writer.days,
    };
    if let Err(e) = crate::usage::flush(usage, &log_days, &writer.sender).await {
        crate::usage::warn_held(usage, "the counts since the last flush were not stored", &e);
    }
    drop(log_writer.queue);
    drop(trace_writer.queue);
    let traces_stopped = join([("trace writer", trace_writer.thread)]);
    let logs_stopped = join([("log writer", log_writer.thread)]);
    if let Err(e) = crate::usage::flush(usage, &log_days, &writer.sender).await {
        crate::usage::warn_held(usage, "the log writer's last counts were not stored", &e);
    }
    drop(writer.sender);
    drop(writer.ui);
    join([("writer", writer.thread)])?;
    traces_stopped?;
    logs_stopped
}

#[cfg(test)]
#[path = "serve_tests.rs"]
mod tests;
