use super::{
    super::{
        State,
        cold::{
            SpanFile,
            turn::tests::{nth, retention, ten_days_back},
        },
        read_trace,
        tests::{MIDNIGHT, TRACE, span},
    },
    BUDGET, ColdScan, Kept, Trace, TraceQuery, bounds,
    cold::blocks_left,
    deadline::checks_left,
    search_tests::upload,
    trace, trace_for,
};
use crate::{
    logs::store::cold::{Kind, layout},
    test_support::scratch,
    time::{DAY_NS, day_of, now_ns},
    traces::Span,
};
use std::{collections::HashSet, path::Path, time::Duration};

const SECOND: i64 = 1_000_000_000;

fn lookup(root: &Path, at: Option<i64>) -> Trace {
    let q = TraceQuery {
        trace: TRACE,
        project: None,
        at,
        kept: Kept::default(),
    };
    // An hour for each tier, so a loaded machine cuts no read short: the
    // budgets have tests of their own.
    let hour = Duration::from_secs(3_600);
    trace_for(root, &q, hour, hour).unwrap()
}

/// The first byte of the span id of each span found.
fn ids(t: &Trace) -> Vec<u8> {
    t.spans.iter().map(|s| s.span_id[0]).collect()
}

fn store(root: &Path, spans: Vec<Span>) -> State {
    let mut state = State::new(root.to_owned());
    state.add(spans).unwrap();
    state.commit().unwrap();
    state
}

#[test]
fn a_trace_across_midnight_is_found_without_a_hint() {
    let root = scratch("span-query-midnight");
    let mut other = span(9, MIDNIGHT + 3 * DAY_NS);
    other.trace_id[0] ^= 1;
    let spans = vec![
        span(1, MIDNIGHT - SECOND),
        span(2, MIDNIGHT + SECOND),
        other,
    ];
    let mut state = store(&root, spans);
    let t = lookup(&root, None);
    assert_eq!(ids(&t), [1, 2]);
    assert_eq!((t.total, t.slowest.len()), (2, 0));
    assert_eq!((t.cold, t.unscanned_to), (None, None));
    state.close_all().unwrap();
}

#[test]
fn a_hint_reads_its_day_and_its_neighbours_and_goes_on_while_they_hold_spans() {
    let root = scratch("span-query-hint");
    // Days -3, -2 and 0 from 2026-12-04 hold the trace, day -1 does not.
    let day = |n: i64, id| span(id, MIDNIGHT + n * DAY_NS + 60 * SECOND);
    let mut state = store(&root, vec![day(-3, 3), day(-2, 2), day(0, 1)]);
    assert_eq!(ids(&lookup(&root, Some(MIDNIGHT))), [1]);
    assert_eq!(ids(&lookup(&root, Some(MIDNIGHT - 2 * DAY_NS))), [3, 2]);
    assert_eq!(ids(&lookup(&root, Some(MIDNIGHT - DAY_NS))), [3, 2, 1]);
    // No hint reads newest first; a hint whose days hold nothing too.
    assert_eq!(ids(&lookup(&root, None)), [1]);
    assert_eq!(ids(&lookup(&root, Some(MIDNIGHT - 10 * DAY_NS))), [1]);
    state.close_all().unwrap();
}

#[test]
fn a_trace_of_more_than_500_spans_answers_the_first_500_and_names_the_20_slowest() {
    let root = scratch("span-query-large");
    let nth = |i: u16| {
        let mut s = span(0, MIDNIGHT + 3_600 * SECOND + i64::from(i) * SECOND);
        s.span_id = (u64::from(i) + 1).to_be_bytes();
        s.duration = u64::from(i) * 1_000;
        s.name = format!("s{i}");
        s.attributes = vec![("k".into(), crate::traces::AttrValue::Str("v".into()))];
        s
    };
    // Two commits, so the day index has two segments.
    let mut state = store(&root, (0..265).map(nth).collect());
    state.add((265..530).map(nth).collect()).unwrap();
    state.commit().unwrap();
    let t = lookup(&root, Some(MIDNIGHT));
    assert_eq!((t.spans.len(), t.total), (500, 530));
    assert_eq!(
        (t.spans[0].name.as_str(), t.spans[499].name.as_str()),
        ("s0", "s499")
    );
    assert_eq!(t.spans[0].attributes.len(), 1);
    let slowest: Vec<&str> = t.slowest.iter().map(|s| s.name.as_str()).collect();
    let want: Vec<String> = (510..530).rev().map(|i| format!("s{i}")).collect();
    assert_eq!(slowest, want);
    assert!(t.slowest.iter().all(|s| s.attributes.is_empty()));
    state.close_all().unwrap();
}

