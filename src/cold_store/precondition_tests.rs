use super::{Ignored, check};
use crate::cold_store::{
    Client, StoreError,
    fake::{Conditions, Fake},
};

fn client(fake: &Fake) -> Client {
    Client::new(fake.config("bucket", "pre"), Fake::key()).unwrap()
}

const KEY: &str = "pre/0123456789abcdef/doctor/probe";

#[test]
fn a_store_that_honours_conditions_passes_and_keeps_no_probe() {
    let fake = Fake::start();
    check(&client(&fake), KEY).unwrap();
    assert_eq!(fake.objects(), []);
    let counts = fake.counts();
    assert_eq!((counts.puts, counts.gets, counts.deletes), (3, 1, 1));
}

#[test]
fn a_store_that_ignores_conditions_is_refused_by_name() {
    let fake = Fake::start();
    fake.faults().conditions = Conditions::Ignored;
    let e = check(&client(&fake), KEY).unwrap_err();
    let ignored = e.downcast_ref::<Ignored>().expect("refused for the store");
    let text = ignored.to_string();
    assert!(
        text.starts_with(
            "s3://bucket/pre wrote a PUT with If-None-Match: * that it had to refuse: "
        ),
        "{text}"
    );
    assert!(text.contains("Davy uploads, deletes and takes over nothing there"));
    assert_eq!(fake.objects(), [], "the probe is deleted");
}

#[test]
fn a_store_that_does_not_take_conditions_is_refused() {
    let fake = Fake::start();
    fake.faults().conditions = Conditions::Refused;
    let e = check(&client(&fake), KEY).unwrap_err();
    let text = e.downcast_ref::<Ignored>().expect("refused").to_string();
    assert!(
        text.starts_with(
            "s3://bucket/pre does not take a PUT with If-None-Match: *: the store answered 501 NotImplemented"
        ),
        "{text}"
    );
    assert_eq!(fake.objects(), []);
}

#[test]
fn a_store_that_is_down_fails_without_a_verdict() {
    let fake = Fake::start();
    fake.faults().down = true;
    let e = check(&client(&fake), KEY).unwrap_err();
    assert!(e.downcast_ref::<Ignored>().is_none(), "{e:#}");
    assert!(e.downcast_ref::<StoreError>().is_some(), "{e:#}");
}

#[test]
fn a_store_that_sends_no_etags_is_refused_by_name() {
    let fake = Fake::start();
    fake.faults().etagless = u32::MAX;
    let e = check(&client(&fake), KEY).unwrap_err();
    let text = e.downcast_ref::<Ignored>().expect("refused").to_string();
    assert!(
        text.starts_with("s3://bucket/pre sent no ETag for a PUT or for a GET of what it wrote: "),
        "{text}"
    );
    assert!(text.contains("use a store that sends ETags"), "{text}");
    assert_eq!(fake.objects(), [], "the probe is deleted");
}

#[test]
fn a_store_that_sends_no_etag_for_one_write_is_refused() {
    let fake = Fake::start();
    // The probe's write comes with no ETag, its read back with one.
    fake.faults().etagless = 1;
    let e = check(&client(&fake), KEY).unwrap_err();
    let text = e.downcast_ref::<Ignored>().expect("refused").to_string();
    assert!(text.contains("sent no ETag"), "{text}");
    assert_eq!(fake.objects(), [], "the probe is deleted");
}
