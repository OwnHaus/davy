//! Local stand-ins for the hosts the new channel kinds send to, so a test
//! reads each request byte for byte and sets each answer, and no test
//! reaches a real service. A fake serves TLS on an ephemeral port of
//! 127.0.0.1 with a certificate of a test root for the host it stands for,
//! and its client resolves that host to 127.0.0.1 and trusts that root at
//! a time the test sets, so no test reads the clock.

pub(super) mod github;
pub(super) mod linear;
pub(super) mod pagerduty;
pub(super) mod teams;

use crate::{
    monitor::tls_testing::{Clock, Issued, Presented, leaf, provider, root, trusting},
    net,
};
use rustls::ServerConfig;
use std::{
    collections::VecDeque,
    sync::{Arc, Mutex},
};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

/// The most bytes of a request the fake reads.
const MOST: usize = 256 * 1024;

/// One request a fake saw.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Request {
    pub method: String,
    pub path: String,
    /// Each header as sent, its name in lower case, in the order sent.
    pub headers: Vec<(String, String)>,
    pub body: String,
}

/// What a fake answers to a request, given the status a test queued and
/// the requests before it with the status each was given: the status it
/// sends, header lines, each ending in CRLF, and a body. The fake adds the
/// status line, `content-length` and `connection`.
type Answer = fn(u16, &Request, &[(u16, Request)]) -> (u16, String, String);

/// The status a test queues for an answer that is lost: the fake keeps the
/// request and closes the connection without a word, as a timeout or a
/// broken connection leaves a sender.
pub(super) const LOST: u16 = 0;

#[derive(Default)]
struct Shared {
    statuses: VecDeque<u16>,
    seen: Vec<(u16, Request)>,
}

/// A running fake of `host`.
pub(super) struct Server {
    pub port: u16,
    host: &'static str,
    root: Issued,
    shared: Arc<Mutex<Shared>>,
}

impl Server {
    /// Serves `host` on an ephemeral port, answering with `answer` the
    /// status a test queued, and `202` once none is left.
    pub(super) async fn start(host: &'static str, answer: Answer) -> Self {
        let root = root("Davy Test Root");
        let leaf = leaf(&root, host, "2030-01-01T00:00:00", "2031-01-01T00:00:00");
        let config = ServerConfig::builder_with_provider(provider())
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_no_client_auth()
            .with_cert_resolver(Presented::new(&[&leaf, &root]));
        let acceptor = tokio_rustls::TlsAcceptor::from(Arc::new(config));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let shared = Arc::new(Mutex::new(Shared::default()));
        let held = Arc::clone(&shared);
        tokio::spawn(async move {
            loop {
                let (tcp, _) = listener.accept().await.unwrap();
                let (acceptor, shared) = (acceptor.clone(), Arc::clone(&held));
                tokio::spawn(async move {
                    if let Ok(mut tls) = acceptor.accept(tcp).await {
                        serve(&mut tls, &shared, answer).await;
                    }
                });
            }
        });
        Self {
            port,
            host,
            root,
            shared,
        }
    }

    /// Queues the statuses of the next answers, in order.
    pub(super) fn answer(&self, statuses: &[u16]) {
        self.shared
            .lock()
            .unwrap()
            .statuses
            .extend(statuses.iter().copied());
    }

    /// Every request seen so far, the oldest first.
    pub(super) fn seen(&self) -> Vec<Request> {
        let shared = self.shared.lock().unwrap();
        shared.seen.iter().map(|(_, r)| r.clone()).collect()
    }

    /// The URL of `path` on this fake.
    pub(super) fn url(&self, path: &str) -> String {
        format!("https://{}:{}{path}", self.host, self.port)
    }

    /// A client with `reach` that reaches this fake by its host name.
    pub(super) fn client(&self, reach: net::Reach) -> net::Client {
        net::Client::with_tls(
            reach,
            net::Follow::Any(0),
            &[self.host],
            trusting(&self.root),
            Clock::at("2030-06-01T00:00:00"),
        )
        .unwrap()
    }
}

/// Reads one request from `stream`, keeps it and answers it.
async fn serve(
    stream: &mut (impl tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin),
    shared: &Mutex<Shared>,
    answer: Answer,
) {
    let Some(request) = read(stream).await else {
        return;
    };
    let (status, headers, body) = {
        let mut shared = shared.lock().unwrap();
        let queued = shared.statuses.pop_front().unwrap_or(202);
        let answered = answer(queued, &request, &shared.seen);
        shared.seen.push((queued, request));
        answered
    };
    if status == LOST {
        return;
    }
    let reply = format!(
        "HTTP/1.1 {status} Fake\r\n{headers}content-length: {}\r\nconnection: close\r\n\r\n{body}",
        body.len()
    );
    if stream.write_all(reply.as_bytes()).await.is_ok() {
        stream.shutdown().await.unwrap_or_default();
    }
}

/// One request: its head up to the blank line, then as many bytes of body
/// as its `content-length` says.
async fn read(stream: &mut (impl tokio::io::AsyncRead + Unpin)) -> Option<Request> {
    let mut bytes = Vec::new();
    let mut buf = [0u8; 4096];
    let end = loop {
        if let Some(at) = bytes.windows(4).position(|w| w == b"\r\n\r\n") {
            break at;
        }
        let n = stream.read(&mut buf).await.ok().filter(|&n| n > 0)?;
        bytes.extend_from_slice(&buf[..n]);
        if bytes.len() > MOST {
            return None;
        }
    };
    let head = String::from_utf8(bytes[..end].to_vec()).ok()?;
    let mut lines = head.split("\r\n");
    let mut start = lines.next()?.split(' ');
    let (method, path) = (start.next()?.to_owned(), start.next()?.to_owned());
    let headers: Vec<(String, String)> = lines
        .filter_map(|line| line.split_once(':'))
        .map(|(name, value)| (name.to_ascii_lowercase(), value.trim().to_owned()))
        .collect();
    let length: usize = headers
        .iter()
        .find(|(name, _)| name == "content-length")
        .map_or(Some(0), |(_, v)| v.parse().ok())?;
    let mut body = bytes[end + 4..].to_vec();
    while body.len() < length.min(MOST) {
        let n = stream.read(&mut buf).await.ok().filter(|&n| n > 0)?;
        body.extend_from_slice(&buf[..n]);
    }
    Some(Request {
        method,
        path,
        headers,
        body: String::from_utf8(body).ok()?,
    })
}
