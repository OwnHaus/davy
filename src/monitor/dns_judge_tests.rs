//! How a reply is judged: the CNAME chain and its limits, the type asked,
//! expected values, and the reason's codes, quotes, escapes and length.

use super::dns::{DnsValue, Printable, PrintableName, RecordType};
use super::dns_judge::{DnsFailure, MAX_REASON, cut, judge};
use super::dns_message::{Data, Record, Reply};
use super::name::DnsName;
use super::{Outcome, Reason};
use std::net::Ipv4Addr;

fn owner(name: &str) -> PrintableName {
    let labels = name.split('.').map(str::as_bytes).collect::<Vec<_>>();
    PrintableName::new(&labels)
}

fn record(name: &str, data: Data) -> Record {
    Record {
        owner: owner(name),
        data,
    }
}

fn a(name: &str, last: u8) -> Record {
    record(name, Data::A(Ipv4Addr::new(192, 0, 2, last)))
}

fn cname(name: &str, target: &str) -> Record {
    record(name, Data::Cname(owner(target)))
}

fn txt(name: &str, bytes: &[u8]) -> Record {
    record(name, Data::Txt(Printable::escape(bytes)))
}

fn reply(rcode: u8, records: Vec<Record>) -> Reply {
    Reply {
        rcode,
        truncated: false,
        records,
        capped: false,
    }
}

/// The reason `reply` is down for `example.com`, or `up`.
fn judged(reply: &Reply, record: RecordType, expect: &[&str]) -> String {
    let name = DnsName::parse("example.com").unwrap();
    let expect = DnsValue::parse_all(record, expect).unwrap();
    match judge(reply, &name, record, &expect) {
        Outcome::Up => "up".into(),
        Outcome::Down(reason) => reason.to_string(),
    }
}

#[test]
fn a_code_prints_as_its_name_and_an_unknown_one_as_its_number() {
    assert_eq!(DnsFailure::Rcode(2).to_string(), "DNS SERVFAIL");
    assert_eq!(DnsFailure::Rcode(3).to_string(), "DNS NXDOMAIN");
    assert_eq!(DnsFailure::Rcode(10).to_string(), "DNS NOTZONE");
    assert_eq!(DnsFailure::Rcode(11).to_string(), "DNS rcode 11");
    let refused = reply(5, vec![a("example.com", 1)]);
    assert_eq!(judged(&refused, RecordType::A, &[]), "DNS REFUSED");
}

#[test]
fn only_records_of_the_type_asked_count() {
    let mixed = reply(
        0,
        vec![
            record("example.com", Data::Aaaa("2001:db8::1".parse().unwrap())),
            txt("example.com", b"192.0.2.1"),
        ],
    );
    assert_eq!(
        judged(&mixed, RecordType::A, &[]),
        "no A record in the answer"
    );
    assert_eq!(judged(&mixed, RecordType::Aaaa, &["2001:db8::1"]), "up");
}

#[test]
fn the_chain_is_followed_from_the_name_and_records_of_other_names_do_not_count() {
    let chained = reply(
        0,
        vec![
            a("unrelated.example.org", 9),
            cname("example.com", "one.example.net"),
            cname("one.example.net", "two.example.net"),
            a("two.example.net", 1),
        ],
    );
    assert_eq!(judged(&chained, RecordType::A, &["192.0.2.1"]), "up");
    assert_eq!(
        judged(&chained, RecordType::A, &["192.0.2.9"]),
        "no 192.0.2.9 among 192.0.2.1"
    );
    assert_eq!(
        judged(&chained, RecordType::Cname, &["one.example.net"]),
        "up"
    );
}

#[test]
fn a_cname_check_reads_the_name_s_own_record_and_does_not_follow_the_chain() {
    let chained = reply(
        0,
        vec![
            cname("example.com", "b.example.net"),
            cname("b.example.net", "c.example.net"),
        ],
    );
    assert_eq!(
        judged(&chained, RecordType::Cname, &["c.example.net"]),
        "no c.example.net among b.example.net"
    );
    let elsewhere = reply(0, vec![cname("b.example.net", "c.example.net")]);
    assert_eq!(
        judged(&elsewhere, RecordType::Cname, &[]),
        "no CNAME record in the answer"
    );
}

