//! Certificates, a TLS server and a client setup for tests of the
//! certificate a check reads. A test root signs each leaf, and the client
//! trusts that root through the platform's verifier at a time the test
//! sets, so a certificate's dates are literals and no test reads the
//! clock.

use aws_lc_rs::{
    rand::{SecureRandom as _, SystemRandom},
    signature::{ECDSA_P256_SHA256_ASN1_SIGNING, EcdsaKeyPair, KeyPair as _},
};
use jiff::{Timestamp, civil::DateTime, tz::TimeZone};
use rustls::{
    ServerConfig,
    client::danger::ServerCertVerifier,
    crypto::{CryptoProvider, aws_lc_rs::default_provider},
    pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer, UnixTime},
    server::{ClientHello, ResolvesServerCert},
    sign::CertifiedKey,
    time_provider::TimeProvider,
};
use std::{
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

const ECDSA_SHA256: &[u8] = &[0x06, 0x08, 0x2a, 0x86, 0x48, 0xce, 0x3d, 0x04, 0x03, 0x02];
const EC_P256: &[u8] = &[
    0x06, 0x07, 0x2a, 0x86, 0x48, 0xce, 0x3d, 0x02, 0x01, 0x06, 0x08, 0x2a, 0x86, 0x48, 0xce, 0x3d,
    0x03, 0x01, 0x07,
];
const COMMON_NAME: &[u8] = &[0x06, 0x03, 0x55, 0x04, 0x03];
const SERVER_AUTH: &[u8] = &[0x06, 0x08, 0x2b, 0x06, 0x01, 0x05, 0x05, 0x07, 0x03, 0x01];

/// A key pair and the certificate of its public key.
pub(crate) struct Issued {
    pub der: Vec<u8>,
    name: String,
    key: EcdsaKeyPair,
    pkcs8: Vec<u8>,
}

/// The time `at`, such as `2030-06-01T00:00:00`, in UTC.
pub(crate) fn utc(at: &str) -> Timestamp {
    let at: DateTime = at.parse().unwrap();
    TimeZone::UTC.to_timestamp(at).unwrap()
}

/// A root named `name`, valid from 2029 to 2039.
pub(crate) fn root(name: &str) -> Issued {
    authority(name, None, ("2029-01-01T00:00:00", "2039-01-01T00:00:00"))
}

/// An intermediate named `name`, valid from mid 2029 to mid 2034, signed
/// by `root`.
pub(crate) fn intermediate(root: &Issued, name: &str) -> Issued {
    authority(
        name,
        Some(root),
        ("2029-06-01T00:00:00", "2034-06-01T00:00:00"),
    )
}

/// A certificate authority named `name`, signed by `signer` or by itself.
fn authority(name: &str, signer: Option<&Issued>, (from, until): (&str, &str)) -> Issued {
    let key = key();
    let mut issued = Issued {
        der: Vec::new(),
        name: name.into(),
        key: key.0,
        pkcs8: key.1,
    };
    let extensions = [
        extension(&[0x55, 0x1d, 0x13], true, &tlv(0x30, &[0x01, 0x01, 0xff])),
        extension(&[0x55, 0x1d, 0x0f], true, &[0x03, 0x02, 0x01, 0x06]),
    ];
    let validity = (utc(from), utc(until));
    issued.der = certificate(
        &issued,
        signer.unwrap_or(&issued),
        validity,
        &extensions.concat(),
    );
    issued
}

/// A leaf for `host`, a DNS name, valid from `not_before` to
/// `not_after`, signed by `root`.
pub(crate) fn leaf(root: &Issued, host: &str, not_before: &str, not_after: &str) -> Issued {
    let san = tlv(0x82, host.as_bytes());
    leaf_for(root, host, &san, (not_before, not_after))
}

/// A leaf for the IP address `ip`, which its subject alternative names
/// hold as an address, valid from `not_before` to `not_after`, signed by
/// `root`.
pub(crate) fn leaf_ip(
    root: &Issued,
    ip: std::net::IpAddr,
    not_before: &str,
    not_after: &str,
) -> Issued {
    let octets = match ip {
        std::net::IpAddr::V4(ip) => ip.octets().to_vec(),
        std::net::IpAddr::V6(ip) => ip.octets().to_vec(),
    };
    let san = tlv(0x87, &octets);
    leaf_for(root, &ip.to_string(), &san, (not_before, not_after))
}

/// A leaf named `host` whose subject alternative name is `san`, one
/// element.
fn leaf_for(
    root: &Issued,
    host: &str,
    san: &[u8],
    (not_before, not_after): (&str, &str),
) -> Issued {
    let key = key();
    let mut issued = Issued {
        der: Vec::new(),
        name: host.into(),
        key: key.0,
        pkcs8: key.1,
    };
    let extensions = [
        extension(&[0x55, 0x1d, 0x13], true, &tlv(0x30, &[])),
        extension(&[0x55, 0x1d, 0x0f], true, &[0x03, 0x02, 0x07, 0x80]),
        extension(&[0x55, 0x1d, 0x25], false, &tlv(0x30, SERVER_AUTH)),
        extension(&[0x55, 0x1d, 0x11], false, &tlv(0x30, san)),
    ];

    let validity = (utc(not_before), utc(not_after));
    issued.der = certificate(&issued, root, validity, &extensions.concat());
    issued
}

fn key() -> (EcdsaKeyPair, Vec<u8>) {
    let pkcs8 = EcdsaKeyPair::generate_pkcs8(&ECDSA_P256_SHA256_ASN1_SIGNING, &SystemRandom::new())
        .unwrap();
    let pair = EcdsaKeyPair::from_pkcs8(&ECDSA_P256_SHA256_ASN1_SIGNING, pkcs8.as_ref()).unwrap();
    (pair, pkcs8.as_ref().to_vec())
}

/// The certificate of `subject`'s key, signed by `issuer`.
fn certificate(
    subject: &Issued,
    issuer: &Issued,
    (not_before, not_after): (Timestamp, Timestamp),
    extensions: &[u8],
) -> Vec<u8> {
    let mut serial = [0u8; 8];
    SystemRandom::new().fill(&mut serial).unwrap();
    serial[0] = serial[0] & 0x7f | 0x01;
    let point = subject.key.public_key().as_ref();
    let tbs = tlv(
        0x30,
        &[
            tlv(0xa0, &tlv(0x02, &[0x02])),
            tlv(0x02, &serial),
            tlv(0x30, ECDSA_SHA256),
            name(&issuer.name),
            tlv(0x30, &[time(not_before), time(not_after)].concat()),
            name(&subject.name),
            tlv(
                0x30,
                &[tlv(0x30, EC_P256), tlv(0x03, &[&[0], point].concat())].concat(),
            ),
            tlv(0xa3, &tlv(0x30, extensions)),
        ]
        .concat(),
    );
    let signature = issuer.key.sign(&SystemRandom::new(), &tbs).unwrap();
    let signature = tlv(0x03, &[&[0], signature.as_ref()].concat());
    tlv(0x30, &[tbs, tlv(0x30, ECDSA_SHA256), signature].concat())
}

fn name(common: &str) -> Vec<u8> {
    let attribute = tlv(0x30, &[COMMON_NAME, &tlv(0x0c, common.as_bytes())].concat());
    tlv(0x30, &tlv(0x31, &attribute))
}

/// UTCTime before 2050 and GeneralizedTime from then on, as RFC 5280 says.
fn time(at: Timestamp) -> Vec<u8> {
    let at = TimeZone::UTC.to_datetime(at);
    if at.year() < 2050 {
        tlv(0x17, at.strftime("%y%m%d%H%M%SZ").to_string().as_bytes())
    } else {
        tlv(0x18, at.strftime("%Y%m%d%H%M%SZ").to_string().as_bytes())
    }
}

fn extension(oid: &[u8], critical: bool, value: &[u8]) -> Vec<u8> {
    let critical: &[u8] = if critical { &[0x01, 0x01, 0xff] } else { &[] };
    tlv(
        0x30,
        &[&tlv(0x06, oid), critical, &tlv(0x04, value)].concat(),
    )
}

/// One DER element of tag `tag`.
pub(crate) fn tlv(tag: u8, content: &[u8]) -> Vec<u8> {
    let len = content.len();
    let mut out = vec![tag];
    match u8::try_from(len) {
        Ok(short) if short < 0x80 => out.push(short),
        Ok(byte) => out.extend([0x81, byte]),
        Err(_) => out.extend(
            [0x82]
                .iter()
                .chain(&u16::try_from(len).unwrap().to_be_bytes()),
        ),
    }
    out.extend_from_slice(content);
    out
}

pub(crate) fn provider() -> Arc<CryptoProvider> {
    Arc::new(default_provider())
}

/// A clock a test sets, which the TLS setup of its client reads.
#[derive(Debug)]
pub(crate) struct Clock(AtomicU64);

impl Clock {
    /// A clock at `at`, such as `2030-06-01T00:00:00`, in UTC.
    pub(crate) fn at(at: &str) -> Arc<Self> {
        let clock = Arc::new(Self(AtomicU64::new(0)));
        clock.set(at);
        clock
    }

    /// Moves the clock to `at`.
    pub(crate) fn set(&self, at: &str) {
        let secs = u64::try_from(utc(at).as_second()).unwrap();
        self.0.store(secs, Ordering::SeqCst);
    }
}

impl TimeProvider for Clock {
    fn current_time(&self) -> Option<UnixTime> {
        let secs = self.0.load(Ordering::SeqCst);
        Some(UnixTime::since_unix_epoch(Duration::from_secs(secs)))
    }
}

/// The platform's verifier, trusting `root` beside the platform's roots.
pub(crate) fn trusting(root: &Issued) -> Arc<dyn ServerCertVerifier> {
    let root = CertificateDer::from(root.der.clone());
    let verifier =
        rustls_platform_verifier::Verifier::new_with_extra_roots([root], provider()).unwrap();
    Arc::new(verifier)
}

/// The chain a test server presents, which a test may replace between two
/// handshakes. A session the server resumes keeps the chain it began with.
#[derive(Debug)]
pub(crate) struct Presented(Mutex<Arc<CertifiedKey>>);

impl Presented {
    /// A server's chain, `chain`, its leaf first.
    pub(crate) fn new(chain: &[&Issued]) -> Arc<Self> {
        Arc::new(Self(Mutex::new(certified(chain))))
    }

    /// Presents `chain`, its leaf first, from the next full handshake on.
    pub(crate) fn present(&self, chain: &[&Issued]) {
        *self.0.lock().unwrap() = certified(chain);
    }
}

impl ResolvesServerCert for Presented {
    fn resolve(&self, _: ClientHello<'_>) -> Option<Arc<CertifiedKey>> {
        Some(self.0.lock().unwrap().clone())
    }
}

fn certified(chain: &[&Issued]) -> Arc<CertifiedKey> {
    let key = PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(chain[0].pkcs8.clone()));
    let key = provider().key_provider.load_private_key(key).unwrap();
    let chain = chain
        .iter()
        .map(|issued| CertificateDer::from(issued.der.clone()))
        .collect();
    Arc::new(CertifiedKey::new(chain, key))
}

