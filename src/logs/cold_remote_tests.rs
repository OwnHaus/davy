use super::{Record, refuse_without, settle};
use crate::{cold_store::fake::Fake, test_support::scratch};

#[test]
fn the_record_keeps_its_store_id_and_refuses_another_bucket() {
    let root = scratch("cold-record");
    let fake = Fake::start();
    refuse_without(&root).unwrap();
    let first = settle(&root, &fake.config("bucket", "davy/logs")).unwrap();
    assert_eq!(first.len(), 16);
    let record = Record::read(&root).unwrap().unwrap();
    assert_eq!(record.store_id, first);
    assert_eq!(record.config().unwrap().store(), "s3://bucket/davy/logs");
    // The same bucket and prefix at another address keeps the id.
    let moved = Fake::start();
    assert_eq!(
        settle(&root, &moved.config("bucket", "davy/logs")).unwrap(),
        first
    );
    assert_eq!(
        Record::read(&root).unwrap().unwrap().endpoint,
        moved.endpoint()
    );
    for (bucket, prefix) in [("other", "davy/logs"), ("bucket", "davy"), ("bucket", "")] {
        let e = settle(&root, &fake.config(bucket, prefix)).unwrap_err();
        assert!(format!("{e:#}").contains("s3://bucket/davy/logs"), "{e:#}");
    }
    let e = refuse_without(&root).unwrap_err();
    assert!(
        format!("{e:#}").contains("--cold-store s3://bucket/davy/logs"),
        "{e:#}"
    );
    std::fs::write(root.join("cold/remote.json"), "{\"bucket\":1}").unwrap();
    assert!(Record::read(&root).is_err());
    std::fs::remove_dir_all(&root).unwrap();
}
