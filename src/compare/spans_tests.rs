use super::{super::bins, *};
use crate::{
    test_support::scratch,
    time::day_of,
    traces::{
        AttrValue, SAMPLE_RATE, Span, SpanKind, SpanSource, SpanStatus, store, view::fixture,
    },
};
use std::{collections::HashMap, path::PathBuf};

const MS: u64 = 1_000_000;
/// 2025-11-20 at 00:00 UTC, in nanoseconds.
const DAY: i64 = 1_763_596_800_000_000_000;
const HOUR_NS: i64 = 3_600_000_000_000;
const DAY_NS: i64 = 24 * HOUR_NS;
/// An hour, so a loaded machine cuts no read short.
const AMPLE: Duration = Duration::from_secs(3_600);

/// Span `n` of project 1 or 2, release `release` kept at `rate`, ending
/// at 12:00 plus `n` ms after `ms` milliseconds, failed for every tenth.
fn span(n: u32, (project_id, release, rate): (i64, &str, f64), segment: bool, ms: u64) -> Span {
    let id = n.to_le_bytes();
    let mut trace_id = [0; 16];
    trace_id[..4].copy_from_slice(&id);
    let mut span_id = [1; 8];
    span_id[..4].copy_from_slice(&id);
    Span {
        project_id,
        trace_id,
        span_id,
        parent_span_id: (!segment).then_some([9; 8]),
        end: DAY + 12 * HOUR_NS + i64::from(n) * 1_000_000,
        duration: ms * MS,
        name: "GET /".into(),
        op: None,
        service: Some("api".into()),
        kind: SpanKind::Server,
        status: if n.is_multiple_of(10) {
            SpanStatus::Error
        } else {
            SpanStatus::Ok
        },
        segment,
        source: SpanSource::SpanV2,
        attributes: vec![
            ("sentry.release".into(), AttrValue::Str(release.into())),
            (SAMPLE_RATE.into(), AttrValue::Float(rate)),
        ],
        resource: None,
    }
}

/// Of project 1: 120 segments of `1.5`, 1 to 120 ms, with 30 child spans
/// of 500 ms; 25 segments of `1.5.0`, 2 to 50 ms; 5 of `2.0`. Of project
/// 2: 3 segments of `1.5`.
fn spans() -> Vec<Span> {
    let mut spans = Vec::new();
    for i in 1..=120 {
        spans.push(span(i, (1, "1.5", 0.5), true, u64::from(i)));
    }
    for i in 1..=30 {
        spans.push(span(200 + i, (1, "1.5", 0.5), false, 500));
    }
    for i in 1..=25 {
        spans.push(span(300 + i, (1, "1.5.0", 0.25), true, 2 * u64::from(i)));
    }
    for i in 1..=5 {
        spans.push(span(400 + i, (1, "2.0", 0.1), true, 7));
    }
    for i in 1..=3 {
        spans.push(span(500 + i, (2, "1.5", 0.5), true, 9));
    }
    spans
}

/// A data directory with [`spans`] in a hot day.
fn data(name: &str) -> PathBuf {
    let data = scratch(name);
    fixture::write(&data, spans());
    data
}

fn window(since: &str) -> Window {
    Window::parse(Some(since), Some("2025-11-21T00:00:00Z"), 0).unwrap()
}

fn texts(values: &[&str]) -> Vec<Key> {
    values.iter().map(|v| Key::Text((*v).into())).collect()
}

fn ask<'a>(dimension: &'a Dimension, cohorts: Vec<Key>, window: &'a Window) -> Ask<'a> {
    Ask {
        dimension,
        project: Some(1),
        cohorts,
        window,
        segment: true,
        kept: Kept::default(),
    }
}

/// Each cohort's count, errors, p95 and p99.
fn counts(r: &Read) -> Vec<(u64, u64, Option<f64>, Option<f64>)> {
    let c = r.cohorts.iter().map(|c| &c.spans);
    c.map(|s| (s.count, s.errors, s.p95_ms, s.p99_ms)).collect()
}

#[test]
fn releases_that_share_words_are_cohorts_of_their_own() {
    let data = data("compare-spans-cohorts");
    let w = window("2025-11-20T00:00:00Z");
    let values = texts(&["1.5", "1.5.0", "2.0", "3.0"]);
    let r = read(
        &store::dir(&data),
        &ask(&Dimension::Release, values, &w),
        AMPLE,
    )
    .unwrap();
    assert_eq!(
        counts(&r),
        [
            (120, 12, Some(115.133), Some(119.785)),
            (25, 2, Some(48.172), None),
            (5, 0, None, None),
            (0, 0, None, None),
        ]
    );
    assert_eq!(r.cohorts[3].hist, Histogram::new());
    assert_eq!((r.from, r.unscanned_to, r.cold), (None, None, None));
}

