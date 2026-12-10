use super::net::{Client, NotPublic, Reach, reachable};
use reqwest::Method;
use std::net::{IpAddr, SocketAddr};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

const REFUSED: [&str; 48] = [
    "0.0.0.0",
    "0.1.2.3",
    "10.0.0.1",
    "100.64.0.1",
    "100.127.255.254",
    "127.0.0.1",
    "127.255.255.255",
    "168.63.129.16",
    "169.254.169.254",
    "172.16.0.1",
    "172.31.255.255",
    "192.0.0.8",
    "192.0.2.1",
    "192.88.99.1",
    "192.168.1.1",
    "198.18.0.1",
    "198.19.255.255",
    "198.51.100.7",
    "203.0.113.9",
    "224.0.0.1",
    "239.255.255.250",
    "240.0.0.1",
    "255.255.255.255",
    "::",
    "::1",
    "::127.0.0.1",
    "::ffff:127.0.0.1",
    "::ffff:10.0.0.1",
    "::ffff:169.254.169.254",
    "64:ff9b::7f00:1",
    "64:ff9b::a9fe:a9fe",
    "64:ff9b:1::808:808",
    "2002:7f00:1::1",
    "2002:c0a8:101::",
    "100::1",
    "2001::1",
    "2001:1ff::1",
    "2001:db8::1",
    "3fff::1",
    "3fff:fff::1",
    "5f00::1",
    "fc00::1",
    "fd12:3456::1",
    "fd00:ec2::254",
    "fe80::1",
    "fec0::1",
    "ff02::1",
    "::ffff:0:7f00:1",
];

const PUBLIC: [&str; 26] = [
    "1.1.1.1",
    "8.8.8.8",
    "168.63.129.15",
    "168.63.129.17",
    "9.255.255.255",
    "11.0.0.0",
    "100.63.255.255",
    "100.128.0.0",
    "172.15.255.255",
    "172.32.0.0",
    "192.0.1.1",
    "192.88.98.255",
    "192.88.100.0",
    "192.169.0.1",
    "198.17.255.255",
    "198.20.0.0",
    "223.255.255.255",
    "::ffff:8.8.8.8",
    "64:ff9b::808:808",
    "2002:808:808::1",
    "2001:4860:4860::8888",
    "2606:4700:4700::1111",
    "2a00:1450:4001::1",
    "2001:200::1",
    "3fff:1000::1",
    "3ffe::1",
];

#[test]
fn public_reach_refuses_every_address_that_is_not_public() {
    let judged = |ips: &[&str]| -> Vec<(String, bool)> {
        ips.iter()
            .map(|ip| {
                (
                    ip.to_string(),
                    Reach::Public.allows(ip.parse::<IpAddr>().unwrap(), &[]),
                )
            })
            .collect()
    };
    let expect = |ips: &[&str], allowed| -> Vec<(String, bool)> {
        ips.iter().map(|ip| (ip.to_string(), allowed)).collect()
    };
    assert_eq!(judged(&REFUSED), expect(&REFUSED, false));
    assert_eq!(judged(&PUBLIC), expect(&PUBLIC, true));
}

#[test]
fn any_reach_allows_every_address() {
    for ip in ["127.0.0.1", "::1", "10.0.0.1", "169.254.169.254", "8.8.8.8"] {
        let ip: IpAddr = ip.parse().unwrap();
        assert!(Reach::Any.allows(ip, &[ip]), "{ip}");
    }
}

