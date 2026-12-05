use super::*;
use crate::retention::HotDays;
use std::collections::HashMap;

fn dir() -> PathBuf {
    let data = crate::test_support::scratch("serve");
    std::fs::create_dir_all(&data).unwrap();
    data
}

fn args(data: &Path, listen: Option<&str>, public_url: Option<&str>) -> Args {
    Args {
        data: data.to_owned(),
        listen: listen.map(str::to_owned),
        public_url: public_url.map(|u| Url::parse(u).unwrap()),
        log_retention_days: 30,
        trace_retention_days: 30,
        error_retention_days: 36_500,
        max_error_retention_days: None,
        max_new_issues_per_hour: crate::store::new_issues::DEFAULT_PER_HOUR,
        confirm_email_recipients: false,
        hot_days: HotDays::default(),
        mail_from: None,
        cold_store: None,
        cold_store_endpoint: None,
        cold_store_region: None,
        cold_store_style: crate::cold_store::Style::Path,
        no_self_report: false,
        trusted_proxy: vec![],
        reach: crate::net::Reach::Any,
        unstable_traces: false,
        span_quota_default: None,
    }
}

#[test]
fn missing_flags_come_from_the_settings_setup_wrote() {
    let data = dir();
    let flags = args(
        &data,
        Some("127.0.0.1:9000"),
        Some("https://flags.example/"),
    );
    assert_eq!(
        resolve(&flags).unwrap(),
        Resolved {
            listen: "127.0.0.1:9000".to_owned(),
            public_url: Url::parse("https://flags.example/").unwrap(),
            mail_from: None,
            trusted_proxies: vec![],
        }
    );
    assert_eq!(
        format!("{:#}", resolve(&args(&data, None, None)).unwrap_err()),
        format!(
            "cannot read {}/setup.json, run `davy setup --data {} --public-url URL` first: No such file or directory (os error 2)",
            data.display(),
            data.display()
        )
    );
    std::fs::write(
        data.join("setup.json"),
        r#"{"public_url":"https://saved.example/","listen":"127.0.0.1:8000","mail_from":"alerts@saved.example"}"#,
    )
    .unwrap();
    assert_eq!(
        resolve(&args(&data, None, Some("https://flags.example/"))).unwrap(),
        Resolved {
            listen: "127.0.0.1:8000".to_owned(),
            public_url: Url::parse("https://flags.example/").unwrap(),
            mail_from: Some("alerts@saved.example".to_owned()),
            trusted_proxies: vec![],
        }
    );
}

#[test]
fn trusted_proxies_come_from_the_flag_else_the_settings() {
    let data = dir();
    std::fs::write(
        data.join("setup.json"),
        r#"{"public_url":"https://saved.example/","listen":"127.0.0.1:8000","trusted_proxies":["127.0.0.1/32","10.0.0.0/8"]}"#,
    )
    .unwrap();
    let net = |s: &str| http::client::proxy(s).unwrap();
    let saved = resolve(&args(&data, None, None)).unwrap();
    assert_eq!(saved.trusted_proxies, [net("127.0.0.1"), net("10.0.0.0/8")]);
    let mut flags = args(&data, None, None);
    flags.trusted_proxy = vec![net("172.16.0.0/12")];
    let flagged = resolve(&flags).unwrap();
    assert_eq!(flagged.trusted_proxies, [net("172.16.0.0/12")]);
    // A file edited by hand is checked as the flag is.
    std::fs::write(
        data.join("setup.json"),
        r#"{"public_url":"https://saved.example/","listen":"127.0.0.1:8000","trusted_proxies":["0.0.0.0/0"]}"#,
    )
    .unwrap();
    let refused = format!("{:#}", resolve(&args(&data, None, None)).unwrap_err());
    assert!(
        refused.starts_with("trusted_proxies in setup.json"),
        "{refused}"
    );
    // The flag replaces the saved ones, so a bad saved one does not stop it.
    assert_eq!(
        resolve(&flags).unwrap().trusted_proxies,
        flags.trusted_proxy
    );
    // With both flags, the file is not read, and no proxy is trusted.
    let mut both = args(
        &data,
        Some("127.0.0.1:9000"),
        Some("https://flags.example/"),
    );
    assert_eq!(resolve(&both).unwrap().trusted_proxies, []);
    both.trusted_proxy = vec![net("10.0.0.0/8")];
    assert_eq!(resolve(&both).unwrap().trusted_proxies, [net("10.0.0.0/8")]);
}

