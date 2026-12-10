use super::dns::RecordType;
use super::dns_message::{BadReply, Data, MAX_REPLY, Query, Reply};
use super::name::DnsName;
use crate::test_support::fixture;

const ID: u16 = 0x1234;
/// `example.com` as the question of [`reply`] writes it, at offset 12.
const ASKED: &[u8] = b"\x07example\x03com\x00";
/// A compression pointer to the question's name.
const AT_ASKED: &[u8] = &[0xc0, 0x0c];
/// The offset of the first record [`reply`] writes.
const FIRST: u8 = 29;

fn query(id: u16, name: &str, record: RecordType) -> Query {
    Query::new(id, DnsName::parse(name).unwrap(), record)
}

/// A response to `example.com A` with ID [`ID`], the given flags and
/// answer count, and `records` after the question.
fn reply(flags: u16, answers: u16, records: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    for field in [ID, flags, 1, answers, 0, 0] {
        out.extend(field.to_be_bytes());
    }
    out.extend(ASKED);
    out.extend([0, 1, 0, 1]);
    out.extend(records);
    out
}

fn rr(owner: &[u8], rtype: u16, rdata: &[u8]) -> Vec<u8> {
    let mut out = owner.to_vec();
    out.extend(rtype.to_be_bytes());
    out.extend([0, 1, 0, 0, 1, 44]);
    out.extend(u16::try_from(rdata.len()).unwrap().to_be_bytes());
    out.extend(rdata);
    out
}

fn read(records: &[u8], answers: u16) -> Result<Reply, BadReply> {
    query(ID, "example.com", RecordType::A).read_reply(&reply(0x8180, answers, records))
}

fn shown(reply: &Reply) -> Vec<String> {
    reply
        .records
        .iter()
        .map(|r| {
            let kind = match r.data {
                Data::A(_) => "A",
                Data::Aaaa(_) => "AAAA",
                Data::Cname(_) => "CNAME",
                Data::Ns(_) => "NS",
                Data::Mx { .. } => "MX",
                Data::Txt(_) => "TXT",
            };
            format!("{} {kind} {}", r.owner, r.data)
        })
        .collect()
}

#[test]
fn the_query_asks_one_question_with_rd_and_edns0() {
    let bytes = query(0x6678, "example.com", RecordType::A).to_bytes();
    assert_eq!(
        bytes,
        b"\x66\x78\x01\x00\x00\x01\x00\x00\x00\x00\x00\x01\
          \x07example\x03com\x00\x00\x01\x00\x01\
          \x00\x00\x29\x04\xd0\x00\x00\x00\x00\x00\x00"
    );
    let txt = query(0x0102, "_dmarc.ietf.org", RecordType::Txt).to_bytes();
    assert_eq!(
        &txt[12..33],
        b"\x06_dmarc\x04ietf\x03org\x00\x00\x10\x00\x01"
    );
}

#[test]
fn the_query_writes_a_label_of_63_bytes_after_its_length() {
    let label = "a".repeat(63);
    let bytes = query(0x0001, &format!("{label}.com"), RecordType::A).to_bytes();
    assert_eq!(
        &bytes[12..],
        b"\x3faaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa\
          \x03com\x00\x00\x01\x00\x01\
          \x00\x00\x29\x04\xd0\x00\x00\x00\x00\x00\x00"
    );
}

const DKIM: &str = "v=DKIM1; k=rsa; p=MIIBIjANBgkqhkiG9w0BAQEFAAOCAQ8AMIIBCgKCAQEAj6T5sl/RwdSqGoYWaWaFbS2UAeyPrEmd0gogocmRfS441qwR8/0KB81Hw89P0l4YiFRrXYk7NVIGfyCRHAYYZUzCkGeOysI2EjgzLFhd/NEsbRzOEc/kWkK/RO6JFq/5lOn6M9AZw/ap9tds4JG9ApgNNdSpPxp9DmvpsOSgNMVflRxQFrk3kdS4RNAPKu/OPoA7dlR/A/pECryjRoYgENtDXzdnK70HgCekems6UDzxDj61cjyoKoXtEMF/QsaHEQ1Gjfv014rDJBsubk/kT5VqHkWHa/ia68Z5r228Ety/wFfQNjXTx/J7KGZ9GkZlKED659eiJcLnWcKDSiQlhwIDAQAB";

