//! The steps of `connect` on their own: the filter of a DNS answer under
//! each reach, the share of the time each address gets, and the server
//! name a handshake verifies.

use super::{ConnectError, first, kept, server_name};
use crate::monitor::name::Host;
use crate::net::Reach;
use rustls::pki_types::ServerName;
use std::{
    io,
    net::{IpAddr, SocketAddr},
    pin::Pin,
    time::Duration,
};
use tokio::time::Instant;

fn addr(s: &str) -> SocketAddr {
    s.parse().unwrap()
}

/// The addresses of this host in the tests: loopback, a private address
/// and one public address of its own.
#[expect(
    clippy::unnecessary_wraps,
    reason = "it stands in for the read of this host's addresses, which can fail"
)]
fn own() -> Option<Vec<IpAddr>> {
    Some(vec![
        "127.0.0.1".parse().unwrap(),
        "192.168.1.20".parse().unwrap(),
        "203.0.114.9".parse().unwrap(),
    ])
}

/// A lookup that answered `addrs`.
#[expect(
    clippy::unnecessary_wraps,
    reason = "it stands in for a lookup, which can fail"
)]
fn answer(addrs: &[&str]) -> io::Result<std::vec::IntoIter<SocketAddr>> {
    let addrs: Vec<SocketAddr> = addrs.iter().map(|a| addr(a)).collect();
    Ok(addrs.into_iter())
}

fn failed() -> io::Result<std::vec::IntoIter<SocketAddr>> {
    Err(io::Error::other("no such name"))
}

#[test]
fn public_keeps_the_public_addresses_of_an_answer_in_its_order() {
    let got = kept(
        Reach::Public,
        answer(&[
            "10.0.0.5:5432",
            "[2606:4700::1]:5432",
            "127.0.0.1:5432",
            "198.51.99.7:5432",
            "[fd00::1]:5432",
            "[::ffff:10.0.0.1]:5432",
            "93.184.216.34:5432",
        ]),
        own,
    );
    assert_eq!(
        got,
        Ok(vec![
            addr("[2606:4700::1]:5432"),
            addr("198.51.99.7:5432"),
            addr("93.184.216.34:5432"),
        ])
    );
}

#[test]
fn public_refuses_an_answer_of_private_loopback_and_own_addresses() {
    for addrs in [
        &["10.0.0.5:22", "192.168.0.1:22", "[fd00::1]:22"][..],
        &["127.0.0.1:22", "[::1]:22", "[::ffff:127.0.0.1]:22"],
        &["203.0.114.9:22", "[::ffff:203.0.114.9]:22"],
        &[],
    ] {
        assert_eq!(
            kept(Reach::Public, answer(addrs), own),
            Err(ConnectError::NotPublic),
            "{addrs:?}"
        );
    }
}

#[test]
fn a_failed_lookup_is_not_public_under_public_and_no_address_under_any() {
    assert_eq!(
        kept(Reach::Public, failed(), own),
        Err(ConnectError::NotPublic)
    );
    assert_eq!(
        kept(Reach::Any, failed(), own),
        Err(ConnectError::NoAddress)
    );
    assert_eq!(
        kept(Reach::Any, answer(&[]), own),
        Err(ConnectError::NoAddress)
    );
}

#[test]
fn public_refuses_every_answer_when_the_addresses_of_this_host_are_not_read() {
    assert_eq!(
        kept(Reach::Public, answer(&["93.184.216.34:443"]), || None),
        Err(ConnectError::NotPublic)
    );
}

#[test]
fn any_keeps_every_address_of_an_answer_in_its_order() {
    let got = kept(
        Reach::Any,
        answer(&["127.0.0.1:22", "10.0.0.5:22", "93.184.216.34:22"]),
        || None,
    );
    assert_eq!(
        got,
        Ok(vec![
            addr("127.0.0.1:22"),
            addr("10.0.0.5:22"),
            addr("93.184.216.34:22"),
        ])
    );
}

type Dialed = Pin<Box<dyn Future<Output = io::Result<SocketAddr>>>>;

