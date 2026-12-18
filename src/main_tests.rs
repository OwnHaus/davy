use super::*;

#[test]
fn every_command_and_flag_says_what_it_is() {
    fn missing(c: &clap::Command, path: &str, out: &mut Vec<String>) {
        for s in c.get_subcommands() {
            let path = format!("{path} {}", s.get_name());
            if s.get_about().is_none() {
                out.push(path.clone());
            }
            for a in s.get_arguments() {
                if a.get_help().is_none() {
                    out.push(format!("{path} {}", a.get_id()));
                }
            }
            missing(s, &path, out);
        }
    }
    let mut out = vec![];
    missing(&cli(), "davy", &mut out);
    assert_eq!(out, Vec::<String>::new());
}

#[test]
fn the_admin_token_is_not_a_command_line_flag() {
    let serve = |extra: &[&str]| {
        let base = ["davy", "serve", "--data", "d", "--listen", "127.0.0.1:0"];
        let url = ["--public-url", "http://127.0.0.1/"];
        Cli::try_parse_from(base.iter().chain(&url).chain(extra)).is_ok()
    };
    assert!(serve(&[]));
    assert!(!serve(&["--token", "0123456789abcdef0123456789abcdef"]));
}

#[test]
fn json_is_for_a_backup_and_not_for_verify() {
    let parse = |args: &[&str]| Cli::try_parse_from(args).is_ok();
    assert!(parse(&[
        "davy", "backup", "--data", "d", "--json", "out.davy"
    ]));
    assert!(parse(&["davy", "backup", "verify", "out.davy"]));
    assert!(!parse(&["davy", "backup", "verify", "out.davy", "--json"]));
    assert!(!parse(&["davy", "backup", "--json", "verify", "out.davy"]));
}

#[test]
fn monitor_add_takes_the_flags_of_one_kind() {
    let add = |extra: &[&str]| {
        let base = ["davy", "monitor", "add", "shop", "API", "--data", "d"];
        Cli::try_parse_from(base.iter().chain(extra)).is_ok()
    };
    assert!(add(&["--url", "https://shop.example/", "--timeout", "5s"]));
    assert!(add(&["--heartbeat", "--grace", "1m"]));
    for bad in [
        &[][..],
        &["--url", "https://shop.example/", "--heartbeat"],
        &["--heartbeat", "--timeout", "5s"],
        &["--heartbeat", "--keyword", "ok"],
        &["--url", "https://shop.example/", "--grace", "1m"],
        &[
            "--url",
            "https://shop.example/",
            "--keyword",
            "a",
            "--no-keyword",
            "b",
        ],
    ] {
        assert!(!add(bad), "{bad:?}");
    }
}

#[test]
fn monitor_edit_takes_at_least_one_change() {
    let edit = |extra: &[&str]| {
        let base = ["davy", "monitor", "edit", "3", "--data", "d"];
        Cli::try_parse_from(base.iter().chain(extra)).is_ok()
    };
    assert!(edit(&["--name", "API", "--project", "blog"]));
    assert!(edit(&["--every", "2h", "--grace", "0s", "--no-slug"]));
    assert!(edit(&["--status-only", "--timeout", "5s", "--json"]));
    for bad in [
        &[][..],
        &["--json"],
        &["--keyword", "a", "--no-keyword", "b"],
        &["--keyword", "a", "--status-only"],
        &["--slug", "backup", "--no-slug"],
        &["--every", "soon"],
    ] {
        assert!(!edit(bad), "{bad:?}");
    }
}

