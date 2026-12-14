//! The runs of a window and the gap test of a recurring one, at literal
//! times.

use super::maintenance::{Hold, Note, Overlap, Scope, When, Window, fits, hold};
use super::schedule::{Crontab, Zone};
use std::{collections::BTreeSet, time::Duration};

fn ms(s: &str) -> i64 {
    s.parse::<jiff::Timestamp>().unwrap().as_millisecond()
}

fn shown(run: Option<(i64, i64)>) -> Option<(String, String)> {
    let at = |ms: i64| jiff::Timestamp::from_millisecond(ms).unwrap().to_string();
    run.map(|(from, until)| (at(from), at(until)))
}

fn span(from: &str, until: &str) -> (String, String) {
    (from.to_owned(), until.to_owned())
}

fn every(cron: &str, zone: &str, length: Duration, cut_at: Option<&str>) -> Window {
    Window {
        id: 1,
        scope: Scope::Project(1),
        when: When::Every {
            cron: Crontab::parse(cron).unwrap(),
            zone: Zone::parse(zone).unwrap(),
            length,
            cut_at: cut_at.map(ms),
        },
        note: None,
        notice: None,
    }
}

/// `(at, run_at(at), next(at))` for each case.
type Case<'a> = (&'a str, Option<(String, String)>, Option<(String, String)>);

