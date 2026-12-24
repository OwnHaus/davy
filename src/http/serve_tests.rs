use super::*;
use crate::logs::{LogLevel, LogRecord, LogSource};
use crate::test_support::scratch;
use crate::usage::{Count, Counter, Signal};
use rusqlite::Connection;

fn record(project_id: i64, at: i64) -> LogRecord {
    LogRecord {
        project_id,
        timestamp: at,
        observed_at: at,
        source: LogSource::Logtail,
        level: LogLevel::Info,
        level_unknown: false,
        message: "payment declined".into(),
        service: None,
        trace_id: None,
        span_id: None,
        attributes: serde_json::Map::new(),
    }
}

fn number(c: &Connection, sql: &str) -> i64 {
    c.query_row(sql, [], |r| r.get(0)).unwrap()
}

/// Stops a server whose log writer, or trace writer when `!logs`, keeps
/// running until the usage counts are stored, as a slow stop does, and
/// checks the counts went out once while it ran. The join of a writer
/// blocks a worker, so the test reads SQLite on another one.
async fn counts_are_stored_while_a_writer_stops(name: &str, logs: bool) {
    let data = scratch(name);
    let c = store::open(&data).unwrap();
    store::create_project(&c, "api").unwrap();
    let writer = store::Writer::start(store::open(&data).unwrap(), 16).unwrap();
    let log_writer = LogWriter::start(logs::dir(&data), 30, logs::store::no_overrides()).unwrap();
    let trace_writer = TraceWriter::start_on(
        crate::traces::store::dir(&data),
        crate::traces::store::floor::roomy,
    )
    .unwrap();
    let now = crate::time::now_ns();
    assert!(log_writer.queue.push(vec![record(1, now)]).is_ok());
    let held: Box<dyn Send> = if logs {
        Box::new(log_writer.queue.clone())
    } else {
        Box::new(trace_writer.queue.clone())
    };
    let usage = Counter::default();
    usage.add(1, Signal::Logs, Count::new(1, 16));
    let stopping = tokio::spawn({
        let usage = usage.clone();
        async move { shut_down(log_writer, trace_writer, &usage, writer).await }
    });
    tokio::time::timeout(Duration::from_secs(30), async {
        while number(&c, "SELECT count(*) FROM usage_daily") == 0 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("the counts are stored while the writer still runs");
    assert!(!stopping.is_finished());
    drop(held);
    stopping.await.unwrap().unwrap();
    assert_eq!(
        number(&c, "SELECT coalesce(sum(records), 0) FROM usage_daily"),
        1,
        "counted once"
    );
    assert_eq!(
        number(
            &c,
            "SELECT coalesce(sum(records), 0) FROM log_days WHERE cut = 0"
        ),
        1,
        "the log writer's last count goes out after it stopped"
    );
    drop(c);
    std::fs::remove_dir_all(&data).unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn counts_are_stored_before_the_log_writer_stops_and_its_own_after() {
    counts_are_stored_while_a_writer_stops("serve-shut-down", true).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn counts_are_stored_before_the_trace_writer_stops() {
    counts_are_stored_while_a_writer_stops("serve-shut-down-traces", false).await;
}

/// Posts a `tools/call` of `tool` to `/mcp` and returns the text of its
/// result.
async fn mcp_tool(app: Router, tool: &str, arguments: serde_json::Value) -> String {
    use tower::ServiceExt;
    let call = serde_json::json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call",
        "params": {"name": tool, "arguments": arguments}});
    let req = axum::http::Request::post("/mcp")
        .header("host", "localhost")
        .header("content-type", "application/json")
        .header("accept", "application/json, text/event-stream")
        .header("authorization", format!("Bearer {MCP_TOKEN}"))
        .body(axum::body::Body::from(call.to_string()))
        .unwrap();
    let reply = app.oneshot(req).await.unwrap();
    assert_eq!(reply.status(), 200);
    let body = axum::body::to_bytes(reply.into_body(), 1 << 20)
        .await
        .unwrap();
    let reply: serde_json::Value = serde_json::from_slice(&body).unwrap();
    reply["result"]["content"][0]["text"]
        .as_str()
        .unwrap()
        .to_owned()
}

const MCP_TOKEN: &str = "a-test-token-that-is-long-enough!";

/// A trace queue for an [`App`] whose spans no writer takes.
fn trace_queue() -> (
    crate::traces::store::TraceQueue,
    crate::traces::store::SpanInbox,
) {
    use crate::traces::store::{QUEUE_BYTES, TraceQueue, floor::Floor};
    TraceQueue::bounded(8, QUEUE_BYTES, Floor::default())
}

/// The join of the log writer blocks a worker, so the test runs on two.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[expect(
    clippy::await_holding_lock,
    reason = "the lock keeps other tests' sinks out for the whole test, and no task of this runtime takes it"
)]
async fn a_warning_of_davy_is_found_with_search_logs_in_the_project_davy() {
    let _lock = self_report::install_lock();
    let data = scratch("serve-self-report");
    let early = Early::install(&data);
    self_report::warn("self report test", "a line from before the writers start");
    let log_writer = LogWriter::start(logs::dir(&data), 30, logs::store::no_overrides()).unwrap();
    let (spans, _inbox) = trace_queue();
    let (sender, _writes) = crossbeam_channel::bounded(8);
    let app = App {
        keys: Arc::new(Keys::new(store::open(&data).unwrap())),
        sender: sender.clone(),
        logs: log_writer.queue.clone(),
        sourcemaps: Arc::new(sourcemaps::Store::open(&data)),
        budget: body::Budget::new(body::MEMORY),
        usage: Counter::default(),
        traces: super::super::Traces::new(spans.clone()),
    };
    let reporter = early.start(&data, &app);
    self_report::warn("self report test", "the disk under the log store is slow");
    reporter.stop().await;
    let usage = app.usage.clone();
    drop(app);
    drop(log_writer.queue);
    tokio::task::spawn_blocking(move || log_writer.thread.join().unwrap())
        .await
        .unwrap();

    let public = url::Url::parse("https://davy.example/").unwrap();
    let status = crate::http::status::cache(&data, &public).unwrap();
    let mcp = mcp::router(
        data.clone(),
        sender,
        Some(Token::new(MCP_TOKEN)),
        &public,
        crate::retention::Defaults::default(),
        (crate::usage::Shared::default(), status),
        false,
    )
    .unwrap();
    let early = mcp_tool(
        mcp.clone(),
        "search_logs",
        serde_json::json!({"project": "davy", "query": "\"before the writers start\"", "level": "warn"}),
    )
    .await;
    let early: serde_json::Value = serde_json::from_str(&early).unwrap();
    assert_eq!(
        early[0]["message"], "a line from before the writers start",
        "{early}"
    );
    let found = mcp_tool(
        mcp,
        "search_logs",
        serde_json::json!({"project": "davy", "query": "\"log store is slow\"", "level": "warn"}),
    )
    .await;
    let hits: serde_json::Value = serde_json::from_str(&found).unwrap();
    assert_eq!(hits.as_array().map(Vec::len), Some(1), "{found}");
    let hit = &hits[0];
    assert_eq!(
        hit["message"], "the disk under the log store is slow",
        "{found}"
    );
    assert_eq!(hit["level"], "warn");
    assert_eq!(hit["service"], "davy");
    assert_eq!(hit["source"], "davy");
    assert_eq!(hit["attributes"]["component"], "self report test");
    let id = store::project_id(&store::open(&data).unwrap(), "davy")
        .unwrap()
        .unwrap();
    assert!(
        usage
            .take()
            .iter()
            .any(|r| r.project == id && r.signal == Signal::Logs)
    );
    std::fs::remove_dir_all(&data).unwrap();
}