#[test]
fn channel_add_takes_a_project_or_all() {
    let add = |extra: &[&str]| {
        let base = ["davy", "channel", "add", "--data", "d"];
        Cli::try_parse_from(base.iter().chain(extra)).is_ok()
    };
    assert!(add(&[
        "webhook",
        "https://hooks.example/",
        "--project",
        "shop"
    ]));
    assert!(add(&["slack", "https://hooks.slack.com/", "--all"]));
    assert!(add(&["email", "ops@example.com", "--all"]));
    for bad in [
        &["webhook", "https://hooks.example/"][..],
        &[
            "webhook",
            "https://hooks.example/",
            "--project",
            "shop",
            "--all",
        ],
        &["sms", "+420123456789", "--all"],
    ] {
        assert!(!add(bad), "{bad:?}");
    }
}

#[test]
fn sql_text_output_separates_columns_with_tabs() {
    let mut out = Vec::new();
    let rows = query::Rows {
        columns: vec!["id".into(), "na\u{1b}me".into()],
        rows: vec![vec![serde_json::json!(1), serde_json::json!("API\t")]],
        truncated: false,
    };
    print_rows(&mut out, &rows, false).unwrap();
    assert_eq!(
        String::from_utf8(out).unwrap(),
        "id\tna\u{fffd}me\n1\tAPI\u{fffd}\n"
    );
}

#[test]
fn text_output_replaces_control_characters() {
    let mut out = Vec::new();
    let issue = store::Issue {
        id: 1,
        status: "unresolved".into(),
        count: 2,
        title: "Error: \u{1b}]52;c;cHduZWQ=\u{7}".into(),
        culprit: Some("a\tb\u{9b}2J".into()),
        discarded_at: None,
    };
    print_issues(&mut out, vec![issue], false).unwrap();
    let hit = LogHit {
        timestamp: "2026-11-20T10:00:00Z".into(),
        timestamp_ns: 0,
        project_id: 1,
        source: logs::LogSource::Logtail,
        level: LogLevel::Info,
        service: Some("api\r".into()),
        message: "line\n\u{1b}[2Jgone".into(),
        trace_id: None,
        span_id: None,
        pattern: None,
        attributes: serde_json::json!({"k\u{1b}": "v\u{7}"})
            .as_object()
            .unwrap()
            .clone(),
    };
    print_logs(&mut out, vec![hit], false).unwrap();
    assert_eq!(
        String::from_utf8(out).unwrap(),
        "1\tunresolved\t2\tError: \u{fffd}]52;c;cHduZWQ=\u{fffd}\ta\u{fffd}b\u{fffd}2J\n\
         2026-11-20T10:00:00Z info  api\u{fffd} line\u{fffd}\u{fffd}[2Jgone k\u{fffd}=v\u{fffd}\n"
    );
}

#[test]
fn a_discarded_issue_is_marked_and_json_escapes_c1_and_bidi_controls() {
    let issue = || store::Issue {
        id: 7,
        status: "unresolved".into(),
        count: 120,
        title: "bot \u{9b}2J\u{202E}gnp.exe".into(),
        culprit: None,
        discarded_at: Some("2026-11-25T10:00:00Z".into()),
    };
    let mut out = Vec::new();
    print_issues(&mut out, vec![issue()], false).unwrap();
    assert_eq!(
        String::from_utf8(out).unwrap(),
        "7\tunresolved (discarded)\t120\tbot \u{fffd}2J\u{fffd}gnp.exe\t\n"
    );
    let mut out = Vec::new();
    print_issues(&mut out, vec![issue()], true).unwrap();
    assert_eq!(
        String::from_utf8(out).unwrap(),
        "[{\"id\":7,\"status\":\"unresolved\",\"count\":120,\"title\":\"bot \\u009b2J\\u202egnp.exe\",\"culprit\":null,\"discarded_at\":\"2026-11-25T10:00:00Z\"}]\n"
    );
}

const MIN: i64 = 60_000_000_000;

