//! The heavy rows `limits` floods the writers with.

use super::{Rng, batch, log, web_batches};
use anyhow::{Result, anyhow};
use davy::{
    logs::{LogRecord, otlp::Encoding},
    time::{DAY_NS, now_ns},
    traces::{AttrValue, Batch, otlp},
};
use serde_json::json;

/// 64 texts of 8 KiB of words and ids, as long messages and long
/// attributes hold, made once so the floods are not slowed by making them.
pub struct Texts(Vec<String>);

const WORDS: [&str; 16] = [
    "order", "cart", "payment", "timeout", "retry", "user", "session", "query", "index", "cache",
    "miss", "upstream", "latency", "worker", "batch", "commit",
];

impl Texts {
    pub fn new(rng: &mut Rng) -> Self {
        let texts = (0..64)
            .map(|_| {
                let mut t = String::with_capacity(8_300);
                while t.len() < 8_192 {
                    if rng.below(4) == 0 {
                        t.push_str(&rng.hex(8));
                    } else {
                        t.push_str(rng.pick(&WORDS));
                    }
                    t.push(' ');
                }
                t
            })
            .collect();
        Self(texts)
    }

    /// `len` bytes of text, starting with an id of its own.
    fn take(&self, rng: &mut Rng, len: usize) -> String {
        let mut t = String::with_capacity(len + 8_192);
        t.push_str(&rng.hex(16));
        while t.len() < len {
            t.push(' ');
            let i = usize::try_from(rng.below(64)).unwrap_or(0);
            t.push_str(&self.0[i]);
        }
        t.truncate(len);
        t
    }
}

/// 100 spans as heavy as the limits let them be: 8 attributes of 7,900
/// bytes, just under the 64 KiB a span's attributes may weigh. Their ends
/// alternate between today and yesterday, the 2 days the writer keeps open.
pub fn heavy_spans(rng: &mut Rng, texts: &Texts) -> Batch {
    let now = now_ns();
    let mut spans = web_batches(rng, 100, 100)
        .pop()
        .map(|b| b.spans)
        .unwrap_or_default();
    for (i, span) in spans.iter_mut().enumerate() {
        span.end = now - i64::try_from(i % 2).unwrap_or(0) * DAY_NS;
        span.attributes = (0..8)
            .map(|k| (format!("attr.{k}"), AttrValue::Str(texts.take(rng, 7_900))))
            .collect();
    }
    batch(spans)
}

/// 100 logs of 60,000-byte messages, over today and the 2 days before,
/// the 3 days the log writer keeps open.
pub fn heavy_logs(rng: &mut Rng, texts: &Texts) -> Vec<LogRecord> {
    let now = now_ns();
    (0..100)
        .map(|i| {
            let message = texts.take(rng, 60_000);
            log(rng, now - (i % 3) * DAY_NS, message)
        })
        .collect()
}

/// One OTLP request of 10,000 segments under one resource of 8 attributes
/// of 7,900 bytes, ends alternating today and yesterday: the batch holds
/// the resource once, and each segment's document a copy of it.
pub fn shared_spans(rng: &mut Rng, texts: &Texts) -> Result<Batch> {
    let now = now_ns();
    let attributes: Vec<_> = (0..8)
        .map(|k| json!({"key": format!("attr.{k}"), "value": {"stringValue": texts.take(rng, 7_900)}}))
        .collect();
    let spans: Vec<_> = (0..10_000)
        .map(|i| {
            let end = now - (i % 2) * DAY_NS;
            json!({
                "traceId": rng.hex(32),
                "spanId": rng.hex(16),
                "name": "GET /cart",
                "kind": 2,
                "startTimeUnixNano": (end - 1_000_000).to_string(),
                "endTimeUnixNano": end.to_string(),
            })
        })
        .collect();
    let body = json!({"resourceSpans": [{
        "resource": {"attributes": attributes},
        "scopeSpans": [{"spans": spans}],
    }]});
    let body = serde_json::to_vec(&body)?;
    let price = otlp::price(&body, Encoding::Json).map_err(|e| anyhow!("{e:?}"))?;
    let mut batch = Batch::new();
    otlp::parse(&body, Encoding::Json, price, 1, &mut otlp::keep, &mut batch)
        .map_err(|e| anyhow!("{e:?}"))?;
    Ok(batch)
}
