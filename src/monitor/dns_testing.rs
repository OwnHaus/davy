//! A DNS responder for tests: a UDP socket and a TCP listener on one port
//! of 127.0.0.1, each answering a query as a test scripts it, and the
//! bytes of names, records and replies.

use std::{
    net::SocketAddr,
    panic::AssertUnwindSafe,
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
};
use tokio::{
    io::{AsyncReadExt as _, AsyncWriteExt as _},
    net::{TcpListener, UdpSocket},
};

/// The flags of a reply with QR, RD and RA, `NOERROR`.
pub const ANSWER: u16 = 0x8180;
/// The TC bit.
pub const TC: u16 = 0x0200;
pub const TYPE_A: u16 = 1;
pub const TYPE_CNAME: u16 = 5;
pub const TYPE_TXT: u16 = 16;
/// The bytes after the question of a query: its EDNS0 record.
const OPT: usize = 11;

/// `name` in wire form, its labels split at `.`.
#[must_use]
pub fn wire(name: &str) -> Vec<u8> {
    let mut out = Vec::new();
    for label in name.split('.').filter(|l| !l.is_empty()) {
        out.push(u8::try_from(label.len()).unwrap());
        out.extend(label.as_bytes());
    }
    out.push(0);
    out
}

/// A record of class `IN` for `owner`, with a TTL of 300.
#[must_use]
pub fn rr(owner: &str, rtype: u16, rdata: &[u8]) -> Vec<u8> {
    let mut out = wire(owner);
    out.extend(rtype.to_be_bytes());
    out.extend([0, 1, 0, 0, 1, 44]);
    out.extend(u16::try_from(rdata.len()).unwrap().to_be_bytes());
    out.extend(rdata);
    out
}

/// TXT data of one string.
#[must_use]
pub fn txt(text: &[u8]) -> Vec<u8> {
    let mut out = vec![u8::try_from(text.len()).unwrap()];
    out.extend(text);
    out
}

/// The reply to `query` with `flags` and `records` as its answer section:
/// the query's ID and question, without its EDNS0 record.
#[must_use]
pub fn answer(query: &[u8], flags: u16, records: &[Vec<u8>]) -> Vec<u8> {
    let mut out = query[..2].to_vec();
    let count = u16::try_from(records.len()).unwrap();
    for field in [flags, 1, count, 0, 0] {
        out.extend(field.to_be_bytes());
    }
    out.extend(&query[12..query.len() - OPT]);
    for record in records {
        out.extend(record);
    }
    out
}

/// `reply` with its ID turned, so it answers another query.
#[must_use]
pub fn other_id(mut reply: Vec<u8>) -> Vec<u8> {
    reply[0] ^= 0xff;
    reply
}

/// One datagram the responder sends for a query.
pub enum Datagram {
    /// From the port the query went to.
    Reply(Vec<u8>),
    /// From another socket of 127.0.0.1, so from another port.
    Elsewhere(Vec<u8>),
}

/// What the TCP listener does with a query.
pub enum OverTcp {
    Reply(Vec<u8>),
    /// Sends these bytes as they are, without a length in front, and closes.
    Raw(Vec<u8>),
    /// Accepts, reads the query and closes without a reply.
    Close,
    /// Accepts, reads the query and keeps the connection open without a
    /// reply until the responder's runtime ends.
    Hang,
}

type OnUdp = Box<dyn Fn(&[u8]) -> Vec<Datagram> + Send>;
type OnTcp = Box<dyn Fn(&[u8]) -> OverTcp + Send>;

/// A running responder: the address it answers on, and what its tasks saw.
/// A handler that panicked fails the test when this drops, as a panic in a
/// spawned task would otherwise only be printed.
pub struct Responder {
    pub at: SocketAddr,
    seen: Arc<Seen>,
}

#[derive(Default)]
struct Seen {
    queries: AtomicUsize,
    panic: Mutex<Option<String>>,
}

