//! The backup command's own files beside the backup.

use super::*;
use crate::test_support::scratch;

#[test]
fn a_killed_backups_temporary_file_goes_with_the_next_backup_to_that_name() {
    let dir = scratch("backup-out");
    fs::create_dir_all(&dir).unwrap();
    for name in [
        ".out.davy.tmp-1",
        ".out.davy.tmp-2",
        ".out.davy.tmp-x",
        ".other.davy.tmp-3",
    ] {
        fs::write(dir.join(name), "half").unwrap();
    }
    // A backup to the same name that still runs holds its file.
    let running = File::open(dir.join(".out.davy.tmp-2")).unwrap();
    running.lock().unwrap();
    leftovers(&dir, "out.davy");
    let mut left: Vec<String> = fs::read_dir(&dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().into_string().unwrap())
        .collect();
    left.sort();
    assert_eq!(
        left,
        [".other.davy.tmp-3", ".out.davy.tmp-2", ".out.davy.tmp-x"]
    );
}

#[test]
fn the_record_names_a_backup_written_to_a_relative_path_absolutely() {
    let data = scratch("backup-record");
    drop(crate::store::open(&data).unwrap());
    let dir = scratch("backup-record-out");
    fs::create_dir_all(&dir).unwrap();
    let root = Path::new(env!("CARGO_MANIFEST_DIR"))
        .canonicalize()
        .unwrap();
    let relative = dir.strip_prefix(&root).unwrap().join("out.davy");
    assert!(relative.is_relative());
    let args = Backup {
        command: None,
        data: Some(data.clone()),
        out: Some(relative),
        json: false,
    };
    backup(&mut Vec::new(), args).unwrap();
    let record = Record::load(&data).unwrap().unwrap();
    assert_eq!(record.to, dir.join("out.davy").display().to_string());
}

#[test]
fn json_names_what_the_backup_holds() {
    let data = scratch("backup-json");
    drop(crate::store::open(&data).unwrap());
    let dir = scratch("backup-json-out");
    fs::create_dir_all(&dir).unwrap();
    let to = dir.join("out.davy");
    let args = Backup {
        command: None,
        data: Some(data.clone()),
        out: Some(to.clone()),
        json: true,
    };
    let mut out = Vec::new();
    backup(&mut out, args).unwrap();
    assert_eq!(String::from_utf8(out.clone()).unwrap().lines().count(), 1);
    let v: serde_json::Value = serde_json::from_slice(&out).unwrap();
    let record = Record::load(&data).unwrap().unwrap();
    assert_eq!(v["to"], to.display().to_string());
    assert_eq!(v["written"], fs::metadata(&to).unwrap().len());
    assert_eq!(v["written"], record.written);
    assert_eq!(
        (v["files"].clone(), v["bytes"].clone()),
        (record.files.into(), record.bytes.into())
    );
    assert_eq!(v["schema"], SCHEMA_VERSION);
    assert_eq!(v["davy_version"], env!("CARGO_PKG_VERSION"));
    assert_eq!(v["at_ms"], record.at_ms);
    assert!(v["seconds"].as_f64().unwrap() >= 0.0);
    assert!(v["pause_ms"].is_u64());
    assert_eq!(v["left_out_not_files"], serde_json::json!([]));
    assert_eq!(v["left_out_long_names"], serde_json::json!([]));
    assert_eq!(v["note"], SECRETS);
}
