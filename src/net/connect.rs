//! A TCP connection to the host and port a monitor names, under the reach
//! every check and delivery obeys, and the TLS handshake over it ("TCP
//! checks" and "Reaching targets" in `docs/design.md`).
//!
//! What [`connect`] does, in order:
//!
//! 1. With TLS, the name the handshake verifies is decided first, so a
//!    host rustls takes as no server name fails as
//!    [`ConnectError::TlsName`] before any packet.
//! 2. An IP literal the reach refuses, and with `Reach::Public` the name
//!    `localhost` or a name under it, fails as [`ConnectError::NotPublic`]
//!    before any packet.
//! 3. A name is looked up once. With `Reach::Public` a failed lookup is
//!    `NotPublic`, as for HTTP checks, and the answer keeps only the
//!    addresses [`reachable`] keeps, the filter of their resolver. An
//!    answer with none left is `NotPublic`.
//! 4. The connection goes to the kept addresses in order and to nothing
//!    else. Each address gets an equal share of the time left, so one
//!    that never answers leaves time for the next. No second lookup
//!    happens, so DNS cannot swap in an address between the check of an
//!    address and the connection to it.
//! 5. With TLS, the handshake verifies the certificate for the name as
//!    typed, sent in SNI, or for an IP literal against the address, with
//!    no SNI. It offers no ALPN and never resumes a session. A verified
//!    handshake ends with `close_notify`, within the time left.
//! 6. No byte of Davy's own goes out beyond the handshake.
//!
//! One timeout covers the lookup, the connection and the handshake.

use super::{NotPublic, Reach, host_now, reachable};
use crate::monitor::name::Host;
use rustls::{
    ClientConfig,
    client::danger::ServerCertVerifier,
    pki_types::ServerName,
    time_provider::{DefaultTimeProvider, TimeProvider},
};
use std::{
    io,
    net::{IpAddr, SocketAddr},
    sync::Arc,
    time::Duration,
};
use tokio::{io::AsyncWriteExt as _, net::TcpStream, time::Instant};
use tokio_rustls::client::TlsStream;

/// The TLS setup of TCP checks: TLS 1.2 and 1.3, a verifier, no client
/// certificate, no ALPN and no resumption.
#[derive(Clone, Debug)]
pub(crate) struct Tls(Arc<ClientConfig>);

impl Tls {
    /// With the platform's verifier and roots, as HTTP checks verify.
    pub(crate) fn platform() -> anyhow::Result<Self> {
        Self::build(super::platform_verifier()?, Arc::new(DefaultTimeProvider))
    }

    /// With `verifier` and `time` in place of the platform's, so a test can
    /// trust its own root at a time it sets.
    #[cfg(test)]
    pub(crate) fn with(
        verifier: Arc<dyn ServerCertVerifier>,
        time: Arc<dyn TimeProvider>,
    ) -> anyhow::Result<Self> {
        Self::build(verifier, time)
    }

    /// The setup of HTTP checks, [`super::tls`], which never resumes a
    /// session, without its ALPN. A TCP check speaks no application
    /// protocol, and a server may refuse one it does not speak.
    fn build(
        verifier: Arc<dyn ServerCertVerifier>,
        time: Arc<dyn TimeProvider>,
    ) -> anyhow::Result<Self> {
        let mut config = super::tls(verifier, time)?;
        config.alpn_protocols.clear();
        Ok(Self(Arc::new(config)))
    }
}

/// A connection that was made, and with TLS the end-entity certificate of
/// the handshake, as DER, which the verifier accepted.
#[derive(Debug)]
pub(crate) struct Connected {
    pub(crate) certificate: Option<Vec<u8>>,
    /// From the start of [`connect`] to the connection, and with TLS to
    /// the end of the handshake, before `close_notify`.
    pub(crate) took: Duration,
}

/// Why no connection, or no handshake, was made. Nothing in it comes from
/// the server: an `io::ErrorKind` is the operating system's, and a
/// `rustls::Error` is what rustls read, which the caller words in Davy's
/// own text.
#[derive(Debug, PartialEq)]
pub(crate) enum ConnectError {
    /// The reach refused the address, or every address of the name, or
    /// with `Reach::Public` the name did not resolve.
    NotPublic,
    /// With `Reach::Any`, the name did not resolve to an address.
    NoAddress,
    /// No connection or no handshake within the timeout.
    Timeout,
    /// No address took the connection, with the error of the last one.
    Connect(io::ErrorKind),
    /// The connection broke during the TLS handshake.
    Handshake(io::ErrorKind),
    /// The TLS handshake failed, such as on a certificate the verifier
    /// refused.
    Tls(rustls::Error),
    /// The host is a name rustls does not take as a server name, so no
    /// handshake can verify it.
    TlsName,
}

