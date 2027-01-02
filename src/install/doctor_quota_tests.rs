use super::*;
use crate::quota::{Settings, Spike};

const D: &str = "/var/lib/davy";

fn project(
    slug: &str,
    errors: Option<u64>,
    logs: Option<u64>,
    today: [u64; 2],
) -> (String, status::Status) {
    let settings = Settings {
        errors,
        logs,
        ..Settings::default()
    };
    let s = status::Status {
        settings,
        today: [today[0], today[1], 0, 0],
        ..status::Status::default()
    };
    (slug.to_owned(), s)
}

#[test]
fn no_quota_is_ok() {
    assert_eq!(check(&[], D), ok("quotas", "no project has a quota"));
}

#[test]
fn quotas_not_reached_are_ok_even_near_the_line() {
    let one = [project("shop", Some(100), None, [99, 0])];
    assert_eq!(
        check(&one, D),
        ok("quotas", "1 project has a quota, not reached today")
    );
    let two = [one[0].clone(), project("blog", None, Some(10), [5, 9])];
    assert_eq!(
        check(&two, D),
        ok("quotas", "2 projects have a quota, none reached today")
    );
}

#[test]
fn a_quota_reached_warns_with_todays_use_and_the_command_that_raises_it() {
    let projects = [
        project("blog", Some(10), Some(2_000_000_000), [3, 2_100_000_000]),
        project("shop", Some(100), None, [100, 0]),
    ];
    assert_eq!(
        check(&projects, D),
        not_ok(
            "quotas",
            Status::Warn,
            "blog used 2.1 GB of its 2.0 GB logs quota today (105%); shop used 100 of its 100 errors quota today (100%); ingest refuses it until midnight UTC",
            "davy project quota blog --data /var/lib/davy --logs SIZE",
        )
    );
}

#[test]
fn the_command_quotes_a_slug_a_shell_would_split() {
    let projects = [project("my shop", Some(1), None, [1, 0])];
    let Check { fix, .. } = check(&projects, "'/srv/my data'");
    assert_eq!(
        fix.as_deref(),
        Some("davy project quota 'my shop' --data '/srv/my data' --errors N")
    );
}

#[test]
fn the_check_reads_the_stored_quotas_and_todays_use() {
    let dir = crate::test_support::scratch("doctor-quota");
    std::fs::create_dir_all(&dir).unwrap();
    let mut c = crate::store::open(&dir).unwrap();
    crate::store::init(&mut c).unwrap();
    crate::store::create_project(&c, "shop").unwrap();
    crate::store::create_project(&c, "blog").unwrap();
    quota::settings::store(
        &c,
        1,
        &Settings {
            errors: Some(2),
            ..Settings::default()
        },
    )
    .unwrap();
    let off = Settings {
        spike: Spike::Off,
        ..Settings::default()
    };
    quota::settings::store(&c, 2, &off).unwrap();
    let now = crate::time::now_ns();
    let row = usage::Row {
        day: crate::time::day_of(now),
        project: 1,
        signal: usage::Signal::Errors,
        count: usage::Count::new(2, 10),
    };
    usage::write(&c, &[row]).unwrap();
    drop(c);
    let got = quotas(&dir, D, now);
    let tomorrow = quotas(&dir, D, now + 86_400_000_000_000);
    std::fs::remove_dir_all(&dir).unwrap();
    assert_eq!(got.status, Status::Warn);
    assert_eq!(
        got.detail,
        "shop used 2 of its 2 errors quota today (100%); ingest refuses it until midnight UTC"
    );
    assert_eq!(
        tomorrow,
        ok("quotas", "1 project has a quota, not reached today")
    );
    let empty = crate::test_support::scratch("doctor-quota");
    assert_eq!(
        quotas(&empty, D, now),
        ok("quotas", "no project has a quota")
    );
}

#[test]
fn the_check_reads_the_default_span_quota_the_server_recorded() {
    let now = crate::time::now_ns();
    let with = |recorded: Option<u64>, spans: usize| {
        let dir = crate::test_support::scratch("doctor-spans");
        std::fs::create_dir_all(&dir).unwrap();
        let c = crate::store::open(&dir).unwrap();
        crate::store::create_project(&c, "web").unwrap();
        quota::settings::record_span_default(&c, recorded).unwrap();
        let row = usage::Row {
            day: crate::time::day_of(now),
            project: 1,
            signal: usage::Signal::Spans,
            count: usage::Count::new(spans, spans * 190),
        };
        usage::write(&c, &[row]).unwrap();
        drop(c);
        let got = quotas(&dir, D, now);
        std::fs::remove_dir_all(&dir).unwrap();
        got
    };
    let lowered = with(Some(3), 4);
    assert_eq!(lowered.status, Status::Warn);
    assert_eq!(
        lowered.detail,
        "web used 4 of its 3 spans quota today (133%); ingest refuses it until midnight UTC"
    );
    assert_eq!(
        with(Some(10_000_000), 6_000_000),
        ok("quotas", "no project has a quota")
    );
    assert_eq!(
        with(None, 6_000_000),
        ok("quotas", "no project has a quota")
    );
}

#[test]
fn the_check_reads_the_default_metric_quota_the_server_recorded() {
    let now = crate::time::now_ns();
    let with = |recorded: Option<u64>, points: usize| {
        let dir = crate::test_support::scratch("doctor-metrics");
        std::fs::create_dir_all(&dir).unwrap();
        let c = crate::store::open(&dir).unwrap();
        crate::store::create_project(&c, "web").unwrap();
        quota::settings::record_metric_default(&c, recorded).unwrap();
        let row = usage::Row {
            day: crate::time::day_of(now),
            project: 1,
            signal: usage::Signal::Metrics,
            count: usage::Count::new(points, points * 40),
        };
        usage::write(&c, &[row]).unwrap();
        drop(c);
        let got = quotas(&dir, D, now);
        std::fs::remove_dir_all(&dir).unwrap();
        got
    };
    let lowered = with(Some(3), 4);
    assert_eq!(lowered.status, Status::Warn);
    assert_eq!(
        lowered.detail,
        "web used 4 of its 3 metrics quota today (133%); ingest refuses it until midnight UTC"
    );
    assert_eq!(
        with(Some(30_000_000), 25_000_000),
        ok("quotas", "no project has a quota")
    );
    assert_eq!(
        with(None, 25_000_000),
        ok("quotas", "no project has a quota")
    );
}

#[test]
fn a_project_with_traces_off_is_named_with_what_it_refused_today() {
    let settings = Settings {
        keep: crate::traces::Keep::of(0),
        ..Settings::default()
    };
    let off = status::Status {
        settings,
        traces_off: [5, 2],
        ..status::Status::default()
    };
    let projects = [("web".to_owned(), off)];
    assert_eq!(
        check(&projects, D),
        ok(
            "quotas",
            "no project has a quota; web has traces off, refused 5 spans and 2 requests today"
        )
    );
    let both = [project("shop", Some(1), None, [1, 0]), projects[0].clone()];
    assert_eq!(
        check(&both, D).detail,
        "shop used 1 of its 1 errors quota today (100%); ingest refuses it until midnight UTC; \
         web has traces off, refused 5 spans and 2 requests today"
    );
}