#[test]
fn public_reach_refuses_an_address_of_this_host_and_what_carries_it() {
    let host: Vec<IpAddr> = ["127.0.0.1", "203.0.114.7", "2a01:4f8::7"]
        .iter()
        .map(|ip| ip.parse().unwrap())
        .collect();
    let judged: Vec<(&str, bool)> = [
        "203.0.114.7",
        "::ffff:203.0.114.7",
        "64:ff9b::cb00:7207",
        "2002:cb00:7207::1",
        "2a01:4f8::7",
        "203.0.114.8",
        "2a01:4f8::8",
    ]
    .into_iter()
    .map(|ip| (ip, Reach::Public.allows(ip.parse().unwrap(), &host)))
    .collect();
    assert_eq!(
        judged,
        [
            ("203.0.114.7", false),
            ("::ffff:203.0.114.7", false),
            ("64:ff9b::cb00:7207", false),
            ("2002:cb00:7207::1", false),
            ("2a01:4f8::7", false),
            ("203.0.114.8", true),
            ("2a01:4f8::8", true),
        ]
    );
}

fn answer(addrs: &[&str]) -> Vec<SocketAddr> {
    addrs.iter().map(|a| a.parse().unwrap()).collect()
}

#[test]
fn a_dns_answer_keeps_only_public_addresses_that_are_not_this_host_s() {
    let host = ["203.0.114.7".parse().unwrap()];
    let mixed = answer(&[
        "10.0.0.5:0",
        "203.0.114.7:0",
        "8.8.8.8:0",
        "[::1]:0",
        "[2606:4700::1111]:0",
    ]);
    assert_eq!(
        reachable(mixed, &host).unwrap(),
        answer(&["8.8.8.8:0", "[2606:4700::1111]:0"])
    );
    let private = answer(&["127.0.0.1:0", "[::1]:0", "192.168.1.1:0"]);
    assert!(matches!(reachable(private, &host), Err(NotPublic)));
    let own = answer(&["203.0.114.7:0", "[::ffff:203.0.114.7]:0"]);
    assert!(matches!(reachable(own, &host), Err(NotPublic)));
    assert!(matches!(reachable([], &host), Err(NotPublic)));
}

#[test]
fn the_addresses_of_this_host_hold_loopback() {
    let host = super::net::host_addrs().unwrap();
    assert!(host.contains(&IpAddr::from([127, 0, 0, 1])), "{host:?}");
}

#[test]
fn public_reach_refuses_every_spelling_of_a_local_address() {
    let forms = [
        ("http://2130706433/", "127.0.0.1"),
        ("http://017700000001/", "127.0.0.1"),
        ("http://0x7f.1/", "127.0.0.1"),
        ("http://127.1/", "127.0.0.1"),
        ("http://127.0.0.1./", "127.0.0.1"),
        ("http://%31%32%37.0.0.1/", "127.0.0.1"),
        ("http://\u{ff11}\u{ff12}\u{ff17}.0.0.1/", "127.0.0.1"),
        ("http://user:pass@127.0.0.1/", "127.0.0.1"),
        ("http://[::]/", "[::]"),
        ("http://[::ffff:0:7f00:1]/", "[::ffff:0:7f00:1]"),
        ("http://[::ffff:7f00:1]/", "[::ffff:7f00:1]"),
    ];
    let client = Client::new(Reach::Public, 0).unwrap();
    let judged: Vec<(&str, String, bool)> = forms
        .iter()
        .map(|&(url, _)| {
            let host = reqwest::Url::parse(url)
                .unwrap()
                .host_str()
                .unwrap()
                .to_owned();
            (url, host, client.request(Method::GET, url).is_err())
        })
        .collect();
    let expected: Vec<(&str, String, bool)> = forms
        .iter()
        .map(|&(url, host)| (url, host.to_owned(), true))
        .collect();
    assert_eq!(judged, expected);
}

#[test]
fn public_reach_refuses_literal_addresses_and_localhost_without_dns() {
    let urls = [
        "http://127.0.0.1:9/",
        "http://[::1]/",
        "https://169.254.169.254/latest",
        "http://localhost:8000/",
        "http://LOCALHOST./",
        "http://api.localhost/",
        "http://203.0.114.7/",
        "http://[::ffff:203.0.114.7]/",
        "https://8.8.8.8/",
        "https://example.com/",
        "https://localhost.example/",
        "not a url",
    ];
    let host = ["203.0.114.7".parse().unwrap()];
    let judged =
        |reach: Reach| -> Vec<bool> { urls.iter().map(|u| reach.refuses(u, &host)).collect() };
    assert_eq!(
        judged(Reach::Public),
        [
            true, true, true, true, true, true, true, true, false, false, false, false
        ]
    );
    assert_eq!(judged(Reach::Any), [false; 12]);
}