/// A data directory with project api and four error logs in the two hours
/// before the last whole hour, three of them timeouts; and that start.
fn count_store() -> (PathBuf, i64) {
    use davy::logs::{LogRecord, LogSource, store::LogWriter};
    let data = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("target")
        .join(format!("test-cli-count-{}", uuid::Uuid::new_v4()));
    store::create_project(&store::open(&data).unwrap(), "api").unwrap();
    let now = now_ns();
    let base = now - now % (60 * MIN) - 120 * MIN;
    let log = |at: i64, message: &str| LogRecord {
        project_id: 1,
        timestamp: at,
        observed_at: now,
        source: LogSource::Logtail,
        level: LogLevel::Error,
        level_unknown: false,
        message: message.into(),
        service: None,
        trace_id: None,
        span_id: None,
        attributes: serde_json::Map::new(),
    };
    let writer = LogWriter::start(logs::dir(&data), 30, logs::store::no_overrides()).unwrap();
    let batch = vec![
        log(base + 10 * MIN, "database timeout"),
        log(base + 10 * MIN + 1, "database timeout"),
        log(base + 70 * MIN, "database timeout"),
        log(base + 71 * MIN, "request completed"),
    ];
    assert!(writer.queue.push(batch).is_ok());
    drop(writer.queue);
    writer.thread.join().unwrap();
    (data, base)
}

/// What `davy logs timeout --count` prints over the two hours from `base`
/// with `extra`.
fn run_count(data: &Path, base: i64, extra: &[&str]) -> String {
    let since = time::rfc3339(base);
    let until = time::rfc3339(base + 120 * MIN - 1);
    let d = data.to_str().unwrap();
    let base_args = ["davy", "logs", "timeout", "--data", d, "--count"];
    let window = ["--since", &since, "--until", &until];
    let args = base_args.iter().chain(&window).chain(extra);
    let Command::Logs(args) = Cli::try_parse_from(args).unwrap().command else {
        panic!("not the logs command");
    };
    let mut out = vec![];
    logs(&mut out, args).unwrap();
    String::from_utf8(out).unwrap()
}

#[test]
fn logs_count_prints_the_buckets_that_have_logs() {
    let (data, base) = count_store();
    let run = |extra: &[&str]| run_count(&data, base, extra);
    let (a, b) = (
        time::rfc3339(base + 10 * MIN),
        time::rfc3339(base + 70 * MIN),
    );
    assert_eq!(run(&[]), format!("3 logs, 1m buckets\n{a}\t2\n{b}\t1\n"));
    assert_eq!(
        run(&["--json"]),
        format!("{{\"total\":3,\"step\":\"1m\",\"buckets\":[[\"{a}\",2],[\"{b}\",1]]}}\n")
    );
    assert!(
        Cli::try_parse_from(["davy", "logs", "--data", "d", "--count", "--limit", "5"]).is_err()
    );
    std::fs::remove_dir_all(&data).unwrap();
}

#[test]
fn logs_count_by_a_field_prints_each_value_and_the_json_of_count_logs() {
    let (data, base) = count_store();
    let run = |extra: &[&str]| run_count(&data, base, extra);
    let (a, b) = (
        time::rfc3339(base + 10 * MIN),
        time::rfc3339(base + 70 * MIN),
    );
    assert_eq!(
        run(&["--by", "level"]),
        "3 logs by level, 1 value\nerror\t3\n"
    );
    assert_eq!(
        run(&["--by", "service", "--top", "5"]),
        "3 logs by service, 0 values\n(missing)\t3\n"
    );
    assert_eq!(
        run(&["--by", "project", "--per-bucket"]),
        format!("3 logs by project, 1 value\napi\t3\n  {a}\t2\n  {b}\t1\n")
    );
    assert_eq!(
        run(&["--by", "project", "--json"]),
        format!(
            "{{\"total\":3,\"step\":\"1m\",\"buckets\":[[\"{a}\",2],[\"{b}\",1]],\"by\":\"project\",\"groups\":[{{\"value\":\"api\",\"count\":3}}],\"other\":0,\"missing\":0,\"distinct\":1}}\n"
        )
    );
    let parse = |args: &[&str]| {
        let all = ["davy", "logs", "--data", "d"].iter().chain(args);
        Cli::try_parse_from(all).is_ok()
    };
    assert!(!parse(&["--by", "level"]), "--by needs --count");
    assert!(!parse(&["--count", "--top", "3"]), "--top needs --by");
    assert!(
        !parse(&["--count", "--per-bucket"]),
        "--per-bucket needs --by"
    );
    assert!(parse(&[
        "--count",
        "--by",
        "level",
        "--top",
        "3",
        "--per-bucket"
    ]));
    std::fs::remove_dir_all(&data).unwrap();
}