/// What an agent reads of the crash `issue` over `mcp`: the event with
/// `issue_context` and the summary in `project_status`.
async fn shows_crash(mcp: Router, issue: i64) {
    let context = mcp_tool(
        mcp.clone(),
        "issue_context",
        serde_json::json!({"issue_id": issue}),
    )
    .await;
    let context: serde_json::Value = serde_json::from_str(&context).unwrap();
    let event = &context["latest_event"];
    assert_eq!(event["level"], "fatal", "{context}");
    assert_eq!(
        event["release"],
        format!("davy@{}", env!("CARGO_PKG_VERSION"))
    );
    assert_eq!(event["platform"], "rust");
    let exception = &event["exceptions"][0];
    assert_eq!(exception["type"], "panic");
    assert_eq!(
        exception["value"],
        "index out of bounds: the len is 0 but the index is 3"
    );
    assert_eq!(exception["handled"], false);
    assert_eq!(
        exception["frames"][0]["function"],
        "davy::logs::store::State::add"
    );
    let status = mcp_tool(mcp, "project_status", serde_json::json!({"slug": "davy"})).await;
    let status: serde_json::Value = serde_json::from_str(&status).unwrap();
    let crashed = &status["davy"]["crashes_24h"];
    assert_eq!(crashed[0]["issue_id"], issue, "{status}");
    assert_eq!(
        crashed[0]["title"],
        "panic: index out of bounds: the len is 0 but the index is 3"
    );
    assert_eq!(crashed[0]["event_count"], 1);
    assert_eq!(status["davy"]["crashes_waiting"], 0);
    assert_eq!(status["davy"]["project"], "davy");
}

