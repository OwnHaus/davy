use super::*;
use crate::test_support::scratch;

#[test]
fn free_disk_space_warns_below_5_gib_and_fails_below_1_gib() {
    let data = Path::new("/var/lib/davy");
    let fix = "shorten retention with davy project retention SLUG --data /var/lib/davy --logs N, or add disk";
    assert_eq!(disk(data, Some(40 * GIB), None), ok("disk", "40 GiB free"));
    assert_eq!(
        disk(data, Some(3 * GIB), None),
        not_ok("disk", Status::Warn, "3 GiB free", fix)
    );
    assert_eq!(
        disk(data, Some(512 << 20), None),
        not_ok("disk", Status::Fail, "512 MiB free", fix)
    );
    assert_eq!(
        disk(data, None, None),
        not_ok("disk", Status::Warn, "free space is unknown", fix)
    );
}

fn full_in(days: Option<u64>) -> Forecast {
    let today: jiff::civil::Date = "2026-11-24".parse().unwrap();
    let full_on = days.map(|n| {
        let n = i64::try_from(n).unwrap();
        today.checked_add(jiff::Span::new().days(n)).unwrap()
    });
    Forecast {
        traces: None,
        curve: Vec::new(),
        growth: GIB,
        longest_days: 30,
        shortest_days: 30,
        steady_state: 100 * GIB,
        tiers: usage::forecast::Tiers::ALL_HOT,
        headroom: 10 * GIB,
        days_left: days,
        full_on,
        errors: None,
        beyond_10_years: false,
        estimate: None,
        unseen: None,
        logs: None,
        full_on_range: [full_on; 2],
    }
}

#[test]
fn the_disk_forecast_warns_under_14_days_and_fails_under_2() {
    let data = Path::new("/var/lib/davy");
    let fix = "shorten retention with davy project retention SLUG --data /var/lib/davy --logs N, or add disk";
    let free = Some(40 * GIB);
    assert_eq!(
        disk(data, free, Some(Ok(full_in(Some(20))))),
        ok(
            "disk",
            "40 GiB free, forecast full on 2026-12-14, in 20 days"
        )
    );
    assert_eq!(
        disk(data, free, Some(Ok(full_in(Some(13))))),
        not_ok(
            "disk",
            Status::Warn,
            "40 GiB free, forecast full on 2026-12-07, in 13 days",
            fix
        )
    );
    assert_eq!(
        disk(data, free, Some(Ok(full_in(Some(1))))),
        not_ok(
            "disk",
            Status::Fail,
            "40 GiB free, forecast full on 2026-11-25, in 1 day",
            fix
        )
    );
    assert_eq!(
        disk(data, Some(3 * GIB), Some(Ok(full_in(Some(0))))),
        not_ok(
            "disk",
            Status::Fail,
            "3 GiB free, forecast full on 2026-11-24, in 0 days",
            fix
        )
    );
    assert_eq!(
        disk(data, free, Some(Ok(full_in(Some(14))))),
        ok(
            "disk",
            "40 GiB free, forecast full on 2026-12-08, in 14 days"
        )
    );
    assert_eq!(
        disk(data, free, Some(Ok(full_in(Some(2))))),
        not_ok(
            "disk",
            Status::Warn,
            "40 GiB free, forecast full on 2026-11-26, in 2 days",
            fix
        )
    );
    assert_eq!(
        disk(data, free, Some(Ok(full_in(None)))),
        ok(
            "disk",
            "40 GiB free, logs never fill it at the current rate"
        )
    );
    assert_eq!(
        disk(
            data,
            free,
            Some(Err(NoForecast::History("too little".into())))
        ),
        ok("disk", "40 GiB free, no forecast: too little")
    );
}

#[test]
fn a_worst_case_says_so_and_only_warns_until_the_disk_is_past_its_limit() {
    let data = Path::new("/var/lib/davy");
    let fix = "the day takes the logs of every project as kept 365 days; watch free space over a few days before you shorten a retention with davy project retention SLUG --data /var/lib/davy --logs N, or add disk";
    let worst = |days| Forecast {
        shortest_days: 7,
        longest_days: 365,
        ..full_in(Some(days))
    };
    assert_eq!(
        disk(data, Some(40 * GIB), Some(Ok(worst(1)))),
        not_ok(
            "disk",
            Status::Warn,
            "40 GiB free, forecast full on 2026-11-25, in 1 day at the earliest at the current rate, if every project kept logs 365 days",
            fix
        )
    );
    assert_eq!(
        disk(data, Some(3 * GIB), Some(Ok(worst(0)))),
        not_ok(
            "disk",
            Status::Fail,
            "3 GiB free, forecast full on 2026-11-24, in 0 days",
            fix
        )
    );
}

#[test]
fn the_disk_line_says_which_default_retention_it_assumed() {
    let line = || {
        ok(
            "disk",
            "40 GiB free, logs never fill it at the current rate",
        )
    };
    assert_eq!(
        assuming(line(), Some(90), false),
        ok(
            "disk",
            "40 GiB free, logs never fill it at the current rate, assuming 90 days of logs for projects without their own"
        )
    );
    assert_eq!(assuming(line(), None, false), line());
}