#[test]
fn slug_help_names_the_public_dsn_authority() {
    let help = Cli::command()
        .find_subcommand_mut("monitor")
        .unwrap()
        .find_subcommand_mut("add")
        .unwrap()
        .render_long_help()
        .to_string();
    assert!(help.contains("Anyone with the"));
    assert!(help.contains("public project DSN can ping a guessable slug"));
    assert!(help.contains("token-only access"));
}

#[test]
fn project_retention_waits_for_a_log_deletion_under_way() {
    let data = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("target")
        .join(format!("test-cli-retention-lock-{}", uuid::Uuid::new_v4()));
    store::create_project(&store::open(&data).unwrap(), "api").unwrap();
    // The log writer of a server on the same data holds the lock.
    let lock = retention::Lock::default().with_dir(&data);
    let held = lock.hold_all().unwrap();
    let d = data.to_str().unwrap().to_owned();
    let (done, changed) = std::sync::mpsc::channel();
    let cli = std::thread::spawn(move || {
        let args = [
            "davy",
            "project",
            "retention",
            "api",
            "--data",
            &d,
            "--logs",
            "9",
        ];
        let Command::Project { command } = Cli::try_parse_from(args).unwrap().command else {
            panic!("not the project command");
        };
        run_project(&mut vec![], command).unwrap();
        done.send(()).unwrap();
    });
    let logs_days = || {
        let c = store::open(&data).unwrap();
        retention::stored(&c, "api")
            .unwrap()
            .unwrap()
            .logs_days
            .map(retention::Days::get)
    };
    let wait = std::time::Duration::from_millis(300);
    assert!(changed.recv_timeout(wait).is_err());
    assert_eq!(logs_days(), None);
    drop(held);
    changed
        .recv_timeout(std::time::Duration::from_secs(10))
        .unwrap();
    assert_eq!(logs_days(), Some(9));
    cli.join().unwrap();
    std::fs::remove_dir_all(&data).unwrap();
}

