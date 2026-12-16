use super::*;

fn at(s: &str) -> i64 {
    time::nanos(time::parse(s).unwrap()).unwrap()
}

/// The window as RFC 3339 times, its hours and its users' days.
fn shown(w: Window) -> (String, String, u64, String, String) {
    let (first, last) = w.users_days();
    (
        time::rfc3339(w.since()),
        time::rfc3339(w.until()),
        w.hours(),
        first.to_string(),
        last.to_string(),
    )
}

fn expected(
    since: &str,
    until: &str,
    hours: u64,
    first: &str,
    last: &str,
) -> (String, String, u64, String, String) {
    (
        since.to_owned(),
        until.to_owned(),
        hours,
        first.to_owned(),
        last.to_owned(),
    )
}

#[test]
fn window_defaults_to_the_7_days_up_to_now_in_whole_hours() {
    let now = at("2026-12-15T10:37:12.5Z");
    assert_eq!(
        shown(Window::parse(None, None, now).unwrap()),
        expected(
            "2026-12-08T10:00:00Z",
            "2026-12-15T11:00:00Z",
            169,
            "2026-12-08",
            "2026-12-15"
        )
    );
}

#[test]
fn window_is_floored_and_raised_across_a_day_and_a_year() {
    let now = at("2027-01-05T00:00:00Z");
    let cases = [
        (
            ("2026-12-31T23:30:00Z", "2027-01-01T00:10:00Z"),
            expected(
                "2026-12-31T23:00:00Z",
                "2027-01-01T01:00:00Z",
                2,
                "2026-12-31",
                "2027-01-01",
            ),
        ),
        (
            ("2026-12-31T23:00:00Z", "2026-12-31T23:59:59.999999999Z"),
            expected(
                "2026-12-31T23:00:00Z",
                "2027-01-01T00:00:00Z",
                1,
                "2026-12-31",
                "2026-12-31",
            ),
        ),
        (
            ("2026-12-31T23:00:00Z", "2027-01-01T00:00:00Z"),
            expected(
                "2026-12-31T23:00:00Z",
                "2027-01-01T00:00:00Z",
                1,
                "2026-12-31",
                "2026-12-31",
            ),
        ),
        (
            ("2026-12-31T23:00:00Z", "2027-01-01T00:00:00.000000001Z"),
            expected(
                "2026-12-31T23:00:00Z",
                "2027-01-01T01:00:00Z",
                2,
                "2026-12-31",
                "2027-01-01",
            ),
        ),
        (
            ("2027-01-01T00:00:00Z", "2027-01-01T00:00:00Z"),
            expected(
                "2027-01-01T00:00:00Z",
                "2027-01-01T01:00:00Z",
                1,
                "2027-01-01",
                "2027-01-01",
            ),
        ),
        (
            ("2026-12-31T22:15:00+01:00", "2026-12-31T22:15:00+01:00"),
            expected(
                "2026-12-31T21:00:00Z",
                "2026-12-31T22:00:00Z",
                1,
                "2026-12-31",
                "2026-12-31",
            ),
        ),
    ];
    for ((since, until), want) in cases {
        assert_eq!(
            shown(Window::parse(Some(since), Some(until), now).unwrap()),
            want,
            "{since}..{until}"
        );
    }
}

#[test]
fn window_before_1970_is_floored_and_raised_the_same() {
    let now = at("2027-01-05T00:00:00Z");
    assert_eq!(
        shown(
            Window::parse(
                Some("1969-12-31T22:30:00Z"),
                Some("1970-01-01T00:00:00.5Z"),
                now
            )
            .unwrap()
        ),
        expected(
            "1969-12-31T22:00:00Z",
            "1970-01-01T01:00:00Z",
            3,
            "1969-12-31",
            "1970-01-01"
        )
    );
    assert_eq!(
        shown(
            Window::parse(
                Some("1969-12-31T23:00:00Z"),
                Some("1969-12-31T23:00:00Z"),
                now
            )
            .unwrap()
        ),
        expected(
            "1969-12-31T23:00:00Z",
            "1970-01-01T00:00:00Z",
            1,
            "1969-12-31",
            "1969-12-31"
        )
    );
}

#[test]
fn window_takes_durations_back_from_now() {
    let now = at("2026-12-15T10:37:12Z");
    assert_eq!(
        shown(Window::parse(Some("2h"), Some("1h"), now).unwrap()),
        expected(
            "2026-12-15T08:00:00Z",
            "2026-12-15T10:00:00Z",
            2,
            "2026-12-15",
            "2026-12-15"
        )
    );
}

#[test]
fn window_of_90_days_is_taken_at_any_minute_and_covers_2161_hours() {
    for (now, since, until, hours) in [
        (
            "2026-12-15T10:37:12Z",
            "2026-09-16T10:00:00Z",
            "2026-12-15T11:00:00Z",
            2_161,
        ),
        (
            "2026-12-15T10:00:00Z",
            "2026-09-16T10:00:00Z",
            "2026-12-15T10:00:00Z",
            2_160,
        ),
    ] {
        let w = Window::parse(Some("90d"), None, at(now)).unwrap();
        assert_eq!(
            (
                time::rfc3339(w.since()),
                time::rfc3339(w.until()),
                w.hours()
            ),
            (since.to_owned(), until.to_owned(), hours),
            "{now}"
        );
    }
}

