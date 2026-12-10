//! DNS checks against a responder in the test process: the answer along a
//! CNAME chain, error codes and missing values, datagrams that are not
//! ours, the deadline, a long reply, the retry over TCP and how it fails,
//! and the resolvers the reach refuses.

use super::dns::{DnsValue, RecordType};
use super::dns_check::{
    self, Datagrams, Failed, Resolver, check, chosen, first_nameserver, received,
};
use super::dns_message::Query;
use super::dns_testing::{
    ANSWER, Datagram, OverTcp, Responder, TC, TYPE_A, TYPE_CNAME, TYPE_TXT, answer, never,
    other_id, responder, rr, txt, wire,
};
use super::name::DnsName;
use super::{Outcome, Reason};
use crate::net::Reach;
use crate::test_support::scratch;
use std::{
    io,
    net::{Ipv4Addr, SocketAddr},
    time::Duration,
};
use tokio::time::{Instant, Interval, interval};

/// Ample for a local responder, so only a test that waits runs into it.
const AMPLE: Duration = Duration::from_secs(10);

fn name(s: &str) -> DnsName {
    DnsName::parse(s).unwrap()
}

fn values(record: RecordType, all: &[&str]) -> Vec<DnsValue> {
    DnsValue::parse_all(record, all).unwrap()
}

fn a(ip: [u8; 4]) -> Vec<u8> {
    rr("www.example.com", TYPE_A, &ip)
}

/// The outcome of a check of `asked` under `Reach::Any` at `resolver`.
async fn outcome(
    resolver: SocketAddr,
    asked: &str,
    record: RecordType,
    expect: &[&str],
) -> Outcome {
    let with = Resolver::new(Reach::Any);
    let expect = values(record, expect);
    check(&with, &name(asked), record, &expect, Some(resolver), AMPLE)
        .await
        .outcome
}

fn shown(outcome: &Outcome) -> String {
    match outcome {
        Outcome::Up => "up".into(),
        Outcome::Down(reason) => reason.to_string(),
    }
}

/// A responder that answers every query over UDP with `flags` and
/// `records`, and never over TCP.
async fn answering(flags: u16, records: Vec<Vec<u8>>) -> Responder {
    responder(
        move |q| vec![Datagram::Reply(answer(q, flags, &records))],
        never,
    )
    .await
}

#[tokio::test]
async fn the_records_along_the_cname_chain_are_judged_and_others_are_not() {
    let records = vec![
        rr("www.example.com", TYPE_CNAME, &wire("web.example.net")),
        rr("web.example.net", TYPE_A, &[192, 0, 2, 1]),
        rr("other.example.org", TYPE_A, &[192, 0, 2, 9]),
    ];
    let r = answering(ANSWER, records).await;
    let at = r.at;
    let up = outcome(at, "WWW.Example.com", RecordType::A, &["192.0.2.1"]).await;
    assert_eq!(up, Outcome::Up);
    let missing = outcome(at, "www.example.com", RecordType::A, &["192.0.2.9"]).await;
    assert_eq!(shown(&missing), "no 192.0.2.9 among 192.0.2.1");
    let cname = outcome(
        at,
        "www.example.com",
        RecordType::Cname,
        &["web.example.net"],
    )
    .await;
    assert_eq!(cname, Outcome::Up);
}

#[tokio::test]
async fn nxdomain_and_an_unknown_code_are_down_with_the_code() {
    let r = answering(ANSWER | 0x3, vec![]).await;
    let got = outcome(r.at, "www.example.com", RecordType::A, &[]).await;
    assert_eq!(shown(&got), "DNS NXDOMAIN");
    let r = answering(ANSWER | 0xb, vec![]).await;
    let got = outcome(r.at, "www.example.com", RecordType::A, &[]).await;
    assert_eq!(shown(&got), "DNS rcode 11");
}