/// Serves `leaf` and its `root` over TLS on a local port, answering each
/// request with `200` and `ok`, and returns the port. A client that refuses
/// the certificate ends the connection, and the server takes the next.
pub(crate) async fn serve(leaf: &Issued, root: &Issued) -> u16 {
    serve_chain(&[leaf, root]).await.0
}

/// Like [`serve`] with `chain`, its leaf first, and the handle that
/// replaces it. The server resumes sessions, as most servers do.
pub(crate) async fn serve_chain(chain: &[&Issued]) -> (u16, Arc<Presented>) {
    let presented = Presented::new(chain);
    let config = ServerConfig::builder_with_provider(provider())
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_no_client_auth()
        .with_cert_resolver(presented.clone());
    let acceptor = tokio_rustls::TlsAcceptor::from(Arc::new(config));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        loop {
            let (tcp, _) = listener.accept().await.unwrap();
            let acceptor = acceptor.clone();
            tokio::spawn(async move {
                if let Ok(mut tls) = acceptor.accept(tcp).await {
                    answer(&mut tls).await;
                }
            });
        }
    });
    (port, presented)
}

/// Reads one request's head and answers `200` with `ok`.
async fn answer(stream: &mut (impl tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin)) {
    let mut head = Vec::new();
    let mut buf = [0u8; 1024];
    while !head.windows(4).any(|w| w == b"\r\n\r\n") {
        match stream.read(&mut buf).await {
            Ok(0) | Err(_) => return,
            Ok(n) => head.extend_from_slice(&buf[..n]),
        }
    }
    let reply = b"HTTP/1.1 200 OK\r\ncontent-length: 2\r\nconnection: close\r\n\r\nok";
    if stream.write_all(reply).await.is_ok() {
        stream.shutdown().await.unwrap_or_default();
    }
}

