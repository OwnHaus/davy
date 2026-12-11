//! What HTTP checks and alert deliveries share when they reach a URL a
//! user typed: the client, the addresses it may connect to, the redirects
//! it follows, and the error text that never holds the URL. TCP checks
//! connect through [`connect`] under the same reach.

mod connect;
pub(crate) use connect::{ConnectError, Tls, connect};

use anyhow::Context as _;
use reqwest::{
    ClientBuilder, Method, RequestBuilder, Url,
    dns::{Addrs, Name, Resolve, Resolving},
    redirect::Policy,
};
use rustls::{
    ClientConfig,
    client::{Resumption, danger::ServerCertVerifier},
    crypto::CryptoProvider,
    time_provider::{DefaultTimeProvider, TimeProvider},
};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::sync::Arc;
use url::Host;

/// Sent with every check and delivery.
pub const USER_AGENT: &str = concat!("Davy/", env!("CARGO_PKG_VERSION"));
pub(crate) const MAX_ERROR_CHARS: usize = 200;

/// IPv4 networks that are not public: those the IANA special-purpose
/// registry marks as not globally reachable, its deprecated 6to4 relay
/// anycast, multicast, and Azure's WireServer, which serves a VM its
/// configuration from a public address.
const NOT_PUBLIC_V4: [(Ipv4Addr, u8); 16] = [
    (Ipv4Addr::UNSPECIFIED, 8),
    (Ipv4Addr::new(10, 0, 0, 0), 8),
    (Ipv4Addr::new(100, 64, 0, 0), 10),
    (Ipv4Addr::new(127, 0, 0, 0), 8),
    (Ipv4Addr::new(168, 63, 129, 16), 32),
    (Ipv4Addr::new(169, 254, 0, 0), 16),
    (Ipv4Addr::new(172, 16, 0, 0), 12),
    (Ipv4Addr::new(192, 0, 0, 0), 24),
    (Ipv4Addr::new(192, 0, 2, 0), 24),
    (Ipv4Addr::new(192, 88, 99, 0), 24),
    (Ipv4Addr::new(192, 168, 0, 0), 16),
    (Ipv4Addr::new(198, 18, 0, 0), 15),
    (Ipv4Addr::new(198, 51, 100, 0), 24),
    (Ipv4Addr::new(203, 0, 113, 0), 24),
    (Ipv4Addr::new(224, 0, 0, 0), 4),
    (Ipv4Addr::new(240, 0, 0, 0), 4),
];
/// Every public IPv6 address is in here, apart from those that carry an
/// IPv4 address.
const GLOBAL_UNICAST: (Ipv6Addr, u8) = (Ipv6Addr::new(0x2000, 0, 0, 0, 0, 0, 0, 0), 3);
/// The parts of `GLOBAL_UNICAST` that are not public.
const NOT_PUBLIC_V6: [(Ipv6Addr, u8); 4] = [
    (Ipv6Addr::new(0x2001, 0, 0, 0, 0, 0, 0, 0), 23),
    (Ipv6Addr::new(0x2001, 0xdb8, 0, 0, 0, 0, 0, 0), 32),
    (Ipv6Addr::new(0x3fff, 0, 0, 0, 0, 0, 0, 0), 20),
    (Ipv6Addr::new(0x5f00, 0, 0, 0, 0, 0, 0, 0), 16),
];
const MAPPED: (Ipv6Addr, u8) = (Ipv6Addr::new(0, 0, 0, 0, 0, 0xffff, 0, 0), 96);
const NAT64: (Ipv6Addr, u8) = (Ipv6Addr::new(0x64, 0xff9b, 0, 0, 0, 0, 0, 0), 96);
const SIX_TO_FOUR: (Ipv6Addr, u8) = (Ipv6Addr::new(0x2002, 0, 0, 0, 0, 0, 0, 0), 16);

/// The addresses a check or delivery may connect to, set with `davy serve
/// --reach`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, clap::ValueEnum)]
pub enum Reach {
    /// Any address, so checks and channels can watch this host and its
    /// network.
    Any,
    /// Public addresses that are not this host's own, so those who add
    /// checks and channels cannot reach its loopback, its private networks
    /// or a service on one of its own public addresses. Other machines with
    /// public addresses behind the same firewall stay reachable.
    Public,
}

impl Reach {
    /// Whether this lets a connection go to `ip`, with `host` the addresses
    /// of this host's interfaces.
    #[must_use]
    pub(crate) fn allows(self, ip: IpAddr, host: &[IpAddr]) -> bool {
        self == Self::Any || (is_public(ip) && !on_host(ip, host))
    }