/// A forecast on errors alone takes no log retention, so the line does not
/// say it assumed one.
#[test]
fn the_disk_line_of_errors_alone_assumes_no_log_retention() {
    let line = || {
        ok(
            "disk",
            "40 GiB free, errors never fill it at the current rate",
        )
    };
    assert_eq!(assuming(line(), Some(30), true), line());
}

#[test]
fn a_forecast_missing_for_a_reason_other_than_history_warns_with_its_own_fix() {
    let data = Path::new("/var/lib/davy");
    let stopped = "the disk walk stopped early, it read 1000000 entries, its limit, so not every log day is measured";
    let left_out = "part of logs is left out of the disk walk (disk.partial says what), so the growth of logs is unknown";
    let known = crate::store::SCHEMA_VERSION;
    let newer = format!(
        "a newer Davy has upgraded this data directory to schema version {}, and this one knows versions up to {known}. Run that release or a newer one, or restore the backup taken before the upgrade",
        known + 1
    );
    let warn = |why: NoForecast| disk(data, Some(40 * GIB), Some(Err(why)));
    assert_eq!(
        warn(NoForecast::Stopped(stopped.into())),
        not_ok(
            "disk",
            Status::Warn,
            format!("40 GiB free, no forecast: {stopped}"),
            "watch free space yourself: the forecast reads at most 1000000 entries in 20 s, files in /var/lib/davy that are not Davy's included"
        )
    );
    assert_eq!(
        warn(NoForecast::LogsLeftOut(left_out.into())),
        not_ok(
            "disk",
            Status::Warn,
            format!("40 GiB free, no forecast: {left_out}"),
            "a forecast needs /var/lib/davy/logs to be a directory on the filesystem of the data directory, not a link or a mount, that the user running doctor may read in full"
        )
    );
    assert_eq!(
        warn(NoForecast::Failed(newer.clone())),
        Check {
            name: "disk",
            status: Status::Warn,
            detail: format!("40 GiB free, no forecast: {newer}"),
            fix: None,
        }
    );
}

#[test]
fn low_free_space_and_a_missing_forecast_give_both_fixes() {
    let data = Path::new("/var/lib/davy");
    let stopped = "the disk walk stopped early, it read 1000000 entries, its limit, so not every log day is measured";
    assert_eq!(
        disk(
            data,
            Some(3 * GIB),
            Some(Err(NoForecast::Stopped(stopped.into())))
        ),
        not_ok(
            "disk",
            Status::Warn,
            format!("3 GiB free, no forecast: {stopped}"),
            "shorten retention with davy project retention SLUG --data /var/lib/davy --logs N, or add disk; watch free space yourself: the forecast reads at most 1000000 entries in 20 s, files in /var/lib/davy that are not Davy's included"
        )
    );
    assert_eq!(
        disk(
            data,
            Some(GIB / 2),
            Some(Err(NoForecast::Failed("x".into())))
        ),
        not_ok(
            "disk",
            Status::Fail,
            "512 MiB free, no forecast: x",
            "shorten retention with davy project retention SLUG --data /var/lib/davy --logs N, or add disk"
        )
    );
}

#[test]
fn the_forecast_takes_the_log_retention_doctor_is_given() {
    let data = scratch("doctor-retention");
    let c = crate::store::open(&data).unwrap();
    crate::store::create_project(&c, "api").unwrap();
    let now = crate::time::now_ns();
    let today = crate::time::day_of(now);
    let yesterday = today.checked_sub(jiff::Span::new().days(1)).unwrap();
    let day = data.join("logs").join(yesterday.to_string());
    std::fs::create_dir_all(&day).unwrap();
    std::fs::write(day.join("segment"), [1_u8; 4096]).unwrap();
    let keep = |days| retention::Defaults {
        logs: retention::Days::new(days).unwrap(),
        ..retention::Defaults::default()
    };
    // 30 days of logs need 2 closed days, 1 day of logs only yesterday.
    let first = today.checked_sub(jiff::Span::new().days(30)).unwrap();
    assert_eq!(
        forecast(&data, keep(30), now).map(|(f, n)| (f.map(|f| f.longest_days), n)),
        Some((
            Err(NoForecast::History(format!(
                "closed log days since {first}, the first day no retention has cut: the disk has 1, a forecast needs 2"
            ))),
            Some(30)
        ))
    );
    assert_eq!(
        forecast(&data, keep(1), now).map(|(f, n)| (f.map(|f| f.longest_days), n)),
        Some((Ok(1), Some(1)))
    );
    // A project with a retention of its own assumes nothing.
    c.execute("UPDATE projects SET log_retention_days = 1", [])
        .unwrap();
    assert_eq!(forecast(&data, keep(30), now).unwrap().1, None);
    std::fs::remove_dir_all(&data).unwrap();
}