/// A dial that never answers for `dead`, refuses `refused`, and connects
/// to every other address at once, giving the address back.
fn dial(
    dead: &'static [&'static str],
    refused: &'static [&'static str],
) -> impl Fn(SocketAddr) -> Dialed {
    move |to: SocketAddr| -> Dialed {
        let named = |list: &[&str]| list.iter().any(|a| addr(a) == to);
        if named(dead) {
            Box::pin(std::future::pending())
        } else if named(refused) {
            Box::pin(async { Err(io::ErrorKind::ConnectionRefused.into()) })
        } else {
            Box::pin(async move { Ok(to) })
        }
    }
}

const DEAD: &str = "192.0.2.1:5432";
const SECOND: &str = "192.0.2.2:5432";
const THIRD: &str = "192.0.2.3:5432";

/// The clock is paused, so it moves only when every task waits on it.
#[tokio::test(start_paused = true)]
async fn a_first_address_that_never_answers_leaves_the_second_its_share() {
    let start = Instant::now();
    let deadline = start + Duration::from_secs(10);
    let got = first(&[addr(DEAD), addr(SECOND)], deadline, dial(&[DEAD], &[])).await;
    assert_eq!(got, Ok(addr(SECOND)));
    assert_eq!(start.elapsed(), Duration::from_secs(5));

    let start = Instant::now();
    let deadline = start + Duration::from_secs(9);
    let addrs = [addr(DEAD), addr(SECOND), addr(THIRD)];
    let got = first(&addrs, deadline, dial(&[DEAD, SECOND], &[])).await;
    assert_eq!(got, Ok(addr(THIRD)));
    assert_eq!(start.elapsed(), Duration::from_secs(6));
}

#[tokio::test(start_paused = true)]
async fn a_refused_address_leaves_the_rest_all_the_time_left() {
    let start = Instant::now();
    let deadline = start + Duration::from_secs(10);
    let addrs = [addr(SECOND), addr(DEAD), addr(THIRD)];
    let got = first(&addrs, deadline, dial(&[DEAD], &[SECOND])).await;
    assert_eq!(got, Ok(addr(THIRD)));
    assert_eq!(start.elapsed(), Duration::from_secs(5));
}

#[tokio::test(start_paused = true)]
async fn the_error_is_the_last_address_s_and_timeout_when_it_ran_out_of_time() {
    let start = Instant::now();
    let deadline = start + Duration::from_secs(10);
    let got = first(
        &[addr(DEAD), addr(SECOND)],
        deadline,
        dial(&[DEAD], &[SECOND]),
    )
    .await;
    assert_eq!(
        got,
        Err(ConnectError::Connect(io::ErrorKind::ConnectionRefused))
    );
    assert_eq!(start.elapsed(), Duration::from_secs(5));

    let start = Instant::now();
    let deadline = start + Duration::from_secs(10);
    let got = first(
        &[addr(SECOND), addr(DEAD)],
        deadline,
        dial(&[DEAD], &[SECOND]),
    )
    .await;
    assert_eq!(got, Err(ConnectError::Timeout));
    assert_eq!(start.elapsed(), Duration::from_secs(10));
}

/// Each name `DnsName` takes at its edges is a server name rustls takes
/// too, so `TlsName` stays the guard of a name the two read differently.
#[test]
fn every_host_name_is_a_tls_server_name_and_an_ip_literal_sends_none() {
    let longest = [
        "a".repeat(63),
        "b".repeat(63),
        "c".repeat(63),
        "d".repeat(61),
    ]
    .join(".");
    for name in [
        "db.example.com",
        "_service._tcp.example.com",
        "xn--bcher-kva.example",
        "0x1.example",
        "1a.example",
        "a-b.c",
        &"x".repeat(63),
        &longest,
    ] {
        let host = Host::parse(name).unwrap();
        let got = server_name(&host).map(|n| n.to_str().into_owned());
        assert_eq!(got, Ok(name.to_owned()), "{name}");
    }
    let ip = Host::parse("::1").unwrap();
    assert!(matches!(server_name(&ip), Ok(ServerName::IpAddress(_))));
}
