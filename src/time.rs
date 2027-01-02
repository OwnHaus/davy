//! Clock reads, timestamp parsing and day arithmetic. Logs keep unix nanoseconds
//! and error events unix milliseconds, both as `i64`. Days are UTC.

use jiff::{Timestamp, civil, tz::TimeZone};
use std::time::Duration;

/// A day in nanoseconds.
pub const DAY_NS: i64 = 86_400_000_000_000;
/// An hour in nanoseconds.
pub const HOUR_NS: i64 = 3_600_000_000_000;

pub fn now_ms() -> i64 {
    Timestamp::now().as_millisecond()
}

pub fn now_ns() -> i64 {
    nanos(Timestamp::now()).unwrap_or(i64::MAX)
}

/// An RFC 3339 timestamp, or a date and time without an offset, read as UTC.
pub fn parse(s: &str) -> Option<Timestamp> {
    s.parse::<Timestamp>().ok().or_else(|| {
        let local: civil::DateTime = s.parse().ok()?;
        TimeZone::UTC.to_timestamp(local).ok()
    })
}

/// Whether `s` is a date and time, with or without an offset, that
/// [`instant`] cannot hold: past the years 1677 to 2262, or past the
/// years a timestamp holds at all, such as `9999-12-31T23:59:59Z`.
pub fn out_of_range(s: &str) -> bool {
    let read = jiff::fmt::temporal::Pieces::parse(s);
    read.is_ok_and(|p| p.time().is_some()) && parse(s).and_then(nanos).is_none()
}

/// `None` outside the years 1677 to 2262, which `i64` nanoseconds cannot hold.
pub fn nanos(t: Timestamp) -> Option<i64> {
    i64::try_from(t.as_nanosecond()).ok()
}

fn from_nanos(ns: i64) -> Timestamp {
    Timestamp::from_nanosecond(i128::from(ns)).expect("every i64 nanosecond is a valid timestamp")
}

pub fn day_of(ns: i64) -> civil::Date {
    TimeZone::UTC.to_datetime(from_nanos(ns)).date()
}

/// Midnight UTC at the start of `day`, saturated to what `i64` nanoseconds hold.
pub fn midnight(day: civil::Date) -> i64 {
    let days = day
        .since(civil::Date::constant(1970, 1, 1))
        .map_or(0, |s| i64::from(s.get_days()));
    days.saturating_mul(DAY_NS)
}

/// Midnight UTC at the end of the day of `ns`, saturated to what `i64`
/// nanoseconds hold.
pub fn next_midnight(ns: i64) -> i64 {
    ns.div_euclid(DAY_NS)
        .saturating_add(1)
        .saturating_mul(DAY_NS)
}

/// Whole seconds from `from` to `to`, both ns, rounded up and at least 1:
/// what a `Retry-After` header says.
pub fn retry_secs(from: i64, to: i64) -> u64 {
    let ns = u64::try_from(to.saturating_sub(from)).unwrap_or(0);
    ns.div_ceil(1_000_000_000).max(1)
}

/// RFC 3339 in UTC, with as many fraction digits as the value needs.
pub fn rfc3339(ns: i64) -> String {
    from_nanos(ns).to_string()
}

/// `rfc3339` for unix milliseconds, the unit of error events.
pub fn rfc3339_ms(ms: i64) -> String {
    rfc3339(ms.saturating_mul(1_000_000))
}

/// A span such as `30s`, `15m`, `1h` or `2d`, or `None` when `s` is not one
/// or does not fit.
pub fn duration(s: &str) -> Option<Duration> {
    let (count, unit_secs) = [('s', 1), ('m', 60), ('h', 3600), ('d', 86_400)]
        .into_iter()
        .find_map(|(suffix, secs)| Some((s.strip_suffix(suffix)?, secs)))?;
    let count: u64 = count.parse().ok()?;
    count.checked_mul(unit_secs).map(Duration::from_secs)
}

/// A point in time from a CLI flag or a tool argument: an RFC 3339 timestamp,
/// or a duration back from `now_ns` such as `30s`, `15m`, `1h` or `2d`.
pub fn instant(s: &str, now_ns: i64) -> Result<i64, String> {
    if let Some(t) = parse(s) {
        return nanos(t).ok_or_else(|| format!("{s:?} is out of range"));
    }
    duration(s)
        .and_then(|back| i64::try_from(back.as_nanos()).ok())
        .and_then(|back| now_ns.checked_sub(back))
        .ok_or_else(|| format!("expected 30m, 1h, 2d or an RFC 3339 timestamp, got {s:?}"))
}