#[test]
fn project_retention_prints_and_changes_a_projects_own_settings() {
    let data = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("target")
        .join(format!("test-cli-retention-{}", uuid::Uuid::new_v4()));
    store::create_project(&store::open(&data).unwrap(), "api").unwrap();
    let d = data.to_str().unwrap().to_owned();
    let run = |extra: &[&str]| {
        let args = ["davy", "project", "retention", "api", "--data", &d];
        let parsed = Cli::try_parse_from(args.iter().chain(extra))?;
        let Command::Project { command } = parsed.command else {
            panic!("not the project command");
        };
        let mut out = vec![];
        run_project(&mut out, command)
            .map_err(|e| clap::Error::raw(clap::error::ErrorKind::InvalidValue, e))?;
        Ok::<_, clap::Error>(String::from_utf8(out).unwrap())
    };
    let shown = |logs: &str, errors: &str| {
        format!(
            "{{\"errors_days\":{errors},\"logs_days\":{logs},\"project\":\"api\",\"traces_days\":null}}\n"
        )
    };
    assert_eq!(run(&[]).unwrap(), shown("null", "null"));
    assert_eq!(run(&["--errors", "90"]).unwrap(), shown("null", "90"));
    assert_eq!(run(&["--logs", "7"]).unwrap(), shown("7", "90"));
    assert_eq!(run(&["--errors", "default"]).unwrap(), shown("7", "null"));
    assert_eq!(run(&[]).unwrap(), shown("7", "null"));
    for bad in ["0", "36501", "forever"] {
        assert!(run(&["--logs", bad]).is_err(), "{bad}");
    }
    assert_eq!(run(&[]).unwrap(), shown("7", "null"));
    let kept = |extra: &[&str]| {
        let max = ["--max-error-retention-days", "90"];
        let shown: serde_json::Value =
            serde_json::from_str(&run(&[extra, &max].concat()).unwrap()).unwrap();
        (
            shown["errors_days"].clone(),
            shown["errors_kept_days"].clone(),
        )
    };
    let (n, null) = (|d: u32| serde_json::json!(d), serde_json::Value::Null);
    assert_eq!(kept(&["--errors", "400"]), (n(400), n(90)));
    assert_eq!(kept(&["--errors", "30"]), (n(30), n(30)));
    assert_eq!(kept(&["--errors", "default"]), (null.clone(), null));
    assert_eq!(run(&[]).unwrap(), shown("7", "null"));
    let traced = |traces: &str| {
        shown("7", "null").replace("\"traces_days\":null", &format!("\"traces_days\":{traces}"))
    };
    assert_eq!(run(&["--traces", "14"]).unwrap(), traced("14"));
    assert_eq!(run(&[]).unwrap(), traced("14"));
    assert_eq!(run(&["--traces", "default"]).unwrap(), traced("null"));
    assert_eq!(run(&[]).unwrap(), shown("7", "null"));
    // Without a trace directory no lock directory is made. One a 0.5.x
    // server or a restore left gets it, so the change waits for a writer.
    let spans = traces::store::dir(&data);
    assert!(!spans.exists());
    std::fs::create_dir_all(&spans).unwrap();
    assert_eq!(run(&["--traces", "default"]).unwrap(), traced("null"));
    assert!(traces::store::lock_dir(&spans).is_dir());
    let args = [
        "davy",
        "project",
        "retention",
        "web",
        "--data",
        &d,
        "--logs",
        "3",
    ];
    let Command::Project { command } = Cli::try_parse_from(args).unwrap().command else {
        panic!("not the project command");
    };
    let refused = run_project(&mut vec![], command).unwrap_err();
    assert_eq!(refused.to_string(), "unknown project \"web\"");
    std::fs::remove_dir_all(&data).unwrap();
}

#[test]
fn project_retention_takes_a_slug_that_starts_with_a_dash_after_the_options() {
    let data = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("target")
        .join(format!("test-cli-dash-slug-{}", uuid::Uuid::new_v4()));
    store::create_project(&store::open(&data).unwrap(), "-x").unwrap();
    let d = data.to_str().unwrap().to_owned();
    // As the savings view prints it.
    let args = [
        "davy",
        "project",
        "retention",
        "--logs",
        "7",
        "--data",
        &d,
        "--",
        "-x",
    ];
    let Command::Project { command } = Cli::try_parse_from(args).unwrap().command else {
        panic!("not the project command");
    };
    let mut out = vec![];
    run_project(&mut out, command).unwrap();
    assert_eq!(
        String::from_utf8(out).unwrap(),
        "{\"errors_days\":null,\"logs_days\":7,\"project\":\"-x\",\"traces_days\":null}\n"
    );
    std::fs::remove_dir_all(&data).unwrap();
}

