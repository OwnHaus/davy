use super::{Budget, DAY, HOUR, MINUTE, Part, Refused, closed_end, days, range, reach_start};

const NOW: i64 = 1_795_132_800 + 12 * HOUR;

#[test]
fn a_range_stays_within_the_reach_and_now() {
    let reach = reach_start(NOW, 400);
    assert_eq!(
        range((None, None), HOUR, NOW, 400).unwrap(),
        (NOW - HOUR, NOW)
    );
    assert_eq!(
        range((Some(i64::MIN), Some(i64::MAX)), HOUR, NOW, 400).unwrap(),
        (reach, NOW)
    );
    assert_eq!(
        range((None, Some(i64::MIN)), DAY, NOW, 400).unwrap(),
        (reach, reach)
    );
    assert_eq!(
        range((Some(i64::MAX), None), DAY, NOW, 400).unwrap(),
        (NOW, NOW)
    );
    assert_eq!(
        range((Some(NOW + DAY), Some(NOW + 2 * DAY)), HOUR, NOW, 400).unwrap(),
        (NOW, NOW)
    );
}

#[test]
fn an_inverted_range_is_refused() {
    let e = range((Some(NOW), Some(NOW - 1)), HOUR, NOW, 400).unwrap_err();
    let refused = e.downcast::<Refused>().unwrap();
    assert_eq!(
        refused.to_string(),
        format!("since {NOW} is after until {}", NOW - 1)
    );
}

#[test]
fn an_empty_range_has_no_days() {
    let dir = crate::test_support::scratch("read-days-empty").join("metrics");
    assert_eq!(days(&dir, NOW, NOW).unwrap().len(), 0);
    assert_eq!(days(&dir, NOW, NOW - DAY).unwrap().len(), 0);
}

#[test]
fn a_minute_is_read_once_its_rows_are_committed() {
    assert_eq!(closed_end(NOW), NOW - 2 * MINUTE);
    assert_eq!(closed_end(NOW + 29), NOW - 2 * MINUTE);
    assert_eq!(closed_end(NOW + 30), NOW - MINUTE);
    assert_eq!(closed_end(i64::MIN), i64::MIN);
}

#[test]
fn a_refusal_quotes_what_was_sent() {
    let r = Refused(vec![
        Part::Sent("a\"b".into()),
        Part::Text(" is 2 metrics".into()),
    ]);
    assert_eq!(r.to_string(), r#""a\"b" is 2 metrics"#);
}

#[test]
fn a_shared_budget_leaves_the_rest_its_share() {
    let b = Budget::checks(10);
    let used = b.share(|half| (0..100).take_while(|_| !half.passed()).count());
    assert_eq!(used, 5);
    let left = (0..100).take_while(|_| !b.passed()).count();
    assert_eq!(left, 5, "half is left after the first pass used its half");
}