/// A crash file of an earlier run becomes an issue an agent opens with
/// `issue_context`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[expect(
    clippy::await_holding_lock,
    reason = "the lock keeps other tests' sinks out for the whole test, and no task of this runtime takes it"
)]
async fn a_crash_of_davy_is_an_issue_of_the_project_davy() {
    use crate::self_report::crash;
    let _lock = self_report::install_lock();
    let data = scratch("serve-self-report-crash");
    let backtrace = "  0: core::panicking::panic_fmt\n  1: davy::logs::store::State::add\n      at ./src/logs/store.rs:120:9\n";
    let report = crash::Report::new(
        "index out of bounds: the len is 0 but the index is 3",
        Some("src/logs/store.rs:120:9".to_owned()),
        "log writer",
        backtrace,
        crate::time::now_ms(),
        crate::event::EventId::fresh().0,
    );
    crash::write(&crash::dir(&data), &report).unwrap();
    let early = Early::install(&data);
    let (spans, _inbox) = trace_queue();
    let writer = store::Writer::start(store::open(&data).unwrap(), 64).unwrap();
    let log_writer = LogWriter::start(logs::dir(&data), 30, logs::store::no_overrides()).unwrap();
    let app = App {
        keys: Arc::new(Keys::new(store::open(&data).unwrap())),
        sender: writer.sender.clone(),
        logs: log_writer.queue.clone(),
        sourcemaps: Arc::new(sourcemaps::Store::open(&data)),
        budget: body::Budget::new(body::MEMORY),
        usage: Counter::default(),
        traces: super::super::Traces::new(spans.clone()),
    };
    early.start(&data, &app).stop().await;
    assert_eq!(crash::pending(&crash::dir(&data)).unwrap().len(), 0);

    let public = url::Url::parse("https://davy.example/").unwrap();
    let status = crate::http::status::cache(&data, &public).unwrap();
    let mcp = mcp::router(
        data.clone(),
        writer.sender.clone(),
        Some(Token::new(MCP_TOKEN)),
        &public,
        crate::retention::Defaults::default(),
        (crate::usage::Shared::default(), status),
        false,
    )
    .unwrap();
    let found = mcp_tool(
        mcp.clone(),
        "sql",
        serde_json::json!({"query": "SELECT i.id FROM issues i JOIN projects p ON p.id = i.project_id WHERE p.slug = 'davy'"}),
    )
    .await;
    let rows: serde_json::Value = serde_json::from_str(&found).unwrap();
    let issue = rows["rows"][0][0].as_i64().unwrap();
    shows_crash(mcp, issue).await;
    assert!(
        app.usage
            .take()
            .iter()
            .any(|r| r.signal == Signal::Errors && r.count.records == 1)
    );
    drop(app);
    drop(log_writer.queue);
    let stopped = tokio::task::spawn_blocking(move || {
        log_writer.thread.join().unwrap();
        drop(writer.sender);
        drop(writer.ui);
        writer.thread.join().unwrap();
    });
    stopped.await.unwrap();
    std::fs::remove_dir_all(&data).unwrap();
}