#[tokio::test]
async fn an_answer_without_the_type_or_the_value_is_down() {
    let r = answering(ANSWER, vec![a([192, 0, 2, 1]), a([192, 0, 2, 2])]).await;
    let at = r.at;
    let got = outcome(at, "www.example.com", RecordType::Txt, &[]).await;
    assert_eq!(shown(&got), "no TXT record in the answer");
    let got = outcome(
        at,
        "www.example.com",
        RecordType::A,
        &["192.0.2.1", "192.0.2.3"],
    )
    .await;
    assert_eq!(shown(&got), "no 192.0.2.3 among 192.0.2.1, 192.0.2.2");
    let got = outcome(at, "www.example.com", RecordType::A, &[]).await;
    assert_eq!(got, Outcome::Up);
}

/// The reply from another port comes first, the one with another ID next,
/// and both say an address the check would report as missing.
#[tokio::test]
async fn a_reply_from_another_port_or_with_another_id_is_dropped() {
    let r = responder(
        |q| {
            vec![
                Datagram::Elsewhere(answer(q, ANSWER, &[a([192, 0, 2, 66])])),
                Datagram::Reply(other_id(answer(q, ANSWER, &[a([192, 0, 2, 77])]))),
                Datagram::Reply(answer(q, ANSWER, &[a([192, 0, 2, 1])])),
            ]
        },
        never,
    )
    .await;
    let got = outcome(r.at, "www.example.com", RecordType::A, &["192.0.2.1"]).await;
    assert_eq!(got, Outcome::Up);
}

/// A datagram that is not ours every 400 ms from the start, without end.
struct NotOurs {
    every: Interval,
    seen: u32,
}

impl Datagrams for NotOurs {
    async fn next(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.every.tick().await;
        self.seen += 1;
        buf[..4].copy_from_slice(b"\0\0\0\0");
        Ok(4)
    }
}

#[tokio::test(start_paused = true)]
async fn datagrams_that_are_not_ours_never_move_the_deadline() {
    let query = Query::new(7, name("example.com"), RecordType::A);
    let start = Instant::now();
    let mut from = NotOurs {
        every: interval(Duration::from_millis(400)),
        seen: 0,
    };
    let deadline = start + Duration::from_secs(5);
    let got = tokio::time::timeout(
        Duration::from_secs(6),
        received(&query, deadline, &mut from),
    )
    .await
    .expect("the wait went past the deadline");
    assert_eq!(got, Err(Failed::Timeout));
    assert_eq!(start.elapsed(), Duration::from_secs(5));
    assert_eq!(from.seen, 13);
}

/// 32 TXT records of 250 bytes, about 8 KB, far past the 1,232 bytes the
/// query offers, as a server may send over UDP anyway.
#[tokio::test]
async fn a_reply_longer_than_the_size_offered_is_read_whole() {
    let records = (b'A'..b'A' + 32)
        .map(|c| rr("example.com", TYPE_TXT, &txt(&[c; 250])))
        .collect::<Vec<_>>();
    let r = answering(ANSWER, records).await;
    let want = String::from_utf8(vec![b'A' + 31; 250]).unwrap();
    let got = outcome(r.at, "example.com", RecordType::Txt, &[&want]).await;
    assert_eq!(got, Outcome::Up);
}

/// The truncated reply says 192.0.2.66, which the check never uses.
#[tokio::test]
async fn a_truncated_reply_is_asked_again_over_tcp_and_its_records_never_used() {
    let r = responder(
        |q| {
            vec![Datagram::Reply(answer(
                q,
                ANSWER | TC,
                &[a([192, 0, 2, 66])],
            ))]
        },
        |q| OverTcp::Reply(answer(q, ANSWER, &[a([192, 0, 2, 1])])),
    )
    .await;
    let at = r.at;
    let got = outcome(at, "www.example.com", RecordType::A, &["192.0.2.1"]).await;
    assert_eq!(got, Outcome::Up);
    let got = outcome(at, "www.example.com", RecordType::A, &["192.0.2.66"]).await;
    assert_eq!(shown(&got), "no 192.0.2.66 among 192.0.2.1");
}

/// The outcome of a check whose UDP reply is truncated and whose TCP
/// listener does as `tcp` says.
async fn retried(tcp: impl Fn(&[u8]) -> OverTcp + Send + 'static) -> String {
    let r = responder(|q| vec![Datagram::Reply(answer(q, ANSWER | TC, &[]))], tcp).await;
    shown(&outcome(r.at, "www.example.com", RecordType::A, &[]).await)
}

