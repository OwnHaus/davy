//! The client's address: the peer of the TCP connection, or, when that
//! peer is a proxy the operator named with `--trusted-proxy`, the address
//! the proxies recorded in `X-Forwarded-For`. [`client_addr`] is the one
//! place it is worked out; a middleware stores it in every request as a
//! [`ClientAddr`]. See "The client's address" in docs/design.md.

use axum::{
    extract::{ConnectInfo, FromRequestParts, Request, State},
    http::{HeaderMap, request::Parts},
    middleware::{self, Next},
    response::Response,
};
use ipnet::{IpNet, Ipv4Net, Ipv6Net};
use std::{
    convert::Infallible,
    fmt,
    net::{IpAddr, Ipv6Addr, SocketAddr},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};

/// The most `X-Forwarded-For` elements read, from the right. No real chain
/// of proxies is longer, and a longer one is not believed past it.
const MOST_HOPS: usize = 32;
/// IPv6 link-local addresses, `fe80::/10`.
const LINK_LOCAL: Ipv6Net = Ipv6Net::new_assert(Ipv6Addr::new(0xfe80, 0, 0, 0, 0, 0, 0, 0), 10);

/// `--trusted-proxy`: an address, such as `127.0.0.1`, or a network, such
/// as `10.0.0.0/8`. An IPv4-mapped IPv6 address or network is its IPv4
/// one, as peers are compared. Refused: a network that holds every
/// address, as it would let any sender name its own, and an IPv6
/// link-local one, as the same link-local address can be another machine
/// on another interface.
pub fn proxy(s: &str) -> Result<IpNet, String> {
    let net = match s.parse::<IpAddr>() {
        Ok(ip) => IpNet::from(ip),
        Err(_) => s.parse::<IpNet>().map_err(|_not_a_network| {
            format!("{s:?} is not an address or a network such as 10.0.0.0/8")
        })?,
    };
    let net = mapped(net);
    if net.prefix_len() == 0 {
        return Err(format!(
            "{s} trusts every address, so any sender could name its own: give the proxy's address or network"
        ));
    }
    if let IpNet::V6(v6) = net
        && (v6.contains(&LINK_LOCAL) || LINK_LOCAL.contains(&v6))
    {
        return Err(format!(
            "{s} is IPv6 link-local, which can be another machine on each interface: give the proxy's global or unique local address"
        ));
    }
    Ok(net.trunc())
}

/// `net` as IPv4 when it lies within the IPv4-mapped IPv6 addresses.
fn mapped(net: IpNet) -> IpNet {
    let IpNet::V6(v6) = net else {
        return net;
    };
    match (v6.addr().to_ipv4_mapped(), v6.prefix_len().checked_sub(96)) {
        (Some(v4), Some(len)) => Ipv4Net::new(v4, len).map_or(net, IpNet::V4),
        _ => net,
    }
}

/// The proxies whose `X-Forwarded-For` Davy believes. None by default.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TrustedProxies(Vec<IpNet>);

impl TrustedProxies {
    #[must_use]
    pub fn new(nets: Vec<IpNet>) -> Self {
        Self(nets)
    }

    fn trusts(&self, ip: IpAddr) -> bool {
        self.0.iter().any(|net| net.contains(&ip))
    }

    fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

/// The client's address, from the peer `peer` the connection came from
/// and the request's `headers`.
///
/// A peer Davy does not trust is the client, whatever its headers say.
/// From a trusted one, the `X-Forwarded-For` addresses are read from the
/// right, where each proxy appended the peer it saw, and the first one not
/// trusted is the client: everything left of it the client wrote itself.
/// When every address read is trusted, the leftmost is. Something that is
/// not an address ends the walk at the last trusted hop, as nothing left
/// of it can be told apart from what the client wrote.
#[must_use]
pub fn client_addr(peer: IpAddr, headers: &HeaderMap, trusted: &TrustedProxies) -> IpAddr {
    let mut client = peer.to_canonical();
    if !trusted.trusts(client) {
        return client;
    }
    // From the last line's last element, without collecting a header the
    // client may have made long. Each element is read as text on its own,
    // so bytes that are not text left of the proxies' elements, where the
    // client writes, do not hide them.
    let lines = headers.get_all("x-forwarded-for").iter().rev();
    let elements = lines.flat_map(|line| line.as_bytes().rsplit(|b| *b == b','));
    for element in elements.take(MOST_HOPS) {
        let Some(ip) = std::str::from_utf8(element).ok().and_then(address) else {
            return client;
        };
        client = ip;
        if !trusted.trusts(ip) {
            return ip;
        }
    }
    client
}

/// One `X-Forwarded-For` element: `1.2.3.4`, `1.2.3.4:5678`, `::1`,
/// `[::1]` or `[::1]:5678`, with IPv4-mapped IPv6 read as IPv4. The zone
/// of `[fe80::1%2]:5678` is dropped: a link-local address is never a
/// trusted proxy, see [`proxy`], so it can only end the walk as the
/// client.
fn address(element: &str) -> Option<IpAddr> {
    let element = element.trim();
    let ip = element
        .parse::<IpAddr>()
        .or_else(|_| element.parse::<SocketAddr>().map(|a| a.ip()))
        .or_else(|_| {
            let inner = element.strip_prefix('[').and_then(|e| e.strip_suffix(']'));
            inner
                .unwrap_or_default()
                .parse::<Ipv6Addr>()
                .map(IpAddr::V6)
        })
        .ok()?;
    Some(ip.to_canonical())
}

/// The client's address of a request, as [`client_addr`] found it. A
/// request that came in without a connection, as in a test, has none.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ClientAddr(pub Option<IpAddr>);

impl fmt::Display for ClientAddr {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.0 {
            Some(ip) => write!(f, "{ip}"),
            None => f.write_str("an unknown address"),
        }
    }
}

