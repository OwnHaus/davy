//! A grouped count as an agent and a person read it: every field of a
//! capped and cut answer, values that cannot steer a terminal, and one
//! line that says why the read stopped.

use super::{
    super::{GroupBy, Grouped, Key, Ranked, Top},
    GroupedCounts,
};
use crate::logs::store::cold::ColdScan;
use serde_json::json;

/// 2026-11-18T10:00:00Z, and 2026-11-18T11:06:40Z.
const FROM: i64 = 1_794_996_000_000_000_000;
const CUT: i64 = 1_795_000_000_000_000_000;
const HOUR: i64 = 3_600_000_000_000;

fn ranked(value: &str, count: u64, up_to: Option<u64>) -> Ranked {
    Ranked {
        key: Key::Text(value.into()),
        count,
        up_to,
        buckets: Vec::new(),
    }
}

/// Eight logs in two hours grouped by `by` into `groups`, `capped` at the
/// cap, cut at `unscanned_to` and with `cold` read.
fn counts(
    groups: Vec<Ranked>,
    capped: Option<usize>,
    unscanned_to: Option<i64>,
    cold: Option<ColdScan>,
) -> GroupedCounts {
    let listed: u64 = groups.iter().map(|r| r.count).sum();
    let g = Grouped {
        by: GroupBy::Attribute("user".into()),
        from: FROM,
        step: HOUR,
        counts: vec![5, 3],
        top: Top {
            groups,
            other: 8 - listed,
            missing: 0,
            distinct: capped.is_none().then_some(2),
            capped,
        },
        cold,
        unscanned_to,
    };
    GroupedCounts::new(g, &|_| None)
}

#[test]
fn a_capped_and_cut_answer_has_capped_up_to_and_unscanned_to() {
    let c = counts(
        vec![ranked("u-1", 4, None), ranked("u-2", 2, Some(3))],
        Some(10_000),
        Some(CUT),
        None,
    );
    assert_eq!(
        serde_json::to_value(&c).unwrap(),
        json!({
            "total": 8, "step": "1h",
            "buckets": [["2026-11-18T10:00:00Z", 5], ["2026-11-18T11:00:00Z", 3]],
            "by": "attributes.user",
            "groups": [{"value": "u-1", "count": 4}, {"value": "u-2", "count": 2, "up_to": 3}],
            "other": 2, "missing": 0, "capped": 10_000,
            "unscanned_to": "2026-11-18T11:06:40Z",
        })
    );
    assert_eq!(
        c.text(),
        "8 logs by attributes.user, over 10000 values\nu-1\t4\nu-2\t2 (up to 3)\n(other)\t2"
    );
    assert_eq!(
        c.note().as_deref(),
        Some("the time budget ran out, so logs up to 2026-11-18T11:06:40Z may be missing")
    );
}

#[test]
fn a_value_with_controls_and_bidi_marks_prints_them_as_replacement_characters() {
    let hostile = "\u{1b}]0;pwned\u{7}red\u{202e}txt\tx\ny";
    let c = counts(vec![ranked(hostile, 8, None)], None, None, None);
    assert_eq!(
        c.text(),
        "8 logs by attributes.user, 2 values\n\u{fffd}]0;pwned\u{fffd}red\u{fffd}txt\u{fffd}x\u{fffd}y\t8"
    );
    assert_eq!(
        serde_json::to_value(&c).unwrap()["groups"][0]["value"],
        hostile,
        "JSON keeps the value, escaped"
    );
    assert_eq!(c.note(), None);
}

#[test]
fn the_note_is_one_line_and_names_the_store_when_the_store_stopped_the_read() {
    let scan = ColdScan {
        from_ns: FROM,
        to_ns: FROM + 2 * HOUR - 1,
        took_ms: 120,
        rows: 40_000,
        ..ColdScan::default()
    };
    let read = "cold logs from 2026-11-18T10:00:00Z to 2026-11-18T11:59:59.999999999Z: 40000 rows read in 120 ms";
    let failed = ColdScan {
        unscanned_to_ns: Some(CUT),
        store_failed: true,
        ..scan.clone()
    };
    let c = counts(vec![ranked("u-1", 8, None)], None, Some(CUT), Some(failed));
    assert_eq!(
        c.note(),
        Some(format!(
            "{read}; the cold store did not answer, so logs up to 2026-11-18T11:06:40Z may be missing"
        ))
    );
    let c = counts(vec![ranked("u-1", 8, None)], None, Some(CUT), Some(scan));
    assert_eq!(
        c.note(),
        Some(format!(
            "{read}; the time budget ran out, so logs up to 2026-11-18T11:06:40Z may be missing"
        )),
        "a hot day cut after cold days were read whole"
    );
}