#[tokio::test]
async fn a_reply_over_tcp_that_is_not_ours_or_truncated_fails_and_names_tcp() {
    let not_ours = retried(|q| OverTcp::Reply(other_id(answer(q, ANSWER, &[])))).await;
    assert_eq!(
        not_ours,
        "connection failed: DNS over TCP: the reply is not the answer to the query"
    );
    let truncated = retried(|q| OverTcp::Reply(answer(q, ANSWER | TC, &[]))).await;
    assert_eq!(
        truncated,
        "connection failed: DNS over TCP: the reply is truncated too"
    );
    let closed = retried(|_| OverTcp::Close).await;
    assert_eq!(
        closed,
        "connection failed: DNS over TCP: the server closed the connection"
    );
}

/// The listener reads the query and never answers. It pauses the clock
/// once the query has come over TCP, so the exchange over UDP runs on the
/// real clock and the deadline then comes without a wait.
#[tokio::test]
async fn a_retry_that_gets_no_reply_over_tcp_times_out_and_names_tcp() {
    let start = Instant::now();
    let got = retried(|_| {
        tokio::time::pause();
        OverTcp::Hang
    })
    .await;
    assert_eq!(got, "connection failed: DNS over TCP: timeout");
    let waited = start.elapsed();
    assert!(waited >= AMPLE && waited < AMPLE * 2, "{waited:?}");
}

/// A handler panics in a task of the responder, which the runtime only
/// prints, so the responder fails the test when it drops.
#[tokio::test]
#[should_panic(expected = "a handler of the responder panicked: the query went over TCP")]
async fn a_query_over_tcp_to_a_responder_that_never_takes_one_fails_the_test() {
    let got = retried(never).await;
    assert_eq!(
        got,
        "connection failed: DNS over TCP: the server closed the connection"
    );
}

#[tokio::test]
async fn a_short_or_empty_reply_over_tcp_fails_and_names_tcp() {
    let short = retried(|_| OverTcp::Raw(vec![0, 100, 0x12, 0x34, 0x81])).await;
    assert_eq!(
        short,
        "connection failed: DNS over TCP: the server closed the connection"
    );
    let half_length = retried(|_| OverTcp::Raw(vec![0])).await;
    assert_eq!(
        half_length,
        "connection failed: DNS over TCP: the server closed the connection"
    );
    let empty = retried(|_| OverTcp::Raw(vec![0, 0])).await;
    assert_eq!(
        empty,
        "connection failed: DNS over TCP: the reply is not the answer to the query"
    );
}

/// The listener is gone, so the retry is refused.
#[tokio::test]
async fn a_retry_refused_over_tcp_names_tcp() {
    let socket = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let at = socket.local_addr().unwrap();
    let serve = async {
        let mut buf = vec![0; 512];
        let (n, from) = socket.recv_from(&mut buf).await.unwrap();
        let reply = answer(&buf[..n], ANSWER | TC, &[]);
        socket.send_to(&reply, from).await.unwrap();
    };
    let (got, ()) = tokio::join!(outcome(at, "www.example.com", RecordType::A, &[]), serve);
    assert_eq!(
        shown(&got),
        "connection failed: DNS over TCP: connection refused"
    );
}

/// A resolv.conf in a fresh folder holding `text`.
fn resolv_conf(text: &str) -> std::path::PathBuf {
    let dir = scratch("resolv-conf");
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("resolv.conf");
    std::fs::write(&path, text).unwrap();
    path
}

/// `chosen` makes no socket, so a refusal it misses sends nothing.
#[tokio::test]
async fn the_system_resolver_is_refused_under_public_before_any_socket() {
    let resolved = resolv_conf("# systemd-resolved\nnameserver 127.0.0.53\noptions edns0\n");
    let deadline = Instant::now() + AMPLE;
    let public = Resolver::reading(Reach::Public, &resolved);
    assert_eq!(
        chosen(&public, None, deadline).await,
        Err(Reason::NotPublic)
    );
    let any = Resolver::reading(Reach::Any, &resolved);
    let system = SocketAddr::from((Ipv4Addr::new(127, 0, 0, 53), 53));
    assert_eq!(chosen(&any, None, deadline).await, Ok(system));
}

