#![no_main]

use davy::monitor::dns::{Printable, PrintableName, RecordType};
use davy::monitor::dns_message::{Data, MAX_RECORDS, Query};
use davy::monitor::name::DnsName;
use libfuzzer_sys::fuzz_target;

// The names of the replies in e2e/fixtures/dns and of the seeds fuzz/seed
// builds, so a mutated seed still matches its question and the fuzzer
// reaches the records.
const NAMES: [&str; 6] = [
    "example.com",
    "www.github.com",
    "ietf.org",
    "google._domainkey.github.com",
    "no-such-name.iana.org",
    "no-such-name.example.com",
];
const TYPES: [RecordType; 6] = [
    RecordType::A,
    RecordType::Aaaa,
    RecordType::Cname,
    RecordType::Mx,
    RecordType::Ns,
    RecordType::Txt,
];
// 255 bytes on the wire hold at most 250 bytes of labels in four labels,
// each byte printed as up to four characters, and three dots.
const MAX_PRINTED_NAME: usize = 1003;

fn printable(s: &str) -> bool {
    s.bytes().all(|b| (b' '..=b'~').contains(&b))
}

fn check_name(name: &PrintableName) {
    let s = name.as_str();
    assert!(printable(s), "{s}");
    assert!(s.len() <= MAX_PRINTED_NAME, "{}", s.len());
    assert!(!s.bytes().any(|b| b.is_ascii_uppercase()), "{s}");
}

// Bytes read as the reply to a query whose ID they start with: at most 100
// records come back, none from a truncated reply, every name is printable
// ASCII in lowercase within its bound, and every TXT value is in the form
// an expected value is parsed into.
fuzz_target!(|data: &[u8]| {
    let id = match data {
        [hi, lo, ..] => u16::from_be_bytes([*hi, *lo]),
        _ => 0,
    };
    for name in NAMES {
        for record in TYPES {
            let query = Query::new(id, DnsName::parse(name).expect("a name"), record);
            let Ok(reply) = query.read_reply(data) else {
                continue;
            };
            assert!(reply.records.len() <= MAX_RECORDS);
            assert!(!reply.truncated || reply.records.is_empty());
            for r in &reply.records {
                check_name(&r.owner);
                match &r.data {
                    Data::A(_) | Data::Aaaa(_) => {}
                    Data::Cname(n) | Data::Ns(n) | Data::Mx { exchange: n, .. } => check_name(n),
                    Data::Txt(t) => {
                        assert!(printable(t.as_str()), "{t}");
                        assert_eq!(Printable::parse(t.as_str()).as_ref(), Ok(t));
                    }
                }
            }
        }
    }
});