/// Connects to `host` at `port` as `reach` allows, with a TLS handshake
/// through `tls` when it is given, within `timeout`. See the module's
/// documentation for the order of the steps.
pub(crate) async fn connect(
    reach: Reach,
    host: &Host,
    port: u16,
    tls: Option<&Tls>,
    timeout: Duration,
) -> Result<Connected, ConnectError> {
    let start = Instant::now();
    let deadline = start + timeout;
    let tls = tls
        .map(|tls| server_name(host).map(|name| (tls, name)))
        .transpose()?;
    let connection = async {
        let addrs = addresses(reach, host, port).await?;
        let stream = first(&addrs, deadline, TcpStream::connect).await?;
        match tls {
            None => Ok((
                Connected {
                    certificate: None,
                    took: start.elapsed(),
                },
                None,
            )),
            Some((tls, name)) => {
                let (certificate, stream) = handshake(tls, name, stream).await?;
                let took = start.elapsed();
                Ok((Connected { certificate, took }, Some(stream)))
            }
        }
    };
    let (connected, stream) = tokio::time::timeout_at(deadline, connection)
        .await
        .unwrap_or(Err(ConnectError::Timeout))?;
    if let Some(mut stream) = stream {
        // The check is up once the handshake verified, so a server that
        // does not take the close in time changes nothing.
        let _closed = tokio::time::timeout_at(deadline, stream.shutdown()).await;
    }
    Ok(connected)
}

/// The name a handshake with `host` verifies. A name goes into SNI and
/// must be in the certificate. An IP address sends no SNI, as RFC 6066
/// allows only names there, and must be in the certificate as an IP
/// address.
fn server_name(host: &Host) -> Result<ServerName<'static>, ConnectError> {
    match host {
        Host::Name(name) => ServerName::try_from(name.as_str().to_owned())
            .map_err(|_not_a_server_name| ConnectError::TlsName),
        Host::Ip(ip) => Ok(ServerName::IpAddress((*ip).into())),
    }
}

/// The addresses a connection to `host` at `port` may go to under `reach`,
/// in the order of the answer. Never empty.
async fn addresses(reach: Reach, host: &Host, port: u16) -> Result<Vec<SocketAddr>, ConnectError> {
    let name = match host {
        Host::Ip(ip) if reach.allows_now(*ip) => return Ok(vec![SocketAddr::new(*ip, port)]),
        Host::Ip(_) => return Err(ConnectError::NotPublic),
        Host::Name(name) => name.as_str(),
    };
    if reach == Reach::Public && super::is_localhost(name) {
        return Err(ConnectError::NotPublic);
    }
    // `DnsName` refuses a name that ends in a number, so the system
    // resolver never reads it as an address.
    let answer = tokio::net::lookup_host((name, port)).await;
    kept(reach, answer, host_now)
}

/// The addresses of the DNS `answer` a connection under `reach` may go to,
/// in its order, with `own` reading the addresses of this host for
/// `Reach::Public`. Never empty.
fn kept(
    reach: Reach,
    answer: io::Result<impl Iterator<Item = SocketAddr>>,
    own: impl FnOnce() -> Option<Vec<IpAddr>>,
) -> Result<Vec<SocketAddr>, ConnectError> {
    match reach {
        Reach::Any => {
            let addrs: Vec<SocketAddr> = answer
                .map_err(|_no_answer| ConnectError::NoAddress)?
                .collect();
            if addrs.is_empty() {
                return Err(ConnectError::NoAddress);
            }
            Ok(addrs)
        }
        Reach::Public => {
            // A failed lookup reads as a name without a public address, so
            // the outcome does not tell a name that only an internal
            // resolver knows from one that does not exist.
            let Ok(answer) = answer else {
                return Err(ConnectError::NotPublic);
            };
            let own = own().ok_or(ConnectError::NotPublic)?;
            reachable(answer, &own).map_err(|NotPublic| ConnectError::NotPublic)
        }
    }
}

/// A connection by `dial` to the first of `addrs` that takes one, trying
/// each in order. Each gets an equal share of the time left before
/// `deadline`, so one that never answers leaves time for the next, and
/// the last gets all that is left. The error is the last address's, and
/// `Timeout` when it ran out of time.
async fn first<S, F>(
    addrs: &[SocketAddr],
    deadline: Instant,
    dial: impl Fn(SocketAddr) -> F,
) -> Result<S, ConnectError>
where
    F: Future<Output = io::Result<S>>,
{
    let mut last = ConnectError::Connect(io::ErrorKind::AddrNotAvailable);
    for (tried, addr) in addrs.iter().enumerate() {
        let left = u32::try_from(addrs.len().saturating_sub(tried)).unwrap_or(u32::MAX);
        let share = deadline.saturating_duration_since(Instant::now()) / left.max(1);
        match tokio::time::timeout(share, dial(*addr)).await {
            Ok(Ok(stream)) => return Ok(stream),
            Ok(Err(e)) => last = ConnectError::Connect(e.kind()),
            Err(_elapsed) => last = ConnectError::Timeout,
        }
    }
    Err(last)
}

/// The TLS handshake over `stream` for `name`, the certificate it
/// verified and the stream, which the caller closes.
async fn handshake(
    tls: &Tls,
    name: ServerName<'static>,
    stream: TcpStream,
) -> Result<(Option<Vec<u8>>, TlsStream<TcpStream>), ConnectError> {
    let stream = tokio_rustls::TlsConnector::from(Arc::clone(&tls.0))
        .connect(name, stream)
        .await
        .map_err(|e| {
            // tokio-rustls wraps the error of rustls in an `io::Error`.
            match e.get_ref().and_then(|e| e.downcast_ref::<rustls::Error>()) {
                Some(tls) => ConnectError::Tls(tls.clone()),
                None => ConnectError::Handshake(e.kind()),
            }
        })?;
    let certificate = stream
        .get_ref()
        .1
        .peer_certificates()
        .and_then(<[_]>::first)
        .map(|der| der.as_ref().to_vec());
    Ok((certificate, stream))
}

#[cfg(test)]
#[path = "connect_tests.rs"]
mod tests;