/// A reply in `e2e/fixtures/dns/` and the query it answers.
struct Capture {
    file: &'static str,
    id: u16,
    name: &'static str,
    record: RecordType,
}

const fn capture(file: &'static str, id: u16, name: &'static str, record: RecordType) -> Capture {
    Capture {
        file,
        id,
        name,
        record,
    }
}

/// The queries of `e2e/fixtures/dns/README.md`.
const CAPTURES: [Capture; 12] = [
    capture("a", 0x6678, "example.com", RecordType::A),
    capture("aaaa", 0x5d1d, "example.com", RecordType::Aaaa),
    capture("cname", 0x9aca, "www.github.com", RecordType::Cname),
    capture("a-via-cname", 0xf623, "www.github.com", RecordType::A),
    capture("mx", 0x0f92, "ietf.org", RecordType::Mx),
    capture("mx-null", 0xff6c, "example.com", RecordType::Mx),
    capture("ns", 0xb1c4, "example.com", RecordType::Ns),
    capture("txt", 0xf806, "example.com", RecordType::Txt),
    capture(
        "txt-split",
        0x9bea,
        "google._domainkey.github.com",
        RecordType::Txt,
    ),
    capture("a-dnssec", 0xfcd3, "example.com", RecordType::A),
    capture("nodata", 0x489b, "no-such-name.example.com", RecordType::A),
    capture("nxdomain", 0xc2b7, "no-such-name.iana.org", RecordType::A),
];

/// The reply in `e2e/fixtures/dns/{file}.bin`, read as the answer to the
/// query it was captured for.
fn captured(file: &str) -> Reply {
    let c = CAPTURES.iter().find(|c| c.file == file).unwrap();
    let bytes = fixture(&format!("dns/{file}.bin"));
    query(c.id, c.name, c.record).read_reply(&bytes).unwrap()
}

#[test]
fn each_record_type_reads_from_a_reply_of_a_real_resolver() {
    let read = |file: &str| shown(&captured(file));
    let two_a = [
        "example.com A 172.66.147.243",
        "example.com A 104.20.23.154",
    ];
    assert_eq!(read("a"), two_a);
    assert_eq!(
        read("aaaa"),
        [
            "example.com AAAA 2606:4700:10::6814:179a",
            "example.com AAAA 2606:4700:10::ac42:93f3",
        ]
    );
    assert_eq!(read("cname"), ["www.github.com CNAME github.com"]);
    assert_eq!(
        read("a-via-cname"),
        [
            "www.github.com CNAME github.com",
            "github.com A 4.159.197.192"
        ]
    );
    assert_eq!(read("mx"), ["ietf.org MX 0 mx.ietf.org"]);
    assert_eq!(read("mx-null"), ["example.com MX 0 ."]);
    assert_eq!(
        read("ns"),
        [
            "example.com NS elliott.ns.cloudflare.com",
            "example.com NS hera.ns.cloudflare.com",
        ]
    );
    assert_eq!(
        read("txt"),
        [
            "example.com TXT v=spf1 -all",
            "example.com TXT _k2n1y4vw3qtb4skdx9e7dxt97qrmmq9",
        ]
    );
    assert_eq!(
        read("txt-split"),
        [format!("google._domainkey.github.com TXT {DKIM}")]
    );
    assert_eq!(read("a-dnssec"), two_a);
    assert_eq!(read("nodata"), [""; 0]);
    assert_eq!(read("nxdomain"), [""; 0]);
    for c in &CAPTURES {
        let got = captured(c.file);
        let rcode = if c.file == "nxdomain" { 3 } else { 0 };
        assert_eq!(
            (got.rcode, got.truncated, got.capped),
            (rcode, false, false),
            "{}",
            c.file
        );
    }
}

