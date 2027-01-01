use super::*;

/// A request of one metric, `name`, holding `data`: the JSON text of a
/// metric's members after its name.
fn one(name: &str, data: &str) -> String {
    format!(
        r#"{{"resourceMetrics":[{{"scopeMetrics":[{{"metrics":[{{"name":"{name}",{data}}}]}}]}}]}}"#
    )
}

fn metrics(decoded: &Decoded) -> Vec<&Metric> {
    decoded
        .request
        .resource_metrics
        .iter()
        .flat_map(|rm| &rm.scope_metrics)
        .flat_map(|sm| &sm.metrics)
        .collect()
}

const POINTS: &str = r#""dataPoints":[{"timeUnixNano":"1","asInt":"1"},{"timeUnixNano":"2"}]"#;

#[test]
fn a_temporality_reads_as_its_name_or_its_number() {
    for (given, want) in [
        ("\"AGGREGATION_TEMPORALITY_CUMULATIVE\"", 2),
        ("2", 2),
        ("\"AGGREGATION_TEMPORALITY_DELTA\"", 1),
        ("null", 0),
    ] {
        let sum = one(
            "a",
            &format!(r#""sum":{{"aggregationTemporality":{given},"isMonotonic":true,{POINTS}}}"#),
        );
        let decoded = decode(&sum).expect("json");
        assert_eq!((decoded.invalid, &decoded.reason), (0, &None), "{given}");
        let [m] = metrics(&decoded)[..] else {
            panic!("one metric: {decoded:?}");
        };
        let Some(Data::Sum(s)) = &m.data else {
            panic!("a sum: {m:?}");
        };
        assert_eq!((s.aggregation_temporality, s.data_points.len()), (want, 2));
        let histogram = one(
            "h",
            &format!(r#""histogram":{{"aggregationTemporality":{given},{POINTS}}}"#),
        );
        let decoded = decode(&histogram).expect("json");
        let Some(Data::Histogram(h)) = &metrics(&decoded)[0].data else {
            panic!("a histogram: {decoded:?}");
        };
        assert_eq!(h.aggregation_temporality, want, "{given}");
    }
}

#[test]
fn data_that_does_not_read_refuses_its_points() {
    for data in [
        format!(r#""sum":{{"aggregationTemporality":"CUMULATIVE",{POINTS}}}"#),
        format!(r#""sum":{{"aggregationTemporality":2,"isMonotonic":"yes",{POINTS}}}"#),
        format!(r#""histogram":{{"aggregationTemporality":1.5,{POINTS}}}"#),
        r#""gauge":{"dataPoints":[{"timeUnixNano":{}},{}]}"#.to_owned(),
        format!(r#""sum":{{"aggregationTemporality":1,{POINTS}}},"gauge":{{}}"#),
    ] {
        let decoded = decode(&one("a.c", &data)).expect("json");
        assert_eq!(decoded.invalid, 2, "{data}");
        assert!(metrics(&decoded).is_empty(), "{data}");
        let reason = decoded.reason.expect("a reason");
        assert!(reason.starts_with("metric \"a.c\" holds "), "{reason}");
    }
    let odd = decode(&one("a", r#""sum":{"dataPoints":7}"#)).expect("json");
    assert_eq!(odd.invalid, 1, "data without a list counts as one point");
}

#[test]
fn only_the_first_reason_is_kept_and_it_is_cut() {
    let long = "é".repeat(400);
    let body = format!(
        r#"{{"resourceMetrics":[{{"scopeMetrics":[{{"metrics":[
        {{"name":"{long}","sum":{{"aggregationTemporality":"NO",{POINTS}}}}},
        {{"name":"b","gauge":{{"dataPoints":[7]}}}},
        {{"name":"c","gauge":{{"dataPoints":[]}}}}]}}]}}]}}"#
    );
    let decoded = decode(&body).expect("json");
    assert_eq!(decoded.invalid, 3);
    let reason = decoded.reason.as_deref().expect("a reason");
    assert!(reason.len() <= MAX_REASON && reason.starts_with("metric \"é"));
    assert_eq!(metrics(&decoded).len(), 1, "the empty gauge reads");
}