#[test]
fn project_remove_with_yes_removes_and_says_so_again() {
    let data = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("target")
        .join(format!("test-cli-remove-{}", uuid::Uuid::new_v4()));
    store::create_project(&store::open(&data).unwrap(), "api").unwrap();
    let d = data.to_str().unwrap().to_owned();
    // With --yes, so it never reads standard input, a terminal or not.
    let run = || {
        let args = ["davy", "project", "remove", "api", "--data", &d, "--yes"];
        let Command::Project { command } = Cli::try_parse_from(args).unwrap().command else {
            panic!("not the project command");
        };
        let mut out = vec![];
        run_project(&mut out, command).unwrap();
        serde_json::from_slice::<serde_json::Value>(&out).unwrap()
    };
    let shown = run();
    assert_eq!(
        (&shown["id"], &shown["state"]),
        (&serde_json::json!(1), &serde_json::json!("removing"))
    );
    assert_eq!(run()["state"], "removing");
    let c = store::open(&data).unwrap();
    assert_eq!(store::project_id(&c, "api").unwrap(), Some(1));
    assert!(!davy::removal::accepts(&c, 1).unwrap());
    std::fs::remove_dir_all(&data).unwrap();
}

#[test]
fn project_remove_without_yes_and_without_a_terminal_refuses() {
    let data = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("target")
        .join(format!("test-cli-remove-{}", uuid::Uuid::new_v4()));
    store::create_project(&store::open(&data).unwrap(), "api").unwrap();
    let d = data.to_str().unwrap().to_owned();
    let args = ["davy", "project", "remove", "api", "--data", &d];
    let Command::Project {
        command: Project::Remove(args),
    } = Cli::try_parse_from(args).unwrap().command
    else {
        panic!("not the project remove command");
    };
    // A file with a line that says yes, as a pipe would carry it.
    let piped = data.join("piped");
    std::fs::write(&piped, "y\n").unwrap();
    let mut out = vec![];
    let err = remove_project(&mut out, &args, std::fs::File::open(&piped).unwrap()).unwrap_err();
    assert_eq!(
        err.to_string(),
        "davy project remove asks before it deletes, and there is no terminal to ask on: add --yes to remove project \"api\""
    );
    assert_eq!(out, b"");
    let c = store::open(&data).unwrap();
    assert!(davy::removal::accepts(&c, 1).unwrap());
    std::fs::remove_dir_all(&data).unwrap();
}

#[test]
fn logs_patterns_prints_a_summary_and_a_line_per_pattern() {
    use davy::logs::{LogRecord, LogSource, store::LogWriter};
    let data = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("target")
        .join(format!("test-cli-patterns-{}", uuid::Uuid::new_v4()));
    store::create_project(&store::open(&data).unwrap(), "api").unwrap();
    let now = now_ns();
    let log = |message: &str| LogRecord {
        project_id: 1,
        timestamp: now - 1,
        observed_at: now,
        source: LogSource::Logtail,
        level: LogLevel::Warn,
        level_unknown: false,
        message: message.into(),
        service: None,
        trace_id: None,
        span_id: None,
        attributes: serde_json::Map::new(),
    };
    let writer = LogWriter::start(logs::dir(&data), 30, logs::store::no_overrides()).unwrap();
    let batch = vec![log("disk 91% full\u{1b}[J"), log("disk 93% full\u{1b}[J")];
    assert!(writer.queue.push(batch).is_ok());
    drop(writer.queue);
    writer.thread.join().unwrap();
    let run = |extra: &[&str]| {
        let mut args = vec![
            "davy",
            "logs",
            "--patterns",
            "--data",
            data.to_str().unwrap(),
        ];
        args.extend(extra);
        let Command::Logs(args) = Cli::try_parse_from(args).unwrap().command else {
            panic!("not the logs command");
        };
        let mut out = Vec::new();
        logs(&mut out, args).unwrap();
        String::from_utf8(out).unwrap()
    };
    let id = logs::patterns::show(logs::patterns::of("disk 1% full\u{1b}[J").id);
    let from = time::day_of(now - 86_400_000_000_000);
    assert_eq!(
        run(&[]),
        format!(
            "{from} to {}: 2 logs, 32 B, 1 patterns\n32 B\t100.0%\t2\t{id}\tdisk <NUM>% full\u{fffd}[J\n",
            time::day_of(now)
        )
    );
    let json: serde_json::Value = serde_json::from_str(&run(&["--json"])).unwrap();
    assert_eq!(json["top"][0]["levels"], serde_json::json!({"warn": 2}));
    std::fs::remove_dir_all(&data).unwrap();
}

