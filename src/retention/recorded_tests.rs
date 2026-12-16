use super::*;
use crate::{store, test_support::scratch};

#[test]
fn a_command_reads_what_the_server_recorded() {
    let c = store::open(&scratch("retention-recorded")).unwrap();
    let fallback = Defaults::default();
    // No server recorded any: the fallback.
    assert_eq!(read(&c, fallback).unwrap(), fallback);
    let served = Defaults {
        errors: Days::new(30).unwrap(),
        max_errors: Some(Days::new(90).unwrap()),
        traces: Days::new(7).unwrap(),
        ..Defaults::default()
    };
    record(&c, served).unwrap();
    assert_eq!(read(&c, fallback).unwrap(), served);
    // A server without a cap records none, and the next start wins.
    let uncapped = Defaults {
        max_errors: None,
        ..served
    };
    record(&c, uncapped).unwrap();
    let capped = Defaults {
        max_errors: Some(Days::new(1).unwrap()),
        ..fallback
    };
    assert_eq!(read(&c, capped).unwrap(), uncapped);
}
