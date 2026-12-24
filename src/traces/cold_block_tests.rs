use super::{Builder, Columns, RowTags, attributes, attributes_of};
use crate::traces::{
    SpanKind, SpanStatus,
    store::{StoredSpan, cold::format::BlockKind},
};
use serde_json::json;

pub(in crate::traces::store) fn span(n: u8, end: i64) -> StoredSpan {
    StoredSpan {
        project_id: 4,
        trace_id: [n; 16],
        span_id: [n; 8],
        parent_span_id: n.is_multiple_of(2).then_some([n + 1; 8]),
        end,
        duration: u64::from(n) * 1_000,
        name: format!("GET /{n}"),
        op: n.is_multiple_of(3).then(|| "http.server".to_owned()),
        service: (!n.is_multiple_of(3)).then(|| "api".to_owned()),
        kind: SpanKind::Server,
        status: SpanStatus::Ok,
        segment: false,
        attributes: json!({"n": n}).as_object().unwrap().clone(),
    }
}

fn built(spans: &[StoredSpan]) -> (super::Header, Vec<u8>, Vec<u8>) {
    let mut b = Builder::default();
    for s in spans {
        let a = serde_json::to_vec(&s.attributes).unwrap();
        let tags = RowTags::of(s);
        assert!(b.fits(s, &a, &tags));
        b.push(s, &a, &tags);
    }
    let (mut h, columns, attrs) = b.take(BlockKind::Other);
    h.columns_raw = u32::try_from(columns.len()).unwrap();
    h.attributes_raw = u32::try_from(attrs.len()).unwrap();
    (h, columns, attrs)
}

#[test]
fn a_block_of_spans_round_trips_column_by_column() {
    let spans = [span(1, 1_000), span(2, 900), span(3, 1_500)];
    let (h, columns, attrs) = built(&spans);
    assert_eq!(
        (h.rows, h.min_end, h.max_end, h.max_duration, h.bits),
        (3, 900, 1_500, 3_000, super::RATES | super::TAGS)
    );
    // Ends from 0: 1,000, then -100 and +600 as zigzag varints; three
    // durations, three flags, three pairs of ids, one parent, then the
    // services, the ops, the names, three rates, three releases and three
    // environments, none of them set.
    assert_eq!(&columns[..6], [0xd0, 0x0f, 0xc7, 0x01, 0xb0, 0x09]);
    assert_eq!(
        columns.len(),
        6 + 6 + 3 + 3 * 24 + 8 + (4 + 4 + 1) + (1 + 1 + 12) + 3 * 7 + 3 * 8 + 3 + 3
    );
    let c = Columns::decode(&columns, &h).unwrap();
    assert_eq!(c.rates, Some(vec![1.0; 3]));
    assert_eq!(
        [&c.releases, &c.environments].map(|t| t.as_ref().map(super::Texts::owned)),
        [Some(vec![None, None, None]), Some(vec![None, None, None])]
    );
    let a = attributes(&attrs, 3).unwrap();
    let back: Vec<_> = a
        .into_iter()
        .enumerate()
        .map(|(i, a)| c.span(i, 4, a))
        .collect();
    assert_eq!(back, spans);
}

#[test]
fn a_row_its_header_does_not_cover_is_refused() {
    let (h, columns, _) = built(&[span(1, 1_000), span(2, 900)]);
    for lie in [
        super::Header { max_end: 999, ..h },
        super::Header { min_end: 901, ..h },
        super::Header {
            max_duration: 1_000,
            ..h
        },
        super::Header {
            bits: super::SEGMENT,
            ..h
        },
        super::Header {
            kind: BlockKind::Errors,
            ..h
        },
    ] {
        assert!(Columns::decode(&columns, &lie).is_err(), "{lie:?}");
    }
    let mut extra = columns.clone();
    extra.push(0);
    assert!(Columns::decode(&extra, &h).is_err(), "a byte too many");
    assert!(Columns::decode(&columns[..columns.len() - 1], &h).is_err());
}

