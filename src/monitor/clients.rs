//! What checks connect with: an HTTP client per redirect policy, as a
//! client fixes its policy when it is built, the connector of TCP checks
//! and the resolver of DNS checks, all under one reach.

use super::{
    dns_check::Resolver,
    http::{HttpTarget, Redirects},
    tcp::Connector,
};
use crate::net;

const MAX_REDIRECTS: usize = 5;

/// The clients of checks.
#[derive(Clone, Debug)]
pub struct Clients {
    follow: net::Client,
    origin: net::Client,
    none: net::Client,
    pub(super) tcp: Connector,
    pub(super) dns: Resolver,
}

impl Clients {
    /// One that follows up to 5 redirects, one that follows up to 5 within
    /// the origin, one that follows none, the TCP connector and the DNS
    /// resolver, each under `reach`.
    pub fn new(reach: net::Reach) -> anyhow::Result<Self> {
        Ok(Self {
            follow: net::Client::new(reach, MAX_REDIRECTS)?,
            origin: net::Client::within_origin(reach, MAX_REDIRECTS)?,
            none: net::Client::new(reach, 0)?,
            tcp: Connector::new(reach)?,
            dns: Resolver::new(reach),
        })
    }

    /// Like `new`, with `name` resolving to `addr` past the reach for HTTP
    /// checks, so a test can stand in a public host for a local server.
    #[cfg(test)]
    pub(crate) fn resolving(
        reach: net::Reach,
        name: &str,
        addr: std::net::SocketAddr,
    ) -> anyhow::Result<Self> {
        use net::Follow;
        Ok(Self {
            follow: net::Client::resolving(reach, Follow::Any(MAX_REDIRECTS), name, addr)?,
            origin: net::Client::resolving(reach, Follow::Origin(MAX_REDIRECTS), name, addr)?,
            none: net::Client::resolving(reach, Follow::Any(0), name, addr)?,
            tcp: Connector::new(reach)?,
            dns: Resolver::new(reach),
        })
    }

    /// Like `resolving` under `Reach::Any`, with each of `names` on
    /// loopback, and `verifier` and `time` in the TLS setup of HTTP and TCP
    /// checks, so a test can trust its own root at a time it sets.
    #[cfg(test)]
    pub(crate) fn with_tls(
        names: &[&str],
        verifier: &std::sync::Arc<dyn rustls::client::danger::ServerCertVerifier>,
        time: &std::sync::Arc<dyn rustls::time_provider::TimeProvider>,
    ) -> anyhow::Result<Self> {
        use net::{Follow, Reach};
        use std::sync::Arc;
        let client = |follow| {
            net::Client::with_tls(Reach::Any, follow, names, verifier.clone(), time.clone())
        };
        Ok(Self {
            follow: client(Follow::Any(MAX_REDIRECTS))?,
            origin: client(Follow::Origin(MAX_REDIRECTS))?,
            none: client(Follow::Any(0))?,
            tcp: Connector::with_tls(Reach::Any, Arc::clone(verifier), Arc::clone(time))?,
            dns: Resolver::new(Reach::Any),
        })
    }

    /// The client of the redirects `t` follows.
    pub(super) fn of(&self, t: &HttpTarget) -> &net::Client {
        match t.follows() {
            Redirects::All => &self.follow,
            Redirects::SameOrigin => &self.origin,
            Redirects::None => &self.none,
        }
    }
}