#[test]
fn the_secret_files_default_to_the_data_directory_unless_a_variable_is_set() {
    let data = dir();
    let vars = |pairs: &[(&str, &str)]| {
        let map: HashMap<String, String> = pairs
            .iter()
            .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
            .collect();
        move |k: &str| map.get(k).cloned()
    };
    let token = data.join("token").to_string_lossy().into_owned();
    assert_eq!(env(&data, vars(&[]))("DAVY_TOKEN_FILE"), None);
    std::fs::write(data.join("token"), "t\n").unwrap();
    std::fs::write(data.join("smtp-url"), "smtp://x\n").unwrap();
    let defaults = env(&data, vars(&[]));
    assert_eq!(defaults("DAVY_TOKEN_FILE"), Some(token));
    assert_eq!(
        defaults("DAVY_SMTP_URL_FILE"),
        Some(data.join("smtp-url").to_string_lossy().into_owned())
    );
    assert_eq!(defaults("DAVY_TOKEN"), None);
    let set = env(
        &data,
        vars(&[("DAVY_TOKEN", "x"), ("DAVY_SMTP_URL_FILE", "/run/s")]),
    );
    assert_eq!(set("DAVY_TOKEN_FILE"), None);
    assert_eq!(set("DAVY_SMTP_URL_FILE").as_deref(), Some("/run/s"));
}

/// Set in the child process of
/// [`no_self_report_installs_no_panic_hook`] to its data directory.
const CHILD_DATA: &str = "DAVY_TEST_SERVE_DATA";
/// Set in the child to `1` for `--no-self-report`.
const CHILD_NO_SELF_REPORT: &str = "DAVY_TEST_SERVE_NO_SELF_REPORT";
const THIS_TEST: &str = "serve::tests::no_self_report_installs_no_panic_hook";

/// A panic hook is the process's for good, so each case runs `davy serve`
/// in a process of its own: this test binary run again for this test. The
/// child's `run` stops at the missing setup, after the hook would be set,
/// and the child panics. With `--no-self-report` the panic is printed and
/// no crash file is saved; without it, the hook saves one.
#[test]
fn no_self_report_installs_no_panic_hook() {
    if let Some(data) = std::env::var_os(CHILD_DATA) {
        let mut flags = args(Path::new(&data), None, None);
        flags.no_self_report = std::env::var_os(CHILD_NO_SELF_REPORT).is_some();
        let runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        let stopped = runtime.block_on(run(flags, None)).unwrap_err();
        assert!(
            format!("{stopped:#}").starts_with("cannot read "),
            "{stopped:#}"
        );
        panic!("a panic of the child of {THIS_TEST}");
    }
    let saved = |no_self_report: bool| {
        let data = dir();
        let mut child = std::process::Command::new(std::env::current_exe().unwrap());
        child
            .args(["--exact", THIS_TEST, "--test-threads=1", "--nocapture"])
            .env(CHILD_DATA, &data)
            .env_remove(CHILD_NO_SELF_REPORT);
        if no_self_report {
            child.env(CHILD_NO_SELF_REPORT, "1");
        }
        let out = child.output().unwrap();
        let stderr = String::from_utf8_lossy(&out.stderr).into_owned();
        assert!(
            !out.status.success() && stderr.contains("a panic of the child of"),
            "{stderr}"
        );
        let files = std::fs::read_dir(crate::self_report::crash::dir(&data));
        files.map_or(0, Iterator::count)
    };
    assert_eq!((saved(true), saved(false)), (0, 1));
}

/// `davy serve` on `data`, listening on an address another socket holds,
/// so a server that gets past its checks fails at once instead of serving.
fn serve_on(data: &Path, flags: bool) -> String {
    serve_with(data, flags, |_| {})
}

/// [`serve_on`] with the flags `more` sets.
fn serve_with(data: &Path, flags: bool, more: impl FnOnce(&mut Args)) -> String {
    let taken = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let listen = taken.local_addr().unwrap().to_string();
    let mut a = if flags {
        args(data, Some(&listen), Some("https://davy.example/"))
    } else {
        args(data, None, None)
    };
    a.no_self_report = true;
    more(&mut a);
    let rt = tokio::runtime::Runtime::new().unwrap();
    let e = rt.block_on(run(a, None)).unwrap_err();
    format!("{e:#}")
}

#[test]
fn a_server_does_not_start_while_a_restore_runs() {
    let data = dir();
    let _restore = crate::backup::swap::Claim::restore(&data).unwrap();
    assert_eq!(
        serve_on(&data, true),
        format!(
            "a restore into {} runs: start the server when it ends",
            data.display()
        )
    );
}

