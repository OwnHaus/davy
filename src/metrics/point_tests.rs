use super::*;

fn key() -> HashKey {
    HashKey::new([1; 32])
}

fn bounds(b: &[f64]) -> Bounds {
    Bounds::new(b, &key()).expect("bounds")
}

#[test]
fn bucket_counts_fit_their_bounds_and_count() {
    let ok = Value::buckets(
        bounds(&[0.0, 10.0]),
        vec![1, 2, 3],
        6,
        Some(40.0),
        Some(-1.0),
        Some(12.0),
    );
    assert!(ok.is_ok());
    let none = Value::buckets(bounds(&[0.0, 10.0]), vec![], 6, Some(40.0), None, None);
    assert!(none.is_ok(), "a point without buckets keeps count and sum");

    let refused = |r: Result<Value, Invalid>| r.expect_err("refused").0;
    assert_eq!(
        refused(Value::buckets(
            bounds(&[0.0, 10.0]),
            vec![1, 2],
            3,
            None,
            None,
            None
        )),
        "2 bucket counts for 2 bounds, want 3"
    );
    assert_eq!(
        refused(Value::buckets(
            bounds(&[0.0, 10.0]),
            vec![1, 2, 3],
            7,
            None,
            None,
            None
        )),
        "count 7 is not the sum of the bucket counts"
    );
    assert_eq!(
        refused(Value::buckets(
            bounds(&[1.0]),
            vec![u64::MAX, 1],
            0,
            None,
            None,
            None
        )),
        "count 0 is not the sum of the bucket counts"
    );
    assert_eq!(
        refused(Value::buckets(
            bounds(&[1.0]),
            vec![1, 1],
            2,
            Some(f64::NAN),
            None,
            None
        )),
        "value NaN is not finite"
    );
    assert_eq!(
        refused(Value::buckets(
            bounds(&[1.0]),
            vec![1, 1],
            2,
            None,
            None,
            Some(f64::INFINITY)
        )),
        "value inf is not finite"
    );
}

#[test]
fn a_min_above_the_max_is_refused() {
    let refused = |r: Result<Value, Invalid>| r.expect_err("refused").0;
    assert_eq!(
        refused(Value::buckets(
            bounds(&[1.0]),
            vec![1, 1],
            2,
            None,
            Some(5.0),
            Some(4.0)
        )),
        "min 5 is above max 4"
    );
    let Ok(Value::Buckets(b)) = Value::buckets(
        bounds(&[1.0]),
        vec![1, 1],
        2,
        Some(3.0),
        Some(0.5),
        Some(0.5),
    ) else {
        panic!("min equal to max is a value");
    };
    assert_eq!(
        (b.counts(), b.count(), b.sum(), b.min(), b.max()),
        (&[1, 1][..], 2, Some(3.0), Some(0.5), Some(0.5))
    );
    assert_eq!(b.bounds().bounds(), [1.0]);
}

#[test]
fn bounds_read_negative_zero_as_zero() {
    let a = bounds(&[-0.0, 5.0]);
    let b = bounds(&[0.0, 5.0]);
    assert_eq!(a, b);
    assert_eq!(a.id, b.id);
    assert_eq!(a.bounds[0].to_bits(), 0);
    assert_ne!(bounds(&[0.0, 6.0]).id, b.id);
    assert_eq!(
        Bounds::new(&[2.0, 1.0], &key()).expect_err("refused").0,
        "histogram bounds must increase, 2 is followed by 1"
    );
}

#[test]
fn an_exemplar_needs_a_trace_and_a_finite_value() {
    let trace = [9; 16];
    assert_eq!(Exemplar::new([0; 16], Some([1; 8]), 1.0), None);
    assert_eq!(Exemplar::new(trace, None, f64::NAN), None);
    let e = Exemplar::new(trace, Some([0; 8]), 2.5).expect("exemplar");
    assert_eq!(e.span_id, None);
    let e = Exemplar::new(trace, Some([3; 8]), 2.5).expect("exemplar");
    assert_eq!(
        (e.trace_id(), e.span_id(), e.value()),
        (trace, Some([3; 8]), 2.5)
    );
}