#[test]
fn an_mx_value_matches_on_both_its_preference_and_its_exchange() {
    let mx = |preference: u16, exchange: &str| {
        record(
            "example.com",
            Data::Mx {
                preference,
                exchange: owner(exchange),
            },
        )
    };
    let mail = reply(0, vec![mx(10, "mail.example.com")]);
    assert_eq!(
        judged(&mail, RecordType::Mx, &["10 mail.example.com"]),
        "up"
    );
    assert_eq!(
        judged(&mail, RecordType::Mx, &["20 mail.example.com"]),
        "no 20 mail.example.com among 10 mail.example.com"
    );
    assert_eq!(
        judged(&mail, RecordType::Mx, &["10 other.example.com"]),
        "no 10 other.example.com among 10 mail.example.com"
    );
}

#[test]
fn a_cname_loop_ends_and_a_chain_past_its_limit_is_not_followed() {
    let looped = reply(
        0,
        vec![
            cname("example.com", "b.example.net"),
            cname("b.example.net", "example.com"),
        ],
    );
    assert_eq!(
        judged(&looped, RecordType::A, &[]),
        "no A record in the answer"
    );

    let step = |i: usize| format!("s{i}.example.net");
    let chain = |steps: usize| {
        let mut records = vec![cname("example.com", &step(1))];
        records.extend((1..steps).map(|i| cname(&step(i), &step(i + 1))));
        records.push(a(&step(steps), 1));
        reply(0, records)
    };
    assert_eq!(judged(&chain(8), RecordType::A, &[]), "up");
    assert_eq!(
        judged(&chain(9), RecordType::A, &[]),
        "no A record in the answer"
    );
}

#[test]
fn a_txt_value_is_quoted_with_its_quotes_escaped_and_not_case_folded() {
    let spf = reply(
        0,
        vec![
            txt("example.com", b"v=spf1 -all"),
            txt("example.com", br#"say "hi", then go"#),
        ],
    );
    assert_eq!(judged(&spf, RecordType::Txt, &["v=spf1 -all"]), "up");
    assert_eq!(
        judged(&spf, RecordType::Txt, &["V=SPF1 -all"]),
        r#"no "V=SPF1 -all" among "v=spf1 -all", "say \"hi\", then go""#
    );
}

#[test]
fn control_bytes_of_a_reply_reach_the_reason_escaped() {
    let hostile = reply(0, vec![txt("example.com", b"ok\r\n\x1b[2Jx\\")]);
    let got = judged(&hostile, RecordType::Txt, &["ok"]);
    assert_eq!(got, r#"no "ok" among "ok\013\010\027[2Jx\\""#);
    assert!(got.bytes().all(|b| matches!(b, b' '..=b'~')));
}

#[test]
fn a_long_reason_is_cut_at_200_characters_and_never_inside_an_escape() {
    let x = |n: usize| "x".repeat(n);
    assert_eq!(cut(&x(250)), x(MAX_REASON));
    assert_eq!(cut(&format!("{}\\001", x(198))), x(198));
    assert_eq!(cut(&format!("{}\\001", x(196))), format!("{}\\001", x(196)));
    assert_eq!(cut(&format!("{}\\\"y", x(199))), x(199));
    assert_eq!(cut(&format!("{}\\\\y", x(198))), format!("{}\\\\", x(198)));

    let bytes = [b"x".repeat(184).as_slice(), b"\x01\x02"].concat();
    let long = reply(0, vec![txt("example.com", &bytes)]);
    let got = judged(&long, RecordType::Txt, &["ok"]);
    let head = format!("no \"ok\" among \"{}", x(184));
    assert_eq!(got, head);
    assert_eq!(got.len(), 199);
}

#[test]
fn a_long_expected_value_leaves_room_for_what_came() {
    let came = reply(0, vec![txt("example.com", b"v=spf1 -all")]);
    let long = "y".repeat(300);
    let got = judged(&came, RecordType::Txt, &[&long]);
    assert_eq!(
        got,
        format!("no \"{}", "y".repeat(99)) + " among \"v=spf1 -all\""
    );
    assert!(got.len() <= MAX_REASON);
}

#[test]
fn a_capped_answer_names_the_first_records_rather_than_listing_them() {
    let mut capped = reply(0, (1..=100).map(|i| a("example.com", i)).collect());
    capped.capped = true;
    assert_eq!(judged(&capped, RecordType::A, &["192.0.2.100"]), "up");
    assert_eq!(
        judged(&capped, RecordType::A, &["192.0.2.200"]),
        "no 192.0.2.200 among the first 100 records"
    );
}

#[test]
fn a_down_answer_is_a_dns_reason() {
    let name = DnsName::parse("example.com").unwrap();
    let got = judge(&reply(3, vec![]), &name, RecordType::A, &[]);
    assert_eq!(got, Outcome::Down(Reason::Dns(DnsFailure::Rcode(3))));
}