/// The trace of the spans `i % 3 == 0` of the test day.
fn trace_zero() -> [u8; 16] {
    let mut t = TRACE;
    t[15] = 0;
    t
}

fn day_lookup(root: &Path, day: jiff::civil::Date, project: Option<i64>) -> Trace {
    let q = TraceQuery {
        trace: trace_zero(),
        project,
        at: Some(bounds(day).0),
        kept: Kept::default(),
    };
    let hour = Duration::from_secs(3_600);
    trace_for(root, &q, hour, hour).unwrap()
}

#[test]
fn a_trace_reads_the_same_from_hot_cold_and_uploaded_days() {
    let (root, mut state, mut r, day) = ten_days_back("span-query-tiers");
    let hot = day_lookup(&root, day, None);
    let want = [1, 4, 7, 10, 13, 16, 19, 22, 25, 28];
    assert_eq!(ids(&hot), want);
    assert_eq!(ids(&day_lookup(&root, day, Some(1))), [1, 7, 13, 19, 25]);
    state.turn_cold(day, &mut r).unwrap();
    let cold = day_lookup(&root, day, None);
    assert_eq!(cold.spans, hot.spans);
    let scan = cold.cold.unwrap();
    assert_eq!((scan.corrupt_blocks, scan.store_failed), (0, false));
    assert_eq!((scan.from_ns, scan.to_ns), bounds(day));
    let fake = upload(&root, &mut state, &r);
    let seg = layout::segment_dir(&root, day, 1);
    assert!(seg.join("1.dsr").exists());
    assert_eq!(day_lookup(&root, day, None).spans, hot.spans);
    // A store that is down stops the lookup; a day read fails instead.
    fake.faults().down = true;
    let down = day_lookup(&root, day, None);
    assert_eq!(ids(&down), Vec::<u8>::new());
    assert!(down.cold.unwrap().store_failed);
    assert!(down.unscanned_to.is_some_and(|at| day_of(at) == day));
    let e = read_trace(&root, day, 1, trace_zero()).unwrap_err();
    assert!(
        format!("{e:#}").contains("the store failed or was slow"),
        "{e:#}"
    );
    state.close_all().unwrap();
}

#[test]
fn a_corrupt_block_is_left_out_and_counted_and_fails_a_day_read() {
    let (root, mut state, mut r, day) = ten_days_back("span-query-corrupt");
    state.turn_cold(day, &mut r).unwrap();
    let path = layout::file(Kind::Spans, &layout::segment_dir(&root, day, 1), 1);
    let file = SpanFile::open(&path).unwrap();
    // The last byte of the columns frame of the first block that may hold
    // the trace goes wrong.
    let i = (0..file.footer.blocks.len())
        .find(|&i| file.may_hold(i, &trace_zero()))
        .unwrap();
    let e = &file.footer.blocks[i];
    let at = usize::try_from(e.offset).unwrap() + e.header.attributes_at() - 1;
    let rows = e.header.rows;
    let mut bytes = std::fs::read(&path).unwrap();
    bytes[at] ^= 1;
    std::fs::write(&path, bytes).unwrap();
    let t = day_lookup(&root, day, Some(1));
    assert_eq!((i, rows), (0, 4));
    assert_eq!(ids(&t), [1]);
    let scan = t.cold.unwrap();
    assert_eq!((scan.corrupt_blocks, scan.corrupt_rows), (1, 4));
    assert_eq!((t.unscanned_to, t.left_out), (None, 1));
    let e = read_trace(&root, day, 1, trace_zero()).unwrap_err();
    assert!(
        format!("{e:#}").contains("failed a check or is gone (1 in all)"),
        "{e:#}"
    );
    state.close_all().unwrap();
}

#[test]
fn a_lookup_out_of_time_says_where_it_stopped() {
    let (root, mut state, mut r, day) = ten_days_back("span-query-budget");
    let q = TraceQuery {
        trace: trace_zero(),
        project: None,
        at: Some(bounds(day).0),
        kept: Kept::default(),
    };
    let t = trace_for(&root, &q, Duration::ZERO, Duration::from_secs(5)).unwrap();
    assert_eq!((t.spans.len(), t.unscanned_to), (0, Some(bounds(day).1)));
    state.turn_cold(day, &mut r).unwrap();
    let left = blocks_left(0);
    let t = trace(&root, &q).unwrap();
    drop(left);
    assert_eq!(t.spans.len(), 0);
    let ColdScan {
        unscanned_to_ns, ..
    } = t.cold.unwrap();
    assert!(unscanned_to_ns.is_some_and(|at| day_of(at) == day));
    assert_eq!(t.unscanned_to, unscanned_to_ns);
    state.close_all().unwrap();
}