#[test]
fn unknown_flags_and_bad_strings_and_attributes_are_refused() {
    let (h, columns, _) = built(&[span(1, 1_000)]);
    // The flags byte follows the end and duration varints.
    let flags = 2 + 2;
    for bad in [0x80, 6, 3 << 3] {
        let mut b = columns.clone();
        b[flags] = bad;
        assert!(Columns::decode(&b, &h).is_err(), "flags {bad:#x}");
    }
    let mut b = columns.clone();
    let last = b.len() - 1;
    b[last] = 0xff;
    assert!(Columns::decode(&b, &h).is_err(), "a name not UTF-8");
    assert!(attributes(&[2, b'[', b']'], 1).is_err(), "not an object");
    assert!(attributes(&[1, b'{'], 1).is_err(), "not JSON");
    assert_eq!(attributes(&[0], 1).unwrap(), [serde_json::Map::new()]);
    assert!(attributes(&[0, 0], 1).is_err(), "a byte too many");
}

#[test]
fn a_lookup_parses_only_the_rows_it_takes() {
    // Rows 0 and 2 are objects, row 1 is not JSON at all.
    let mut raw = vec![7];
    raw.extend(br#"{"a":1}"#);
    raw.extend([1, b'{', 0]);
    let a = attributes_of(&raw, 3, |row, _| row != 1).unwrap();
    let want = [(0, json!({"a": 1})), (2, json!({}))];
    let a: Vec<(usize, serde_json::Value)> = a
        .into_iter()
        .map(|(row, m)| (row, serde_json::Value::Object(m)))
        .collect();
    assert_eq!(a, want);
    assert!(attributes_of(&raw, 3, |_, _| true).is_err(), "row 1 parsed");
    assert!(attributes_of(&raw, 4, |_, _| false).is_err(), "a row short");
}

#[test]
fn each_row_keeps_the_sdk_rate_times_the_keep_rate() {
    let mut rated = [span(1, 1_000), span(2, 1_100), span(3, 1_200)];
    rated[0]
        .attributes
        .insert("sentry.sample_rate".into(), json!(0.25));
    rated[0].attributes.insert("davy.keep".into(), json!(0.5));
    rated[1].attributes.insert("davy.keep".into(), json!(0.1));
    // Ingest never stores a rate out of (0, 1]; one counts as none.
    rated[2]
        .attributes
        .insert("sentry.sample_rate".into(), json!(2.0));
    let (h, columns, _) = built(&rated);
    let c = Columns::decode(&columns, &h).unwrap();
    assert_eq!(c.rates, Some(vec![0.125, 0.1, 1.0]));
}

#[test]
fn a_block_from_before_the_rates_reads_without_them() {
    let (h, mut columns, _) = built(&[span(1, 1_000), span(2, 900)]);
    columns.truncate(columns.len() - 2 * 8 - 2 - 2);
    let old = super::Header {
        bits: h.bits & !(super::RATES | super::TAGS),
        columns_raw: u32::try_from(columns.len()).unwrap(),
        ..h
    };
    let c = Columns::decode(&columns, &old).unwrap();
    assert_eq!((c.len(), c.rates, c.releases), (2, None, None));
}

#[test]
fn a_rate_out_of_range_is_refused() {
    let (h, columns, _) = built(&[span(1, 1_000)]);
    for bad in [0.0, -0.5, 1.5, f64::NAN, f64::INFINITY] {
        let mut lie = columns.clone();
        // The rate, then a release and an environment of none.
        let at = lie.len() - 8 - 2;
        lie[at..at + 8].copy_from_slice(&f64::to_le_bytes(bad));
        let e = format!("{:#}", Columns::decode(&lie, &h).unwrap_err());
        assert!(e.contains("a rate of"), "{bad}: {e}");
    }
}
