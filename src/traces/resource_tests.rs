//! A resource's attributes as its segments share them: the rule
//! [`Shared`] keeps, checked against [`Attrs`] on random resources, and
//! how [`otlp::parse`] reads, scrubs and shares a resource.

use super::{
    otlp::{keep, parse, price},
    raw::Heavy,
    *,
};
use crate::logs::otlp::Encoding;
use opentelemetry_proto::tonic::{
    collector::trace::v1::ExportTraceServiceRequest,
    common::v1::{AnyValue, KeyValue, any_value::Value as V},
    resource::v1::Resource,
    trace::v1::{ResourceSpans, ScopeSpans, Span as Wire},
};
use prost::Message;
use std::sync::Arc;

/// A resource attribute as an adapter reads it.
type Read = (String, Result<Option<AttrValue>, Heavy>);

/// A small xorshift, so a failure can be run again from its seed.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }

    fn below(&mut self, n: usize) -> usize {
        usize::try_from(self.next() % u64::try_from(n).expect("a u64")).expect("a usize")
    }

    fn one_in(&mut self, n: usize) -> bool {
        self.below(n) == 0
    }
}

/// How a family of random resources is drawn.
#[derive(Debug, Clone, Copy)]
struct Family {
    name: &'static str,
    /// The most attributes of the resource.
    len: usize,
    /// The keys the resource and the span draw from; fewer repeat more.
    keys: usize,
    /// One value in this many is too heavy to build.
    heavy: usize,
    /// One own attribute in this many is a `resource.<k>` key.
    shadow: usize,
    /// Strings of up to 9,000 bytes, not short ones only.
    long: bool,
    /// Keys empty, or long enough that `resource.` takes them past
    /// [`MAX_NAME`].
    odd_keys: bool,
}

const FAMILIES: [Family; 6] = [
    Family {
        name: "within the limits",
        len: 60,
        keys: 1000,
        heavy: 0,
        shadow: 4,
        long: false,
        odd_keys: false,
    },
    Family {
        name: "over the limits",
        len: 300,
        keys: 1000,
        heavy: 0,
        shadow: 6,
        long: true,
        odd_keys: false,
    },
    Family {
        name: "duplicate keys",
        len: 300,
        keys: 40,
        heavy: 0,
        shadow: 3,
        long: true,
        odd_keys: false,
    },
    Family {
        name: "heavy arrays",
        len: 200,
        keys: 60,
        heavy: 5,
        shadow: 4,
        long: true,
        odd_keys: false,
    },
    Family {
        name: "empty and long keys",
        len: 200,
        keys: 80,
        heavy: 9,
        shadow: 4,
        long: true,
        odd_keys: true,
    },
    Family {
        name: "many heavy arrays",
        len: 300,
        keys: 400,
        heavy: 2,
        shadow: 2,
        long: false,
        odd_keys: false,
    },
];

fn key(rng: &mut Rng, f: Family) -> String {
    if f.odd_keys && rng.one_in(10) {
        let len = [0, MAX_NAME - "resource.".len(), MAX_NAME - 8, 1100][rng.below(4)];
        return "x".repeat(len);
    }
    format!("k{}", rng.below(f.keys))
}

fn value(rng: &mut Rng, f: Family) -> AttrValue {
    let text = |n: usize| AttrValue::Str("v".repeat(n));
    match rng.below(7) {
        0 if f.long => text([3000, 9000][rng.below(2)]),
        0 | 1 => text(rng.below(40)),
        2 => AttrValue::Int(i64::try_from(rng.below(100)).expect("an int")),
        3 => AttrValue::Float(if rng.one_in(2) { 0.0 } else { -0.0 }),
        4 => AttrValue::Bool(true),
        5 => AttrValue::Array(
            (0..rng.below(300))
                .map(|i| AttrValue::Int(i64::try_from(i).expect("an int")))
                .collect(),
        ),
        _ => text(rng.below(400)),
    }
}

fn resource(rng: &mut Rng, f: Family) -> Vec<Read> {
    (0..rng.below(f.len + 1))
        .map(|_| {
            let v = if f.heavy > 0 && rng.one_in(f.heavy) {
                Err(Heavy)
            } else if rng.one_in(20) {
                Ok(None)
            } else {
                Ok(Some(value(rng, f)))
            };
            (key(rng, f), v)
        })
        .collect()
}

