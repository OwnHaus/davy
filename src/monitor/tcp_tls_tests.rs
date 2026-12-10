//! What the server of a TCP check with TLS sees: the hello, a full
//! handshake at every check and the `close_notify` that ends it, and the
//! reasons of a server that closes during the handshake.

use super::name::Host;
use super::tcp::{Connector, check, reason};
use super::tls_testing::{Clock, Seen, leaf, leaf_ip, root, serve_seen, trusting};
use super::{Outcome, Reason, TlsFailure};
use crate::net::{ConnectError, Reach};
use std::{io::ErrorKind, net::IpAddr, time::Duration};

const NOW: &str = "2030-06-01T00:00:00";
const FROM: &str = "2030-05-01T00:00:00";
const UNTIL: &str = "2030-07-30T12:00:00";
const AMPLE: Duration = Duration::from_secs(10);

fn host(host: &str) -> Host {
    Host::parse(host).unwrap()
}

#[tokio::test]
async fn a_name_goes_in_sni_with_no_alpn_and_each_check_makes_a_full_handshake() {
    let root = root("Davy Test Root");
    let leaf = leaf(&root, "localhost", FROM, UNTIL);
    let (port, mut seen) = serve_seen(&[&leaf, &root]).await;
    let connector = Connector::with_tls(Reach::Any, trusting(&root), Clock::at(NOW)).unwrap();
    for _ in 0..2 {
        let got = check(&connector, &host("localhost"), port, true, AMPLE).await;
        assert_eq!(got.outcome, Outcome::Up);
        assert_eq!(
            seen.recv().await.unwrap(),
            Seen {
                sni: Some("localhost".into()),
                alpn: None,
                full: true,
                close_notify: true,
            }
        );
    }
}

#[tokio::test]
async fn an_ip_literal_sends_no_sni() {
    let root = root("Davy Test Root");
    let loopback: IpAddr = "127.0.0.1".parse().unwrap();
    let leaf = leaf_ip(&root, loopback, FROM, UNTIL);
    let (port, mut seen) = serve_seen(&[&leaf, &root]).await;
    let connector = Connector::with_tls(Reach::Any, trusting(&root), Clock::at(NOW)).unwrap();
    let got = check(&connector, &host("127.0.0.1"), port, true, AMPLE).await;
    assert_eq!(got.outcome, Outcome::Up);
    assert_eq!(
        seen.recv().await.unwrap(),
        Seen {
            sni: None,
            alpn: None,
            full: true,
            close_notify: true,
        }
    );
}

/// The listener closes each connection as it takes it, so the client's
/// hello meets a closed connection.
#[tokio::test]
async fn a_server_that_closes_during_the_handshake_is_down_in_davy_s_words() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        loop {
            drop(listener.accept().await.unwrap());
        }
    });
    let connector = Connector::new(Reach::Any).unwrap();
    let got = check(&connector, &host("127.0.0.1"), port, true, AMPLE).await;
    let closed = Reason::Tls(TlsFailure::Other("the server closed the connection"));
    assert_eq!(
        closed.to_string(),
        "TLS failed: the server closed the connection"
    );
    assert_eq!(got.outcome, Outcome::Down(closed));
}

#[test]
fn each_error_of_the_system_reads_as_a_fixed_phrase() {
    let reasons = [
        (ConnectError::Timeout, "timeout"),
        (ConnectError::Connect(ErrorKind::TimedOut), "timeout"),
        (ConnectError::Handshake(ErrorKind::TimedOut), "timeout"),
        (
            ConnectError::Connect(ErrorKind::ConnectionRefused),
            "connection failed: connection refused",
        ),
        (
            ConnectError::Connect(ErrorKind::ConnectionReset),
            "connection failed: connection reset",
        ),
        (
            ConnectError::Connect(ErrorKind::HostUnreachable),
            "connection failed: host unreachable",
        ),
        (
            ConnectError::Connect(ErrorKind::NetworkUnreachable),
            "connection failed: network unreachable",
        ),
        (
            ConnectError::Connect(ErrorKind::AddrNotAvailable),
            "connection failed: no local address reaches the host",
        ),
        (
            ConnectError::Connect(ErrorKind::PermissionDenied),
            "connection failed: the system gave another error",
        ),
        (
            ConnectError::NoAddress,
            "connection failed: the name does not resolve",
        ),
        (
            ConnectError::Handshake(ErrorKind::UnexpectedEof),
            "TLS failed: the server closed the connection",
        ),
        (
            ConnectError::Handshake(ErrorKind::ConnectionReset),
            "TLS failed: the server closed the connection",
        ),
        (
            ConnectError::Handshake(ErrorKind::BrokenPipe),
            "TLS failed: the server closed the connection",
        ),
        (
            ConnectError::Handshake(ErrorKind::InvalidData),
            "TLS failed: the connection broke",
        ),
        (
            ConnectError::TlsName,
            "TLS failed: the host is no TLS server name",
        ),
        (ConnectError::NotPublic, "address is not public"),
    ];
    for (e, text) in reasons {
        let got = reason(e).to_string();
        assert_eq!(got, text);
    }
    assert_eq!(
        reason(ConnectError::Handshake(ErrorKind::UnexpectedEof)),
        Reason::Tls(TlsFailure::Other("the server closed the connection"))
    );
}