/// A server on a data directory that never held spans, as every install
/// before traces: its trace writer's first pass lets a removed project be
/// forgotten once the log writer's has too.
#[test]
fn a_server_without_spans_forgets_a_removed_project() {
    let s = crate::removal::testing::Server::new("serve-forgets-without-spans");
    s.remove("shop", true, None).unwrap();
    // Removed two days ago, so a pass of today vouches it has no span.
    s.c.execute(
        "UPDATE removed_projects SET removed_at=removed_at-2*86400000",
        [],
    )
    .unwrap();
    let defaults = crate::retention::Defaults::default();
    let trace_writer = trace_writer(&s.root, defaults, s.writer.traces.clone()).unwrap();
    let days = crate::usage::IndexDays {
        logs: logs::store::LogDays::default(),
        traces: trace_writer.days.clone(),
    };
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let (cut, usage) = (
        "SELECT traces_cut FROM removed_projects",
        Counter::default(),
    );
    let deadline = std::time::Instant::now() + Duration::from_secs(30);
    // The flusher stores what the writer's pass marked once it has run.
    while s.number(cut) == 0 {
        assert!(std::time::Instant::now() < deadline, "no trace pass");
        let flushed = crate::usage::flush(&usage, &days, &s.writer.sender);
        assert!(runtime.block_on(flushed).is_ok());
        std::thread::yield_now();
    }
    drop(trace_writer.queue);
    trace_writer.thread.join().unwrap();
    let today = crate::time::day_of(crate::time::now_ns());
    crate::removal::testing::log_pass(&s.c, today);
    s.sweep();
    let (shown, _) = s.remove("shop", true, None).unwrap();
    assert_eq!(
        shown,
        serde_json::json!({"id": 1, "project": "shop", "state": "removed"})
    );
}

/// `serve` spawns the RDAP task, which builds its client once a monitor
/// names a domain. The builder here fails, so nothing goes out.
#[tokio::test]
async fn the_rdap_task_runs_and_builds_its_client_once_a_monitor_names_a_domain() {
    let data = scratch("serve-rdap");
    let c = store::open(&data).unwrap();
    let project = store::create_project(&c, "shop").unwrap();
    let target = monitor::Target::Http(monitor::http::HttpTarget::get(
        monitor::CheckUrl::parse("https://www.example.com/health").unwrap(),
        monitor::Expect::Status,
        Duration::from_secs(10),
    ));
    let domain = monitor::name::DomainName::parse("example.com").unwrap();
    let web = monitor::NewMonitor::new("web", target, None)
        .unwrap()
        .with_domain(Some((domain, None)))
        .unwrap();
    monitor::store::add(&c, project.0, &web, 0).unwrap();
    let writer = store::Writer::start(store::open(&data).unwrap(), 8).unwrap();
    let (built, building) = tokio::sync::oneshot::channel();
    let task = rdap(&data, &writer.sender, move || {
        built.send(()).unwrap();
        anyhow::bail!("the addresses of this host were not read")
    })
    .unwrap();
    building.await.unwrap();
    task.abort();
    assert!(task.await.unwrap_err().is_cancelled());
}

