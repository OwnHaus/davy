//! Batches of many segments, as a Collector in front of a gateway or a
//! message consumer sends them: a segment holds its resource's attributes,
//! which the segments of one resource share.

use super::shapes::{adversarial_otlp, kv, node_resource, request, s, wire};
use super::{Cost, SPAN_BUDGET, alone, measure_both, table};
use davy::traces::MAX_SPANS;
use opentelemetry_proto::tonic::{
    collector::trace::v1::ExportTraceServiceRequest,
    common::v1::{KeyValue, any_value::Value as V},
    trace::v1::{ResourceSpans, Span as Wire},
};

/// The resource of a Node service on Kubernetes in a cloud: 34 attributes,
/// about 1.4 KB.
pub fn k8s_resource() -> Vec<KeyValue> {
    let mut r = node_resource();
    let pairs = [
        ("process.runtime.description", "Node.js"),
        ("process.command", "/app/dist/server.js"),
        ("host.id", "0f3a1c9e7b5d4f2a8c6e1b3d5f7a9c0e"),
        ("os.type", "linux"),
        ("os.version", "6.8.0-1021-aws"),
        ("cloud.provider", "aws"),
        ("cloud.platform", "aws_eks"),
        ("cloud.region", "eu-central-1"),
        ("cloud.availability_zone", "eu-central-1a"),
        ("cloud.account.id", "123456789012"),
        ("k8s.pod.name", "checkout-7d9f8b6c5d-x2k4q"),
        ("k8s.pod.uid", "6a1c2f0e-4b3d-4c5e-9f7a-8b9c0d1e2f3a"),
        ("k8s.namespace.name", "shop"),
        ("k8s.deployment.name", "checkout"),
        (
            "k8s.node.name",
            "ip-10-0-12-34.eu-central-1.compute.internal",
        ),
        ("k8s.cluster.name", "prod-eu-1"),
        ("container.image.name", "registry.example.com/shop/checkout"),
        ("container.image.tag", "2.4.0"),
    ];
    r.extend(pairs.iter().map(|(k, v)| kv(k, s(v))));
    r.push(kv("container.id", s(&"c0ffee12".repeat(8))));
    assert_eq!(r.len(), 34);
    r
}

/// What an HTTP server span sets.
fn http(i: usize) -> Vec<KeyValue> {
    let port = 52_000 + i64::try_from(i % 100).expect("a port");
    vec![
        kv("http.request.method", s("GET")),
        kv("http.response.status_code", V::IntValue(200)),
        kv("http.route", s("/cart/:id")),
        kv("url.path", s("/cart/17")),
        kv("url.scheme", s("https")),
        kv("server.address", s("shop.example.com")),
        kv("network.peer.address", s("10.0.3.7")),
        kv("network.peer.port", V::IntValue(port)),
        kv(
            "user_agent.original",
            s("Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/537.36"),
        ),
    ]
}

/// `n` spans under the k8s resource, a server span that starts a segment
/// every `every`, with the attributes of an HTTP server or none.
pub fn segments(n: usize, every: usize, own: bool) -> ExportTraceServiceRequest {
    let spans = (0..n)
        .map(|i| {
            let segment = i.is_multiple_of(every);
            Wire {
                parent_span_id: if segment { Vec::new() } else { vec![0xb7; 8] },
                kind: if segment { 2 } else { 3 },
                ..wire(i, if own { http(i) } else { Vec::new() })
            }
        })
        .collect();
    request(k8s_resource(), spans)
}

#[test]
fn a_batch_of_segments_keeps_every_span() {
    let _alone = alone();
    let mut costs: Vec<Cost> = Vec::new();
    let mut shapes = vec![(8192, 1, false), (MAX_SPANS, 10, false)];
    for n in [512, 1000, 8192, MAX_SPANS] {
        for every in [1, 10] {
            shapes.push((n, every, true));
        }
    }
    for (n, every, own) in shapes {
        let name = format!("{n} spans, a segment every {every}, own attributes {own}");
        for c in measure_both(&name, &segments(n, every, own)) {
            assert_eq!(c.kept, n, "{}", c.name);
            costs.push(c);
        }
    }
    let table = table(&costs);
    println!("{table}");
    for c in &costs {
        assert!(c.peak <= c.charge, "{} past its charge:\n{table}", c.name);
        assert!(
            c.charge < SPAN_BUDGET,
            "{} past the budget:\n{table}",
            c.name
        );
    }
}

/// `resources` ResourceSpans, each of the k8s resource with a pod IP of
/// its own, 35 attributes, or of one IP when not `distinct`, with `per`
/// spans in one segment, each with the attributes of an HTTP server: a
/// batch from a Collector in front of many pods.
pub fn pods(resources: usize, per: usize, distinct: bool) -> ExportTraceServiceRequest {
    let resource_spans = (0..resources)
        .map(|r| {
            let mut resource = k8s_resource();
            let ip = if distinct { r } else { 0 };
            resource.push(kv(
                "k8s.pod.ip",
                s(&format!("10.0.{}.{}", ip / 256, ip % 256)),
            ));
            let spans = (0..per)
                .map(|i| {
                    let n = r * per + i;
                    Wire {
                        parent_span_id: if i == 0 { Vec::new() } else { vec![0xb7; 8] },
                        kind: if i == 0 { 2 } else { 3 },
                        ..wire(n, http(n))
                    }
                })
                .collect();
            let mut one = request(resource, spans).resource_spans;
            one.pop().expect("a ResourceSpans")
        })
        .collect::<Vec<ResourceSpans>>();
    ExportTraceServiceRequest { resource_spans }
}

#[test]
fn a_batch_of_many_resources_keeps_every_span() {
    let _alone = alone();
    let mut costs: Vec<Cost> = Vec::new();
    let shapes = [
        (1000, 1, true),
        (500, 2, true),
        (4096, 2, true),
        (4096, 2, false),
    ];
    for (resources, per, distinct) in shapes {
        let name = format!("{resources} resources x {per} spans, distinct {distinct}");
        for c in measure_both(&name, &pods(resources, per, distinct)) {
            assert_eq!(c.kept, resources * per, "{}", c.name);
            costs.push(c);
        }
    }
    let table = table(&costs);
    println!("{table}");
    for c in &costs {
        assert!(c.peak <= c.charge, "{} past its charge:\n{table}", c.name);
        assert!(
            c.charge < SPAN_BUDGET,
            "{} past the budget:\n{table}",
            c.name
        );
    }
}

/// One span under each of 8,192 distinct k8s resources holds about 64 MiB,
/// so it is charged past the budget and refused whole, as "Memory" in
/// "Traces" of `docs/design.md` says.
#[test]
fn a_resource_for_every_span_is_charged_past_the_budget() {
    let _alone = alone();
    for c in measure_both("8192 resources x 1 span", &pods(8192, 1, true)) {
        assert!(c.charge > SPAN_BUDGET, "{} fits the budget", c.name);
        assert!(c.peak <= c.charge, "{} past its charge", c.name);
    }
}

#[test]
fn input_built_to_cost_more_keeps_what_the_design_says() {
    let _alone = alone();
    let kept = |name: &str| {
        let (_, request) = adversarial_otlp()
            .into_iter()
            .find(|(n, _)| *n == name)
            .expect("a shape");
        measure_both(name, &request).map(|c| c.kept)
    };
    assert_eq!(kept("a big resource on 10,000 segments"), [MAX_SPANS; 2]);
    assert_eq!(kept("a long release and scope name"), [991, 869]);
}