/// Four days of the trace, two hot and two cold, so a cut can fall in
/// either tier and on either side of the hinted day.
fn four_days(name: &str) -> (std::path::PathBuf, State, Vec<jiff::civil::Date>) {
    let root = scratch(name);
    let now = now_ns();
    let days: Vec<_> = (10..14).map(|n| day_of(now - n * DAY_NS)).collect();
    let mut state = State::new(root.clone());
    for &day in &days {
        state.add((0..30).map(|i| nth(day, i)).collect()).unwrap();
        state.commit().unwrap();
    }
    let mut r = retention(&root);
    for day in [days[0], days[2]] {
        state.turn_cold(day, &mut r).unwrap();
    }
    (root, state, days)
}

#[test]
fn every_span_that_ends_after_unscanned_to_is_in_the_answer() {
    let (root, mut state, days) = four_days("span-query-cut-bound");
    let want: Vec<(i64, [u8; 8])> = days
        .iter()
        .flat_map(|&d| (0..30).filter(|i| i % 3 == 0).map(move |i| nth(d, i)))
        .map(|s| (s.end, s.span_id))
        .collect();
    let long = Duration::from_secs(3_600);
    for at in [None, Some(bounds(days[1]).0)] {
        let q = TraceQuery {
            trace: trace_zero(),
            project: None,
            at,
            kept: Kept::default(),
        };
        let all = trace_for(&root, &q, long, long).unwrap();
        assert_eq!((all.spans.len(), all.unscanned_to), (want.len(), None));
        for (hot, blocks) in (0..24).map(|n| (long, n)).chain([(Duration::ZERO, 24)]) {
            let left = blocks_left(blocks);
            let t = trace_for(&root, &q, hot, long).unwrap();
            drop(left);
            let got: HashSet<_> = t.spans.iter().map(|s| (s.end, s.span_id)).collect();
            assert!(got.iter().all(|s| want.contains(s)));
            let missed = want.iter().filter(|s| !got.contains(s)).map(|s| s.0).max();
            assert!(
                missed.is_none_or(|end| t.unscanned_to.is_some_and(|cut| end <= cut)),
                "{at:?} {blocks}: {missed:?} missed past {:?}",
                t.unscanned_to
            );
        }
    }
    state.close_all().unwrap();
}

#[test]
fn a_hot_read_out_of_time_cuts_the_lookup_at_the_end_of_its_day() {
    let (root, mut state, days) = four_days("span-lookup-hot-cut");
    let q = TraceQuery {
        trace: trace_zero(),
        project: None,
        at: None,
        kept: Kept::default(),
    };
    let long = Duration::from_secs(3_600);
    // The newest day is cold. One look at the deadline per hot index of
    // one segment: none cuts at the hot day before it, one lets that day
    // and the cold one before it go and cuts at the oldest.
    for (looks, total, cut) in [(0, 10, days[1]), (1, 30, days[3])] {
        let checks = checks_left(looks);
        let t = trace_for(&root, &q, long, long).unwrap();
        drop(checks);
        assert_eq!((t.total, t.unscanned_to), (total, Some(bounds(cut).1)));
    }
    state.close_all().unwrap();
}

#[test]
fn a_lookup_out_of_time_while_opening_files_says_where_it_stopped() {
    let (root, mut state, days) = four_days("span-lookup-open-cut");
    let q = TraceQuery {
        trace: [7; 16],
        project: None,
        at: None,
        kept: Kept::default(),
    };
    // No block lets an id stored nowhere through, so only the opening of
    // the files sees the cold budget run out: at the newest day, cold.
    let got = trace_for(&root, &q, Duration::from_secs(3600), Duration::ZERO).unwrap();
    assert_eq!((got.total, got.unscanned_to), (0, Some(bounds(days[0]).1)));
    let got = trace_for(&root, &q, Duration::from_secs(3600), BUDGET).unwrap();
    assert_eq!((got.total, got.unscanned_to), (0, None));
    state.close_all().unwrap();
}