fn check(w: &Window, cases: &[Case<'_>]) {
    for (at, run, next) in cases {
        assert_eq!(shown(w.run_at(ms(at))), *run, "run_at {at}");
        assert_eq!(shown(w.next(ms(at))), *next, "next {at}");
    }
}

#[test]
fn a_one_off_window_is_active_from_its_start_until_its_end() {
    let w = Window {
        when: When::Once {
            from: ms("2026-12-13T02:00:00Z"),
            until: ms("2026-12-13T04:00:00Z"),
        },
        ..every("0 3 * * *", "UTC", Duration::from_hours(1), None)
    };
    let run = || Some(span("2026-12-13T02:00:00Z", "2026-12-13T04:00:00Z"));
    check(
        &w,
        &[
            ("2026-12-13T01:59:59.999Z", None, run()),
            ("2026-12-13T02:00:00Z", run(), run()),
            ("2026-12-13T03:59:59.999Z", run(), run()),
            ("2026-12-13T04:00:00Z", None, None),
        ],
    );
}

#[test]
fn a_recurring_window_follows_prague_across_both_dst_changes() {
    let w = every("30 2 * * *", "Europe/Prague", Duration::from_hours(1), None);
    check(
        &w,
        &[
            // 02:30 CET.
            (
                "2026-03-28T01:30:00Z",
                Some(span("2026-03-28T01:30:00Z", "2026-03-28T02:30:00Z")),
                Some(span("2026-03-28T01:30:00Z", "2026-03-28T02:30:00Z")),
            ),
            // 02:30 does not happen on 29 March, so the run starts at
            // 02:30 at the offset before the change, 03:30 CEST.
            (
                "2026-03-28T03:00:00Z",
                None,
                Some(span("2026-03-29T01:30:00Z", "2026-03-29T02:30:00Z")),
            ),
            // 03:10 CEST is past 02:30 on the wall clock, and the run is
            // still ahead.
            (
                "2026-03-29T01:10:00Z",
                None,
                Some(span("2026-03-29T01:30:00Z", "2026-03-29T02:30:00Z")),
            ),
            (
                "2026-03-29T01:45:00Z",
                Some(span("2026-03-29T01:30:00Z", "2026-03-29T02:30:00Z")),
                Some(span("2026-03-29T01:30:00Z", "2026-03-29T02:30:00Z")),
            ),
            (
                "2026-03-29T02:29:59.999Z",
                Some(span("2026-03-29T01:30:00Z", "2026-03-29T02:30:00Z")),
                Some(span("2026-03-29T01:30:00Z", "2026-03-29T02:30:00Z")),
            ),
            // 02:30 CEST.
            (
                "2026-03-29T02:30:00Z",
                None,
                Some(span("2026-03-30T00:30:00Z", "2026-03-30T01:30:00Z")),
            ),
            // 02:30 happens twice on 25 October, and the run starts at the
            // first, CEST.
            (
                "2026-10-25T00:45:00Z",
                Some(span("2026-10-25T00:30:00Z", "2026-10-25T01:30:00Z")),
                Some(span("2026-10-25T00:30:00Z", "2026-10-25T01:30:00Z")),
            ),
            // 02:45 CET, the second time round, holds nothing.
            (
                "2026-10-25T01:45:00Z",
                None,
                Some(span("2026-10-26T01:30:00Z", "2026-10-26T02:30:00Z")),
            ),
        ],
    );
}

#[test]
fn runs_that_a_dst_night_brings_together_count_as_one_to_the_later_end() {
    // 01:00 and 03:00 are 2 hours apart on the wall clock, so 90 minutes
    // fits. On 29 March 03:00 CEST is 1 hour after 01:00 CET.
    let length = Duration::from_mins(90);
    let cron = Crontab::parse("0 1,3 * * *").unwrap();
    let prague = Zone::parse("Europe/Prague").unwrap();
    assert_eq!(
        fits(&cron, &prague, length, ms("2026-03-01T00:00:00Z")),
        Ok(())
    );
    let w = every("0 1,3 * * *", "Europe/Prague", length, None);
    let merged = || Some(span("2026-03-29T00:00:00Z", "2026-03-29T02:30:00Z"));
    check(
        &w,
        &[
            ("2026-03-29T00:15:00Z", merged(), merged()),
            ("2026-03-29T01:15:00Z", merged(), merged()),
            // Only the later run is active now, and it ends as before.
            (
                "2026-03-29T01:45:00Z",
                Some(span("2026-03-29T01:00:00Z", "2026-03-29T02:30:00Z")),
                Some(span("2026-03-29T01:00:00Z", "2026-03-29T02:30:00Z")),
            ),
        ],
    );
}

#[test]
fn a_cut_ends_the_run_in_progress_and_keeps_the_later_ones() {
    let w = every(
        "0 3 * * *",
        "UTC",
        Duration::from_hours(1),
        Some("2026-12-12T03:20:00Z"),
    );
    let tomorrow = || Some(span("2026-12-13T03:00:00Z", "2026-12-13T04:00:00Z"));
    check(
        &w,
        &[
            // The run before the cut is not counted, also looking back.
            ("2026-12-12T03:10:00Z", None, tomorrow()),
            ("2026-12-12T03:30:00Z", None, tomorrow()),
            ("2026-12-13T03:00:00Z", tomorrow(), tomorrow()),
        ],
    );
    // A cut at the very start of a run ends that run too.
    let at_start = every(
        "0 3 * * *",
        "UTC",
        Duration::from_hours(1),
        Some("2026-12-12T03:00:00Z"),
    );
    assert_eq!(shown(at_start.run_at(ms("2026-12-12T03:00:00Z"))), None);
}

#[test]
fn fits_refuses_a_length_not_shorter_than_the_gap_and_names_the_two_runs() {
    let now = "2026-12-11T10:15:00Z";
    let cases = [
        (
            "0 * * * *",
            "UTC",
            60,
            Some(("2026-12-11T11:00:00Z", "2026-12-11T12:00:00Z")),
        ),
        (
            "0 * * * *",
            "Europe/Prague",
            60,
            Some(("2026-12-11T11:00:00Z", "2026-12-11T12:00:00Z")),
        ),
        ("0 * * * *", "UTC", 59, None),
        (
            "*/30 * * * *",
            "UTC",
            30,
            Some(("2026-12-11T10:30:00Z", "2026-12-11T11:00:00Z")),
        ),
        ("*/30 * * * *", "UTC", 29, None),
        (
            "0 9 * * *",
            "UTC",
            24 * 60,
            Some(("2026-12-12T09:00:00Z", "2026-12-13T09:00:00Z")),
        ),
        ("0 3 * * SUN", "Europe/Prague", 24 * 60, None),
        // Two runs an hour apart on the 1st of a month, far ahead.
        (
            "0 1,2 1 2 *",
            "UTC",
            60,
            Some(("2027-02-01T01:00:00Z", "2027-02-01T02:00:00Z")),
        ),
        ("0 1,2 1 2 *", "UTC", 59, None),
    ];
    for (cron, zone, minutes, overlap) in cases {
        let got = fits(
            &Crontab::parse(cron).unwrap(),
            &Zone::parse(zone).unwrap(),
            Duration::from_mins(minutes),
            ms(now),
        );
        let want = overlap.map_or(Ok(()), |(first, second)| {
            Err(Overlap {
                first: ms(first),
                second: ms(second),
            })
        });
        assert_eq!(got, want, "{cron} {zone} {minutes}m");
    }
}

#[test]
fn fits_reads_400_days_ahead_and_no_further() {
    // The two runs of 29 February 2028, an hour apart, are 441 days after
    // 2026-12-15 and 393 days after 2027-02-01.
    let cron = Crontab::parse("0 0,1 29 2 *").unwrap();
    let utc = Zone::utc();
    let hour = Duration::from_hours(1);
    assert_eq!(fits(&cron, &utc, hour, ms("2026-12-15T00:00:00Z")), Ok(()));
    assert_eq!(
        fits(&cron, &utc, hour, ms("2027-02-01T00:00:00Z")),
        Err(Overlap {
            first: ms("2028-02-29T00:00:00Z"),
            second: ms("2028-02-29T01:00:00Z"),
        })
    );
    let shown = Overlap {
        first: ms("2026-12-11T11:00:00Z"),
        second: ms("2026-12-11T12:00:00Z"),
    };
    assert_eq!(
        shown.to_string(),
        "the runs at 2026-12-11T11:00:00Z and 2026-12-11T12:00:00Z"
    );
}

#[test]
fn every_run_of_a_dst_night_is_found_in_the_order_of_its_instants() {
    // Each run of a skipped hour starts at the offset before the change, so
    // it starts after runs that follow it on the wall clock.
    let cases = [
        (
            "0,30 2 * * *",
            "Europe/Prague",
            10,
            "2027-03-28T01:30:00Z",
            "2027-03-28T01:40:00Z",
        ),
        (
            "*/15 2 * * *",
            "Europe/Prague",
            5,
            "2027-03-28T01:15:00Z",
            "2027-03-28T01:20:00Z",
        ),
        // 02:35 is real and 15:35Z, the skipped 02:15 is 15:45Z.
        (
            "15,35 2 * * *",
            "Australia/Lord_Howe",
            5,
            "2027-10-02T15:35:00Z",
            "2027-10-02T15:40:00Z",
        ),
        (
            "0,30 1,2 * * *",
            "Antarctica/Troll",
            10,
            "2027-03-28T01:30:00Z",
            "2027-03-28T01:40:00Z",
        ),
        (
            "0,30 2 * * *",
            "America/New_York",
            20,
            "2027-03-14T07:30:00Z",
            "2027-03-14T07:50:00Z",
        ),
        (
            "0,30 0 * * *",
            "Africa/Cairo",
            20,
            "2027-04-29T22:30:00Z",
            "2027-04-29T22:50:00Z",
        ),
    ];
    for (cron, zone, minutes, at, end) in cases {
        let w = every(cron, zone, Duration::from_mins(minutes), None);
        let run = Some(span(at, end));
        assert_eq!(shown(w.run_at(ms(at))), run, "run_at {cron} {zone}");
        assert_eq!(shown(w.next(ms(at))), run, "next {cron} {zone}");
    }
}

/// The run active at `at` among `starts`, each lasting `len`, read the
/// slow way: the earliest that started by `at` and ends after it, to the
/// end of the runs that overlap it.
fn listed_run_at(starts: &BTreeSet<i64>, len: i64, at: i64) -> Option<(i64, i64)> {
    let first = *starts.range(at - len + 1..=at).next()?;
    let mut end = first + len;
    for start in starts.range(first + 1..) {
        if *start >= end {
            break;
        }
        end = start + len;
    }
    Some((first, end))
}

/// A crontab, the wall-clock hours and minutes it matches, its zone, the
/// run length in minutes and the day of a DST change.
type ListedCase<'a> = (&'a str, &'a [(i8, i8)], &'a str, i64, &'a str);

#[test]
fn run_at_agrees_minute_by_minute_with_the_runs_listed_by_hand_around_dst_changes() {
    let hourly: Vec<(i8, i8)> = (0..24).flat_map(|h| [(h, 5), (h, 35)]).collect();
    let cases: [ListedCase<'_>; 8] = [
        (
            "*/15 2 * * *",
            &[(2, 0), (2, 15), (2, 30), (2, 45)],
            "Europe/Prague",
            5,
            "2027-03-28",
        ),
        (
            "*/15 2 * * *",
            &[(2, 0), (2, 15), (2, 30), (2, 45)],
            "Europe/Prague",
            10,
            "2026-10-25",
        ),
        ("5,35 * * * *", &hourly, "Europe/Prague", 20, "2027-03-28"),
        (
            "15,35 2 * * *",
            &[(2, 15), (2, 35)],
            "Australia/Lord_Howe",
            5,
            "2027-10-03",
        ),
        (
            "15,45 1 * * *",
            &[(1, 15), (1, 45)],
            "Australia/Lord_Howe",
            10,
            "2027-04-04",
        ),
        (
            "0,30 1,2 * * *",
            &[(1, 0), (1, 30), (2, 0), (2, 30)],
            "Antarctica/Troll",
            10,
            "2027-03-28",
        ),
        (
            "0,30 2 * * *",
            &[(2, 0), (2, 30)],
            "America/New_York",
            20,
            "2027-03-14",
        ),
        (
            "0,30 0 * * *",
            &[(0, 0), (0, 30)],
            "Africa/Cairo",
            20,
            "2027-04-30",
        ),
    ];
    for (cron, minutes, zone, len, day) in cases {
        let w = every(cron, zone, Duration::from_mins(len.cast_unsigned()), None);
        let z = Zone::parse(zone).unwrap();
        let day: jiff::civil::Date = day.parse().unwrap();
        let instant = |d: i64, h: i8, m: i8| {
            let date = day.checked_add(jiff::Span::new().days(d)).unwrap();
            z.instant(date.at(h, m, 0, 0)).unwrap().as_millisecond()
        };
        let starts: BTreeSet<i64> = (-2..=2)
            .flat_map(|d| minutes.iter().map(move |&(h, m)| (d, h, m)))
            .map(|(d, h, m)| instant(d, h, m))
            .collect();
        let len = len * 60_000;
        let mut at = instant(-1, 0, 0);
        while at < instant(2, 0, 0) {
            assert_eq!(
                w.run_at(at),
                listed_run_at(&starts, len, at),
                "{cron} {zone} at {}",
                shown(Some((at, at))).unwrap().0
            );
            at += 60_000;
        }
    }
}

#[test]
fn a_skipped_minute_is_found_up_to_3_hours_back_on_the_wall_clock() {
    // Troll skips 01:00 to 03:00, so 02:30 runs at 02:30Z, 04:30 on the
    // wall clock, and a time of 04:10 must look back past 03:10.
    let w = every(
        "30 2 * * *",
        "Antarctica/Troll",
        Duration::from_mins(10),
        None,
    );
    assert_eq!(
        shown(w.next(ms("2027-03-28T02:10:00Z"))),
        Some(span("2027-03-28T02:30:00Z", "2027-03-28T02:40:00Z"))
    );
}

#[test]
fn a_cut_holds_in_a_dst_night_also_when_it_is_later_than_the_time_asked() {
    let w = every(
        "30 2 * * *",
        "Europe/Prague",
        Duration::from_hours(1),
        Some("2026-03-29T01:10:00Z"),
    );
    assert_eq!(
        shown(w.next(ms("2026-03-29T01:15:00Z"))),
        Some(span("2026-03-29T01:30:00Z", "2026-03-29T02:30:00Z"))
    );
    // A cut during the run ends it, for a time after the cut and one long
    // after the run's start.
    let cut = every(
        "30 2 * * *",
        "Europe/Prague",
        Duration::from_hours(1),
        Some("2026-03-29T01:35:00Z"),
    );
    let tomorrow = || Some(span("2026-03-30T00:30:00Z", "2026-03-30T01:30:00Z"));
    check(
        &cut,
        &[
            ("2026-03-29T01:40:00Z", None, tomorrow()),
            ("2026-03-29T02:29:00Z", None, tomorrow()),
        ],
    );
}

#[test]
fn a_long_run_is_found_from_a_time_far_into_it() {
    let w = every("0 3 * * *", "UTC", Duration::from_hours(23), None);
    assert_eq!(
        shown(w.run_at(ms("2026-12-12T23:00:00Z"))),
        Some(span("2026-12-12T03:00:00Z", "2026-12-13T02:00:00Z"))
    );
}

#[test]
fn a_run_that_ends_as_the_next_starts_is_not_joined_to_it() {
    // On 29 March 01:00 CET is 00:00Z and 03:00 CEST is 01:00Z.
    let w = every(
        "0 1,3 * * *",
        "Europe/Prague",
        Duration::from_hours(1),
        None,
    );
    assert_eq!(
        shown(w.run_at(ms("2026-03-29T00:30:00Z"))),
        Some(span("2026-03-29T00:00:00Z", "2026-03-29T01:00:00Z"))
    );
}

#[test]
fn runs_that_always_overlap_are_joined_up_to_1440_of_them() {
    // `fits` refuses this window, so only a row written by hand has it.
    let w = every("*/30 * * * *", "UTC", Duration::from_mins(45), None);
    // From the run of 10:00, 1,440 later runs 30 minutes apart, the last
    // at 10:00 thirty days later, which ends 45 minutes after it.
    assert_eq!(
        shown(w.run_at(ms("2026-12-11T10:15:00Z"))),
        Some(span("2026-12-11T10:00:00Z", "2027-01-10T10:45:00Z"))
    );
}

#[test]
fn fits_reads_up_to_10_000_runs() {
    // Runs at 00:00, 00:59, 23:00 and 23:59 of odd days, so the first two
    // a minute apart are 31 March and 1 April, 116 runs ahead.
    assert_eq!(
        fits(
            &Crontab::parse("0,59 0,23 1-31/2 * *").unwrap(),
            &Zone::utc(),
            Duration::from_mins(2),
            ms("2027-02-02T00:00:00Z"),
        ),
        Err(Overlap {
            first: ms("2027-03-31T23:59:00Z"),
            second: ms("2027-04-01T00:00:00Z"),
        })
    );
}

#[test]
fn a_note_is_one_line_of_text() {
    assert_eq!(
        Note::parse("  db upgrade ").map(|n| n.as_str().to_owned()),
        Ok("db upgrade".to_owned())
    );
    let one_line = "a note is one line, without a line break, a tab or another control character";
    for bad in [
        "db\nupgrade",
        "db\r\nupgrade",
        "db\rupgrade",
        "db\tupgrade",
        "db\u{7}",
        "db\u{85}upgrade",
        "db\u{2028}upgrade",
        "db\u{2029}upgrade",
    ] {
        assert_eq!(Note::parse(bad), Err(one_line.to_owned()), "{bad:?}");
    }
    assert_eq!(
        Note::parse(&"x".repeat(201)),
        Err("the text holds 201 characters, not 1 to 200".to_owned())
    );
}

fn once(id: i64, from: &str, until: &str) -> Window {
    Window {
        id,
        scope: Scope::Project(1),
        when: When::Once {
            from: ms(from),
            until: ms(until),
        },
        note: None,
        notice: None,
    }
}

#[test]
fn a_hold_is_by_the_active_run_that_ends_last_and_the_lowest_id_on_a_tie() {
    let windows = [
        once(3, "2026-12-13T02:00:00Z", "2026-12-13T05:00:00Z"),
        once(1, "2026-12-13T01:00:00Z", "2026-12-13T05:00:00Z"),
        once(2, "2026-12-13T02:00:00Z", "2026-12-13T06:00:00Z"),
        once(4, "2026-12-13T03:00:00Z", "2026-12-13T07:00:00Z"),
    ];
    let at = |s: &str| hold(&windows, ms(s));
    let until = |by, s| Some(Hold { by, until: ms(s) });
    assert_eq!(at("2026-12-13T00:59:59.999Z"), None);
    assert_eq!(at("2026-12-13T01:00:00Z"), until(1, "2026-12-13T05:00:00Z"));
    assert_eq!(at("2026-12-13T02:30:00Z"), until(2, "2026-12-13T06:00:00Z"));
    assert_eq!(at("2026-12-13T03:00:00Z"), until(4, "2026-12-13T07:00:00Z"));
    assert_eq!(at("2026-12-13T07:00:00Z"), None);
    assert_eq!(
        hold(&windows[..2], ms("2026-12-13T02:30:00Z")),
        until(1, "2026-12-13T05:00:00Z")
    );
}

#[test]
fn runs_on_29_february_that_add_never_sees_hold_to_the_end_of_the_last() {
    // 29 February 2028 is more than 400 days ahead, so `fits` reads no run
    // of it, and its runs a minute apart merge into nearly two days.
    let w = every("* * 29 2 *", "UTC", Duration::from_hours(24), None);
    assert_eq!(
        hold(&[w], ms("2028-02-29T00:00:30Z")),
        Some(Hold {
            by: 1,
            until: ms("2028-03-01T23:59:00Z")
        })
    );
}

#[test]
fn no_hold_lasts_more_than_7_days() {
    // A row written by hand that `fits` would refuse is always active.
    let w = every("0 * * * *", "UTC", Duration::from_hours(24), None);
    assert_eq!(
        hold(&[w], ms("2026-12-13T02:10:00Z")),
        Some(Hold {
            by: 1,
            until: ms("2026-12-20T02:10:00Z")
        })
    );
}