#[test]
fn window_given_back_is_the_same_window() {
    let now = at("2026-12-15T10:37:12Z");
    for (since, until) in [
        (Some("90d"), None),
        (None, None),
        (
            Some("2026-12-14T23:59:59.999999999Z"),
            Some("2026-12-15T00:00:00.000000001Z"),
        ),
        (Some("2026-12-15T10:00:00Z"), Some("2026-12-15T10:00:00Z")),
        (Some("1h"), Some("1h")),
    ] {
        let w = Window::parse(since, until, now).unwrap();
        let (since_back, until_back) = (time::rfc3339(w.since()), time::rfc3339(w.until()));
        assert_eq!(
            Window::parse(Some(&since_back), Some(&until_back), now),
            Ok(w),
            "{since:?}..{until:?}"
        );
    }
    assert_eq!(
        shown(
            Window::parse(
                Some("2026-12-08T10:00:00Z"),
                Some("2026-12-15T11:00:00Z"),
                now
            )
            .unwrap()
        ),
        expected(
            "2026-12-08T10:00:00Z",
            "2026-12-15T11:00:00Z",
            169,
            "2026-12-08",
            "2026-12-15"
        )
    );
}

#[test]
fn window_refuses_more_than_2161_hours_an_until_before_since_and_out_of_range() {
    let now = at("2026-12-15T10:37:12Z");
    let cases = [
        (
            (Some("120d"), None),
            "the window is 2881 hours, and a comparison covers at most 2161: 90 days and the hour they start in",
        ),
        (
            (Some("2026-09-16T09:59:59.999999999Z"), None),
            "the window is 2162 hours, and a comparison covers at most 2161: 90 days and the hour they start in",
        ),
        (
            (
                Some("2026-09-16T10:00:00Z"),
                Some("2026-12-15T11:00:00.000000001Z"),
            ),
            "the window is 2162 hours, and a comparison covers at most 2161: 90 days and the hour they start in",
        ),
        (
            (Some("1677-09-22T00:00:00Z"), Some("2262-04-11T00:00:00Z")),
            "the window is 5124048 hours, and a comparison covers at most 2161: 90 days and the hour they start in",
        ),
        (
            (Some("1h"), Some("2h")),
            "until 2026-12-15T08:37:12Z is before since 2026-12-15T09:37:12Z, and a comparison covers 1 hour to 90 days",
        ),
        (
            (Some("2026-12-15T10:30:00Z"), Some("2026-12-15T10:29:59Z")),
            "until 2026-12-15T10:29:59Z is before since 2026-12-15T10:30:00Z, and a comparison covers 1 hour to 90 days",
        ),
        (
            (Some("yesterday"), None),
            "expected 30m, 1h, 2d or an RFC 3339 timestamp, got \"yesterday\"",
        ),
        (
            (
                Some("2262-04-11T23:00:00Z"),
                Some("2262-04-11T23:47:16.854775807Z"),
            ),
            "\"2262-04-11T23:47:16.854775807Z\" is out of range",
        ),
        (
            (Some("2262-04-11T23:00:00Z"), Some("2262-04-11T23:00:00Z")),
            "\"2262-04-11T23:00:00Z\" is out of range",
        ),
        (
            (
                Some("1677-09-21T00:12:43.145224192Z"),
                Some("1677-09-21T00:12:43.145224192Z"),
            ),
            "\"1677-09-21T00:12:43.145224192Z\" is out of range",
        ),
    ];
    for ((since, until), refusal) in cases {
        assert_eq!(
            Window::parse(since, until, now),
            Err(refusal.to_owned()),
            "{since:?}..{until:?}"
        );
    }
}

#[test]
fn window_starting_later_keeps_its_end_in_whole_hours() {
    let now = at("2026-12-15T10:37:12.5Z");
    let w = Window::parse(
        Some("2026-12-14T00:00:00Z"),
        Some("2026-12-15T00:00:00Z"),
        now,
    )
    .unwrap();
    let from = |s: &str| w.starting(at(s)).map(shown);
    // Before since, the window as it is.
    assert_eq!(from("2026-12-13T05:00:00Z"), Some(shown(w)));
    assert_eq!(w.starting(i64::MIN), Some(w));
    // Inside an hour, from the next.
    assert_eq!(
        from("2026-12-14T05:00:00.001Z"),
        Some(expected(
            "2026-12-14T06:00:00Z",
            "2026-12-15T00:00:00Z",
            18,
            "2026-12-14",
            "2026-12-14"
        ))
    );
    assert_eq!(from("2026-12-14T23:00:00Z").map(|s| s.2), Some(1));
    // Within the last hour or later, nothing.
    assert_eq!(from("2026-12-14T23:00:00.001Z"), None);
    assert_eq!(from("2026-12-15T00:00:00Z"), None);
    assert_eq!(w.starting(i64::MAX), None);
}
