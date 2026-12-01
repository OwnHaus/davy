use super::*;
use axum::{
    body::{Body, to_bytes},
    http::HeaderValue,
    routing::get,
};
use tower::ServiceExt;

fn trusted(nets: &[&str]) -> TrustedProxies {
    TrustedProxies::new(nets.iter().map(|n| proxy(n).unwrap()).collect())
}

fn xff(lines: &[&str]) -> HeaderMap {
    let mut headers = HeaderMap::new();
    for line in lines {
        headers.append("x-forwarded-for", HeaderValue::from_str(line).unwrap());
    }
    headers
}

fn ip(s: &str) -> IpAddr {
    s.parse().unwrap()
}

/// The client of a request from `peer` with these `X-Forwarded-For` lines.
fn client(peer: &str, lines: &[&str], nets: &[&str]) -> String {
    client_addr(ip(peer), &xff(lines), &trusted(nets)).to_string()
}

#[test]
fn a_peer_not_trusted_is_the_client_whatever_it_sends() {
    assert_eq!(client("203.0.113.9", &["1.2.3.4"], &[]), "203.0.113.9");
    assert_eq!(
        client("203.0.113.9", &["1.2.3.4"], &["127.0.0.1"]),
        "203.0.113.9"
    );
    // A spoofer next to the proxy's network, but outside it.
    assert_eq!(
        client("10.0.1.1", &["1.2.3.4"], &["10.0.0.0/24"]),
        "10.0.1.1"
    );
}

#[test]
fn behind_a_trusted_proxy_the_rightmost_untrusted_address_is_the_client() {
    let proxy = ["127.0.0.1"];
    assert_eq!(client("127.0.0.1", &["1.2.3.4"], &proxy), "1.2.3.4");
    assert_eq!(client("127.0.0.1", &[], &proxy), "127.0.0.1");
    // What the client wrote itself stays left of what the proxy appended.
    assert_eq!(
        client("127.0.0.1", &["6.6.6.6, 1.2.3.4"], &proxy),
        "1.2.3.4"
    );
    assert_eq!(
        client("127.0.0.1", &["6.6.6.6", "1.2.3.4"], &proxy),
        "1.2.3.4"
    );
    // A chain: a CDN's address, then the load balancer's, both trusted.
    let chain = ["127.0.0.1", "10.0.0.0/8"];
    assert_eq!(
        client("127.0.0.1", &["6.6.6.6, 1.2.3.4, 10.0.0.2"], &chain),
        "1.2.3.4"
    );
    // The client cannot pass for a proxy by writing trusted addresses.
    assert_eq!(
        client("127.0.0.1", &["10.0.0.9, 1.2.3.4"], &chain),
        "1.2.3.4"
    );
}

#[test]
fn when_every_address_is_trusted_the_leftmost_is_the_client() {
    let chain = ["127.0.0.1", "10.0.0.0/8"];
    assert_eq!(
        client("127.0.0.1", &["10.0.0.3, 10.0.0.2"], &chain),
        "10.0.0.3"
    );
}

#[test]
fn something_that_is_not_an_address_ends_the_walk_at_the_last_trusted_hop() {
    let chain = ["127.0.0.1", "10.0.0.0/8"];
    for garbage in [
        "unknown",
        "_hidden",
        "",
        "1.2.3",
        "1.2.3.4.5",
        "example.com",
    ] {
        assert_eq!(
            client("127.0.0.1", &[&format!("6.6.6.6, {garbage}")], &chain),
            "127.0.0.1",
            "{garbage:?}"
        );
        let line = format!("6.6.6.6, {garbage}, 10.0.0.2");
        assert_eq!(client("127.0.0.1", &[&line], &chain), "10.0.0.2");
    }
    let mut headers = xff(&["6.6.6.6"]);
    let latin1 = HeaderValue::from_bytes(b"1.2.3.4\xff").unwrap();
    headers.append("x-forwarded-for", latin1);
    let found = client_addr(ip("127.0.0.1"), &headers, &trusted(&chain));
    assert_eq!(found, ip("127.0.0.1"));
    // Bytes that are not text where the client writes, on the line the
    // proxy appended to, do not hide the address the proxy wrote.
    let line = HeaderValue::from_bytes(b"\xff6.6.6.6, 1.2.3.4, 10.0.0.2").unwrap();
    let mut headers = HeaderMap::new();
    headers.append("x-forwarded-for", line);
    let found = client_addr(ip("127.0.0.1"), &headers, &trusted(&chain));
    assert_eq!(found, ip("1.2.3.4"));
}

#[test]
fn ports_brackets_and_mapped_addresses_are_read() {
    let proxy = ["127.0.0.1"];
    for (element, found) in [
        ("1.2.3.4:5678", "1.2.3.4"),
        (" 1.2.3.4 ", "1.2.3.4"),
        ("2001:db8::1", "2001:db8::1"),
        ("[2001:db8::1]", "2001:db8::1"),
        ("[2001:db8::1]:443", "2001:db8::1"),
        ("::ffff:1.2.3.4", "1.2.3.4"),
        ("[::ffff:1.2.3.4]:80", "1.2.3.4"),
        // A zone is dropped; a link-local address is never trusted.
        ("[fe80::1%2]:443", "fe80::1"),
    ] {
        assert_eq!(client("127.0.0.1", &[element], &proxy), found, "{element}");
    }
    // A dual-stack socket gives the proxy's address as IPv4-mapped IPv6.
    assert_eq!(client("::ffff:127.0.0.1", &["1.2.3.4"], &proxy), "1.2.3.4");
    assert_eq!(client("::ffff:203.0.113.9", &[], &[]), "203.0.113.9");
    // A mapped address in the trusted set is the IPv4 one.
    assert_eq!(
        client("127.0.0.1", &["1.2.3.4"], &["::ffff:127.0.0.1"]),
        "1.2.3.4"
    );
}