/// The responder is on 127.0.0.1, so a regression asks only it.
#[tokio::test]
async fn a_resolver_refused_under_public_gets_no_query() {
    let r = answering(ANSWER, vec![a([192, 0, 2, 1])]).await;
    let with = Resolver::new(Reach::Public);
    let asked = name("www.example.com");
    let got = check(&with, &asked, RecordType::A, &[], Some(r.at), AMPLE).await;
    assert_eq!(got.outcome, Outcome::Down(Reason::NotPublic));
    assert_eq!(r.queries(), 0);
    let with = Resolver::new(Reach::Any);
    let got = check(&with, &asked, RecordType::A, &[], Some(r.at), AMPLE).await;
    assert_eq!(got.outcome, Outcome::Up);
    assert_eq!(r.queries(), 1);
}

#[tokio::test]
async fn a_host_without_a_nameserver_is_down_with_the_file_named() {
    let empty = resolv_conf("search example.com\n");
    let with = Resolver::reading(Reach::Any, &empty);
    let got = check(&with, &name("example.com"), RecordType::A, &[], None, AMPLE).await;
    assert_eq!(
        shown(&got.outcome),
        "connection failed: this host names no nameserver in /etc/resolv.conf"
    );
}

/// A FIFO blocks whoever opens it for reading until a writer comes, so it
/// is never opened. The timeout is short only so that a check that does
/// open it fails fast; the writer opened after it frees that read.
#[cfg(unix)]
#[tokio::test]
async fn a_resolv_conf_that_is_not_a_regular_file_is_not_read() {
    use std::os::unix::fs::OpenOptionsExt as _;
    let dir = scratch("resolv-conf-fifo");
    std::fs::create_dir_all(&dir).unwrap();
    let fifo = dir.join("resolv.conf");
    nix::unistd::mkfifo(&fifo, nix::sys::stat::Mode::S_IRWXU).unwrap();
    let with = Resolver::reading(Reach::Any, &fifo);
    let short = Duration::from_millis(500);
    let got = check(&with, &name("example.com"), RecordType::A, &[], None, short).await;
    let writer = std::fs::OpenOptions::new()
        .write(true)
        .custom_flags(nix::libc::O_NONBLOCK)
        .open(&fifo);
    assert_eq!(
        shown(&got.outcome),
        "connection failed: this host names no nameserver in /etc/resolv.conf"
    );
    assert!(writer.is_err(), "the FIFO was opened for reading");
    assert_eq!(dns_check::system_resolver(&dir), None);
}

#[test]
fn the_first_nameserver_that_parses_without_a_zone_is_read_on_port_53() {
    let text = "# comment\nsearch lan\nnameserver not-an-address\nnameserver fe80::1%en0\nnameserver 192.0.2.53\n";
    assert_eq!(
        first_nameserver(text),
        Some("192.0.2.53:53".parse().unwrap())
    );
    assert_eq!(
        first_nameserver("nameserver fe80::1\n"),
        Some("[fe80::1]:53".parse().unwrap())
    );
    assert_eq!(first_nameserver("domain lan\n"), None);
}

#[test]
fn a_byte_that_is_not_utf8_hides_no_nameserver() {
    let path = resolv_conf("");
    std::fs::write(&path, b"# caf\xe9\nnameserver 192.0.2.53\n").unwrap();
    assert_eq!(
        dns_check::system_resolver(&path),
        Some("192.0.2.53:53".parse().unwrap())
    );
}

/// 64 KiB is 65,536 bytes. The address of the line cut there would read
/// as `192.168.1.1`.
#[test]
fn only_the_first_64_kib_are_read_and_a_line_cut_there_is_dropped() {
    let path = resolv_conf("");
    let line = "nameserver 192.168.1.10\n";
    let pad = |n: usize| format!("#{}\n", "x".repeat(n - 2));
    let cut = format!("{}{line}", pad(65_536 - 22));
    std::fs::write(&path, &cut).unwrap();
    assert_eq!(dns_check::system_resolver(&path), None);
    let past = format!("{}{line}", pad(65_536));
    std::fs::write(&path, &past).unwrap();
    assert_eq!(dns_check::system_resolver(&path), None);
    let whole = format!("{}{line}", pad(65_536 - 24));
    std::fs::write(&path, format!("{whole}# more past the end\n")).unwrap();
    assert_eq!(
        dns_check::system_resolver(&path),
        Some("192.168.1.10:53".parse().unwrap())
    );
}

