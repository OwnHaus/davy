//! An S3-compatible bucket cold log files move to, see "Object storage" in
//! docs/design.md. This module knows the store's address, its key and how
//! to talk to it; what moves there and when is the log writer's.

mod body;
pub mod client;
pub mod error;
#[cfg(any(test, feature = "fake-store"))]
pub mod fake;
#[cfg(any(test, feature = "fake-store"))]
mod fake_ops;
mod list;
pub mod precondition;
pub mod sigv4;

use anyhow::{Context as _, bail, ensure};
use serde::{Deserialize, Serialize};

pub use client::Client;
pub use error::{Kind, StoreError};
pub use sigv4::Key;

/// The variable holding `ACCESS_KEY_ID:SECRET`; `_FILE` names a file.
pub const KEY_VAR: &str = "DAVY_COLD_STORE_KEY";
/// The file in the data directory the key is read from by default.
pub const KEY_FILE: &str = "cold-store-key";
const MAX_PREFIX: usize = 200;

/// How a request names the bucket.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, clap::ValueEnum)]
#[serde(rename_all = "lowercase")]
pub enum Style {
    /// `https://HOST/BUCKET/KEY`
    Path,
    /// `https://BUCKET.HOST/KEY`
    Virtual,
}

/// Where the store is. No secret: the key is apart.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Config {
    pub bucket: String,
    /// Empty, or parts joined by `/`, without a slash at either end.
    pub prefix: String,
    pub endpoint: url::Url,
    pub region: String,
    pub style: Style,
}

impl Config {
    /// The store of `--cold-store` and its companions, each checked.
    pub fn new(store: &str, endpoint: &str, region: &str, style: Style) -> anyhow::Result<Self> {
        let (bucket, prefix) = parse_store(store)?;
        Ok(Self {
            bucket,
            prefix,
            endpoint: parse_endpoint(endpoint)?,
            region: parse_region(region)?,
            style,
        })
    }

    /// `HOST[:PORT]` of the endpoint, as the `Host` header carries it.
    pub fn host(&self) -> String {
        let host = self.endpoint.host_str().unwrap_or_default();
        match self.endpoint.port() {
            Some(port) => format!("{host}:{port}"),
            None => host.to_owned(),
        }
    }

    /// `s3://BUCKET/PREFIX`, as the flag gives it.
    pub fn store(&self) -> String {
        if self.prefix.is_empty() {
            format!("s3://{}", self.bucket)
        } else {
            format!("s3://{}/{}", self.bucket, self.prefix)
        }
    }
}

/// The bucket and prefix of `s3://BUCKET/PREFIX`.
fn parse_store(store: &str) -> anyhow::Result<(String, String)> {
    let Some(rest) = store.strip_prefix("s3://") else {
        bail!("--cold-store takes s3://BUCKET/PREFIX, not {store:?}");
    };
    let (bucket, prefix, slash) = match rest.split_once('/') {
        Some((bucket, prefix)) => (bucket, prefix, true),
        None => (rest, "", false),
    };
    let bucket_ok = (3..=63).contains(&bucket.len())
        && bucket
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'.' || b == b'-');
    ensure!(
        bucket_ok,
        "the bucket {bucket:?} is not 3 to 63 lowercase letters, digits, dots and hyphens"
    );
    let prefix_ok = prefix.len() <= MAX_PREFIX
        && prefix
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-' | b'/'))
        && (!slash || prefix.split('/').all(|p| !matches!(p, "" | "." | "..")));
    ensure!(
        prefix_ok,
        "the prefix {prefix:?} is not up to {MAX_PREFIX} letters, digits, `.`, `_`, `-` and `/`, with no empty, `.` or `..` part and no slash at either end"
    );
    Ok((bucket.to_owned(), prefix.to_owned()))
}

/// The endpoint: `https://HOST[:PORT]`, or `http` to a loopback address.
fn parse_endpoint(text: &str) -> anyhow::Result<url::Url> {
    let url = url::Url::parse(text)
        .ok()
        .filter(|u| u.has_host() && u.username().is_empty() && u.password().is_none())
        .filter(|u| u.path() == "/" && u.query().is_none() && u.fragment().is_none());
    let Some(url) = url else {
        bail!("--cold-store-endpoint takes https://HOST[:PORT], with no path, user or query");
    };
    let loopback = match url.host() {
        Some(url::Host::Ipv4(ip)) => ip.is_loopback(),
        Some(url::Host::Ipv6(ip)) => ip.is_loopback(),
        Some(url::Host::Domain(d)) => d == "localhost",
        None => false,
    };
    match url.scheme() {
        "https" => Ok(url),
        "http" if loopback => Ok(url),
        "http" => bail!("--cold-store-endpoint needs https, plain http only to a loopback address"),
        other => bail!("--cold-store-endpoint takes https, not {other}"),
    }
}

fn parse_region(region: &str) -> anyhow::Result<String> {
    let ok = (1..=64).contains(&region.len())
        && region
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-');
    ensure!(
        ok,
        "--cold-store-region takes a name of letters, digits and hyphens"
    );
    Ok(region.to_owned())
}

/// The key from `DAVY_COLD_STORE_KEY` or its file, through `env`, which
/// sets the file's default. `None` when neither is set. An error never
/// holds the key.
pub fn key(env: impl Fn(&str) -> Option<String>) -> anyhow::Result<Option<Key>> {
    let Some(text) = crate::secret::read(KEY_VAR, env)? else {
        return Ok(None);
    };
    let (id, secret) = text
        .split_once(':')
        .filter(|(id, secret)| !id.is_empty() && !secret.is_empty())
        .with_context(|| format!("{KEY_VAR} holds ACCESS_KEY_ID:SECRET, with a colon between"))?;
    let printable = |s: &str| s.bytes().all(|b| b.is_ascii_graphic());
    ensure!(
        printable(id) && printable(secret),
        "{KEY_VAR} holds a space or a byte that is not printable ASCII"
    );
    Ok(Some(Key::new(id.to_owned(), secret.to_owned())))
}

#[cfg(test)]
#[path = "config_tests.rs"]
mod tests;