#[test]
fn child_spans_count_without_segment() {
    let data = data("compare-spans-children");
    let w = window("2025-11-20T00:00:00Z");
    let a = Ask {
        segment: false,
        ..ask(&Dimension::Release, texts(&["1.5", "1.5.0"]), &w)
    };
    let r = read(&store::dir(&data), &a, AMPLE).unwrap();
    let longest = Some(498.441);
    assert_eq!(
        counts(&r),
        [(150, 15, longest, longest), (25, 2, Some(48.172), None)]
    );
}

#[test]
fn projects_are_cohorts_by_id() {
    let data = data("compare-spans-projects");
    let w = window("2025-11-20T00:00:00Z");
    let a = Ask {
        project: None,
        ..ask(&Dimension::Project, vec![Key::Num(2), Key::Num(1)], &w)
    };
    let r = read(&store::dir(&data), &a, AMPLE).unwrap();
    assert_eq!(
        counts(&r),
        [(3, 0, None, None), (150, 14, Some(112.876), Some(119.785))]
    );
}

#[test]
fn the_bins_of_each_cohort_sum_to_its_count() {
    let data = data("compare-spans-bins");
    let w = window("2025-11-20T00:00:00Z");
    let a = ask(&Dimension::Release, texts(&["1.5", "1.5.0"]), &w);
    let r = read(&store::dir(&data), &a, AMPLE).unwrap();
    let hists: Vec<&Histogram> = r.cohorts.iter().map(|c| &c.hist).collect();
    let b = bins::of(&hists).unwrap();
    let sums: Vec<u64> = b.counts.iter().map(|c| c.iter().sum()).collect();
    assert_eq!(sums, [120, 25]);
    assert_eq!(b.edges_ms.len(), b.counts[0].len() + 1);
}

#[test]
fn the_sample_rate_is_that_of_span_stats_over_the_cohorts() {
    let data = data("compare-spans-rate");
    let root = store::dir(&data);
    let w = window("2025-11-20T00:00:00Z");
    let a = ask(&Dimension::Release, texts(&["1.5", "1.5.0"]), &w);
    let r = read(&root, &a, AMPLE).unwrap();
    let q = StatsQuery {
        project: Some(1),
        since: w.since(),
        until: w.until() - 1,
        text: vec![
            r#"segment:true AND (attributes.sentry.release:"1.5" OR attributes.sentry.release:"1.5.0")"#
                .into(),
        ],
        by: By::Name,
        sort: Sort::Count,
        top: 1,
        values: Vec::new(),
        kept: Kept::default(),
    };
    let stats = query::stats_for(&root, &q, AMPLE).unwrap();
    assert_eq!(stats.total, 145);
    assert_eq!(r.sample_rate, stats.sample_rate.map(SampleRate::of));
    assert_eq!(
        r.sample_rate,
        Some(SampleRate {
            low: 0.25,
            high: 0.5
        })
    );
}

#[test]
fn a_zero_budget_counts_nothing_and_says_where_the_read_stopped() {
    let w = window("2025-11-20T00:00:00Z");
    let a = ask(&Dimension::Release, texts(&["1.5", "1.5.0"]), &w);
    let hot = data("compare-spans-budget");
    let cold = scratch("compare-spans-budget-cold");
    store::write_cold(&store::dir(&cold), spans(), day_of(DAY));
    let end = "2025-11-20T23:59:59.999999999Z";
    let mut notes = Vec::new();
    for data in [hot, cold] {
        let r = read(&store::dir(&data), &a, Duration::ZERO).unwrap();
        assert_eq!(counts(&r), [(0, 0, None, None); 2], "{data:?}");
        assert_eq!((r.from, r.unscanned_to.as_deref()), (None, Some(end)));
        // The time is left out: a cut read may still take some.
        let note = r
            .cold
            .map(|c| (c.cold_from, c.cold_to, c.rows_read, c.unscanned_to));
        notes.push(note);
    }
    let day = "2025-11-20T00:00:00Z".to_owned();
    let cut = (day, end.to_owned(), 0, Some(end.to_owned()));
    assert_eq!(notes, [None, Some(cut)]);
}