/// Reads one request without a body from `conn`. False when the peer
/// closed first.
async fn read_request(conn: &mut tokio::net::TcpStream) -> bool {
    let mut seen = Vec::new();
    let mut buf = [0; 1024];
    while !seen.windows(4).any(|w| w == b"\r\n\r\n") {
        match conn.read(&mut buf).await {
            Ok(0) | Err(_) => return false,
            Ok(n) => seen.extend_from_slice(&buf[..n]),
        }
    }
    true
}

/// A server that answers the first request on each connection with
/// keep-alive and closes the connection when the next request on it comes,
/// as a server does whose idle timeout ends as a request arrives.
async fn closes_idle_connections() -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move {
        while let Ok((mut conn, _)) = listener.accept().await {
            tokio::spawn(async move {
                if read_request(&mut conn).await {
                    let ok = b"HTTP/1.1 200 OK\r\ncontent-length: 2\r\n\r\nok";
                    conn.write_all(ok).await.unwrap();
                    read_request(&mut conn).await;
                }
            });
        }
    });
    base
}

#[tokio::test]
async fn each_request_opens_a_new_connection_so_a_closed_idle_one_cannot_fail_it() {
    let base = closes_idle_connections().await;
    let client = Client::new(Reach::Any, 0).unwrap();
    let mut statuses = Vec::new();
    for _ in 0..3 {
        let sent = client.request(Method::GET, &base).unwrap().send().await;
        statuses.push(
            sent.map(|r| r.status().as_u16())
                .map_err(super::net::error_text),
        );
    }
    assert_eq!(statuses, [Ok(200), Ok(200), Ok(200)]);
}

#[tokio::test]
async fn a_public_reach_goes_through_no_proxy_a_caller_sets() {
    let proxy = closes_idle_connections().await;
    let mut got = Vec::new();
    for reach in [Reach::Any, Reach::Public] {
        let client = Client::proxied(reach, &proxy).unwrap();
        let sent = client.request(Method::GET, "http://name.invalid/").unwrap();
        got.push(match sent.send().await {
            Ok(r) => Ok(r.status().as_u16()),
            Err(e) => Err(super::net::not_public(&e)),
        });
    }
    assert_eq!(got, [Ok(200), Err(true)]);
}

#[test]
fn public_reach_asks_a_resolver_only_at_a_public_address_on_port_53() {
    let at = |text: &str| text.parse::<SocketAddr>().unwrap();
    let refused = [
        "127.0.0.53:53",
        "127.0.0.1:53",
        "[::ffff:127.0.0.1]:53",
        "[::1]:53",
        "10.0.0.1:53",
        "9.9.9.9:5353",
        "9.9.9.9:853",
    ];
    for resolver in refused.map(at) {
        assert!(!Reach::Public.allows_resolver(resolver), "{resolver}");
        assert!(Reach::Public.refuses_resolver(resolver, &[]), "{resolver}");
        assert!(Reach::Any.allows_resolver(resolver), "{resolver}");
        assert!(!Reach::Any.refuses_resolver(resolver, &[]), "{resolver}");
    }
    for resolver in ["9.9.9.9:53", "[2620:fe::fe]:53"].map(at) {
        assert!(Reach::Public.allows_resolver(resolver), "{resolver}");
        assert!(!Reach::Public.refuses_resolver(resolver, &[]), "{resolver}");
    }
    let host = ["9.9.9.9".parse().unwrap()];
    assert!(Reach::Public.refuses_resolver(at("9.9.9.9:53"), &host));
}
