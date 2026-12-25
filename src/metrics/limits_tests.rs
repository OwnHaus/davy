use super::*;

fn refused<T: fmt::Debug>(r: Result<T, Invalid>) -> String {
    r.expect_err("refused").0
}

#[test]
fn limits_are_the_designed_numbers() {
    assert_eq!(MAX_NAME, 255);
    assert_eq!(MAX_UNIT, 63);
    assert_eq!(MAX_ATTRIBUTES, 32);
    assert_eq!(MAX_KEY, 128);
    assert_eq!(MAX_VALUE, 256);
    assert_eq!(MAX_SERIES_KEY, 4096);
    assert_eq!(MAX_BOUNDS, 128);
}

#[test]
fn a_name_is_a_letter_then_letters_digits_and_four_signs() {
    assert_eq!(
        name("http.server.request.duration"),
        Ok("http.server.request.duration")
    );
    assert_eq!(name("a"), Ok("a"));
    assert_eq!(name("Queue_depth-2/s"), Ok("Queue_depth-2/s"));
    let longest = format!("m{}", "x".repeat(254));
    assert_eq!(name(&longest).map(str::len), Ok(255));

    assert_eq!(refused(name("")), "metric name is empty");
    assert_eq!(
        refused(name(&format!("m{}", "x".repeat(255)))),
        "metric name is 256 bytes, at most 255"
    );
    assert_eq!(
        refused(name("9lives")),
        "metric name must start with a letter"
    );
    assert_eq!(
        refused(name("_private")),
        "metric name must start with a letter"
    );
    assert_eq!(
        refused(name("évents")),
        "metric name must start with a letter"
    );
    assert_eq!(
        refused(name("cart value")),
        "metric name holds ' '; letters, digits, _ . - and / are allowed"
    );
    assert_eq!(
        refused(name("latency:p99")),
        "metric name holds ':'; letters, digits, _ . - and / are allowed"
    );
}

#[test]
fn a_unit_is_short_printable_ascii() {
    assert_eq!(unit(""), Ok(""));
    assert_eq!(unit("ms"), Ok("ms"));
    assert_eq!(unit("{request}/s"), Ok("{request}/s"));
    assert_eq!(unit(&"b".repeat(63)).map(str::len), Ok(63));

    assert_eq!(
        refused(unit(&"b".repeat(64))),
        "unit is 64 bytes, at most 63"
    );
    assert_eq!(refused(unit("µs")), "unit must be printable ASCII");
    assert_eq!(refused(unit("ms\n")), "unit must be printable ASCII");
}

#[test]
fn a_key_is_1_to_128_bytes() {
    assert_eq!(key("route"), Ok("route"));
    assert_eq!(key(&"k".repeat(128)).map(str::len), Ok(128));
    assert_eq!(refused(key("")), "attribute key is empty");
    assert_eq!(
        refused(key(&"k".repeat(129))),
        "attribute key is 129 bytes, at most 128"
    );
}

#[test]
fn counts_and_lengths_stop_at_their_limit() {
    assert_eq!(attributes(32), Ok(32));
    assert_eq!(refused(attributes(33)), "33 attributes, at most 32");
    assert_eq!(series_key(4096), Ok(4096));
    assert_eq!(
        refused(series_key(4097)),
        "series key is 4097 bytes, at most 4096"
    );
}

#[test]
fn a_value_is_finite() {
    assert_eq!(finite(-1.5), Ok(-1.5));
    assert_eq!(finite(0.0), Ok(0.0));
    assert_eq!(refused(finite(f64::NAN)), "value NaN is not finite");
    assert_eq!(refused(finite(f64::INFINITY)), "value inf is not finite");
    assert_eq!(
        refused(finite(f64::NEG_INFINITY)),
        "value -inf is not finite"
    );
}

#[test]
fn bounds_are_few_finite_and_increasing() {
    assert_eq!(bounds(&[]), Ok(&[][..]));
    assert_eq!(bounds(&[-1.0, 0.0, 2.5]), Ok(&[-1.0, 0.0, 2.5][..]));
    let most: Vec<f64> = (0..128).map(f64::from).collect();
    assert_eq!(bounds(&most).map(<[f64]>::len), Ok(128));

    let many: Vec<f64> = (0..129).map(f64::from).collect();
    assert_eq!(refused(bounds(&many)), "129 histogram bounds, at most 128");
    assert_eq!(
        refused(bounds(&[1.0, f64::INFINITY])),
        "histogram bound inf is not finite"
    );
    assert_eq!(
        refused(bounds(&[f64::NAN])),
        "histogram bound NaN is not finite"
    );
    assert_eq!(
        refused(bounds(&[1.0, 5.0, 5.0])),
        "histogram bounds must increase, 5 is followed by 5"
    );
    assert_eq!(
        refused(bounds(&[1.0, 0.5])),
        "histogram bounds must increase, 1 is followed by 0.5"
    );
}

#[test]
fn a_long_value_is_cut_on_a_char_boundary() {
    let fits = "v".repeat(256);
    assert_eq!(cut(fits.clone()), fits);

    let long = "v".repeat(300);
    let cut_long = cut(long);
    assert_eq!(cut_long.len(), 256);
    assert_eq!(cut_long, format!("{}…", "v".repeat(253)));

    // 2-byte characters: 253 bytes end inside the 127th, so 252 are kept.
    let wide = "é".repeat(200);
    let cut_wide = cut(wide);
    assert_eq!(cut_wide, format!("{}…", "é".repeat(126)));
    assert_eq!(cut_wide.len(), 255);
}