    /// False when `url`'s host is an address this refuses now. A host name
    /// is checked when it resolves.
    fn allows_url(self, url: &Url) -> bool {
        let ip = match url.host() {
            Some(Host::Ipv4(ip)) => IpAddr::V4(ip),
            Some(Host::Ipv6(ip)) => IpAddr::V6(ip),
            Some(Host::Domain(_)) | None => return true,
        };
        self.allows_now(ip)
    }

    /// Whether this lets a connection go to `ip` now. With `Public` it
    /// reads the addresses of this host, and refuses when it cannot.
    fn allows_now(self, ip: IpAddr) -> bool {
        self == Self::Any || host_now().is_some_and(|host| self.allows(ip, &host))
    }

    /// True when this refuses `url` without asking DNS, with `host` the
    /// addresses of this host's interfaces: its host is an address this
    /// refuses, or with `Public` `localhost` or a name under it, which
    /// RFC 6761 keeps on loopback. A URL that does not parse is not
    /// refused here.
    #[must_use]
    pub fn refuses(self, url: &str, host: &[IpAddr]) -> bool {
        let Ok(url) = Url::parse(url) else {
            return false;
        };
        match url.host() {
            Some(Host::Domain(name)) => self == Self::Public && is_localhost(name),
            Some(Host::Ipv4(ip)) => !self.allows(IpAddr::V4(ip), host),
            Some(Host::Ipv6(ip)) => !self.allows(IpAddr::V6(ip), host),
            None => false,
        }
    }

    /// Whether a DNS check may send its query to `resolver` now: any
    /// resolver with `Any`, and with `Public` an address this allows, on
    /// port 53 so a query cannot reach another service. With `Public` it
    /// reads the addresses of this host, and refuses when it cannot.
    pub(crate) fn allows_resolver(self, resolver: SocketAddr) -> bool {
        self == Self::Any
            || (resolver.port() == crate::monitor::dns::DNS_PORT && self.allows_now(resolver.ip()))
    }

    /// True when this refuses a DNS check that asks `resolver`, with
    /// `host` the addresses of this host's interfaces, as
    /// [`Self::allows_resolver`] judges it.
    #[must_use]
    pub fn refuses_resolver(self, resolver: SocketAddr, host: &[IpAddr]) -> bool {
        self == Self::Public
            && (resolver.port() != crate::monitor::dns::DNS_PORT
                || !self.allows(resolver.ip(), host))
    }

    /// True when this refuses a TCP check of `target` without asking DNS,
    /// as [`Self::refuses`] does for a URL.
    #[must_use]
    pub fn refuses_host(self, target: &crate::monitor::name::Host, host: &[IpAddr]) -> bool {
        match target {
            crate::monitor::name::Host::Name(name) => {
                self == Self::Public && is_localhost(name.as_str())
            }
            crate::monitor::name::Host::Ip(ip) => !self.allows(*ip, host),
        }
    }
}

/// Whether `name` is `localhost` or a name under it, which RFC 6761 keeps
/// on loopback, with or without a trailing dot.
fn is_localhost(name: &str) -> bool {
    let name = name.trim_end_matches('.');
    name == "localhost" || name.ends_with(".localhost")
}

fn is_public(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(ip) => is_public_v4(ip),
        IpAddr::V6(ip) => match carried_v4(ip) {
            Some(v4) => is_public_v4(v4),
            None => in_v6(ip, GLOBAL_UNICAST) && !NOT_PUBLIC_V6.iter().any(|&n| in_v6(ip, n)),
        },
    }
}

fn is_public_v4(ip: Ipv4Addr) -> bool {
    !NOT_PUBLIC_V4.iter().any(|&(net, len)| {
        let mask = u32::MAX.checked_shl(32 - u32::from(len)).unwrap_or(0);
        ip.to_bits() & mask == net.to_bits()
    })
}

fn in_v6(ip: Ipv6Addr, (net, len): (Ipv6Addr, u8)) -> bool {
    let mask = u128::MAX.checked_shl(128 - u32::from(len)).unwrap_or(0);
    ip.to_bits() & mask == net.to_bits()
}

/// Whether `ip`, or the IPv4 address it carries, is one of `host`.
fn on_host(ip: IpAddr, host: &[IpAddr]) -> bool {
    let carried = match ip {
        IpAddr::V4(_) => None,
        IpAddr::V6(v6) => carried_v4(v6).map(IpAddr::V4),
    };
    host.contains(&ip) || carried.is_some_and(|v4| host.contains(&v4))
}