#[test]
fn spans_start_where_retention_keeps_them() {
    let data = data("compare-spans-from");
    let w = window("2025-11-19T00:00:00Z");
    // A day kept at 2025-11-21 12:00 starts on 2025-11-20.
    let kept = Kept::new(1, HashMap::new(), DAY + 36 * HOUR_NS);
    let a = Ask {
        kept,
        ..ask(&Dimension::Release, texts(&["1.5", "1.5.0"]), &w)
    };
    let r = read(&store::dir(&data), &a, AMPLE).unwrap();
    assert_eq!(r.from.as_deref(), Some("2025-11-20T00:00:00Z"));
    assert_eq!(
        counts(&r),
        [
            (120, 12, Some(115.133), Some(119.785)),
            (25, 2, Some(48.172), None)
        ]
    );
}

#[test]
fn projects_start_where_the_one_that_keeps_least_does() {
    let data = scratch("compare-spans-from-projects");
    // A segment of each project on 2025-11-20 and on 2025-11-28.
    let mut spans = Vec::new();
    for (n, project) in [(1, 1), (2, 2)] {
        spans.push(span(n, (project, "1.5", 1.0), true, 5));
        let mut later = span(10 + n, (project, "1.5", 1.0), true, 5);
        later.end += 8 * DAY_NS;
        spans.push(later);
    }
    fixture::write(&data, spans);
    // At 2025-11-30 12:00, project 1 keeps 30 days and project 2 seven,
    // from 2025-11-23.
    let now = DAY + 10 * DAY_NS + 12 * HOUR_NS;
    let kept = Kept::new(30, HashMap::from([(2, 7)]), now);
    let w = Window::parse(Some("14d"), None, now).unwrap();
    let a = Ask {
        project: None,
        kept,
        ..ask(&Dimension::Project, vec![Key::Num(1), Key::Num(2)], &w)
    };
    let r = read(&store::dir(&data), &a, AMPLE).unwrap();
    assert_eq!(r.from.as_deref(), Some("2025-11-23T00:00:00Z"));
    let c = counts(&r);
    assert_eq!(c, [(1, 0, None, None), (1, 0, None, None)]);
}

#[test]
fn a_window_retention_keeps_none_of_reads_no_span() {
    let data = data("compare-spans-none-kept");
    let now = DAY + 36 * HOUR_NS;
    let w = Window::parse(Some("60d"), Some("40d"), now).unwrap();
    let a = Ask {
        kept: Kept::new(30, HashMap::new(), now),
        ..ask(&Dimension::Release, texts(&["1.5", "1.5.0"]), &w)
    };
    let r = read(&store::dir(&data), &a, AMPLE).unwrap();
    assert_eq!(r.from.as_deref(), Some("2025-10-12T12:00:00Z"));
    assert_eq!(counts(&r), [(0, 0, None, None); 2]);
    assert_eq!((r.unscanned_to, r.cold, r.sample_rate), (None, None, None));
}

#[test]
fn a_read_takes_2_to_6_cohorts() {
    let data = data("compare-spans-cohorts-count");
    let w = window("2025-11-20T00:00:00Z");
    let seven: Vec<Key> = (1..=7).map(|i| Key::Text(i.to_string().into())).collect();
    for cohorts in [Vec::new(), texts(&["1.5"]), seven] {
        let n = cohorts.len();
        let e = read(
            &store::dir(&data),
            &ask(&Dimension::Release, cohorts, &w),
            AMPLE,
        )
        .unwrap_err();
        assert_eq!(
            e.to_string(),
            format!("a comparison reads 2 to 6 cohorts, not {n}")
        );
    }
}

#[test]
fn a_value_span_stats_cut_counts_the_longer_value_it_shows() {
    let data = scratch("compare-spans-long-value");
    let stored = format!("{}tail end", "ab ".repeat(66));
    let shown = format!("{}ta", "ab ".repeat(66));
    let spans = (1..=4).map(|i| {
        let mut s = span(i, (1, "1.5", 1.0), true, 5);
        let note = if i == 4 { "ab" } else { stored.as_str() };
        s.attributes.push(("note".into(), AttrValue::from(note)));
        s
    });
    fixture::write(&data, spans.collect());
    let w = window("2025-11-20T00:00:00Z");
    let note = Dimension::Attribute("note".into());
    let r = read(
        &store::dir(&data),
        &ask(&note, texts(&[&shown, "ab"]), &w),
        AMPLE,
    )
    .unwrap();
    assert_eq!(counts(&r), [(3, 0, None, None), (1, 0, None, None)]);
}
