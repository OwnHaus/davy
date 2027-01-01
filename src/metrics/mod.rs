//! Metrics: counters, gauges and histograms from Sentry `trace_metric`
//! items and OTLP exporters, folded into rows per series and minute. This
//! is the model every source builds through: [`Point`] and its [`Value`],
//! [`SeriesKey`] with the limits and the identity rule, and [`hist`] for
//! bucketed values. See "Metrics" in docs/design.md.

pub mod cumulative;
pub mod hist;
pub mod identity;
pub mod keys;
pub mod limits;
pub mod otlp;
mod point;
pub mod sentry;
mod series;

pub use limits::Invalid;
pub use point::{Bounds, Buckets, Exemplar, Point, Value};
pub use series::{AttrValue, Attrs, HashKey, Kind, SeriesKey, otlp_attributes, sentry_attributes};