/// The addresses of this host's interfaces, IPv4 and IPv6, as the
/// operating system lists them now.
#[cfg(unix)]
pub fn host_addrs() -> std::io::Result<Vec<IpAddr>> {
    Ok(nix::ifaddrs::getifaddrs()?
        .filter_map(|interface| {
            let address = interface.address?;
            address
                .as_sockaddr_in()
                .map(|v4| IpAddr::V4(v4.ip()))
                .or_else(|| address.as_sockaddr_in6().map(|v6| IpAddr::V6(v6.ip())))
        })
        .collect())
}

/// The addresses of this host's interfaces, which only Unix reads.
#[cfg(not(unix))]
pub fn host_addrs() -> std::io::Result<Vec<IpAddr>> {
    Err(std::io::Error::new(
        std::io::ErrorKind::Unsupported,
        "the addresses of this host are read on Unix only",
    ))
}

/// The addresses of this host's interfaces now. `None` after a warning
/// when they cannot be read, so the caller refuses rather than guesses.
fn host_now() -> Option<Vec<IpAddr>> {
    host_addrs()
        .inspect_err(|e| {
            crate::self_report::warn(
                "net",
                format_args!(
                    "refused a check or delivery, as the addresses of this host were not read: {e}"
                ),
            );
        })
        .ok()
}

/// The IPv4 address an IPv4-mapped, NAT64 or 6to4 address reaches.
fn carried_v4(ip: Ipv6Addr) -> Option<Ipv4Addr> {
    let o = ip.octets();
    if in_v6(ip, MAPPED) || in_v6(ip, NAT64) {
        Some(Ipv4Addr::new(o[12], o[13], o[14], o[15]))
    } else if in_v6(ip, SIX_TO_FOUR) {
        Some(Ipv4Addr::new(o[2], o[3], o[4], o[5]))
    } else {
        None
    }
}

/// The error of a request to an address `Reach::Public` refuses.
#[derive(Debug)]
pub struct NotPublic;

impl std::fmt::Display for NotPublic {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("address is not public")
    }
}

impl std::error::Error for NotPublic {}

/// The error of a redirect to another origin, from a client that follows
/// only within the origin of its first request.
#[derive(Debug)]
pub struct OtherOrigin;

impl std::fmt::Display for OtherOrigin {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("redirect to another origin")
    }
}

impl std::error::Error for OtherOrigin {}

/// The error of a redirect to a URL that is not `https`, from a client
/// that follows only `https`.
#[derive(Debug)]
pub struct NotHttps;

impl std::fmt::Display for NotHttps {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("redirected to a URL that is not https")
    }
}

impl std::error::Error for NotHttps {}

/// Which redirects a client follows, fixed when it is built.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Follow {
    /// Up to this many, to any origin. With 0, a redirect is the answer.
    Any(usize),
    /// Up to this many, each within the origin of the first request, the
    /// same scheme, host and port.
    Origin(usize),
    /// Up to this many, each to an `https` URL, so no hop goes out in
    /// plain text.
    Https(usize),
}

/// Resolves a name to the addresses `Reach::Public` allows. The connection
/// goes to what this returns, so a second DNS answer cannot swap in another
/// address.
struct PublicOnly;

impl Resolve for PublicOnly {
    fn resolve(&self, name: Name) -> Resolving {
        Box::pin(async move {
            // A failed lookup reads as a name without a public address, so
            // the outcome does not tell a name that only an internal
            // resolver knows from one that does not exist.
            let Ok(answer) = tokio::net::lookup_host((name.as_str(), 0)).await else {
                return Err(NotPublic.into());
            };
            let host = host_now().ok_or(NotPublic)?;
            Ok(Box::new(reachable(answer, &host)?.into_iter()) as Addrs)
        })
    }
}

/// The addresses of a DNS `answer` that `Reach::Public` allows, with `host`
/// the addresses of this host's interfaces. `NotPublic` when none is left.
pub(crate) fn reachable(
    answer: impl IntoIterator<Item = SocketAddr>,
    host: &[IpAddr],
) -> Result<Vec<SocketAddr>, NotPublic> {
    let kept: Vec<SocketAddr> = answer
        .into_iter()
        .filter(|addr| Reach::Public.allows(addr.ip(), host))
        .collect();
    if kept.is_empty() {
        Err(NotPublic)
    } else {
        Ok(kept)
    }
}

/// The HTTP client of checks and deliveries, with the reach it enforces.
#[derive(Clone, Debug)]
pub struct Client {
    http: reqwest::Client,
    reach: Reach,
}

