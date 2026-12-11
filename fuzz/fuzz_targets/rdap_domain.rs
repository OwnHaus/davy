#![no_main]

use davy::monitor::expiry::Registration;
use davy::monitor::name::{DnsName, DomainName};
use davy::monitor::rdap::{Bootstrap, DATES, registration};
use libfuzzer_sys::fuzz_target;

// The names of the answers in e2e/fixtures/rdap, so a mutated seed still
// names its domain and the fuzzer reaches the events.
const NAMES: [&str; 6] = [
    "example.com",
    "iana.org",
    "bbc.co.uk",
    "sidn.nl",
    "no-such-name-q7x2k9z4.com",
    "no-such-name-q7x2k9z4.co.uk",
];
// Every failure the parser writes, apart from a status.
const FAILURES: [&str; 4] = [
    "answer over 256 KiB",
    "answer is not an RDAP domain",
    "answer is for another domain",
    "expiration date is not a timestamp",
];
const BOOTSTRAP: [&str; 3] = [
    "bootstrap over 1 MiB",
    "bootstrap is not an RDAP bootstrap file",
    "bootstrap holds too many entries",
];

// Bytes read as a registry's answer for each name and as a bootstrap file:
// a failure is only ever Davy's own text, a 404 always reads as a name the
// registry does not know, a date is in the window, and every URL a
// bootstrap gives is https, with no user name or password, on a DNS name
// that is not special-use, and ends in `domain/` and the name asked for.
fuzz_target!(|data: &[u8]| {
    for name in NAMES {
        let name = DomainName::parse(name).expect("a name");
        for status in [200, 404, 503] {
            match registration(&name, status, data) {
                Registration::Failed(why) => {
                    assert_ne!(status, 404);
                    let why = why.as_str();
                    assert!(
                        FAILURES.contains(&why) || why == format!("registry answered {status}"),
                        "{why}"
                    );
                }
                Registration::Expires(at) => {
                    assert_eq!(status, 200);
                    assert!(DATES.contains(&at), "{at}");
                }
                Registration::NoData => assert_eq!(status, 200),
                Registration::Unknown(why) => {
                    assert_eq!(status, 404);
                    let known = format!("the registry does not know {}", name.as_str());
                    assert_eq!(why.as_str(), known);
                }
                Registration::Pending => panic!("an answer is never pending"),
            }
        }
    }
    match Bootstrap::parse(data) {
        Err(why) => assert!(BOOTSTRAP.contains(&why.as_str()), "{why}"),
        Ok(b) => {
            for name in NAMES {
                let name = DomainName::parse(name).expect("a name");
                if let Some(url) = b.url(&name) {
                    assert_eq!(url.scheme(), "https", "{url}");
                    assert!(
                        url.username().is_empty() && url.password().is_none(),
                        "{url}"
                    );
                    // An address never parses as a DNS name, as its last
                    // label is a number or it is in brackets.
                    let host = url.host_str().and_then(|h| DnsName::parse(h).ok());
                    let host = host.expect("a DNS name");
                    assert!(!host.is_special_use(), "{url}");
                    let tail = format!("/domain/{}", name.as_str());
                    assert!(url.path().ends_with(&tail), "{url}");
                }
            }
        }
    }
});