/// The value of the time flag `--FLAG` in Unix milliseconds: an RFC 3339
/// time with its offset and nothing else, so a span such as `2h`, a time
/// without an offset or one with a zone annotation is never read as a time.
pub fn flag_ms(flag: &str, s: &str) -> Result<i64, String> {
    rfc3339_only(s)
        .and_then(nanos)
        .map(|ns| ns.div_euclid(1_000_000))
        .ok_or_else(|| {
            format!("--{flag} is an RFC 3339 time such as 2026-12-08T10:00:00Z, not {s:?}")
        })
}

/// `s` when it has the shape of an RFC 3339 date-time,
/// `YYYY-MM-DDTHH:MM:SS[.fraction](Z|+HH:MM|-HH:MM)`, with at most nine
/// fraction digits, an offset hour below 24 and no leap second, which a
/// timestamp cannot hold; jiff then checks the calendar. jiff alone also
/// reads the wider ISO 8601 and Temporal forms, such as `20261213T020000Z`
/// or a `[zone]` annotation after the offset.
fn rfc3339_only(s: &str) -> Option<Timestamp> {
    let b = s.as_bytes();
    let digits = |from: usize, to: usize| {
        b.get(from..to)
            .is_some_and(|d| d.iter().all(u8::is_ascii_digit))
    };
    let at = |i: usize, c: u8| b.get(i) == Some(&c);
    let shaped = digits(0, 4)
        && at(4, b'-')
        && digits(5, 7)
        && at(7, b'-')
        && digits(8, 10)
        && matches!(b.get(10), Some(b'T' | b't'))
        && digits(11, 13)
        && at(13, b':')
        && digits(14, 16)
        && at(16, b':')
        && digits(17, 19)
        && b.get(17..19) != Some(b"60");
    let fraction = if at(19, b'.') {
        let n = b.iter().skip(20).take_while(|c| c.is_ascii_digit()).count();
        if !(1..=9).contains(&n) {
            return None;
        }
        n + 1
    } else {
        0
    };
    let offset = match b.get(19 + fraction..)? {
        [b'Z' | b'z'] => true,
        [b'+' | b'-', h1, h2, b':', m1, m2] => {
            [h1, h2, m1, m2].iter().all(|d| d.is_ascii_digit()) && [*h1, *h2] < *b"24"
        }
        _ => false,
    };
    (shaped && offset).then(|| s.parse().ok()).flatten()
}

/// The integer part of `n`, or `None` when `n` is not finite or does not fit an `i64`.
#[expect(
    clippy::cast_possible_truncation,
    reason = "the range is checked first"
)]
pub fn whole(n: f64) -> Option<i64> {
    const TWO_POW_63: f64 = 9_223_372_036_854_775_808.0;
    (n.is_finite() && (-TWO_POW_63..TWO_POW_63).contains(&n)).then_some(n as i64)
}

