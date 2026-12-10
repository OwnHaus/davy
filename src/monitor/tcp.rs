//! TCP checks: a connection to a host and port, with a verified TLS
//! handshake for `--tls`, through `net::connect` ("TCP checks" in
//! `docs/design.md`).

use super::{
    Outcome, Reason, TlsFailure,
    cert::{self, Certificate, Served},
    check::Checked,
    name::Host,
    tcp_store,
};
use crate::net::{self, ConnectError, Reach};
use anyhow::Context as _;
use std::{
    io::ErrorKind,
    time::{Duration, Instant},
};

/// What TCP checks connect with: the reach and the TLS setup.
#[derive(Clone, Debug)]
pub struct Connector {
    reach: Reach,
    tls: net::Tls,
}

impl Connector {
    /// Under `reach`, verifying with the platform's verifier and roots.
    /// With `Reach::Public`, fails when the addresses of this host cannot
    /// be read.
    pub fn new(reach: Reach) -> anyhow::Result<Self> {
        if reach == Reach::Public {
            net::host_addrs().context("--reach public needs the addresses of this host")?;
        }
        Ok(Self {
            reach,
            tls: net::Tls::platform()?,
        })
    }

    /// Like `new`, with `verifier` and `time` in place of the platform's,
    /// so a test can trust its own root at a time it sets.
    #[cfg(test)]
    pub(crate) fn with_tls(
        reach: Reach,
        verifier: std::sync::Arc<dyn rustls::client::danger::ServerCertVerifier>,
        time: std::sync::Arc<dyn rustls::time_provider::TimeProvider>,
    ) -> anyhow::Result<Self> {
        Ok(Self {
            reach,
            tls: net::Tls::with(verifier, time)?,
        })
    }
}

/// Connects to `host` at `port`, with a TLS handshake when `tls`, within
/// `timeout`. `ms` is the time to connect, and with TLS to the end of the
/// handshake. `status` stays empty, and `url` holds the target as
/// `host:port`, which the certificate is stored against.
pub async fn check(
    connector: &Connector,
    host: &Host,
    port: u16,
    tls: bool,
    timeout: Duration,
) -> Checked {
    let start = Instant::now();
    let tls_setup = tls.then_some(&connector.tls);
    let connected = net::connect(connector.reach, host, port, tls_setup, timeout).await;
    let took = match &connected {
        Ok(connected) => connected.took,
        Err(_) => start.elapsed(),
    };
    let ms = i64::try_from(took.as_millis()).unwrap_or(i64::MAX);
    let target = tcp_store::written(host, port);
    let (outcome, certificate) = match connected {
        Ok(connected) if tls => (
            Outcome::Up,
            certificate(&target, connected.certificate.as_deref()),
        ),
        Ok(_) => (Outcome::Up, Certificate::None),
        Err(e) => (Outcome::Down(reason(e)), Certificate::None),
    };
    Checked {
        outcome,
        status: None,
        ms,
        certificate,
        url: Some(target),
    }
}

/// The certificate a verified handshake to `target` showed, as `der`.
fn certificate(target: &str, der: Option<&[u8]>) -> Certificate {
    der.and_then(cert::validity)
        .map_or(Certificate::Unreadable, |validity| {
            Certificate::Read(Served {
                host: target.to_owned(),
                validity,
            })
        })
}

/// The reason of a failed connection, in Davy's own words: a fixed
/// phrase for each error of the operating system, and the reason of the
/// timeout for its own timeout.
pub(super) fn reason(e: ConnectError) -> Reason {
    match e {
        ConnectError::NotPublic => Reason::NotPublic,
        ConnectError::NoAddress => Reason::Connect("the name does not resolve".into()),
        ConnectError::Timeout
        | ConnectError::Connect(ErrorKind::TimedOut)
        | ConnectError::Handshake(ErrorKind::TimedOut) => Reason::Timeout,
        ConnectError::Connect(kind) => Reason::Connect(refused(kind).into()),
        ConnectError::Handshake(kind) => Reason::Tls(TlsFailure::Other(broke(kind))),
        ConnectError::Tls(e) => Reason::Tls(TlsFailure::of(&e)),
        ConnectError::TlsName => Reason::Tls(TlsFailure::Other("the host is no TLS server name")),
    }
}

/// Why no address took the connection, or a DNS query got no reply.
pub(super) fn refused(kind: ErrorKind) -> &'static str {
    match kind {
        ErrorKind::ConnectionRefused => "connection refused",
        ErrorKind::ConnectionReset | ErrorKind::ConnectionAborted => "connection reset",
        ErrorKind::HostUnreachable => "host unreachable",
        ErrorKind::NetworkUnreachable => "network unreachable",
        ErrorKind::AddrNotAvailable => "no local address reaches the host",
        _ => "the system gave another error",
    }
}

/// How the connection broke during the TLS handshake.
fn broke(kind: ErrorKind) -> &'static str {
    match kind {
        ErrorKind::UnexpectedEof
        | ErrorKind::ConnectionReset
        | ErrorKind::ConnectionAborted
        | ErrorKind::BrokenPipe => "the server closed the connection",
        _ => "the connection broke",
    }
}