/// A session of a person in `data`, as a `Cookie` value.
fn session_cookie(c: &Connection) -> String {
    use crate::accounts::{Email, Secret, hash_password, store as accounts};
    let (invite, session) = (Secret::random().unwrap(), Secret::random().unwrap());
    let now = crate::time::now_ms();
    let email = Email::parse("ann@example.com").unwrap();
    accounts::add(c, &email, &invite.hash(), now)
        .unwrap()
        .unwrap();
    let welcome = accounts::Change::Welcome {
        invite: invite.hash(),
        password: hash_password("correct horse battery").unwrap(),
        session: session.hash(),
        at: now,
    };
    assert_eq!(accounts::apply(c, &welcome).unwrap(), Ok(()));
    format!("{}={}", crate::ui::session::COOKIE, session.encode())
}

/// The status and JSON body of `req` sent to `routes`.
async fn answer(
    routes: &Router,
    req: axum::http::Request<axum::body::Body>,
) -> (u16, serde_json::Value) {
    use tower::ServiceExt;
    let reply = routes.clone().oneshot(req).await.unwrap();
    let status = reply.status().as_u16();
    let body = axum::body::to_bytes(reply.into_body(), 1 << 24)
        .await
        .unwrap();
    (status, serde_json::from_slice(&body).unwrap_or_default())
}

/// The uptime parts reach the web UI and `/mcp` through [`reached`], as
/// `serve` builds them: the windows' route, the `tool` of a monitor row
/// and the `monitors` tool.
#[tokio::test]
async fn the_uptime_parts_reach_the_ui_and_mcp_as_serve_builds_them() {
    use axum::{body::Body, http::Request};
    let data = scratch("serve-uptime");
    let c = store::open(&data).unwrap();
    let project = store::create_project(&c, "shop").unwrap();
    let target = monitor::Target::Http(monitor::http::HttpTarget::get(
        monitor::CheckUrl::parse("https://shop.example/health").unwrap(),
        monitor::Expect::Status,
        Duration::from_secs(10),
    ));
    let web = monitor::NewMonitor::new("web", target, None).unwrap();
    monitor::store::add(&c, project.0, &web, 0).unwrap();
    let cookie = session_cookie(&c);
    let (routes, _writer) = reached_on(&data);
    let get = |path: &str| {
        Request::get(path)
            .header("host", "davy.example")
            .header("cookie", &cookie)
            .body(Body::empty())
            .unwrap()
    };
    let (windows, _) = answer(&routes, get("/ui/api/maintenance")).await;
    assert_eq!(windows, 200);
    let (status, list) = answer(&routes, get("/ui/api/monitors")).await;
    assert_eq!(status, 200);
    assert!(list["monitors"][0]["tool"].is_object(), "{list}");
    let tools = Request::post("/mcp")
        .header("host", "localhost")
        .header("content-type", "application/json")
        .header("accept", "application/json, text/event-stream")
        .header("authorization", format!("Bearer {MCP_TOKEN}"))
        .body(Body::from(
            r#"{"jsonrpc":"2.0","id":1,"method":"tools/list"}"#,
        ))
        .unwrap();
    let (status, tools) = answer(&routes, tools).await;
    assert_eq!(status, 200);
    let named = tools["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .any(|t| t["name"] == "monitors");
    assert!(named);
}

/// The routes `serve` builds over `data`, and the writer they send to.
fn reached_on(data: &std::path::Path) -> (Router, store::Writer) {
    let writer = store::Writer::start(store::open(data).unwrap(), 8).unwrap();
    let (spans, _inbox) = trace_queue();
    let app = App {
        keys: Arc::new(Keys::new(store::open(data).unwrap())),
        sender: writer.sender.clone(),
        logs: logs::store::LogQueue::bounded(1, 1 << 20).0,
        sourcemaps: Arc::new(sourcemaps::Store::open(data)),
        budget: body::Budget::new(body::MEMORY),
        usage: Counter::default(),
        traces: super::super::Traces::new(spans),
    };
    let public = url::Url::parse("https://davy.example/").unwrap();
    let routes = reached(
        data,
        &app,
        writer.ui.clone(),
        Some(Token::new(MCP_TOKEN)),
        None,
        &public,
        crate::retention::Defaults::default(),
        crate::usage::Shared::default(),
        (crate::http::status::cache(data, &public).unwrap(), false),
    )
    .unwrap();
    (routes, writer)
}

/// The compare routes reach the web UI through [`reached`], on every
/// server.
#[tokio::test]
async fn the_compare_routes_reach_the_ui_as_serve_builds_it() {
    use axum::{body::Body, http::Request};
    let data = scratch("serve-compare");
    let c = store::open(&data).unwrap();
    store::create_project(&c, "shop").unwrap();
    let cookie = session_cookie(&c);
    let get = || {
        Request::get("/ui/api/compare/values?dimension=project")
            .header("host", "davy.example")
            .header("cookie", &cookie)
            .body(Body::empty())
            .unwrap()
    };
    let (routes, _writer) = reached_on(&data);
    let (status, body) = answer(&routes, get()).await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["values"][0]["value"], "shop", "{body}");
}