#[test]
fn every_prefix_of_a_real_reply_is_refused_or_read_whole() {
    for &Capture {
        file,
        id,
        name,
        record,
    } in &CAPTURES
    {
        let bytes = fixture(&format!("dns/{file}.bin"));
        let query = query(id, name, record);
        let whole = query.read_reply(&bytes).unwrap();
        for n in 0..bytes.len() {
            match query.read_reply(&bytes[..n]) {
                Ok(read) => assert_eq!(read, whole, "{file} cut to {n}"),
                Err(BadReply::NotOurs) => assert!(n < 12 + name.len() + 6, "{file} cut to {n}"),
                Err(BadReply::Malformed(e)) => assert_eq!(e, "the reply ends inside a record"),
            }
        }
    }
}

#[test]
fn a_reply_to_another_query_is_not_ours() {
    let a = reply(0x8180, 0, &[]);
    let cases = [
        (
            "another ID",
            query(0x4321, "example.com", RecordType::A),
            a.clone(),
        ),
        (
            "another type",
            query(ID, "example.com", RecordType::Aaaa),
            a.clone(),
        ),
        (
            "another name",
            query(ID, "example.org", RecordType::A),
            a.clone(),
        ),
        ("a parent name", query(ID, "com", RecordType::A), a.clone()),
        (
            "a query",
            query(ID, "example.com", RecordType::A),
            reply(0x0100, 0, &[]),
        ),
        (
            "another opcode",
            query(ID, "example.com", RecordType::A),
            reply(0x8900, 0, &[]),
        ),
        (
            "a header",
            query(ID, "example.com", RecordType::A),
            a[..12].to_vec(),
        ),
        ("nothing", query(ID, "example.com", RecordType::A), vec![]),
    ];
    for (what, query, bytes) in cases {
        assert_eq!(query.read_reply(&bytes), Err(BadReply::NotOurs), "{what}");
    }
    let mut two = a.clone();
    two[5] = 2;
    two.extend(&a[12..]);
    let ours = query(ID, "example.com", RecordType::A);
    assert_eq!(
        ours.read_reply(&two),
        Err(BadReply::NotOurs),
        "two questions"
    );
    let mut class = a.clone();
    class[28] = 3;
    assert_eq!(ours.read_reply(&class), Err(BadReply::NotOurs), "class CH");
    let mut long = a;
    long.resize(MAX_REPLY + 1, 0);
    assert_eq!(ours.read_reply(&long), Err(BadReply::NotOurs), "too long");
    assert!(ours.read_reply(&long[..MAX_REPLY]).is_ok());
}

#[test]
fn the_name_of_the_question_matches_in_any_case() {
    let mut bytes = reply(0x8180, 1, &rr(AT_ASKED, 1, &[192, 0, 2, 1]));
    bytes[13..20].copy_from_slice(b"ExAmPlE");
    let got = query(ID, "example.com", RecordType::A)
        .read_reply(&bytes)
        .unwrap();
    assert_eq!(shown(&got), ["example.com A 192.0.2.1"]);
}

/// A bare header with ID [`ID`], the given flags and counts of questions
/// and answers.
fn header(flags: u16, questions: u16, answers: u16) -> Vec<u8> {
    [ID, flags, questions, answers, 0, 0]
        .iter()
        .flat_map(|f| f.to_be_bytes())
        .collect()
}

