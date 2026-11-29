//! An S3-compatible bucket cold log files move to, see "Object storage" in
//! docs/design.md. This module knows the store's address, its key and how
//! to talk to it; what moves there and when is the log writer's.

pub mod sigv4;
