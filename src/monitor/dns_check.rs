//! DNS checks: one query to one resolver over UDP, asked again over TCP
//! when the reply is truncated, then judged by `dns_judge` ("DNS checks"
//! in `docs/design.md`).

use super::{
    Outcome, Reason,
    cert::Certificate,
    check::Checked,
    dns::{DNS_PORT, DnsValue, RecordType},
    dns_judge,
    dns_message::{BadReply, MAX_REPLY, Query, Reply},
    name::DnsName,
    tcp,
};
use crate::net::Reach;
use std::{
    io::{self, ErrorKind},
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr},
    path::{Path, PathBuf},
    time::Duration,
};
use tokio::{
    io::{AsyncReadExt as _, AsyncWriteExt as _},
    net::{TcpStream, UdpSocket},
    time::{Instant, timeout_at},
};

/// Where a check without `--resolver` finds its resolver.
pub const RESOLV_CONF: &str = "/etc/resolv.conf";
/// Bytes of `/etc/resolv.conf` read, far more than any holds.
const MAX_RESOLV_CONF: u64 = 64 * 1024;

/// What DNS checks ask with: the reach a resolver must pass, and the file
/// that names the resolver of a check without one.
#[derive(Clone, Debug)]
pub struct Resolver {
    reach: Reach,
    resolv_conf: PathBuf,
}

impl Resolver {
    #[must_use]
    pub fn new(reach: Reach) -> Self {
        Self::reading(reach, Path::new(RESOLV_CONF))
    }

    /// Like `new`, with `resolv_conf` in place of `/etc/resolv.conf`, so a
    /// test can name the system resolver.
    #[must_use]
    pub fn reading(reach: Reach, resolv_conf: &Path) -> Self {
        Self {
            reach,
            resolv_conf: resolv_conf.to_owned(),
        }
    }
}

/// The address of the first `nameserver` line of resolv.conf `text` whose
/// address parses, on port 53. A line whose address has a zone after `%`
/// is passed over, as a link-local address without its zone names no one
/// resolver, and a zone cannot be kept, as `--resolver` refuses one too.
/// Search domains and options are not read, as a check asks for the name
/// as written.
#[must_use]
pub fn first_nameserver(text: &str) -> Option<SocketAddr> {
    text.lines().find_map(|line| {
        let mut words = line.split_whitespace();
        if words.next() != Some("nameserver") {
            return None;
        }
        let ip = words.next()?.parse::<IpAddr>().ok()?;
        Some(SocketAddr::new(ip, DNS_PORT))
    })
}

/// The first nameserver of the resolv.conf at `path`, read now, or `None`
/// when it is not a regular file, cannot be read or names none. A FIFO or a
/// device would block the read, so only a regular file is opened. Bytes
/// that are not UTF-8 are read as U+FFFD, so one of them in a comment
/// cannot hide the nameservers. When the file runs past
/// [`MAX_RESOLV_CONF`] bytes, the line cut at the end is dropped, so a cut
/// address such as `192.168.1.1` of `192.168.1.10` is never asked.
#[must_use]
pub fn system_resolver(path: &Path) -> Option<SocketAddr> {
    use std::io::Read as _;
    if !std::fs::metadata(path).ok()?.is_file() {
        return None;
    }
    let mut bytes = Vec::new();
    std::fs::File::open(path)
        .and_then(|f| f.take(MAX_RESOLV_CONF + 1).read_to_end(&mut bytes))
        .ok()?;
    let cap = usize::try_from(MAX_RESOLV_CONF).unwrap_or(usize::MAX);
    if bytes.len() > cap {
        let end = bytes
            .get(..cap)
            .and_then(|kept| kept.iter().rposition(|&b| b == b'\n'))
            .map_or(0, |at| at + 1);
        bytes.truncate(end);
    }
    first_nameserver(&String::from_utf8_lossy(&bytes))
}