fn own(rng: &mut Rng, f: Family) -> Vec<(String, AttrValue)> {
    (0..rng.below(150))
        .map(|i| {
            let k = if rng.one_in(f.shadow) {
                format!("resource.{}", key(rng, f))
            } else {
                format!("own.{i}")
            };
            let v = if rng.one_in(30) {
                AttrValue::Str("o".repeat(9000))
            } else {
                value(rng, f)
            };
            (k, v)
        })
        .collect()
}

/// What [`Shared`] keeps of a resource, by the rule `docs/design.md` gives:
/// the first value of each key, in order, while the count and the bytes
/// fit, each as read, so [`Attrs::put`] cuts it again and marks the
/// segment that keeps it; the arrays too heavy to build, which a later value of their key
/// still follows; and how many it drops for every segment.
#[derive(Default)]
struct Reduced {
    kept: Vec<(String, AttrValue)>,
    heavy: Vec<String>,
    extra: u64,
}

fn reduce(resource: &[Read]) -> Reduced {
    let mut r = Reduced::default();
    let mut weight = 0;
    for (k, v) in resource {
        let key = format!("resource.{k}");
        match v {
            Ok(None) => {}
            _ if key.len() > MAX_NAME => r.extra += 1,
            _ if r.kept.iter().any(|(k, _)| *k == key) => {}
            Err(Heavy) if r.heavy.len() < MAX_ATTRIBUTES => r.heavy.push(key),
            Err(Heavy) => r.extra += 1,
            Ok(Some(v)) => {
                let mut short = v.clone();
                attrs::cut(&mut short);
                let w = key.len() + attrs::weigh(&short);
                if r.kept.len() >= MAX_ATTRIBUTES || weight + w > MAX_ATTRIBUTE_BYTES {
                    r.extra += 1;
                } else {
                    weight += w;
                    r.kept.push((key, v.clone()));
                }
            }
        }
    }
    r
}

fn put_own(own: &[(String, AttrValue)]) -> Attrs {
    let mut attrs = Attrs::new();
    for (k, v) in own {
        attrs.put(k.clone(), v.clone());
    }
    attrs
}

/// A segment's attributes by the shared path, its own first.
fn shared(resource: &[Read], own: &[(String, AttrValue)]) -> Vec<(String, AttrValue)> {
    let mut s = Shared::default();
    for (k, v) in resource {
        s.push(k, v.clone());
    }
    let s = s.seal(&mut keep);
    let mut attrs = put_own(own);
    let kept = s.select(&mut attrs);
    let mut all = attrs.finish(false);
    let marks = all
        .iter()
        .position(|(k, _)| k.starts_with("davy."))
        .unwrap_or(all.len());
    let from_resource = kept
        .iter()
        .flat_map(|r| r.iter())
        .map(|(k, v)| (k.to_owned(), v.clone()));
    all.splice(marks..marks, from_resource.collect::<Vec<_>>());
    all
}

/// A segment's attributes as [`Attrs::put`] gives them: its own, then the
/// reduced resource, one by one.
fn by_put(r: &Reduced, own: &[(String, AttrValue)]) -> Vec<(String, AttrValue)> {
    let mut attrs = put_own(own);
    for k in &r.heavy {
        attrs.put_heavy(k);
    }
    for (k, v) in &r.kept {
        attrs.put(k.clone(), v.clone());
    }
    attrs.drop_unread(r.extra);
    attrs.finish(false)
}

/// A segment's attributes when each resource attribute is put after its
/// own as read, which the shared path matches while the resource drops
/// nothing and no key follows a value of itself.
fn plain(resource: &[Read], own: &[(String, AttrValue)]) -> Vec<(String, AttrValue)> {
    let mut attrs = put_own(own);
    for (k, v) in resource {
        match v {
            Ok(None) => {}
            Err(Heavy) => attrs.put_heavy(&format!("resource.{k}")),
            Ok(Some(v)) => attrs.put(format!("resource.{k}"), v.clone()),
        }
    }
    attrs.finish(false)
}