#[test]
fn a_chain_longer_than_32_is_not_believed_past_it() {
    let chain = ["127.0.0.1", "10.0.0.0/8"];
    let hops = vec!["10.0.0.1"; MOST_HOPS].join(", ");
    assert_eq!(
        client("127.0.0.1", &[&format!("1.2.3.4, {hops}")], &chain),
        "10.0.0.1"
    );
    let fewer = vec!["10.0.0.1"; MOST_HOPS - 1].join(", ");
    assert_eq!(
        client("127.0.0.1", &[&format!("1.2.3.4, {fewer}")], &chain),
        "1.2.3.4"
    );
}

#[test]
fn a_trusted_proxy_is_an_address_or_a_network_but_not_everyone() {
    assert_eq!(proxy("127.0.0.1").unwrap().to_string(), "127.0.0.1/32");
    assert_eq!(proxy("10.1.2.3/8").unwrap().to_string(), "10.0.0.0/8");
    assert_eq!(proxy("fd00::/8").unwrap().to_string(), "fd00::/8");
    assert_eq!(proxy("::1").unwrap().to_string(), "::1/128");
    assert_eq!(proxy("::ffff:10.0.0.1").unwrap().to_string(), "10.0.0.1/32");
    // A mapped network is the IPv4 one, which a peer is compared with.
    let mapped = proxy("::ffff:10.1.0.0/104").unwrap();
    assert_eq!(mapped.to_string(), "10.0.0.0/8");
    let net = proxy("::ffff:127.0.0.1/128").unwrap();
    assert_eq!(net.to_string(), "127.0.0.1/32");
    assert_eq!(
        client("::ffff:127.0.0.1", &["1.2.3.4"], &["::ffff:127.0.0.1/128"]),
        "1.2.3.4"
    );
    for refused in [
        "0.0.0.0/0",
        "::/0",
        "::ffff:0.0.0.0/96",
        "fe80::1",
        "fe80::/10",
        "fe80::/64",
        "8000::/1",
        "example.com",
        "10.0.0.0/33",
        "",
    ] {
        assert!(proxy(refused).is_err(), "{refused:?}");
    }
}

/// The client address a handler behind [`layer`] sees for a request from
/// `peer` with an `X-Forwarded-For` of `line`.
async fn seen(nets: &[&str], peer: Option<&str>, line: Option<&str>) -> String {
    let routes = axum::Router::new().route(
        "/",
        get(|client: ClientAddr| async move { client.to_string() }),
    );
    let mut req = Request::builder().uri("/").body(Body::empty()).unwrap();
    if let Some(peer) = peer {
        let addr = SocketAddr::new(ip(peer), 40_000);
        req.extensions_mut().insert(ConnectInfo(addr));
    }
    if let Some(line) = line {
        let value = HeaderValue::from_str(line).unwrap();
        req.headers_mut().insert("x-forwarded-for", value);
    }
    let r = layer(routes, trusted(nets)).oneshot(req).await.unwrap();
    let body = to_bytes(r.into_body(), 1024).await.unwrap();
    String::from_utf8(body.to_vec()).unwrap()
}

#[tokio::test]
async fn every_request_carries_the_client_address() {
    let proxy = ["127.0.0.1"];
    assert_eq!(
        seen(&proxy, Some("127.0.0.1"), Some("1.2.3.4")).await,
        "1.2.3.4"
    );
    assert_eq!(
        seen(&proxy, Some("203.0.113.9"), Some("1.2.3.4")).await,
        "203.0.113.9"
    );
    assert_eq!(
        seen(&[], Some("127.0.0.1"), Some("1.2.3.4")).await,
        "127.0.0.1"
    );
    assert_eq!(
        seen(&proxy, None, Some("1.2.3.4")).await,
        "an unknown address"
    );
}

#[test]
fn the_hint_is_for_a_nearby_peer_whose_header_is_ignored() {
    let quiet = |layer: &Layer| !layer.hinted.load(Ordering::Relaxed);
    let fresh = |nets: &[&str]| Layer {
        trusted: trusted(nets),
        hinted: AtomicBool::new(false),
    };
    let sent = xff(&["1.2.3.4"]);
    // Anyone on the internet can send the header: no hint to trust them.
    let layer = fresh(&[]);
    hint(&layer, ip("203.0.113.9"), &sent);
    assert!(quiet(&layer));
    // A trusted proxy, or a nearby peer without the header: nothing to say.
    let layer = fresh(&["127.0.0.1"]);
    hint(&layer, ip("127.0.0.1"), &sent);
    hint(&layer, ip("10.0.0.5"), &HeaderMap::new());
    assert!(quiet(&layer));
    // The flag refuses a link-local IPv6 proxy, so the hint never names one.
    let layer = fresh(&[]);
    hint(&layer, ip("fe80::1"), &sent);
    assert!(quiet(&layer));
    for peer in ["127.0.0.1", "::1", "10.0.0.5", "172.17.0.1", "fd00::5"] {
        let layer = fresh(&[]);
        hint(&layer, ip(peer), &sent);
        assert!(!quiet(&layer), "{peer}");
    }
}
