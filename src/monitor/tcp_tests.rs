//! TCP checks against local listeners: a connection, a closed port, a
//! handshake that never answers, certificates for a name and for an IP
//! address, the reach under `public`, and the certificate a check stores
//! and warns about.

use super::cert::{Certificate, Served, Validity};
use super::check::Checked;
use super::checkin_store_tests::memory;
use super::name::Host;
use super::tcp::{Connector, check};
use super::tls_testing::{Clock, Issued, leaf, leaf_ip, root, serve, trusting, utc};
use super::{CheckUrl, NewMonitor, Outcome, Reason, Target, TlsFailure, store};
use crate::alert::Destination;
use crate::net::Reach;
use rusqlite::Connection;
use std::{net::IpAddr, time::Duration};

const NOW: &str = "2030-06-01T00:00:00";
const FROM: &str = "2030-05-01T00:00:00";
const UNTIL: &str = "2030-07-30T12:00:00";
/// Ample for a local connection, so only a server that never answers
/// runs into it.
const AMPLE: Duration = Duration::from_secs(10);

fn ms(at: &str) -> i64 {
    utc(at).as_millisecond()
}

fn host(host: &str) -> Host {
    Host::parse(host).unwrap()
}

/// A connector under `Reach::Any` that trusts `root` at [`NOW`].
fn trusting_root(root: &Issued) -> Connector {
    Connector::with_tls(Reach::Any, trusting(root), Clock::at(NOW)).unwrap()
}

/// A TLS check of `name` at `port`, trusting `root` at [`NOW`].
async fn tls_check(root: &Issued, name: &str, port: u16) -> Checked {
    check(&trusting_root(root), &host(name), port, true, AMPLE).await
}

/// The certificate of `name` at `port`, valid from [`FROM`] to [`UNTIL`].
fn served(name: &str, port: u16) -> Certificate {
    Certificate::Read(Served {
        host: format!("{name}:{port}"),
        validity: Validity {
            not_before: ms(FROM),
            not_after: ms(UNTIL),
        },
    })
}

#[tokio::test]
async fn a_local_listener_is_up_and_names_its_host_and_port() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let connector = Connector::new(Reach::Any).unwrap();
    let got = check(&connector, &host("127.0.0.1"), port, false, AMPLE).await;
    assert_eq!(got.outcome, Outcome::Up);
    assert_eq!(got.status, None);
    assert_eq!(got.certificate, Certificate::None);
    assert_eq!(got.url, Some(format!("127.0.0.1:{port}")));
}

#[tokio::test]
async fn a_closed_port_is_down_with_the_connection_refused() {
    let port = {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.local_addr().unwrap().port()
    };
    let connector = Connector::new(Reach::Any).unwrap();
    let got = check(&connector, &host("127.0.0.1"), port, false, AMPLE).await;
    assert_eq!(
        got.outcome,
        Outcome::Down(Reason::Connect("connection refused".into()))
    );
    assert_eq!(got.url, Some(format!("127.0.0.1:{port}")));
}

/// The listener takes the connection into its backlog and never answers
/// the client's hello, so only the timeout ends the check, and the
/// connection waits in the backlog afterwards.
#[tokio::test]
async fn a_handshake_that_never_answers_times_out() {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let port = listener.local_addr().unwrap().port();
    let connector = Connector::new(Reach::Any).unwrap();
    let short = Duration::from_millis(50);
    let got = check(&connector, &host("127.0.0.1"), port, true, short).await;
    assert_eq!(got.outcome, Outcome::Down(Reason::Timeout));
    assert_eq!(got.certificate, Certificate::None);
    let accepted = listener.accept().map(|_| ()).map_err(|e| e.kind());
    assert_eq!(accepted, Ok(()));
}

#[tokio::test]
async fn a_certificate_for_the_name_is_up_and_read_and_one_for_another_name_is_refused() {
    let root = root("Davy Test Root");
    let right = leaf(&root, "localhost", FROM, UNTIL);
    let port = serve(&right, &root).await;
    let got = tls_check(&root, "localhost", port).await;
    assert_eq!(got.outcome, Outcome::Up);
    assert_eq!(got.certificate, served("localhost", port));
    assert_eq!(got.url, Some(format!("localhost:{port}")));

    let other = leaf(&root, "other.example.com", FROM, UNTIL);
    let port = serve(&other, &root).await;
    let got = tls_check(&root, "localhost", port).await;
    assert_eq!(
        got.outcome,
        Outcome::Down(Reason::Tls(TlsFailure::OtherName))
    );
    assert_eq!(got.certificate, Certificate::None);
}

