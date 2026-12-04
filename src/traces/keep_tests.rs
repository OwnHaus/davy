use super::{KEEP, Keep, MILLION, low56};
use crate::traces::{AttrValue, Batch, Span, SpanKind, SpanSource, SpanStatus};

/// A trace id from `n`, its bytes spread as random ones are.
fn trace_id(n: u64) -> [u8; 16] {
    let mix = |mut z: u64| {
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    };
    let mut id = [0; 16];
    id[..8].copy_from_slice(&mix(n).to_be_bytes());
    id[8..].copy_from_slice(&mix(n ^ 0x9e37_79b9_7f4a_7c15).to_be_bytes());
    id
}

fn span(project_id: i64, trace_id: [u8; 16], segment: bool, service: &str) -> Span {
    Span {
        project_id,
        trace_id,
        span_id: [1; 8],
        parent_span_id: None,
        end: 1,
        duration: 1,
        name: "GET /cart".into(),
        op: None,
        service: Some(service.into()),
        kind: SpanKind::Server,
        status: SpanStatus::Unset,
        segment,
        source: SpanSource::Transaction,
        attributes: Vec::new(),
        resource: None,
    }
}

/// A batch of `project` with a root and a child of each of 1,000 traces.
fn batch(project: i64, service: &str) -> Batch {
    let mut b = Batch::new();
    for n in 0..1_000 {
        b.spans.push(span(project, trace_id(n), true, service));
        b.spans.push(span(project, trace_id(n), false, service));
    }
    b.recount();
    b
}

fn kept(b: &Batch) -> Vec<[u8; 16]> {
    let mut ids: Vec<_> = b.spans.iter().map(|s| s.trace_id).collect();
    ids.dedup();
    ids
}

#[test]
fn keep_is_the_same_per_trace_across_projects_and_services() {
    let tenth = Keep::of(100_000).unwrap();
    let (mut web, mut api) = (batch(1, "web"), batch(2, "api"));
    web.sample(tenth);
    api.sample(tenth);
    let ids = kept(&web);
    assert_eq!(ids, kept(&api), "both projects keep the same traces");
    assert!((70..=130).contains(&ids.len()), "{} of 1,000", ids.len());
    assert_eq!(web.spans.len(), 2 * ids.len(), "a trace is kept whole");
    assert_eq!(web.sampled, 2_000 - 2 * crate::traces::n64(ids.len()));
    assert_eq!(web.roots.sampled, 1_000 - crate::traces::n64(ids.len()));
    assert_eq!(web.read(), 2_000, "spans sampled were read");
    for s in &web.spans {
        assert_eq!(s.attributes, [(KEEP.to_owned(), AttrValue::Float(0.1))]);
    }
    let mut half = batch(3, "web");
    half.sample(Keep::of(500_000).unwrap());
    let more = kept(&half);
    assert!(
        ids.iter().all(|id| more.contains(id)),
        "a lower rate keeps a subset"
    );
}

#[test]
fn keep_reads_the_low_56_bits_of_the_trace_id() {
    let mut id = [0xff; 16];
    id[9] = 0x7f;
    assert_eq!(low56(&id), 0x7f_ffff_ffff_ffff);
    let half = Keep::of(500_000).unwrap();
    assert!(half.keeps(&id), "byte 8 is not read");
    id[9] = 0x80;
    id[10..].fill(0);
    assert!(!half.keeps(&id));
    assert!(!Keep::of(0).unwrap().keeps(&[0; 16]), "0 keeps none");
    let most = Keep::of(MILLION - 1).unwrap();
    assert!(most.keeps(&[0; 16]) && !most.keeps(&[0xff; 16]));
}

#[test]
fn a_keep_rate_parses_from_0_to_1_in_millionths() {
    assert_eq!(Keep::parse("0.1"), Ok(Keep::of(100_000)));
    assert_eq!(Keep::parse("0"), Ok(Keep::of(0)));
    assert_eq!(
        Keep::parse("1"),
        Ok(None),
        "1 keeps every trace, as none does"
    );
    assert_eq!(
        Keep::parse("0.0000004").unwrap_err(),
        "0.0000004 keeps less than one trace in a million"
    );
    assert_eq!(
        Keep::parse("0.9999996").unwrap_err(),
        "0.9999996 drops less than one trace in a million; give 1 to keep every trace"
    );
    assert_eq!(Keep::parse("0.9999994"), Ok(Keep::of(999_999)));
    assert_eq!(Keep::parse("0.0000006"), Ok(Keep::of(1)));
    for bad in ["1.5", "-0.1", "-0", "-0.0", "10%", "", "NaN", "inf"] {
        assert!(Keep::parse(bad).is_err(), "{bad}");
    }
    assert_eq!(Keep::of_column(None), None);
    assert_eq!(Keep::of_column(Some(1.0)), None);
    assert_eq!(Keep::of_column(Some(0.25)).map(Keep::rate), Some(0.25));
    assert!(Keep::of_column(Some(0.0)).is_some_and(Keep::off));
}