/// What a test server saw of one TLS client.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Seen {
    /// The name the client sent in SNI.
    pub sni: Option<String>,
    /// The application protocols the client offered.
    pub alpn: Option<Vec<Vec<u8>>>,
    /// Whether the handshake was full, not a resumed session.
    pub full: bool,
    /// Whether the client sent `close_notify` before it closed.
    pub close_notify: bool,
}

/// Serves `chain`, its leaf first, over TLS on a local port, resuming
/// sessions as most servers do, and returns the port and what the server
/// saw of each client, in order, once the client closed.
pub(crate) async fn serve_seen(
    chain: &[&Issued],
) -> (u16, tokio::sync::mpsc::UnboundedReceiver<Seen>) {
    let config = ServerConfig::builder_with_provider(provider())
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_no_client_auth()
        .with_cert_resolver(Arc::new(Presented(Mutex::new(certified(chain)))));
    let config = Arc::new(config);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
    tokio::spawn(async move {
        loop {
            let (tcp, _) = listener.accept().await.unwrap();
            let acceptor =
                tokio_rustls::LazyConfigAcceptor::new(rustls::server::Acceptor::default(), tcp);
            let start = acceptor.await.unwrap();
            let hello = start.client_hello();
            let sni = hello.server_name().map(str::to_owned);
            let alpn = hello
                .alpn()
                .map(|offered| offered.map(<[u8]>::to_vec).collect());
            let mut tls = start.into_stream(Arc::clone(&config)).await.unwrap();
            let full = tls.get_ref().1.handshake_kind() != Some(rustls::HandshakeKind::Resumed);
            let close_notify = matches!(tls.read(&mut [0u8; 1]).await, Ok(0));
            let seen = Seen {
                sni,
                alpn,
                full,
                close_notify,
            };
            tx.send(seen).unwrap();
        }
    });
    (port, rx)
}