#[tokio::test]
async fn an_ip_literal_is_verified_against_its_ip_address_and_not_a_name() {
    let root = root("Davy Test Root");
    let loopback: IpAddr = "127.0.0.1".parse().unwrap();
    let port = serve(&leaf_ip(&root, loopback, FROM, UNTIL), &root).await;
    let got = tls_check(&root, "127.0.0.1", port).await;
    assert_eq!(got.outcome, Outcome::Up);
    assert_eq!(got.certificate, served("127.0.0.1", port));

    let port = serve(&leaf(&root, "localhost", FROM, UNTIL), &root).await;
    let got = tls_check(&root, "127.0.0.1", port).await;
    assert_eq!(
        got.outcome,
        Outcome::Down(Reason::Tls(TlsFailure::OtherName))
    );
}

/// Each target is refused before any packet, so the listener, which
/// every loopback target would reach, gets no connection.
#[tokio::test]
async fn a_literal_the_reach_refuses_and_localhost_are_not_public_under_public() {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let port = listener.local_addr().unwrap().port();
    let connector = Connector::new(Reach::Public).unwrap();
    for target in [
        "127.0.0.1",
        "::1",
        "::ffff:127.0.0.1",
        "10.0.0.1",
        "192.168.1.1",
        "169.254.169.254",
        "0.0.0.0",
        "::",
        "localhost",
        "api.localhost",
    ] {
        for tls in [false, true] {
            let got = check(&connector, &host(target), port, tls, AMPLE).await;
            assert_eq!(got.outcome, Outcome::Down(Reason::NotPublic), "{target}");
        }
    }
    let accepted = listener.accept().map(|_| ()).map_err(|e| e.kind());
    assert_eq!(accepted, Err(std::io::ErrorKind::WouldBlock));
}

/// Project 1 with a Slack channel and the TCP monitor `db` of
/// `localhost` at `port` with TLS, which warns 14 days ahead.
fn tcp_monitor(port: u16) -> (Connection, i64) {
    let c = memory();
    let slack = Destination::Slack(CheckUrl::parse("https://hooks.example/x").unwrap());
    crate::alert::store::add(&c, Some(1), &slack, false, 0).unwrap();
    let target = Target::Tcp {
        host: host("localhost"),
        port,
        tls: true,
        timeout: AMPLE,
    };
    let m = NewMonitor::new("db", target, None).unwrap();
    let id = store::add(&c, 1, &m, 0).unwrap().id;
    (c, id)
}

/// The host and dates of the certificate stored for `id`.
fn stored(c: &Connection, id: i64) -> (Option<String>, Option<i64>, Option<i64>) {
    c.query_row(
        "SELECT tls_host,tls_valid_from,tls_not_after FROM monitors WHERE id=?1",
        [id],
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
    )
    .unwrap()
}

/// The Slack lines of `monitor.expiring` queued so far.
fn sent(c: &Connection) -> Vec<String> {
    c.prepare("SELECT payload FROM notifications WHERE type='monitor.expiring' ORDER BY id")
        .unwrap()
        .query_map([], |r| r.get::<_, String>(0))
        .unwrap()
        .map(|p| {
            let body: serde_json::Value = serde_json::from_str(&p.unwrap()).unwrap();
            body["text"].as_str().unwrap().to_owned()
        })
        .collect()
}

#[tokio::test]
async fn a_tcp_check_stores_its_certificate_and_warns_before_it_expires() {
    let root = root("Davy Test Root");
    let port = serve(&leaf(&root, "localhost", FROM, UNTIL), &root).await;
    let (c, id) = tcp_monitor(port);
    let got = tls_check(&root, "localhost", port).await;
    assert!(store::checked(&c, id, ms("2030-07-20T12:00:00"), &got, true).unwrap());
    let certificate = (
        Some(format!("localhost:{port}")),
        Some(ms(FROM)),
        Some(ms(UNTIL)),
    );
    assert_eq!(stored(&c, id), certificate);
    assert_eq!(
        sent(&c),
        [format!(
            "[shop] db: certificate for localhost:{port} expires in 10 days (2030-07-30)"
        )]
    );

    let down = Checked {
        outcome: Outcome::Down(Reason::Timeout),
        status: None,
        ms: 50,
        certificate: Certificate::None,
        url: Some(format!("localhost:{port}")),
    };
    assert!(store::checked(&c, id, ms("2030-07-20T12:01:00"), &down, true).unwrap());
    assert_eq!(stored(&c, id), certificate);
    assert_eq!(sent(&c).len(), 1);
}