#[test]
fn an_error_with_no_question_and_no_answer_is_read_as_its_code() {
    let ours = query(ID, "example.com", RecordType::A);
    let formerr = Reply {
        rcode: 1,
        truncated: false,
        records: vec![],
        capped: false,
    };
    assert_eq!(ours.read_reply(&header(0x8181, 0, 0)), Ok(formerr));
    let mut with_opt = header(0x8181, 0, 0);
    with_opt[11] = 1;
    with_opt.extend(rr(b"\x00", 41, &[]));
    assert_eq!(ours.read_reply(&with_opt).map(|r| r.rcode), Ok(1));
    let cases = [
        ("NOERROR", header(0x8180, 0, 0)),
        ("an answer", header(0x8181, 0, 1)),
        ("a query", header(0x0101, 0, 0)),
        ("another opcode", header(0x8901, 0, 0)),
    ];
    for (what, bytes) in cases {
        assert_eq!(ours.read_reply(&bytes), Err(BadReply::NotOurs), "{what}");
    }
    let other = query(0x4321, "example.com", RecordType::A);
    assert_eq!(
        other.read_reply(&header(0x8181, 0, 0)),
        Err(BadReply::NotOurs),
        "another ID"
    );
}

#[test]
fn a_truncated_reply_is_read_no_further_than_its_question() {
    let bytes = reply(0x8380, 3, b"\xff\xff\xff");
    let got = query(ID, "example.com", RecordType::A)
        .read_reply(&bytes)
        .unwrap();
    let want = Reply {
        rcode: 0,
        truncated: true,
        records: vec![],
        capped: false,
    };
    assert_eq!(got, want);
}

#[test]
fn a_truncated_error_keeps_its_code_and_no_records() {
    let bytes = reply(0x8382, 1, &rr(AT_ASKED, 1, &[192, 0, 2, 1]));
    let got = query(ID, "example.com", RecordType::A)
        .read_reply(&bytes)
        .unwrap();
    let want = Reply {
        rcode: 2,
        truncated: true,
        records: vec![],
        capped: false,
    };
    assert_eq!(got, want);
}

#[test]
fn a_compression_loop_is_refused() {
    let back = Err(BadReply::Malformed(
        "a compression pointer that does not point back",
    ));
    assert_eq!(
        read(&rr(&[0xc0, FIRST], 1, &[192, 0, 2, 1]), 1),
        back,
        "to itself"
    );
    assert_eq!(
        read(&rr(&[1, b'a', 0xc0, FIRST], 1, &[192, 0, 2, 1]), 1),
        back,
        "into its own labels"
    );
    // The first record's data points at the second record's owner, which
    // points back at that data.
    let data = FIRST + 2 + 10;
    let mut records = rr(AT_ASKED, 99, &[0xc0, data + 2]);
    records.extend(rr(&[0xc0, data], 5, AT_ASKED));
    assert_eq!(read(&records, 2), back, "two pointers at each other");
}

#[test]
fn a_pointer_into_the_header_is_refused() {
    // Counts chosen so that offset 7 reads as the name `a`: the low byte of
    // ANCOUNT is 1, NSCOUNT is `a` and 0. The question is a pointer there.
    let mut bytes = Vec::new();
    for field in [ID, 0x8180, 1, 1, 0x6100, 0] {
        bytes.extend(field.to_be_bytes());
    }
    bytes.extend([0xc0, 0x07, 0, 1, 0, 1]);
    bytes.extend(rr(b"\x01a\x00", 1, &[192, 0, 2, 1]));
    assert_eq!(
        query(ID, "a", RecordType::A).read_reply(&bytes),
        Err(BadReply::NotOurs),
        "in the question"
    );
    assert_eq!(
        read(&rr(&[0xc0, 0x07], 1, &[192, 0, 2, 1]), 1),
        Err(BadReply::Malformed("a compression pointer into the header")),
        "in an owner"
    );
}

#[test]
fn a_forward_pointer_is_refused() {
    let next = FIRST + 2 + 10 + 2;
    let mut records = rr(AT_ASKED, 5, &[0xc0, next]);
    records.extend(rr(b"\x03www\xc0\x0c", 1, &[192, 0, 2, 1]));
    assert_eq!(
        read(&records, 2),
        Err(BadReply::Malformed(
            "a compression pointer that does not point back"
        ))
    );
}

