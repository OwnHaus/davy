//! The host a request names and the host of the public URL, by one rule,
//! so the web UI guard and the status pages compare like with like.

use axum::http::header;
use url::Url;

/// The host a request names, for the web UI guard and the status pages:
/// the URI's authority, else the one `Host` header, by [`bare`]. `None`
/// for two `Host` headers or one that does not parse. `X-Forwarded-Host`
/// and `Forwarded` are not read.
pub fn request_host<B>(req: &axum::http::Request<B>) -> Option<String> {
    let mut hosts = req.headers().get_all(header::HOST).iter();
    let (host, None) = (hosts.next(), hosts.next()) else {
        return None;
    };
    let named = match req.uri().authority() {
        Some(authority) => authority.host().to_owned(),
        None => host?
            .to_str()
            .ok()?
            .parse::<axum::http::uri::Authority>()
            .ok()?
            .host()
            .to_owned(),
    };
    bare(&named)
}

/// The host of the public URL by the rule of [`request_host`], so a
/// public URL written with a trailing dot still names the host requests
/// arrive for. `None` for a URL without a host.
pub fn public_host(url: &Url) -> Option<String> {
    bare(url.host_str()?)
}

/// `host` lowercased, without the brackets of an IPv6 literal or one
/// trailing dot, `None` when nothing is left.
fn bare(host: &str) -> Option<String> {
    let host = host.trim_start_matches('[').trim_end_matches(']');
    let host = host.strip_suffix('.').unwrap_or(host);
    (!host.is_empty()).then(|| host.to_ascii_lowercase())
}