/// Every string in the JSON `payload`, at any depth.
fn strings(payload: &str) -> Vec<String> {
    fn walk(value: &serde_json::Value, out: &mut Vec<String>) {
        match value {
            serde_json::Value::String(s) => out.push(s.clone()),
            serde_json::Value::Array(all) => all.iter().for_each(|v| walk(v, out)),
            serde_json::Value::Object(all) => all.values().for_each(|v| walk(v, out)),
            _ => {}
        }
    }
    let mut out = Vec::new();
    walk(&serde_json::from_str(payload).unwrap(), &mut out);
    out
}

/// A TXT record with a carriage return, a line break, an escape sequence,
/// a NUL and `<!channel>`, and a CNAME to a name whose label holds a NUL,
/// reach the check row, the incident and the webhook, Slack and e-mail
/// notices only escaped, Slack's with `<` and `>` as entities too.
#[tokio::test]
async fn control_bytes_of_a_reply_reach_the_check_row_and_every_notice_escaped() {
    let hostile = txt(b"ok\r\n\x1b[2J\0<!channel>");
    let txt_reason = r#"no "ok" among "ok\013\010\027[2J\000<!channel>""#;
    escaped_everywhere(
        RecordType::Txt,
        "ok",
        rr("example.com", TYPE_TXT, &hostile),
        txt_reason,
    )
    .await;
    let target = wire("a\0b.example.net");
    let cname_reason = r"no ok.example.net among a\000b.example.net";
    escaped_everywhere(
        RecordType::Cname,
        "ok.example.net",
        rr("example.com", TYPE_CNAME, &target),
        cname_reason,
    )
    .await;
}

async fn escaped_everywhere(record: RecordType, expected: &str, answered: Vec<u8>, reason: &str) {
    use crate::alert::{Destination, EmailAddress, store as channels};
    let r = answering(ANSWER, vec![answered]).await;
    let at = r.at;
    let c = super::checkin_store_tests::memory();
    let hook = super::CheckUrl::parse("https://hooks.example/x").unwrap();
    let mail = EmailAddress::parse("ops@example.com").unwrap();
    for to in [
        Destination::Webhook(hook.clone()),
        Destination::Slack(hook),
        Destination::Email(mail),
    ] {
        channels::add(&c, Some(1), &to, false, 0).unwrap();
    }
    let expect = values(record, &[expected]);
    let target = super::Target::Dns {
        name: name("example.com"),
        record,
        expect: expect.clone(),
        resolver: Some(at),
        timeout: AMPLE,
    };
    let m = super::NewMonitor::new("dns", target, None).unwrap();
    let id = super::store::add(&c, 1, &m, 0).unwrap().id;
    let with = Resolver::new(Reach::Any);
    for at_ms in [1_000, 2_000] {
        let got = check(
            &with,
            &name("example.com"),
            record,
            &expect,
            Some(at),
            AMPLE,
        )
        .await;
        assert!(super::store::checked(&c, id, at_ms, &got, true).unwrap());
    }
    let column = |sql: &str| -> Vec<String> {
        c.prepare(sql)
            .unwrap()
            .query_map([], |r| r.get(0))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap()
    };
    assert_eq!(
        column("SELECT reason FROM checks ORDER BY at"),
        [reason, reason]
    );
    assert_eq!(column("SELECT reason FROM incidents"), [reason]);
    let slack = reason.replace('<', "&lt;").replace('>', "&gt;");
    let payloads = column("SELECT payload FROM notifications ORDER BY channel_id");
    assert_eq!(payloads.len(), 3);
    for (payload, shown) in payloads.iter().zip([reason, &slack, reason]) {
        let all = strings(payload);
        assert!(all.iter().any(|s| s.contains(shown)), "{payload}");
        assert!(
            all.iter().all(|s| !s.contains(['\r', '\x1b', '\0'])),
            "{payload}"
        );
    }
    assert!(!payloads[1].contains("<!channel>"), "{}", payloads[1]);
}