/// Whether a key follows a value of itself in `resource`.
fn repeats(resource: &[Read]) -> bool {
    let mut seen = std::collections::HashSet::new();
    resource.iter().any(|(k, v)| {
        let again = seen.contains(k.as_str());
        if matches!(v, Ok(Some(_))) {
            seen.insert(k.as_str());
        }
        again
    })
}

#[test]
fn a_shared_resource_keeps_what_put_keeps_of_it_reduced() {
    let mut rng = Rng(0x9e37_79b9_7f4a_7c15);
    let mut exact = 0;
    for f in FAMILIES {
        for case in 0..400 {
            let (resource, own) = (resource(&mut rng, f), own(&mut rng, f));
            let reduced = reduce(&resource);
            let got = shared(&resource, &own);
            assert_eq!(got, by_put(&reduced, &own), "{}, case {case}", f.name);
            if reduced.extra == 0 && !repeats(&resource) {
                assert_eq!(got, plain(&resource, &own), "{}, case {case}", f.name);
                exact += 1;
            }
        }
    }
    assert!(exact > 300, "only {exact} cases met put order exactly");
}

#[test]
fn the_rule_differs_from_put_order_only_as_the_design_says() {
    let read = |k: &str, v: AttrValue| (k.to_owned(), Ok(Some(v)));
    // A key again after 128 keys keeps its first value, so it drops nothing.
    let mut full: Vec<Read> = (0..MAX_ATTRIBUTES)
        .map(|i| read(&format!("k{i}"), AttrValue::Int(1)))
        .collect();
    full.push(read("k0", AttrValue::Int(2)));
    assert_eq!(shared(&full, &[]), plain(&full, &[]));
    // A heavy array does not keep a later value of its key out.
    let heavy = vec![("k".to_owned(), Err(Heavy)), read("k", AttrValue::Int(2))];
    assert_eq!(shared(&heavy, &[]), plain(&heavy, &[]));
    // The first value decides: one that does not fit beside the span's
    // own attributes is not followed by a later, smaller one.
    let big = AttrValue::Str("v".repeat(MAX_TEXT));
    let first = vec![read("a", big), read("a", AttrValue::Int(1))];
    let own: Vec<_> = (0..7)
        .map(|i| (format!("own.{i}"), AttrValue::Str("o".repeat(MAX_TEXT))))
        .collect();
    let got = shared(&first, &own);
    assert!(got.iter().all(|(k, _)| k != "resource.a"));
    assert!(plain(&first, &own).iter().any(|(k, _)| k == "resource.a"));
}

fn kv(key: &str, value: V) -> KeyValue {
    KeyValue {
        key: key.into(),
        value: Some(AnyValue { value: Some(value) }),
        ..KeyValue::default()
    }
}

fn text(v: &str) -> V {
    V::StringValue(v.into())
}

/// A request of one ResourceSpans per resource, each with `per` segments.
fn request(resources: &[Vec<KeyValue>], per: u8) -> ExportTraceServiceRequest {
    let mut id = 0;
    let resource_spans = resources
        .iter()
        .map(|attributes| {
            let spans = (0..per)
                .map(|_| {
                    id += 1;
                    Wire {
                        trace_id: vec![0x4b; 16],
                        span_id: vec![id; 8],
                        name: "GET /cart".into(),
                        start_time_unix_nano: 1_795_165_575_000_000_000,
                        end_time_unix_nano: 1_795_165_575_050_000_000,
                        ..Wire::default()
                    }
                })
                .collect();
            ResourceSpans {
                resource: Some(Resource {
                    attributes: attributes.clone(),
                    ..Resource::default()
                }),
                scope_spans: vec![ScopeSpans {
                    spans,
                    ..ScopeSpans::default()
                }],
                ..ResourceSpans::default()
            }
        })
        .collect();
    ExportTraceServiceRequest { resource_spans }
}

/// Parses `request` in both encodings with `scrub`, checks they agree,
/// and gives the protobuf one.
fn both(request: &ExportTraceServiceRequest, scrub: &mut dyn FnMut(&str, &mut AttrValue)) -> Batch {
    let mut run = |body: &[u8], encoding| {
        let mut out = Batch::new();
        parse(
            body,
            encoding,
            price(body, encoding).unwrap(),
            7,
            &mut *scrub,
            &mut out,
        )
        .unwrap();
        out
    };
    let proto = run(&request.encode_to_vec(), Encoding::Protobuf);
    let json = run(&serde_json::to_vec(request).unwrap(), Encoding::Json);
    assert_eq!(proto.spans, json.spans);
    proto
}