impl Client {
    /// Follows up to `redirects` redirects. With 0, a redirect is the answer.
    /// With `Reach::Public`, fails when the addresses of this host cannot be
    /// read.
    pub fn new(reach: Reach, redirects: usize) -> anyhow::Result<Self> {
        Self::build(reach, Follow::Any(redirects), |builder| builder)
    }

    /// Like `new`, and a redirect to another origin fails with
    /// [`OtherOrigin`], so headers that carry a credential stay on the
    /// origin they were set for.
    pub fn within_origin(reach: Reach, redirects: usize) -> anyhow::Result<Self> {
        Self::build(reach, Follow::Origin(redirects), |builder| builder)
    }

    /// Like `new`, and a redirect to a URL that is not `https` fails with
    /// [`NotHttps`] before it is followed.
    pub fn https_only(reach: Reach, redirects: usize) -> anyhow::Result<Self> {
        Self::build(reach, Follow::Https(redirects), |builder| builder)
    }

    /// Like `new`, and never through a proxy the environment names.
    pub fn without_proxy(reach: Reach, redirects: usize) -> anyhow::Result<Self> {
        Self::build(reach, Follow::Any(redirects), ClientBuilder::no_proxy)
    }

    /// Like `new` or `within_origin`, with `name` resolving to `addr`
    /// without the reach check, so a test can stand in a public host for a
    /// local server.
    #[cfg(test)]
    pub(crate) fn resolving(
        reach: Reach,
        follow: Follow,
        name: &str,
        addr: SocketAddr,
    ) -> anyhow::Result<Self> {
        Self::build(reach, follow, |builder| builder.resolve(name, addr))
    }

    /// Like `resolving`, with each of `names` resolving to loopback at the
    /// port of its URL, and the TLS setup of [`tls`] with `verifier` and
    /// `time` in place of the platform's, so a test can trust its own root
    /// at a time it sets.
    #[cfg(test)]
    pub(crate) fn with_tls(
        reach: Reach,
        follow: Follow,
        names: &[&str],
        verifier: Arc<dyn ServerCertVerifier>,
        time: Arc<dyn TimeProvider>,
    ) -> anyhow::Result<Self> {
        let tls = tls(verifier, time)?;
        Self::build(reach, follow, |mut builder| {
            for name in names {
                builder = builder.resolve(name, SocketAddr::from((Ipv4Addr::LOCALHOST, 0)));
            }
            builder.use_preconfigured_tls(tls)
        })
    }

    /// Like `new`, through the proxy at `proxy` as a caller's own setting,
    /// so a test can show that it does not undo the reach.
    #[cfg(test)]
    pub(crate) fn proxied(reach: Reach, proxy: &str) -> anyhow::Result<Self> {
        let proxy = reqwest::Proxy::all(proxy)?;
        Self::build(reach, Follow::Any(0), |builder| builder.proxy(proxy))
    }

    fn build(
        reach: Reach,
        follow: Follow,
        extra: impl FnOnce(ClientBuilder) -> ClientBuilder,
    ) -> anyhow::Result<Self> {
        if reach == Reach::Public {
            host_addrs().context("--reach public needs the addresses of this host")?;
        }
        let builder = reqwest::Client::builder()
            .use_preconfigured_tls(tls(platform_verifier()?, Arc::new(DefaultTimeProvider))?)
            .user_agent(USER_AGENT)
            // A redirect target must not learn the URL it came from, which
            // can hold a token.
            .referer(false)
            // A pooled connection can be closed by the server just as a
            // request goes out on it, which fails a check of a service that
            // is up. A fresh connection also times what a new visitor sees.
            .pool_max_idle_per_host(0)
            // A check reads the certificate its answer came over.
            .tls_info(true);
        // After `extra`, so a caller cannot undo what keeps the reach.
        let mut builder = extra(builder).redirect(policy(reach, follow));
        if reach == Reach::Public {
            // A proxy would resolve the name itself, past the check.
            builder = builder.dns_resolver(PublicOnly).no_proxy();
        }
        Ok(Self {
            http: builder.build()?,
            reach,
        })
    }

    /// A request to `url`, refused at once when its host is an address the
    /// reach refuses.
    pub fn request(&self, method: Method, url: &str) -> Result<RequestBuilder, NotPublic> {
        match Url::parse(url) {
            Ok(parsed) if !self.reach.allows_url(&parsed) => Err(NotPublic),
            _ => Ok(self.http.request(method, url)),
        }
    }
}

/// The crypto of every client: the process default when one is installed,
/// and aws-lc-rs otherwise, as reqwest picks it.
fn crypto() -> Arc<CryptoProvider> {
    CryptoProvider::get_default()
        .cloned()
        .unwrap_or_else(|| Arc::new(rustls::crypto::aws_lc_rs::default_provider()))
}