/// A restore stopped right after its commit: the old settings and token are
/// still in place, and the restored ones wait in the journal. The server
/// must read the restored ones, here a token too short to start with.
#[test]
fn a_server_finishes_a_stopped_restore_before_it_reads_its_settings() {
    let data = dir();
    let taken = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let setup = format!(
        r#"{{"public_url":"https://davy.example/","listen":"{}"}}"#,
        taken.local_addr().unwrap()
    );
    std::fs::write(data.join("setup.json"), &setup).unwrap();
    std::fs::write(data.join(TOKEN_FILE), "o".repeat(40)).unwrap();
    let ready = data.join(".restore-ready");
    std::fs::create_dir(&ready).unwrap();
    std::fs::write(ready.join("setup.json"), &setup).unwrap();
    std::fs::write(ready.join(TOKEN_FILE), "short").unwrap();
    std::fs::write(ready.join(".aside"), ".replaced-T-1").unwrap();
    assert_eq!(
        serve_on(&data, false),
        "the admin token has 5 characters and needs 32, `davy setup` writes one to DATA/token"
    );
    assert_eq!(
        std::fs::read_to_string(data.join(TOKEN_FILE)).unwrap(),
        "short"
    );
    assert!(!ready.exists());
}

#[test]
fn the_maximum_error_retention_holds_a_longer_setting_and_default() {
    #[derive(clap::Parser)]
    struct Serve {
        #[command(flatten)]
        args: Args,
    }
    let defaults = |extra: &[&str]| {
        let base = [
            "serve",
            "--data",
            "/nowhere",
            "--error-retention-days",
            "400",
        ];
        let parsed = <Serve as clap::Parser>::try_parse_from(base.iter().chain(extra));
        retention_defaults(&parsed.unwrap().args)
            .unwrap()
            .error_days()
    };
    let own = retention::Days::new(100).ok();
    let capped = defaults(&["--max-error-retention-days", "30"]);
    assert_eq!((capped.of(own).get(), capped.of(None).get()), (30, 30));
    let free = defaults(&[]);
    assert_eq!((free.of(own).get(), free.of(None).get()), (100, 400));
    let refused = <Serve as clap::Parser>::try_parse_from([
        "serve",
        "--data",
        "/nowhere",
        "--max-error-retention-days",
        "36501",
    ]);
    assert!(refused.is_err());
}

#[test]
fn a_trace_retention_of_0_is_refused_with_and_without_unstable_traces() {
    #[derive(clap::Parser)]
    struct Serve {
        #[command(flatten)]
        args: Args,
    }
    let refused = |extra: &[&str]| {
        let base = ["serve", "--data", "/nowhere", "--trace-retention-days"];
        let parsed = <Serve as clap::Parser>::try_parse_from(base.iter().chain(extra)).unwrap();
        let options = options(&parsed.args, vec![]).map(|_| ()).unwrap_err();
        let defaults = retention_defaults(&parsed.args).map(|_| ()).unwrap_err();
        [options.to_string(), defaults.to_string()]
    };
    let zero = "--trace-retention-days: retention is 1 to 36500 days, not 0";
    assert_eq!(refused(&["0"]), [zero, zero]);
    assert_eq!(refused(&["0", "--unstable-traces"]), [zero, zero]);
    let huge = "--trace-retention-days: retention is 1 to 36500 days, not 36501";
    assert_eq!(refused(&["36501"]), [huge, huge]);
}

#[test]
fn reach_defaults_to_any_and_public_reaches_the_tasks() {
    #[derive(clap::Parser)]
    struct Serve {
        #[command(flatten)]
        args: Args,
    }
    let reach = |extra: &[&str]| {
        let base = ["serve", "--data", "/nowhere"];
        <Serve as clap::Parser>::try_parse_from(base.iter().chain(extra))
            .map(|parsed| options(&parsed.args, vec![]).unwrap().reach)
    };
    assert_eq!(reach(&[]).unwrap(), crate::net::Reach::Any);
    assert_eq!(reach(&["--reach", "any"]).unwrap(), crate::net::Reach::Any);
    assert_eq!(
        reach(&["--reach", "public"]).unwrap(),
        crate::net::Reach::Public
    );
    let refused = reach(&["--reach", "private"]).unwrap_err();
    assert_eq!(refused.kind(), clap::error::ErrorKind::InvalidValue);
    assert_eq!(
        refused.to_string().lines().next().unwrap(),
        "error: invalid value 'private' for '--reach <REACH>'"
    );
}

