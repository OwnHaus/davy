use super::*;
use opentelemetry_proto::tonic::common::v1::{ArrayValue, KeyValueList};

fn kv(key: &str, value: any_value::Value) -> KeyValue {
    KeyValue {
        key: key.into(),
        value: Some(AnyValue { value: Some(value) }),
        ..Default::default()
    }
}

fn bytes(attrs: &[KeyValue]) -> Vec<u8> {
    let mut out = Vec::new();
    put_attrs(&mut out, attrs);
    out
}

#[test]
fn values_of_other_types_are_other_bytes() {
    use any_value::Value as V;
    let lists = [
        vec![kv("a", V::StringValue("1".into()))],
        vec![kv("a", V::IntValue(1))],
        vec![kv("a", V::DoubleValue(1.0))],
        vec![kv("a", V::BoolValue(true))],
        vec![kv("a", V::BytesValue(vec![1]))],
        vec![kv("a", V::StringValueStrindex(1))],
        vec![kv("a", V::ArrayValue(ArrayValue::default()))],
        vec![kv("a", V::KvlistValue(KeyValueList::default()))],
        vec![KeyValue {
            key: "a".into(),
            ..Default::default()
        }],
        // Where one key ends and the next begins.
        vec![
            kv("a", V::StringValue("b".into())),
            kv("c", V::StringValue(String::new())),
        ],
        vec![kv("a", V::StringValue("bc".into()))],
        vec![],
    ];
    let all: Vec<Vec<u8>> = lists.iter().map(|l| bytes(l)).collect();
    for (i, a) in all.iter().enumerate() {
        for b in &all[i + 1..] {
            assert_ne!(a, b);
        }
    }
}

#[test]
fn the_resource_keeps_the_first_of_each_kept_key() {
    use any_value::Value as V;
    let attrs = [
        kv("service.name", V::StringValue("a".into())),
        kv("service.name", V::StringValue("b".into())),
        kv("telemetry.sdk.name", V::StringValue("x".into())),
        kv("host.name", V::StringValue("h".into())),
    ];
    let kept = resource(&attrs);
    assert_eq!(
        kept,
        [
            ("service.name".into(), AttrValue::Str("a".into())),
            ("host.name".into(), AttrValue::Str("h".into())),
        ]
    );
    let mut cluster = attrs.to_vec();
    cluster.push(kv("k8s.pod.name", V::StringValue("p".into())));
    assert_eq!(
        resource(&cluster).len(),
        1,
        "a cluster's host.name names the pod"
    );
}

#[test]
fn long_text_is_cut_before_it_is_copied() {
    use any_value::Value as V;
    let long = "é".repeat(100_000);
    let attrs = [kv(&"k".repeat(10_000), V::StringValue(long))];
    let read = point(&attrs);
    let [(key, AttrValue::Str(value))] = read.as_slice() else {
        panic!("a string");
    };
    assert_eq!(key.len(), MAX_KEY + 4);
    assert!(value.len() <= WINDOW + 4 && value.len() > WINDOW);
}

#[test]
fn bytes_arrays_and_maps_read_as_text() {
    use any_value::Value as V;
    let attrs = [
        kv("b", V::BytesValue(vec![0, 1, 2])),
        kv("i", V::StringValueStrindex(3)),
        kv(
            "a",
            V::ArrayValue(ArrayValue {
                values: vec![AnyValue {
                    value: Some(V::IntValue(1)),
                }],
            }),
        ),
    ];
    let read = point(&attrs);
    assert_eq!(read.len(), 2, "a string table index reads as nothing");
    assert_eq!(read[0], ("b".into(), AttrValue::Str("AAEC".into())));
    assert!(matches!(&read[1].1, AttrValue::Str(s) if s.contains('1')));
}