impl<S: Send + Sync> FromRequestParts<S> for ClientAddr {
    type Rejection = Infallible;

    fn from_request_parts(
        parts: &mut Parts,
        _: &S,
    ) -> impl Future<Output = Result<Self, Infallible>> + Send {
        let found = parts.extensions.get::<Self>().copied();
        std::future::ready(Ok(found.unwrap_or(Self(None))))
    }
}

struct Layer {
    trusted: TrustedProxies,
    /// Whether the hint to set `--trusted-proxy` was given this start.
    hinted: AtomicBool,
}

/// `routes` with the [`ClientAddr`] of each request stored in it.
pub fn layer(routes: axum::Router, trusted: TrustedProxies) -> axum::Router {
    let state = Arc::new(Layer {
        trusted,
        hinted: AtomicBool::new(false),
    });
    routes.layer(middleware::from_fn_with_state(state, store))
}

/// `routes` as the server serves them: with the peer of each connection,
/// which [`layer`] reads, and the [`ClientAddr`] it finds.
pub fn service(
    routes: axum::Router,
    trusted: TrustedProxies,
) -> axum::extract::connect_info::IntoMakeServiceWithConnectInfo<axum::Router, SocketAddr> {
    layer(routes, trusted).into_make_service_with_connect_info::<SocketAddr>()
}

async fn store(State(layer): State<Arc<Layer>>, mut req: Request, next: Next) -> Response {
    let peer = req
        .extensions()
        .get::<ConnectInfo<SocketAddr>>()
        .map(|ConnectInfo(addr)| addr.ip());
    let client = peer.map(|peer| {
        hint(&layer, peer, req.headers());
        client_addr(peer, req.headers(), &layer.trusted)
    });
    req.extensions_mut().insert(ClientAddr(client));
    next.run(req).await
}

/// Once per start, when a proxy on this host or a private network sends
/// `X-Forwarded-For` that Davy ignores, names the flag that would make it
/// believe it. Not for a public peer: anyone can send the header, and the
/// hint must not suggest trusting them. Nor for a peer [`proxy`] refuses,
/// such as an IPv6 link-local one, as the flag would not take it.
fn hint(layer: &Layer, peer: IpAddr, headers: &HeaderMap) {
    let peer = peer.to_canonical();
    if layer.trusted.trusts(peer)
        || !nearby(peer)
        || proxy(&peer.to_string()).is_err()
        || !headers.contains_key("x-forwarded-for")
        || layer.hinted.swap(true, Ordering::Relaxed)
    {
        return;
    }
    let how = if layer.trusted.is_empty() {
        "no proxy is trusted"
    } else {
        "it is not a trusted proxy"
    };
    crate::self_report::info(
        "serve",
        format_args!(
            "a request from {peer} carried X-Forwarded-For, which Davy ignores as {how}; if {peer} is your reverse proxy and nothing else reaches Davy from it, start davy serve with --trusted-proxy {peer}"
        ),
    );
}

/// A loopback, private or link-local address, where a reverse proxy runs.
fn nearby(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(ip) => ip.is_loopback() || ip.is_private() || ip.is_link_local(),
        IpAddr::V6(ip) => ip.is_loopback() || ip.is_unique_local() || ip.is_unicast_link_local(),
    }
}

#[cfg(test)]
#[path = "client_tests.rs"]
mod tests;