#[test]
fn options_carry_the_flags() {
    let mut flags = args(&dir(), None, None);
    flags.no_self_report = true;
    flags.confirm_email_recipients = true;
    flags.max_new_issues_per_hour = 7;
    flags.reach = crate::net::Reach::Public;
    let options = options(&flags, vec![]).unwrap();
    assert_eq!(
        (
            options.self_report,
            options.confirm_email_recipients,
            options.new_issues_per_hour,
            options.reach,
        ),
        (false, true, 7, crate::net::Reach::Public)
    );
}

#[test]
fn the_cold_store_takes_the_span_files_under_their_own_prefix_only_with_unstable_traces() {
    use crate::logs::store::cold::remote::Record;
    let data = dir();
    let env = |k: &str| (k == crate::cold_store::KEY_VAR).then(|| "id:secret".to_owned());
    let mut flags = args(&data, None, None);
    flags.cold_store = Some("s3://bucket/davy".into());
    flags.cold_store_endpoint = Some("https://s3.example.com".into());
    flags.cold_store_region = Some("eu-1".into());
    let (logs, traces) = (crate::logs::dir(&data), crate::traces::store::dir(&data));

    cold_store(&flags, env).unwrap();
    assert_eq!(Record::read(&logs).unwrap().unwrap().prefix, "davy");
    assert!(!traces.exists(), "no trace directory without the flag");

    flags.unstable_traces = true;
    cold_store(&flags, env).unwrap();
    let record = Record::read(&traces).unwrap().unwrap();
    assert_eq!(
        (record.bucket.as_str(), record.prefix.as_str()),
        ("bucket", "davy")
    );
    assert_ne!(
        record.store_id,
        Record::read(&logs).unwrap().unwrap().store_id
    );

    // A record stays in use without the flag, and needs its store.
    flags.unstable_traces = false;
    cold_store(&flags, env).unwrap();
    flags.cold_store = None;
    let refused = format!("{:#}", cold_store(&flags, env).unwrap_err());
    assert!(
        refused.starts_with("the cold files of this data directory are in s3://bucket/davy "),
        "{refused}"
    );
    std::fs::remove_dir_all(crate::logs::store::cold::layout::cold_root(&logs)).unwrap();
    let refused = format!("{:#}", cold_store(&flags, env).unwrap_err());
    assert!(
        refused.starts_with("the cold files of this data directory are in s3://bucket/davy (see "),
        "{refused}"
    );
    assert!(refused.contains("traces/cold/remote.json"), "{refused}");
    let spans =
        crate::logs::store::cold::remote::of(&traces, crate::logs::store::cold::Kind::Spans);
    let key = spans
        .unwrap()
        .unwrap()
        .object(jiff::civil::date(2026, 12, 1), 1, 7);
    assert_eq!(
        key,
        format!("davy/traces/{}/2026-12-01/1/7.dsc", record.store_id)
    );
}

/// A server without `--unstable-traces` starts on a trace directory it may
/// not enter, as 0.5.2 did, which never looked into it: it gets as far as
/// the listen address another socket holds. With the flag it refuses.
#[test]
fn a_server_without_the_flag_starts_on_a_trace_directory_it_may_not_enter() {
    if crate::test_support::as_root() {
        return;
    }
    let data = dir();
    let traces = crate::traces::store::dir(&data);
    std::fs::create_dir(&traces).unwrap();
    let _mode = crate::test_support::Mode::set(&traces, 0o000, 0o700);
    let started = serve_on(&data, true);
    assert!(started.starts_with("Address already in use"), "{started}");
    let store = |a: &mut Args| {
        a.cold_store = Some("s3://bucket/davy".into());
        a.cold_store_endpoint = Some("https://s3.example.com".into());
        a.cold_store_region = Some("eu-1".into());
    };
    std::fs::write(data.join(crate::cold_store::KEY_FILE), "id:secret").unwrap();
    let started = serve_with(&data, true, store);
    assert!(started.starts_with("Address already in use"), "{started}");
    let refused = serve_with(&data, true, |a| a.unstable_traces = true);
    assert_eq!(
        refused,
        format!(
            "reading {}/cold/remote.json: Permission denied (os error 13)",
            traces.display()
        )
    );
}

/// The same for a file where the trace directory would be.
#[test]
fn a_server_without_the_flag_starts_on_a_file_in_place_of_the_trace_directory() {
    let data = dir();
    let traces = crate::traces::store::dir(&data);
    std::fs::write(&traces, "not a directory").unwrap();
    let started = serve_on(&data, true);
    assert!(started.starts_with("Address already in use"), "{started}");
    let refused = serve_with(&data, true, |a| a.unstable_traces = true);
    assert!(
        refused.starts_with(&format!("reading {}/cold/remote.json: ", traces.display())),
        "{refused}"
    );
}
