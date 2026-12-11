//! A local RDAP server over TLS for the tests of the RDAP task. A test
//! sets the raw answer of each path, and the server keeps the path and the
//! `Accept` header of each request, so a test counts what the task asked.
//! Each answer closes its connection. A plain server without TLS stands
//! for a hop over `http`.

use super::tls_testing::{Issued, Presented, provider};
use rustls::ServerConfig;
use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

/// The most bytes of a request's head the server reads.
const HEAD: usize = 16 * 1024;

/// One request the server saw.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Asked {
    pub path: String,
    pub accept: Option<String>,
}

#[derive(Debug, Default)]
struct Shared {
    answers: HashMap<String, Vec<u8>>,
    asked: Vec<Asked>,
}

/// A running server: its port, the answers it gives and what it saw.
#[derive(Clone, Debug)]
pub(crate) struct Registry {
    pub port: u16,
    shared: Arc<Mutex<Shared>>,
}

impl Registry {
    /// Serves `chain`, its leaf first, on a local port. A path without an
    /// answer gets `500`.
    pub(crate) async fn start(chain: &[&Issued]) -> Self {
        let config = ServerConfig::builder_with_provider(provider())
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_no_client_auth()
            .with_cert_resolver(Presented::new(chain));
        Self::listen(Some(tokio_rustls::TlsAcceptor::from(Arc::new(config)))).await
    }

    /// Serves plain HTTP on a local port, as [`Registry::start`] does over
    /// TLS.
    pub(crate) async fn plain() -> Self {
        Self::listen(None).await
    }

    async fn listen(acceptor: Option<tokio_rustls::TlsAcceptor>) -> Self {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let shared = Arc::new(Mutex::new(Shared::default()));
        let held = Arc::clone(&shared);
        tokio::spawn(async move {
            loop {
                let (mut tcp, _) = listener.accept().await.unwrap();
                let acceptor = acceptor.clone();
                let shared = Arc::clone(&held);
                tokio::spawn(async move {
                    match acceptor {
                        Some(acceptor) => {
                            if let Ok(mut tls) = acceptor.accept(tcp).await {
                                serve(&mut tls, &shared).await;
                            }
                        }
                        None => serve(&mut tcp, &shared).await,
                    }
                });
            }
        });
        Self { port, shared }
    }

    /// Answers `path` with the raw bytes `response` from now on. An empty
    /// `response` never comes: the connection stays open without a byte.
    pub(crate) fn answer(&self, path: &str, response: Vec<u8>) {
        let mut shared = self.shared.lock().unwrap();
        shared.answers.insert(path.to_owned(), response);
    }

    /// The requests seen so far, oldest first.
    pub(crate) fn asked(&self) -> Vec<Asked> {
        self.shared.lock().unwrap().asked.clone()
    }

    /// The paths of the requests seen so far, oldest first.
    pub(crate) fn paths(&self) -> Vec<String> {
        self.asked().into_iter().map(|a| a.path).collect()
    }
}

/// A raw answer with `status`, such as `200 OK`, the extra header lines
/// `headers`, each ending in CRLF, and `body`.
pub(crate) fn raw(status: &str, headers: &str, body: &[u8]) -> Vec<u8> {
    let mut out = format!(
        "HTTP/1.1 {status}\r\ncontent-type: application/rdap+json\r\n\
         content-length: {}\r\n{headers}connection: close\r\n\r\n",
        body.len()
    )
    .into_bytes();
    out.extend_from_slice(body);
    out
}

/// A `200` with the JSON `body`.
pub(crate) fn json(body: &str) -> Vec<u8> {
    raw("200 OK", "", body.as_bytes())
}

/// Reads one request's head, keeps what it asked, and writes its answer.
async fn serve(
    stream: &mut (impl tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin),
    shared: &Mutex<Shared>,
) {
    let mut head = Vec::new();
    let mut buf = [0u8; 1024];
    while !head.windows(4).any(|w| w == b"\r\n\r\n") && head.len() < HEAD {
        match stream.read(&mut buf).await {
            Ok(0) | Err(_) => return,
            Ok(n) => head.extend_from_slice(&buf[..n]),
        }
    }
    let head = String::from_utf8_lossy(&head);
    let path = head.split(' ').nth(1).unwrap_or_default().to_owned();
    let accept = head.lines().find_map(|line| {
        let (name, value) = line.split_once(':')?;
        name.eq_ignore_ascii_case("accept")
            .then(|| value.trim().to_owned())
    });
    let reply = {
        let mut shared = shared.lock().unwrap();
        shared.asked.push(Asked {
            path: path.clone(),
            accept,
        });
        shared
            .answers
            .get(&path)
            .cloned()
            .unwrap_or_else(|| raw("500 Internal Server Error", "", b""))
    };
    if reply.is_empty() {
        std::future::pending::<()>().await;
    }
    if stream.write_all(&reply).await.is_ok() {
        stream.shutdown().await.unwrap_or_default();
    }
}