/// A record whose data holds a chain of `pointers` pointers, the first to
/// the question's name and each later one to the one before it, then a
/// record whose owner points at the last, `pointers + 1` jumps in all.
fn chain(pointers: u16) -> Vec<u8> {
    let data = u16::from(FIRST) + 2 + 10;
    let mut links = vec![0xc0, 0x0c];
    for i in 1..pointers {
        links.extend((0xc000 | (data + 2 * (i - 1))).to_be_bytes());
    }
    let mut records = rr(AT_ASKED, 99, &links);
    records.extend(rr(
        &(0xc000 | (data + 2 * (pointers - 1))).to_be_bytes(),
        1,
        &[192, 0, 2, 1],
    ));
    records
}

#[test]
fn a_name_reads_through_64_pointers_and_no_more() {
    let got = read(&chain(63), 2).unwrap();
    assert_eq!(shown(&got), ["example.com A 192.0.2.1"]);
    assert_eq!(
        read(&chain(64), 2),
        Err(BadReply::Malformed(
            "a name with more than 64 compression pointers"
        ))
    );
}

/// A name of labels of `a` with the given lengths, ending in the root.
fn name(lens: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    for &len in lens {
        out.push(len);
        out.extend(std::iter::repeat_n(b'a', usize::from(len)));
    }
    out.push(0);
    out
}

#[test]
fn a_name_holds_255_bytes_and_no_more() {
    let long = Err(BadReply::Malformed("a name longer than 255 bytes"));
    let got = read(&rr(&name(&[63, 63, 63, 61]), 1, &[192, 0, 2, 1]), 1).unwrap();
    assert_eq!(got.records[0].owner.as_str().len(), 253);
    assert_eq!(
        read(&rr(&name(&[63, 63, 63, 62]), 1, &[192, 0, 2, 1]), 1),
        long
    );
    // The same limit holds for a name put together through a pointer.
    let through = |first: &[u8]| {
        let mut records = rr(&name(first), 1, &[192, 0, 2, 1]);
        let mut owner = name(&[63]);
        owner.pop();
        owner.extend([0xc0, FIRST]);
        records.extend(rr(&owner, 1, &[192, 0, 2, 1]));
        read(&records, 2)
    };
    let got = through(&[63, 63, 61]).unwrap();
    assert_eq!(got.records[1].owner.as_str().len(), 253);
    assert_eq!(through(&[63, 63, 62]), long);
}

#[test]
fn a_label_of_an_extended_type_is_refused() {
    for kind in [0x40, 0x80] {
        assert_eq!(
            read(&rr(&[kind | 1, 0], 1, &[192, 0, 2, 1]), 1),
            Err(BadReply::Malformed(
                "a label of another type than a length or a pointer"
            )),
            "{kind:#x}"
        );
    }
}

#[test]
fn opt_rrsig_dname_and_other_classes_are_skipped() {
    let mut records = rr(b"\x00", 41, &[0, 10, 0, 4, 1, 2, 3, 4]);
    records.extend(rr(AT_ASKED, 46, &[0xff; 40]));
    records.extend(rr(AT_ASKED, 39, b"\x07example\x03net\x00"));
    let mut chaos = rr(AT_ASKED, 16, b"\x03bad");
    chaos[5] = 3;
    records.extend(chaos);
    records.extend(rr(b"\x03www\xc0\x0c", 5, b"\x03www\x07example\x03net\x00"));
    let got = read(&records, 5).unwrap();
    assert_eq!(shown(&got), ["www.example.com CNAME www.example.net"]);
}

fn many(count: u16) -> Vec<u8> {
    let mut records = Vec::new();
    for i in 1..=count {
        let [hi, lo] = i.to_be_bytes();
        records.extend(rr(AT_ASKED, 1, &[10, 0, hi, lo]));
    }
    records
}