impl Responder {
    /// The queries that came, over UDP and over TCP.
    pub fn queries(&self) -> usize {
        self.seen.queries.load(Ordering::SeqCst)
    }
}

impl Drop for Responder {
    fn drop(&mut self) {
        let panic = self.seen.panic.lock().unwrap().take();
        if let Some(panic) = panic
            && !std::thread::panicking()
        {
            panic!("a handler of the responder panicked: {panic}");
        }
    }
}

/// A responder that answers each query over UDP with the datagrams `udp`
/// gives, and each over TCP as `tcp` says. Its tasks end with the runtime
/// of the test.
pub async fn responder(
    udp: impl Fn(&[u8]) -> Vec<Datagram> + Send + 'static,
    tcp: impl Fn(&[u8]) -> OverTcp + Send + 'static,
) -> Responder {
    let (socket, listener) = one_port().await;
    let at = socket.local_addr().unwrap();
    let seen = Arc::new(Seen::default());
    tokio::spawn(serve_udp(socket, Box::new(udp), Arc::clone(&seen)));
    tokio::spawn(serve_tcp(listener, Box::new(tcp), Arc::clone(&seen)));
    Responder { at, seen }
}

/// A UDP socket and a TCP listener on the same free port, tried again when
/// another test takes the TCP port in between.
async fn one_port() -> (UdpSocket, TcpListener) {
    for _ in 0..50 {
        let socket = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        if let Ok(listener) = TcpListener::bind(socket.local_addr().unwrap()).await {
            return (socket, listener);
        }
    }
    panic!("no port free for both UDP and TCP");
}

/// What `handler` gives for `query`, counted, or None when it panicked,
/// with the panic kept for [`Responder`]'s drop.
fn handled<T>(seen: &Seen, query: &[u8], handler: impl Fn(&[u8]) -> T) -> Option<T> {
    seen.queries.fetch_add(1, Ordering::SeqCst);
    std::panic::catch_unwind(AssertUnwindSafe(|| handler(query)))
        .map_err(|payload| {
            let text = payload
                .downcast_ref::<&str>()
                .map(|s| (*s).to_owned())
                .or_else(|| payload.downcast_ref::<String>().cloned())
                .unwrap_or_default();
            *seen.panic.lock().unwrap() = Some(text);
        })
        .ok()
}

async fn serve_udp(socket: UdpSocket, on: OnUdp, seen: Arc<Seen>) {
    let elsewhere = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let mut buf = vec![0; 65_535];
    while let Ok((n, from)) = socket.recv_from(&mut buf).await {
        for datagram in handled(&seen, &buf[..n], &on).unwrap_or_default() {
            let sent = match datagram {
                Datagram::Reply(bytes) => socket.send_to(&bytes, from).await,
                Datagram::Elsewhere(bytes) => elsewhere.send_to(&bytes, from).await,
            };
            sent.unwrap();
        }
    }
}

async fn serve_tcp(listener: TcpListener, on: OnTcp, seen: Arc<Seen>) {
    let mut held = Vec::new();
    while let Ok((mut stream, _)) = listener.accept().await {
        let mut len = [0; 2];
        if stream.read_exact(&mut len).await.is_err() {
            continue;
        }
        let mut query = vec![0; usize::from(u16::from_be_bytes(len))];
        if stream.read_exact(&mut query).await.is_err() {
            continue;
        }
        match handled(&seen, &query, &on) {
            Some(OverTcp::Reply(reply)) => {
                let mut framed = u16::try_from(reply.len()).unwrap().to_be_bytes().to_vec();
                framed.extend(reply);
                stream.write_all(&framed).await.unwrap();
            }
            Some(OverTcp::Raw(bytes)) => stream.write_all(&bytes).await.unwrap(),
            Some(OverTcp::Hang) => held.push(stream),
            Some(OverTcp::Close) | None => {}
        }
    }
}

/// A TCP handler for a test whose query never goes over TCP.
pub fn never(_query: &[u8]) -> OverTcp {
    panic!("the query went over TCP")
}
