//! Metrics: counters, gauges and histograms from Sentry `trace_metric`
//! items and OTLP exporters, folded into rows per series and minute. This
//! is the model every source builds through: [`Point`] and its [`Value`],
//! [`SeriesKey`] with the limits and the identity rule, and [`hist`] for
//! bucketed values. See "Metrics" in docs/design.md.

pub mod cap;
pub mod cap_store;
pub mod cli;
pub mod cold;
pub mod cumulative;
pub mod cut_only;
pub mod days;
mod held;
pub mod hist;
pub mod hours;
pub mod identity;
pub mod keys;
pub mod limits;
pub mod migration;
pub mod minutes;
pub mod names;
pub mod otlp;
pub mod point;
pub mod read;
pub mod retention;
pub mod row;
pub mod sentry;
mod series;
pub mod stats;
pub mod store;
pub mod view;
pub mod writer;

pub use limits::Invalid;
pub use point::{Bounds, Buckets, Exemplar, Point, Value};
pub use series::{
    AttrValue, Attrs, HashKey, Kind, SeriesKey, otlp_attributes, otlp_scrubbed, sentry_attributes,
    sentry_scrubbed,
};