/// Asks `resolver`, or the first nameserver of resolv.conf read now, for
/// the `record` of `name` within `timeout`, and judges the reply against
/// `expect`. `ms` is the time to the reply or the failure. `status` and
/// `url` stay empty, as a DNS check has no status and no certificate.
pub async fn check(
    with: &Resolver,
    name: &DnsName,
    record: RecordType,
    expect: &[DnsValue],
    resolver: Option<SocketAddr>,
    timeout: Duration,
) -> Checked {
    let start = Instant::now();
    let outcome = match asked(with, name, record, resolver, start + timeout).await {
        Ok(reply) => dns_judge::judge(&reply, name, record, expect),
        Err(reason) => Outcome::Down(reason),
    };
    Checked {
        outcome,
        status: None,
        ms: i64::try_from(start.elapsed().as_millis()).unwrap_or(i64::MAX),
        certificate: Certificate::None,
        url: None,
    }
}

/// The reply that answers the query, over TCP when the one over UDP is
/// truncated, or why none came by `deadline`.
async fn asked(
    with: &Resolver,
    name: &DnsName,
    record: RecordType,
    resolver: Option<SocketAddr>,
    deadline: Instant,
) -> Result<Reply, Reason> {
    let resolver = chosen(with, resolver, deadline).await?;
    let query = Query::new(random_id()?, name.clone(), record);
    let reply = over_udp(resolver, &query, deadline)
        .await
        .map_err(|e| e.reason(false))?;
    if !reply.truncated {
        return Ok(reply);
    }
    over_tcp(resolver, &query, deadline)
        .await
        .map_err(|e| e.reason(true))
}

/// `resolver`, or the first nameserver of resolv.conf read by `deadline`,
/// when the reach lets the check ask it. No socket is made here.
pub(super) async fn chosen(
    with: &Resolver,
    resolver: Option<SocketAddr>,
    deadline: Instant,
) -> Result<SocketAddr, Reason> {
    let resolver = match resolver {
        Some(resolver) => resolver,
        None => system(&with.resolv_conf, deadline).await?,
    };
    if with.reach.allows_resolver(resolver) {
        Ok(resolver)
    } else {
        Err(Reason::NotPublic)
    }
}

/// The first nameserver of the resolv.conf at `path`, read on a blocking
/// thread by `deadline`, as a hung network mount could stall the read.
async fn system(path: &Path, deadline: Instant) -> Result<SocketAddr, Reason> {
    let path = path.to_owned();
    let read = tokio::task::spawn_blocking(move || system_resolver(&path));
    match timeout_at(deadline, read).await {
        Ok(read) => read.ok().flatten().ok_or_else(|| {
            Reason::Connect("this host names no nameserver in /etc/resolv.conf".into())
        }),
        Err(_elapsed) => Err(Reason::Connect(
            "/etc/resolv.conf was not read within the timeout".into(),
        )),
    }
}

fn random_id() -> Result<u16, Reason> {
    let mut id = [0; 2];
    getrandom::fill(&mut id)
        .map_err(|_no_rng| Reason::Connect("the system gave no random query ID".into()))?;
    Ok(u16::from_be_bytes(id))
}

/// Why no usable reply came.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum Failed {
    Timeout,
    Io(ErrorKind),
    Malformed(&'static str),
    NotOurs,
    Truncated,
}

impl From<io::Error> for Failed {
    fn from(e: io::Error) -> Self {
        Self::Io(e.kind())
    }
}

impl Failed {
    /// The reason, in Davy's own words, with `over TCP` named for the
    /// retry, as RFC 2181 section 9 keeps a truncated answer from use.
    fn reason(self, tcp: bool) -> Reason {
        let text = match self {
            Self::Timeout if !tcp => return Reason::Timeout,
            Self::Timeout => "timeout".to_owned(),
            Self::Io(ErrorKind::UnexpectedEof) => "the server closed the connection".to_owned(),
            Self::Io(kind) => tcp::refused(kind).to_owned(),
            Self::Malformed(why) => format!("the DNS reply is malformed: {why}"),
            Self::NotOurs => "the reply is not the answer to the query".to_owned(),
            Self::Truncated => "the reply is truncated too".to_owned(),
        };
        Reason::Connect(if tcp {
            format!("DNS over TCP: {text}")
        } else {
            text
        })
    }
}