/// The platform's verifier with the platform's roots, as reqwest builds it.
fn platform_verifier() -> anyhow::Result<Arc<dyn ServerCertVerifier>> {
    let verifier = rustls_platform_verifier::Verifier::new(crypto())
        .map_err(|e| anyhow::anyhow!("the platform's TLS verifier: {e}"))?;
    Ok(Arc::new(verifier))
}

/// The TLS setup of every client, as reqwest builds its own: TLS 1.2 and
/// 1.3, `verifier`, no client certificate, SNI and ALPN `http/1.1`. Unlike
/// reqwest's it never resumes a session, as a resumed handshake verifies
/// nothing and carries the certificate of the first one, so a check would
/// keep reading the dates of a certificate the server has replaced and
/// pass on one that has expired since.
fn tls(
    verifier: Arc<dyn ServerCertVerifier>,
    time: Arc<dyn TimeProvider>,
) -> anyhow::Result<ClientConfig> {
    let mut config = ClientConfig::builder_with_details(crypto(), time)
        .with_protocol_versions(rustls::ALL_VERSIONS)
        .map_err(|e| anyhow::anyhow!("TLS versions: {e}"))?
        .dangerous()
        .with_custom_certificate_verifier(verifier)
        .with_no_client_auth();
    config.alpn_protocols = vec![b"http/1.1".to_vec()];
    config.resumption = Resumption::disabled();
    Ok(config)
}

/// Follows redirects as `follow` says, each to an address `reach` allows.
/// The reach holds on every hop, also within the origin.
fn policy(reach: Reach, follow: Follow) -> Policy {
    let (redirects, origin_only, https_only) = match follow {
        Follow::Any(n) => (n, false, false),
        Follow::Origin(n) => (n, true, false),
        Follow::Https(n) => (n, false, true),
    };
    if redirects == 0 {
        return Policy::none();
    }
    let limited = Policy::limited(redirects);
    Policy::custom(move |attempt| {
        // The first of `previous` is the URL of the first request.
        let elsewhere = || {
            attempt
                .previous()
                .first()
                .is_none_or(|first| first.origin() != attempt.url().origin())
        };
        if !reach.allows_url(attempt.url()) {
            attempt.error(NotPublic)
        } else if origin_only && elsewhere() {
            attempt.error(OtherOrigin)
        } else if https_only && attempt.url().scheme() != "https" {
            attempt.error(NotHttps)
        } else {
            limited.redirect(attempt)
        }
    })
}

/// `e` and its sources. An `io::Error` hides the error it wraps from
/// `source()`, so the walk takes the innermost wrapped error in its place,
/// whose text is the same, as TLS errors come wrapped twice.
fn causes(e: &reqwest::Error) -> impl Iterator<Item = &(dyn std::error::Error + 'static)> {
    std::iter::successors(Some(e as &(dyn std::error::Error + 'static)), |e| {
        let mut source = e.source()?;
        while let Some(wrapped) = source
            .downcast_ref::<std::io::Error>()
            .and_then(std::io::Error::get_ref)
        {
            source = wrapped;
        }
        Some(source)
    })
}

/// The TLS error that failed the request, such as a certificate the
/// verifier refused.
#[must_use]
pub fn tls_error(e: &reqwest::Error) -> Option<&rustls::Error> {
    causes(e).find_map(<dyn std::error::Error>::downcast_ref::<rustls::Error>)
}

/// True when the reach refused an address on the way, in DNS or on a
/// redirect.
#[must_use]
pub fn not_public(e: &reqwest::Error) -> bool {
    causes(e).any(<dyn std::error::Error>::is::<NotPublic>)
}

/// True when a client built `within_origin` refused a redirect to another
/// origin.
#[must_use]
pub fn other_origin(e: &reqwest::Error) -> bool {
    causes(e).any(<dyn std::error::Error>::is::<OtherOrigin>)
}

/// True when a client built `https_only` refused a redirect to a URL that
/// is not `https`.
#[must_use]
pub fn not_https(e: &reqwest::Error) -> bool {
    causes(e).any(<dyn std::error::Error>::is::<NotHttps>)
}

/// Why a request failed, with its causes, cut to 200 characters. It never
/// holds the URL, because a delivery URL is a credential.
#[must_use]
pub fn error_text(e: reqwest::Error) -> String {
    causes(&e.without_url())
        .map(ToString::to_string)
        .collect::<Vec<_>>()
        .join(": ")
        .chars()
        .take(MAX_ERROR_CHARS)
        .collect()
}
