//! What `davy serve` keeps of each status page: the page, the JSON and
//! the feed, rendered once per change, each with a gzip copy and the
//! `ETag` of both, so a request reads memory and nothing else.

use super::{atom, html, json, json::Base, view::View};
use anyhow::Result;
use axum::body::Bytes;
use flate2::{Compression, write::GzEncoder};
use std::io::Write as _;

/// One body as it is served: the plain bytes and their gzip copy, each
/// with its strong `ETag`, 16 hex characters of the plain bytes' blake3,
/// `-gz` added for the copy.
#[derive(Clone, Debug)]
pub struct Body {
    pub plain: Bytes,
    pub gzip: Bytes,
    pub etag: String,
    pub etag_gz: String,
}

impl Body {
    pub fn new(plain: Vec<u8>) -> Result<Self> {
        let mut gz = GzEncoder::new(Vec::with_capacity(plain.len() / 4), Compression::default());
        gz.write_all(&plain)?;
        let gzip = gz.finish()?;
        let hex = blake3::hash(&plain).to_hex();
        let tag = &hex.as_str()[..16];
        Ok(Self {
            etag: format!("\"{tag}\""),
            etag_gz: format!("\"{tag}-gz\""),
            plain: Bytes::from(plain),
            gzip: Bytes::from(gzip),
        })
    }

    /// The bytes the body holds.
    pub fn bytes(&self) -> usize {
        self.plain.len() + self.gzip.len() + self.etag.len() + self.etag_gz.len()
    }
}

/// A page's three bodies, rendered from one view.
#[derive(Clone, Debug)]
pub struct Rendered {
    pub html: Body,
    pub json: Body,
    pub feed: Body,
}

impl Rendered {
    /// The bodies of view `v` with links under `base`.
    pub fn build(v: &View, base: &Base) -> Result<Self> {
        Ok(Self {
            html: Body::new(html::page(v, base)?.into_bytes())?,
            json: Body::new(json::render(v, base)?.into_bytes())?,
            feed: Body::new(atom::feed(v, base)?.into_bytes())?,
        })
    }

    /// The bytes the three bodies hold.
    pub fn bytes(&self) -> usize {
        self.html.bytes() + self.json.bytes() + self.feed.bytes()
    }
}

#[cfg(test)]
#[path = "cache_tests.rs"]
mod tests;
