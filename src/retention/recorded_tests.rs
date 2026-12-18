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

#[test]
fn a_directory_without_a_store_has_the_built_in_defaults() {
    let data = scratch("retention-recorded-none");
    assert_eq!(of(&data).unwrap(), Defaults::default());
    let c = store::open(&data).unwrap();
    assert_eq!(of(&data).unwrap(), Defaults::default());
    let served = Defaults {
        errors: Days::new(30).unwrap(),
        traces: Days::new(7).unwrap(),
        ..Defaults::default()
    };
    record(&c, served).unwrap();
    assert_eq!(of(&data).unwrap(), served);
}

#[test]
fn a_store_this_build_cannot_read_is_an_error() {
    let data = scratch("retention-recorded-broken");
    std::fs::create_dir_all(&data).unwrap();
    std::fs::write(data.join(store::DB_FILE), b"not a database").unwrap();
    let e = of(&data).unwrap_err().to_string();
    assert!(e.contains("not a database"), "{e}");
}
