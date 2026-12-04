//! Requests no SDK builds but a client may send: protobuf that sends a
//! message field again and again, which prost merges into one message so
//! a list in it keeps growing, and JSON that hides fields serde does not
//! know inside an `AnyValue`, which serde still buffers.

use super::{Cost, alone, measure_otlp, table, wire};
use davy::logs::otlp::Encoding;
use prost::Message;

/// A length-delimited field: its key, its length and `bytes`.
fn field(tag: u8, bytes: &[u8]) -> Vec<u8> {
    let mut out = vec![tag << 3 | 2];
    let mut len = bytes.len();
    while len >= 0x80 {
        out.push(u8::try_from(len & 0x7f).expect("seven bits") | 0x80);
        len >>= 7;
    }
    out.push(u8::try_from(len).expect("seven bits"));
    out.extend_from_slice(bytes);
    out
}

/// `bytes` sent `n` times over.
fn times(n: usize, bytes: &[u8]) -> Vec<u8> {
    bytes.repeat(n)
}

/// An empty `AnyValue` or `KeyValue`, as an entry of a list.
const EMPTY: [u8; 2] = [0x0a, 0x00];

/// A request of one span with the attribute `kv`, under `resource`.
fn one_span(resource: &[u8], kv: &[u8]) -> Vec<u8> {
    let mut span = wire(0, Vec::new()).encode_to_vec();
    span.extend(field(9, kv));
    let scope = field(2, &span);
    let mut resource_spans = resource.to_vec();
    resource_spans.extend(field(2, &scope));
    field(1, &resource_spans)
}

/// Lists of `n` entries sent four at a time, in each field prost merges.
fn merged(n: usize) -> Vec<(&'static str, Vec<u8>)> {
    let chunks = n / 4;
    let four = times(4, &EMPTY);
    let key = field(1, b"a");
    let array = times(chunks, &field(5, &four));
    let kvlist = times(chunks, &field(6, &four));
    let value = times(chunks, &field(2, &field(5, &four)));
    let resource = times(chunks, &field(1, &four));
    let attr = |value: &[u8]| [key.as_slice(), value].concat();
    vec![
        (
            "an array sent in chunks",
            one_span(&[], &attr(&field(2, &array))),
        ),
        (
            "a key-value list sent in chunks",
            one_span(&[], &attr(&field(2, &kvlist))),
        ),
        ("a value sent in chunks", one_span(&[], &attr(&value))),
        ("a resource sent in chunks", one_span(&resource, &attr(&[]))),
    ]
}

/// An attribute whose `AnyValue` also holds `n` entries serde does not
/// know: keys, a list or an object, which its buffer still copies.
fn buffered(n: usize) -> Vec<(&'static str, Vec<u8>)> {
    let span = |value: &str| {
        format!(
            r#"{{"resourceSpans":[{{"scopeSpans":[{{"spans":[{{"traceId":"4b4b4b4b4b4b4b4b4b4b4b4b4b4b4b4b","spanId":"0000000000000001","startTimeUnixNano":"1","endTimeUnixNano":"2","attributes":[{{"key":"a","value":{{"stringValue":"v",{value}}}}}]}}]}}]}}]}}"#
        )
        .into_bytes()
    };
    let keys = vec![r#""":1"#; n].join(",");
    let list = format!(r#""x":[{}]"#, vec!["1"; n].join(","));
    let object = format!(r#""x":{{{}}}"#, vec![r#""":1"#; n].join(","));
    vec![
        ("unknown keys in a value", span(&keys)),
        ("an unknown list in a value", span(&list)),
        ("an unknown object in a value", span(&object)),
    ]
}

#[test]
fn input_prost_merges_or_serde_buffers_is_held_to_the_charge() {
    let _alone = alone();
    let mut costs: Vec<Cost> = Vec::new();
    // Just past a power of two, where a list's room is the most over it.
    for (name, body) in merged((1 << 18) + 4) {
        costs.push(measure_otlp(name, &body, Encoding::Protobuf));
    }
    for (name, body) in buffered((1 << 17) + 1) {
        costs.push(measure_otlp(name, &body, Encoding::Json));
    }
    let table = table(&costs);
    println!("{table}");
    for c in &costs {
        assert!(c.peak <= c.charge, "{} past its charge:\n{table}", c.name);
        assert_eq!(c.kept, 1, "{}:\n{table}", c.name);
    }
}
