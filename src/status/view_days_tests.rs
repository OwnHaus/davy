//! The letter of a day's bar, its down minutes and the uptime of bars,
//! from the parts of each day alone.

use super::*;
use crate::status::DAY_MS;

const MIN: i64 = 60_000;
const HOUR: i64 = 60 * MIN;

/// A whole day with `down_ms` down and nothing else.
fn down(down_ms: i64) -> Parts {
    Parts {
        length_ms: DAY_MS,
        down_ms,
        ..Parts::default()
    }
}

fn bar(day: i64, parts: Parts) -> Bar {
    Bar {
        day: Day(day),
        letter: letter(&parts, Letter::Nothing),
        parts,
    }
}

#[test]
fn the_bar_letters_take_the_worst_of_measured_and_declared() {
    let maint = Parts {
        maint_ms: HOUR,
        ..down(0)
    };
    let unseen = Parts {
        unseen_ms: DAY_MS,
        ..down(0)
    };
    let cases = [
        (unseen, Letter::Nothing, 'n'),
        (unseen, Letter::Major, 'M'),
        (down(0), Letter::Nothing, 'u'),
        (maint, Letter::Nothing, 'w'),
        (down(MIN), Letter::Nothing, 'm'),
        // 1% of the day is 14 minutes 24 seconds.
        (down(864_000 - 1), Letter::Nothing, 'm'),
        (down(864_000), Letter::Nothing, 'M'),
        // Down inside maintenance is not down.
        (
            Parts {
                down_ms: HOUR,
                maint_down_ms: HOUR,
                ..maint
            },
            Letter::Nothing,
            'w',
        ),
        // 1% of what was seen outside maintenance: 12 of 20 hours.
        (
            Parts {
                unseen_ms: 4 * HOUR,
                down_ms: 12 * MIN,
                ..down(0)
            },
            Letter::Nothing,
            'M',
        ),
        (down(0), Letter::Minor, 'm'),
        (down(HOUR), Letter::Minor, 'M'),
        (maint, Letter::Minor, 'm'),
    ];
    for (parts, declared, want) in cases {
        assert_eq!(
            letter(&parts, declared).as_char(),
            want,
            "{parts:?} {declared:?}"
        );
    }
}

#[test]
fn uptime_rounds_down_so_99_999_shows_99_99() {
    let mut bars: Vec<Bar> = (0..90).map(|d| bar(d, down(0))).collect();
    assert_eq!(uptime(&bars), Some(10_000));
    // 0.001% of 90 days.
    bars[3] = bar(3, down(77_760));
    assert_eq!(uptime(&bars), Some(9_999));
    bars[3] = bar(3, down(1));
    assert_eq!(uptime(&bars), Some(9_999));
    assert_eq!(uptime(&[bar(0, down(DAY_MS / 2))]), Some(5_000));
}

#[test]
fn a_day_all_maintenance_shows_w_and_counts_in_no_uptime() {
    let all = Parts {
        down_ms: 2 * HOUR,
        maint_ms: DAY_MS,
        maint_down_ms: 2 * HOUR,
        ..down(0)
    };
    let b = bar(1, all);
    assert_eq!(b.letter, Letter::Maintenance);
    assert_eq!(b.down_min(), 120);
    assert_eq!(uptime(&[b]), None);
    assert_eq!(uptime(&[b, bar(2, down(DAY_MS / 4))]), Some(7_500));
}

#[test]
fn a_day_all_unseen_shows_n_and_counts_in_no_uptime() {
    let b = bar(
        1,
        Parts {
            unseen_ms: DAY_MS,
            ..down(0)
        },
    );
    assert_eq!((b.letter, b.down_min()), (Letter::Nothing, 0));
    assert_eq!(uptime(&[b]), None);
    assert_eq!(uptime(&[b, bar(2, down(DAY_MS / 4))]), Some(7_500));
    assert_eq!(uptime(&[]), None);
}

#[test]
fn down_minutes_round_up() {
    let mins: Vec<i64> = [0, 1, MIN, MIN + 1, HOUR]
        .into_iter()
        .map(|d| bar(1, down(d)).down_min())
        .collect();
    assert_eq!(mins, [0, 1, 1, 2, 60]);
}

#[test]
fn the_bars_of_nothing_span_90_days_to_today() {
    let bars = days::nothing(Day(100));
    assert_eq!(bars.len(), 90);
    assert_eq!((bars[0].day, bars[89].day), (Day(100), Day(189)));
}