#[test]
fn a_reply_of_150_records_is_read_to_100() {
    let got = read(&many(150), 150).unwrap();
    assert!(got.capped);
    assert_eq!(got.records.len(), 100);
    assert_eq!(shown(&got)[0], "example.com A 10.0.0.1");
    assert_eq!(shown(&got)[99], "example.com A 10.0.0.100");
    // The records after the hundredth are never read.
    let mut broken = many(100);
    broken.extend(b"\xff\xff");
    assert_eq!(read(&broken, 150).unwrap().records.len(), 100);
    let exact = read(&many(100), 100).unwrap();
    assert!(!exact.capped);
}

#[test]
fn control_bytes_and_bytes_outside_ascii_are_escaped() {
    let mut records = rr(
        b"\x07A\0.b\\\xff\n\xc0\x0c",
        16,
        b"\x10\n\x1b\0<!channel>\\\xc3\xa9",
    );
    records.extend(rr(AT_ASKED, 5, b"\x03a.b\x07Example\x03com\x00"));
    records.extend(rr(AT_ASKED, 15, b"\x00\x0a\x02\x7f\x20\x00"));
    let got = read(&records, 3).unwrap();
    assert_eq!(
        shown(&got),
        [
            r"a\000\046b\\\255\010.example.com TXT \010\027\000<!channel>\\\195\169",
            r"example.com CNAME a\046b.example.com",
            r"example.com MX 10 \127\032",
        ]
    );
}

#[test]
fn separators_in_a_name_print_as_ddd_and_stay_in_a_txt_value() {
    let mut records = rr(b"\x0ba b,c\"d;(e)\xc0\x0c", 5, b"\x03www\xc0\x0c");
    records.extend(rr(AT_ASKED, 16, b"\x0ba b,c\"d;(e)"));
    let got = read(&records, 2).unwrap();
    assert_eq!(
        shown(&got),
        [
            r"a\032b\044c\034d\059\040e\041.example.com CNAME www.example.com",
            r#"example.com TXT a b,c"d;(e)"#,
        ]
    );
    let Data::Cname(target) = &got.records[0].data else {
        panic!("{:?}", got.records[0]);
    };
    let www = DnsName::parse("WWW.Example.com.").unwrap();
    assert_eq!(target.as_str(), www.as_str());
}

#[test]
fn a_record_that_breaks_its_type_is_refused() {
    let cases: [(u16, &[u8], &str); 9] = [
        (
            1,
            &[192, 0, 2],
            "an A record of another length than 4 bytes",
        ),
        (
            28,
            &[0x20, 1, 0xd, 0xb8],
            "an AAAA record of another length than 16 bytes",
        ),
        (
            5,
            b"\x03www\x00\x00",
            "a name that does not fill its record",
        ),
        (5, b"", "a record with no room for its name"),
        (15, &[0], "an MX record shorter than its preference"),
        (15, &[0, 10], "a record with no room for its name"),
        (16, b"", "a TXT record with no string"),
        (16, b"\x05abc", "a TXT string longer than its record"),
        (16, b"\x00\x05abc", "a TXT string longer than its record"),
    ];
    for (rtype, rdata, want) in cases {
        assert_eq!(
            read(&rr(AT_ASKED, rtype, rdata), 1),
            Err(BadReply::Malformed(want)),
            "{want}"
        );
    }
    // A name in a record's data may not run on into the next record.
    let mut records = rr(AT_ASKED, 2, b"\x03www");
    records.extend(rr(b"\x00", 1, &[192, 0, 2, 1]));
    assert_eq!(
        read(&records, 2),
        Err(BadReply::Malformed("a name that does not fill its record"))
    );
    let mut past = rr(AT_ASKED, 1, &[192, 0, 2, 1]);
    past.pop();
    assert_eq!(
        read(&past, 1),
        Err(BadReply::Malformed("the reply ends inside a record"))
    );
    let got = read(&rr(AT_ASKED, 16, b"\x00"), 1).unwrap();
    assert_eq!(shown(&got), ["example.com TXT "]);
}
