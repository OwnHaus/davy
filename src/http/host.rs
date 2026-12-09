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

/// The hosts `/mcp` answers for: loopback and the host of the public
/// URL, a name also with one trailing dot. Its transport compares the
/// `Host` without stripping the dot, so both spellings are listed, and
/// `/mcp` takes the hosts the web UI guard takes.
pub fn mcp_hosts(public_url: &Url) -> Vec<String> {
    let public = public_host(public_url).unwrap_or_else(|| "localhost".to_owned());
    ["localhost", "127.0.0.1", "::1"]
        .map(str::to_owned)
        .into_iter()
        .chain([public])
        .flat_map(|h| {
            let dotted = (!h.contains(':')).then(|| format!("{h}."));
            [Some(h), dotted]
        })
        .flatten()
        .collect()
}

/// The origin of the public URL with its port, as `/mcp` allows it: the
/// host as the URL writes it, so an IPv6 literal keeps its brackets and
/// the browser's `Origin` matches, as the web UI guard compares it.
pub fn public_origin(url: &Url) -> String {
    format!(
        "{}://{}:{}",
        url.scheme(),
        url.host_str().unwrap_or("localhost"),
        url.port_or_known_default().unwrap_or(443)
    )
}

/// `host` lowercased, without the brackets of an IPv6 literal or one
/// trailing dot, `None` when nothing is left.
fn bare(host: &str) -> Option<String> {
    let host = host.trim_start_matches('[').trim_end_matches(']');
    let host = host.strip_suffix('.').unwrap_or(host);
    (!host.is_empty()).then(|| host.to_ascii_lowercase())
}