fn held_by(span: &Span) -> *const Shared {
    Arc::as_ptr(span.resource.as_ref().expect("a resource").shared())
}

#[test]
fn a_resource_the_same_as_the_one_before_is_held_once() {
    let pod = |ip: &str, zero: f64| {
        vec![
            kv("k8s.pod.ip", text(ip)),
            kv("weight", V::DoubleValue(zero)),
        ]
    };
    let resources = [
        pod("10.0.0.1", 0.0),
        pod("10.0.0.1", 0.0),
        pod("10.0.0.1", -0.0),
        pod("10.0.0.1", 0.0),
    ];
    let mut out = both(&request(&resources, 2), &mut keep);
    let held: Vec<_> = out.spans.iter().map(held_by).collect();
    assert_eq!(held.len(), 8);
    assert!(held[..4].iter().all(|p| *p == held[0]), "the same resource");
    assert_ne!(held[4], held[0], "-0.0 is not 0.0");
    assert_ne!(held[6], held[4], "only the one before is shared");
    let heap = out.heap();
    out.recount();
    assert_eq!(out.heap(), heap, "recount weighs as push did");
    out.spans[0]
        .attributes
        .push(("note".into(), AttrValue::Str("x".repeat(100))));
    out.recount();
    assert!(out.heap() > heap, "recount sees a span changed in place");
}

#[test]
fn a_resource_is_scrubbed_once_before_its_segments_share_it() {
    let resource = vec![
        kv("service.name", text("checkout")),
        kv("user.email", text("jane@example.com")),
        kv("host.name", text("web-1")),
    ];
    let mut seen = Vec::new();
    let mut scrub = |k: &str, v: &mut AttrValue| {
        seen.push(k.to_owned());
        if k == "resource.user.email" {
            *v = AttrValue::Str("x".repeat(MAX_TEXT + 10));
        }
    };
    let out = both(&request(&[resource], 3), &mut scrub);
    // Each encoding read the resource once, for all three segments.
    assert_eq!(
        seen,
        ["resource.user.email", "resource.host.name"].repeat(2)
    );
    for span in &out.spans {
        let email = span
            .all_attributes()
            .find(|(k, _)| *k == "resource.user.email");
        assert_eq!(
            email,
            Some(("resource.user.email", &AttrValue::Str("x".repeat(MAX_TEXT))))
        );
        assert_eq!(
            span.attributes.last(),
            Some(&(TRUNCATED.into(), AttrValue::Bool(true)))
        );
    }
}

/// The largest resource a request keeps is what one span may hold: a
/// segment keeps its resource within the 64 KiB of attributes any span
/// may have, its own included, and drops the rest. So a span quota, a
/// count, bounds what segments store as it bounds any span (`docs/design.md`,
/// "Disk").
#[test]
fn the_largest_resource_a_segment_keeps_weighs_what_a_span_may() {
    let heavy: Vec<KeyValue> = (0..16)
        .map(|i| kv(&format!("k{i:02}"), text(&"r".repeat(MAX_TEXT))))
        .collect();
    let out = both(&request(&[heavy], 1), &mut |_, _| {});
    let segment = &out.spans[0];
    let weight = |(k, v): (&str, &AttrValue)| k.len() + attrs::weigh(v);
    let resource: Vec<_> = segment
        .all_attributes()
        .skip(segment.attributes.len())
        .collect();
    assert_eq!(resource.len(), 7, "7 of 8,204 bytes fit in 64 KiB");
    let kept: usize = resource.into_iter().map(weight).sum();
    assert_eq!(kept, 57_428);
    let all: usize = segment.all_attributes().map(weight).sum();
    assert!(all <= MAX_ATTRIBUTE_BYTES, "{all}");
    assert_eq!(
        segment
            .attributes
            .iter()
            .find(|(k, _)| k == DROPPED_ATTRIBUTES),
        Some(&(DROPPED_ATTRIBUTES.to_owned(), AttrValue::Int(9)))
    );
}