/// The jobs the tasks of [`tasks`] send are answered until a pass of the
/// rules comes; gives whether one came.
fn a_pass_of_the_rules_came(inbox: &crossbeam_channel::Receiver<store::Write>) -> bool {
    while let Ok(w) = inbox.recv_timeout(Duration::from_secs(30)) {
        let rules = matches!(w.job, store::Job::Rules(_));
        drop(w.done.send(Ok(())));
        if rules {
            return true;
        }
    }
    false
}

/// `serve` hands `--unstable-rules` to the evaluator: with it a pass of
/// the rules reaches the writer, without it the rules task ends at once.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_rules_are_evaluated_only_with_the_flag() {
    use crate::rules::{State, fixture};
    for rules in [true, false] {
        let data = scratch(&format!("serve-rules-{rules}"));
        let c = store::open(&data).unwrap();
        fixture::fill(&c);
        fixture::rule(
            &c,
            "issue.frequency",
            fixture::frequency(3, "10m"),
            &[1],
            State::Live,
        );
        let log_writer =
            LogWriter::start(logs::dir(&data), 30, logs::store::no_overrides()).unwrap();
        let traces = TraceWriter::start_on(
            crate::traces::store::dir(&data),
            crate::traces::store::floor::roomy,
        )
        .unwrap();
        let public = url::Url::parse("https://davy.example").unwrap();
        let status = crate::http::status::cache(&data, &public).unwrap();
        let outbound = Outbound {
            mailing: alert::confirm_task::Mailing {
                smtp: None,
                confirm: false,
            },
            reach: net::Reach::Any,
            rules,
        };
        let (sender, inbox) = crossbeam_channel::bounded(64);
        let usage = Counter::default();
        let (tasks, flusher) = tasks(
            &data,
            &sender,
            crate::retention::Defaults::default(),
            outbound,
            &public,
            &usage,
            (&log_writer, &traces, status),
        )
        .unwrap();
        let (_, task) = tasks.iter().find(|(name, _)| *name == "rules").unwrap();
        if rules {
            let answering = tokio::task::spawn_blocking(move || a_pass_of_the_rules_came(&inbox));
            assert!(answering.await.unwrap());
            assert!(!task.is_finished());
        } else {
            tokio::time::timeout(Duration::from_secs(30), async {
                while !task.is_finished() {
                    tokio::task::yield_now().await;
                }
            })
            .await
            .expect("the rules task ends at once");
            drop(inbox);
        }
        stop(tasks).await.unwrap();
        flusher.stop().await.unwrap();
        // The log and trace writers stop as `serve` stops them.
        let writer = store::Writer::start(store::open(&data).unwrap(), 8).unwrap();
        shut_down(log_writer, traces, &usage, writer).await.unwrap();
        drop(c);
        std::fs::remove_dir_all(&data).unwrap();
    }
}
