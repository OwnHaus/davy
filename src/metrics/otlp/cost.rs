//! The heap a metrics request takes once decoded, found without decoding
//! it, as `logs::otlp::cost` finds it for logs.

use crate::{
    heap,
    logs::otlp::{Encoding, Field, KEY_VALUE, RESOURCE, SCOPE, walk},
};
use opentelemetry_proto::tonic::{
    common::v1::KeyValue,
    metrics::v1::{
        Exemplar, ExponentialHistogramDataPoint, HistogramDataPoint, Metric, NumberDataPoint,
        ResourceMetrics, ScopeMetrics, SummaryDataPoint, summary_data_point::ValueAtQuantile,
    },
};

/// The heap `super::decode` takes. Errors where a protobuf body does not
/// hold the messages it reads.
pub fn cost(body: &[u8], encoding: Encoding) -> Result<usize, String> {
    match encoding {
        // Each JSON object becomes a message, which takes no more than the
        // largest of them, held as a growing list holds it.
        Encoding::Json => heap::json(body, 3 * LARGEST).map_err(|e| e.to_string()),
        Encoding::Protobuf => walk(body, &REQUEST, 0),
    }
}

const LARGEST: usize = {
    let sizes = [
        size_of::<ResourceMetrics>(),
        size_of::<ScopeMetrics>(),
        size_of::<Metric>(),
        size_of::<NumberDataPoint>(),
        size_of::<HistogramDataPoint>(),
        size_of::<ExponentialHistogramDataPoint>(),
        size_of::<SummaryDataPoint>(),
        size_of::<Exemplar>(),
        size_of::<KeyValue>(),
    ];
    let mut largest = 0;
    let mut i = 0;
    while i < sizes.len() {
        if sizes[i] > largest {
            largest = sizes[i];
        }
        i += 1;
    }
    largest
};

static REQUEST: [(u32, Field); 1] = [(
    1,
    Field::Many(size_of::<ResourceMetrics>(), &RESOURCE_METRICS),
)];
static RESOURCE_METRICS: [(u32, Field); 3] = [
    (1, Field::One(&RESOURCE)),
    (2, Field::Many(size_of::<ScopeMetrics>(), &SCOPE_METRICS)),
    (3, Field::Text),
];
static SCOPE_METRICS: [(u32, Field); 3] = [
    (1, Field::One(&SCOPE)),
    (2, Field::Many(size_of::<Metric>(), &METRIC)),
    (3, Field::Text),
];
static METRIC: [(u32, Field); 9] = [
    (1, Field::Text),
    (2, Field::Text),
    (3, Field::Text),
    (12, Field::Many(size_of::<KeyValue>(), &KEY_VALUE)),
    (5, Field::One(&NUMBERS)),
    (7, Field::One(&NUMBERS)),
    (9, Field::One(&HISTOGRAMS)),
    (10, Field::One(&EXPONENTIALS)),
    (11, Field::One(&SUMMARIES)),
];
static NUMBERS: [(u32, Field); 1] = [(1, Field::Many(size_of::<NumberDataPoint>(), &NUMBER))];
static HISTOGRAMS: [(u32, Field); 1] =
    [(1, Field::Many(size_of::<HistogramDataPoint>(), &HISTOGRAM))];
static EXPONENTIALS: [(u32, Field); 1] = [(
    1,
    Field::Many(size_of::<ExponentialHistogramDataPoint>(), &EXPONENTIAL),
)];
static SUMMARIES: [(u32, Field); 1] = [(1, Field::Many(size_of::<SummaryDataPoint>(), &SUMMARY))];
static NUMBER: [(u32, Field); 2] = [
    (7, Field::Many(size_of::<KeyValue>(), &KEY_VALUE)),
    (5, Field::Many(size_of::<Exemplar>(), &EXEMPLAR)),
];
static HISTOGRAM: [(u32, Field); 4] = [
    (9, Field::Many(size_of::<KeyValue>(), &KEY_VALUE)),
    (6, Field::Numbers(8)),
    (7, Field::Numbers(8)),
    (8, Field::Many(size_of::<Exemplar>(), &EXEMPLAR)),
];
static EXPONENTIAL: [(u32, Field); 4] = [
    (1, Field::Many(size_of::<KeyValue>(), &KEY_VALUE)),
    (8, Field::One(&BUCKETS)),
    (9, Field::One(&BUCKETS)),
    (11, Field::Many(size_of::<Exemplar>(), &EXEMPLAR)),
];
static BUCKETS: [(u32, Field); 1] = [(2, Field::Numbers(1))];
static SUMMARY: [(u32, Field); 2] = [
    (7, Field::Many(size_of::<KeyValue>(), &KEY_VALUE)),
    (6, Field::Many(size_of::<ValueAtQuantile>(), &[])),
];
static EXEMPLAR: [(u32, Field); 3] = [
    (7, Field::Many(size_of::<KeyValue>(), &KEY_VALUE)),
    (4, Field::Text),
    (5, Field::Text),
];