/// A fresh socket connected to `resolver`, so the kernel drops datagrams
/// from any other address or port and the source port is new each time.
async fn over_udp(resolver: SocketAddr, query: &Query, deadline: Instant) -> Result<Reply, Failed> {
    let sent = async {
        let local: IpAddr = if resolver.is_ipv4() {
            Ipv4Addr::UNSPECIFIED.into()
        } else {
            Ipv6Addr::UNSPECIFIED.into()
        };
        let socket = UdpSocket::bind((local, 0)).await?;
        socket.connect(resolver).await?;
        socket.send(&query.to_bytes()).await?;
        Ok(socket)
    };
    let socket = timeout_at(deadline, sent)
        .await
        .unwrap_or(Err(Failed::Timeout))?;
    received(query, deadline, &mut &socket).await
}

/// Where datagrams come from: a connected socket, or a script in a test.
pub(super) trait Datagrams {
    /// The next datagram, written into `buf`, and its length.
    fn next(&mut self, buf: &mut [u8]) -> impl Future<Output = io::Result<usize>> + Send;
}

impl Datagrams for &UdpSocket {
    fn next(&mut self, buf: &mut [u8]) -> impl Future<Output = io::Result<usize>> + Send {
        self.recv(buf)
    }
}

/// The first datagram from `from`, read into a buffer of [`MAX_REPLY`]
/// bytes, that answers `query`. A datagram that is not ours is dropped and
/// the wait goes on, but never past `deadline`, however many come.
pub(super) async fn received(
    query: &Query,
    deadline: Instant,
    from: &mut impl Datagrams,
) -> Result<Reply, Failed> {
    let receive = async {
        let mut buf = vec![0; MAX_REPLY];
        loop {
            let n = from.next(&mut buf).await?;
            match query.read_reply(buf.get(..n).unwrap_or_default()) {
                Ok(reply) => return Ok(reply),
                Err(BadReply::NotOurs) => {}
                Err(BadReply::Malformed(why)) => return Err(Failed::Malformed(why)),
            }
        }
    };
    timeout_at(deadline, receive)
        .await
        .unwrap_or(Err(Failed::Timeout))
}

/// The query again over one TCP connection, by `deadline`. Nothing else
/// can come on that connection, so a reply that is not ours or is
/// truncated again fails.
async fn over_tcp(resolver: SocketAddr, query: &Query, deadline: Instant) -> Result<Reply, Failed> {
    let exchange = async {
        let mut stream = TcpStream::connect(resolver).await?;
        let message = query.to_bytes();
        let len = u16::try_from(message.len())
            .map_err(|_too_long| Failed::Malformed("query too long"))?;
        let mut framed = Vec::with_capacity(2 + message.len());
        framed.extend(len.to_be_bytes());
        framed.extend(message);
        stream.write_all(&framed).await?;
        let mut len = [0; 2];
        stream.read_exact(&mut len).await?;
        let mut buf = vec![0; usize::from(u16::from_be_bytes(len))];
        stream.read_exact(&mut buf).await?;
        match query.read_reply(&buf) {
            Ok(reply) if reply.truncated => Err(Failed::Truncated),
            Ok(reply) => Ok(reply),
            Err(BadReply::NotOurs) => Err(Failed::NotOurs),
            Err(BadReply::Malformed(why)) => Err(Failed::Malformed(why)),
        }
    };
    timeout_at(deadline, exchange)
        .await
        .unwrap_or(Err(Failed::Timeout))
}
