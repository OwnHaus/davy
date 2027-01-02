//! Reading the body of one Sentry request on the blocking pool: decoded,
//! parsed into what [`super::accept`] queues, its metrics read and its
//! spans split off.

use super::{
    Failure, Parsed, body, body::Held, metrics, parse_sentry, scrubbed_records, traces,
    traces::Traces,
};
use crate::{quota::Limits, scrub::Policy, sourcemaps, usage};
use std::sync::Arc;

/// What reading the body of one Sentry request needs, on the blocking
/// pool.
pub(super) struct Reading {
    pub(super) project: i64,
    pub(super) legacy: bool,
    pub(super) limits: Limits,
    pub(super) maps: Arc<sourcemaps::Store>,
    pub(super) spans: Traces,
    pub(super) policy: Arc<Policy>,
    pub(super) usage: usage::Counter,
    pub(super) metrics: Option<metrics::Reader>,
}
impl Reading {
    /// Decodes and parses `bytes`, and splits off its spans.
    pub(super) fn read(
        self,
        bytes: Vec<u8>,
        encoding: &str,
        mut held: Held,
    ) -> Result<(Parsed, Held, Option<traces::EnvelopeSpans>), Failure> {
        let (project, legacy, policy) = (self.project, self.legacy, &self.policy);
        let body = body::decode(bytes, encoding, &mut held)?;
        // A transaction posted to `/store/` is spans.
        let transaction = legacy && traces::is_transaction(&body);
        let mut parsed = Ok(Parsed::new(None));
        if !transaction {
            let (limits, maps) = (&self.limits, &self.maps);
            parsed = parse_sentry(&body, project, legacy, limits, maps, &mut held, policy)
                .and_then(|mut parsed| {
                    scrubbed_records(&mut held, |m| policy.logs(&mut parsed.logs, m))?;
                    Ok(parsed)
                })
                .inspect_err(|f| {
                    if !legacy {
                        traces::refuse_envelope(&self.usage, project, &body, f);
                    }
                });
        }
        let parsed = match &self.metrics {
            Some(metrics) => metrics.read(&body, &mut held, parsed, (&self.limits, policy))?,
            None => parsed?,
        };
        let on = self.metrics.is_some();
        let split = (!legacy || transaction)
            .then(|| traces::split(&body, &self.spans, project, transaction, on, &self.limits))
            .flatten();
        let capacity = body.capacity();
        drop(body);
        held.release(capacity);
        let spans = split.map(|s| s.map_or_else(|refused| refused, |s| s.parse(policy)));
        Ok((parsed, held, spans))
    }
}