#[cfg(test)]
#[path = "time/midnight_tests.rs"]
mod midnight_tests;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn instant_reads_a_timestamp_or_a_duration_back_from_now() {
        let now = 1_795_164_121_054_000_000;
        assert_eq!(instant("90s", now), Ok(now - 90_000_000_000));
        assert_eq!(instant("2d", now), Ok(now - 172_800_000_000_000));
        assert_eq!(instant("2026-11-20", now), Ok(1_795_132_800_000_000_000));
        for bad in ["", "h", "1w", "-", "99999999999d"] {
            assert!(instant(bad, now).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn midnight_is_the_start_of_the_day_in_utc() {
        let day: civil::Date = "2026-11-20".parse().unwrap();
        assert_eq!(midnight(day), 1_795_132_800_000_000_000);
        assert_eq!(day_of(midnight(day)), day);
        assert_eq!(day_of(midnight(day) - 1), "2026-11-19".parse().unwrap());
        assert_eq!(midnight(civil::Date::constant(1970, 1, 1)), 0);
    }

    #[test]
    fn duration_reads_a_count_and_a_unit() {
        assert_eq!(duration("90s"), Some(Duration::from_secs(90)));
        assert_eq!(duration("5m"), Some(Duration::from_mins(5)));
        assert_eq!(duration("2d"), Some(Duration::from_hours(48)));
        assert_eq!(duration("0s"), Some(Duration::ZERO));
        for bad in ["", "s", "1w", "-1s", "1.5h", "99999999999999999999d"] {
            assert_eq!(duration(bad), None, "{bad:?}");
        }
    }

    #[test]
    fn parse_reads_offsets_and_treats_a_missing_zone_as_utc() {
        let ns = |s| parse(s).and_then(nanos);
        assert_eq!(
            ns("2026-11-20T08:42:01.054Z"),
            Some(1_795_164_121_054_000_000)
        );
        assert_eq!(
            ns("2026-11-20T09:42:01.054+01:00"),
            Some(1_795_164_121_054_000_000)
        );
        assert_eq!(
            ns("2026-11-20T08:42:01.054"),
            Some(1_795_164_121_054_000_000)
        );
        assert_eq!(ns("2026-11-20"), Some(1_795_132_800_000_000_000));
        assert_eq!(ns("yesterday"), None);
        assert_eq!(ns("1500-01-01T00:00:00Z"), None);
    }

    #[test]
    fn flag_ms_takes_an_rfc3339_time_with_an_offset_only() {
        for (s, ms) in [
            ("2026-12-13T02:00:00Z", 1_797_127_200_000),
            ("2026-12-13T03:00:00+01:00", 1_797_127_200_000),
            ("2026-12-12T21:30:00-04:30", 1_797_127_200_000),
            ("2026-12-13t02:00:00z", 1_797_127_200_000),
            ("2026-12-13T02:00:00-00:00", 1_797_127_200_000),
            ("2026-12-14T01:59:00+23:59", 1_797_127_200_000),
            ("2026-12-13T02:00:00.5Z", 1_797_127_200_500),
            ("2026-12-13T02:00:00.123456789Z", 1_797_127_200_123),
            ("1969-12-31T23:59:59.9995Z", -1),
        ] {
            assert_eq!(flag_ms("from", s), Ok(ms), "{s:?}");
        }
        for bad in [
            "",
            "2h",
            "2026-12-13",
            "2026-12-13T02",
            "2026-12-13T02:00Z",
            "2026-12-13T02:00:00",
            "2026-12-13T02:00[Europe/Prague]",
            "2026-12-13T02:00:00Z[Europe/Prague]",
            "2026-12-13T02:00:00+05:00[Europe/Prague]",
            "2026-12-13T02:00:00Z[u-ca=iso8601]",
            "20261213T020000Z",
            "2026-12-13 02:00:00Z",
            "2026-12-13T02:00:60Z",
            "2026-12-13T24:00:00Z",
            "2026-02-30T02:00:00Z",
            "2026-12-13T02:00:00+01",
            "2026-12-13T02:00:00+0100",
            "2026-12-13T02:00:00+01:00:00",
            "2026-12-13T02:00:00+24:00",
            "2026-12-13T02:00:00+01:60",
            "2026-12-13T02:00:00+1a:00",
            "2026-12-13T02:00:00,5Z",
            "2026-12-13T02:00:00.Z",
            "2026-12-13T02:00:00.1234567891Z",
            "+002026-12-13T02:00:00Z",
            " 2026-12-13T02:00:00Z",
            "2026-12-13T02:00:00Z ",
            "1500-01-01T00:00:00Z",
        ] {
            assert_eq!(
                flag_ms("until", bad),
                Err(format!(
                    "--until is an RFC 3339 time such as 2026-12-08T10:00:00Z, not {bad:?}"
                )),
                "{bad:?}"
            );
        }
    }

    #[test]
    fn rfc3339_prints_only_the_fraction_it_needs() {
        assert_eq!(rfc3339(1_795_164_121_000_000_000), "2026-11-20T08:42:01Z");
        assert_eq!(
            rfc3339(1_795_164_121_054_000_000),
            "2026-11-20T08:42:01.054Z"
        );
        assert_eq!(
            rfc3339(1_795_164_121_054_000_001),
            "2026-11-20T08:42:01.054000001Z"
        );
    }

    #[test]
    fn whole_rejects_what_i64_cannot_hold() {
        assert_eq!(whole(1.9), Some(1));
        assert_eq!(whole(-1.9), Some(-1));
        assert_eq!(whole(f64::NAN), None);
        assert_eq!(whole(9.3e18), None);
    }
}