#[test]
fn logs_patterns_names_the_days_it_left_out_and_why() {
    let r = PatternReport {
        from: "2026-11-01".into(),
        to: "2026-11-02".into(),
        records: 0,
        bytes: "0 B".into(),
        raw_bytes: 0,
        patterns: 0,
        top: vec![],
        unread: vec!["2026-11-02".into(), "2026-11-01".into()],
        restarted: vec!["2026-11-02".into()],
        truncated: true,
    };
    let mut out = Vec::new();
    print_patterns(&mut out, &r, false).unwrap();
    assert_eq!(
        String::from_utf8(out).unwrap(),
        "2026-11-01 to 2026-11-02: 0 logs, 0 B, 0 patterns\n\
         left out, counters unreadable: 2026-11-02, 2026-11-01\n\
         counted in part, counters restarted: 2026-11-02\n\
         left out, past the bound of a report: the days before 2026-11-01\n"
    );
}

#[test]
fn help_names_the_trace_commands_and_their_settings() {
    let help = cli().render_long_help().to_string();
    assert!(
        help.contains("\n  trace ") && help.contains("\n  traces "),
        "{help}"
    );
    let shown = |path: &[&str], arg: &str| {
        let mut c = cli();
        for name in path {
            c = c.find_subcommand(name).unwrap().clone();
        }
        let help = c.render_long_help().to_string();
        assert!(help.contains(arg), "{path:?} names {arg}: {help}");
    };
    shown(&["project"], "\n  traces ");
    shown(&["project", "retention"], "--traces");
    shown(&["project", "quota"], "--spans");
    shown(&["project", "quota"], "--spike-spans");
    shown(&["serve"], "--trace-retention-days");
    shown(&["serve"], "--span-quota-default");
}

#[test]
fn davy_context_takes_the_trace_retention() {
    let args = [
        "davy",
        "context",
        "7",
        "--data",
        "d",
        "--trace-retention-days",
        "14",
    ];
    let m = cli().try_get_matches_from(args).unwrap();
    let Command::Context(a) = Command::from_arg_matches(&m).unwrap() else {
        panic!("not context");
    };
    assert_eq!((a.issue_id, a.traces.trace_retention_days), (7, Some(14)));
}

#[test]
fn maintenance_and_compare_are_in_the_help() {
    let help = cli().render_long_help().to_string();
    for command in ["monitor", "maintenance", "compare"] {
        assert!(help.contains(&format!("\n  {command} ")), "{help}");
    }
    let parsed = Cli::try_parse_from(["davy", "maintenance", "list", "--data", "d"]).unwrap();
    assert!(matches!(parsed.command, Command::Maintenance(_)));
}

#[test]
fn the_old_unstable_flags_are_refused_by_every_command_that_took_them() {
    use clap::error::ErrorKind::UnknownArgument;
    let (u, c) = ("--unstable-uptime", "--unstable-compare");
    let lines = [
        ("serve --data d", u),
        ("monitor list --data d", u),
        ("maintenance list --data d", u),
        ("doctor --data d", u),
        ("monitor add s x --data d --heartbeat", u),
        ("serve --data d", c),
        ("compare release 1 2 --project s --data d", c),
    ];
    for (line, flag) in lines {
        let ok: Vec<&str> = std::iter::once("davy").chain(line.split(' ')).collect();
        let old = [ok.as_slice(), &[flag]].concat();
        let kind = |args: &[&str]| Cli::try_parse_from(args).err().map(|e| e.kind());
        assert_ne!(kind(&ok), Some(UnknownArgument), "{ok:?}");
        assert_eq!(kind(&old), Some(UnknownArgument), "{old:?}");
    }
}
