use super::{
    Kind, days, deletes_dir, files, is_stub, local_files, project_of, remove_seal, seal,
    segment_dir, segments, stub, stub_temps, temp_dir, temp_of, temps, tombstone, tombstone_of,
    tombstones, write_atomic, write_seal,
};
use crate::test_support::scratch;
use jiff::civil::date;

#[test]
fn names_are_read_one_way_only() {
    assert_eq!(project_of(Kind::Logs, "42.dlc"), Some((42, false)));
    assert_eq!(project_of(Kind::Logs, "42.dlr"), Some((42, true)));
    assert_eq!(project_of(Kind::Logs, ".42.dlr.tmp"), None);
    assert_eq!(project_of(Kind::Logs, "42.dlx"), None);
    assert_eq!(project_of(Kind::Logs, "042.dlc"), None);
    assert_eq!(project_of(Kind::Logs, "+42.dlc"), None);
    assert_eq!(project_of(Kind::Logs, "42.dlc.tmp"), None);
    assert_eq!(project_of(Kind::Logs, ".dlc"), None);
    assert_eq!(temp_of(".3.tmp"), Some(3));
    assert_eq!(temp_of(".0.tmp"), None);
    assert_eq!(temp_of(".03.tmp"), None);
    assert_eq!(temp_of("3.tmp"), None);
}

#[test]
fn days_segments_and_files_are_listed_without_strays() {
    let root = scratch("cold-layout");
    let day = date(2026, 11, 20);
    for seq in [1, 2, 10] {
        std::fs::create_dir_all(segment_dir(&root, day, seq)).unwrap();
    }
    std::fs::create_dir_all(temp_dir(&root, day, 11)).unwrap();
    let cold = root.join("cold");
    std::fs::create_dir_all(cold.join("2026-11-21/01")).unwrap();
    std::fs::create_dir_all(cold.join("+002026-11-22")).unwrap();
    std::fs::write(cold.join("2026-11-23"), b"a file").unwrap();
    std::os::unix::fs::symlink(&cold, cold.join("2026-11-24")).unwrap();
    let seg = segment_dir(&root, day, 1);
    std::os::unix::fs::symlink(seg.join("7.dlc"), seg.join("8.dlc")).unwrap();
    std::fs::write(seg.join("7.dlc"), b"x").unwrap();
    std::fs::write(seg.join("patterns-7.json"), b"{}").unwrap();
    std::fs::create_dir_all(seg.join("9.dlc")).unwrap();

    assert_eq!(days(&root).unwrap(), vec![day, date(2026, 11, 21)]);
    assert_eq!(segments(&root, day).unwrap(), vec![1, 2, 10]);
    assert_eq!(
        segments(&root, date(2026, 11, 21)).unwrap(),
        Vec::<u32>::new()
    );
    assert_eq!(temps(&root, day).unwrap(), vec![11]);
    assert_eq!(
        files(Kind::Logs, &seg).unwrap(),
        vec![(7, seg.join("7.dlc"))]
    );
    // A stub stands for its file when the file is gone, never beside it.
    std::fs::write(seg.join("7.dlr"), b"x").unwrap();
    write_atomic(&seg, "5.dlr", b"stub").unwrap();
    assert_eq!(
        files(Kind::Logs, &seg).unwrap(),
        vec![(5, seg.join("5.dlr")), (7, seg.join("7.dlc"))]
    );
    assert_eq!(
        local_files(Kind::Logs, &seg).unwrap(),
        vec![(7, seg.join("7.dlc"))]
    );
    assert!(!seg.join(".5.dlr.tmp").exists());
    assert!(segments(&root, date(2026, 11, 24)).is_err());
    std::fs::remove_dir_all(&root).unwrap();
}

#[test]
fn a_seal_is_written_read_and_removed() {
    let hot = scratch("cold-seal");
    std::fs::create_dir_all(&hot).unwrap();
    assert_eq!(seal(&hot).unwrap(), None);
    write_seal(&hot, 3).unwrap();
    assert_eq!(seal(&hot).unwrap(), Some(3));
    write_seal(&hot, 4).unwrap();
    assert_eq!(seal(&hot).unwrap(), Some(4));
    std::fs::write(hot.join("cold-seal"), b"4x").unwrap();
    assert_eq!(seal(&hot).unwrap(), None);
    remove_seal(&hot).unwrap();
    remove_seal(&hot).unwrap();
    assert_eq!(seal(&hot).unwrap(), None);
    assert_eq!(seal(&hot.join("missing")).unwrap(), None);
    std::fs::remove_dir_all(&hot).unwrap();
}

#[test]
fn tombstones_and_stub_temps_are_read_one_way_only() {
    let day = date(2026, 11, 20);
    assert_eq!(tombstone(day, 3, 42), "2026-11-20.3.42");
    assert_eq!(tombstone_of("2026-11-20.3.42"), Some((day, 3, 42)));
    for bad in [
        "2026-11-20.03.42",
        "2026-11-20.3.042",
        "2026-11-20.3.+42",
        "2026-11-20.0.42",
        "2026-11-20.3",
        "2026-11-20.3.42.tmp",
        ".2026-11-20.3.42.tmp",
        "2026-13-20.3.42",
    ] {
        assert_eq!(tombstone_of(bad), None, "{bad}");
    }

    let root = scratch("cold-layout-deletes");
    assert_eq!(
        tombstones(&root).unwrap().len(),
        0,
        "no directory, no tombstones"
    );
    std::fs::create_dir_all(deletes_dir(&root)).unwrap();
    for name in [
        "2026-11-21.1.7",
        "2026-11-20.2.7",
        "stray",
        ".2026-11-20.1.7.tmp",
    ] {
        std::fs::write(deletes_dir(&root).join(name), b"").unwrap();
    }
    std::fs::create_dir(deletes_dir(&root).join("2026-11-20.1.8")).unwrap();
    let found = tombstones(&root).unwrap();
    assert_eq!(
        found,
        [
            ("2026-11-20.2.7".to_owned(), (day, 2, 7)),
            ("2026-11-21.1.7".to_owned(), (date(2026, 11, 21), 1, 7)),
        ]
    );

    let dir = segment_dir(&root, day, 1);
    std::fs::create_dir_all(&dir).unwrap();
    for name in [".3.dlr.tmp", ".4.dlc.tmp", "5.dlr", ".x.dlr.tmp"] {
        std::fs::write(dir.join(name), b"").unwrap();
    }
    assert_eq!(
        stub_temps(Kind::Logs, &dir).unwrap(),
        [dir.join(".3.dlr.tmp")]
    );
    assert!(is_stub(Kind::Logs, &stub(Kind::Logs, &dir, 5)));
    assert!(!is_stub(Kind::Logs, &dir.join("5.dlc")));
    assert!(!is_stub(Kind::Logs, &dir.join("5.DLR.tmp")));
    std::fs::remove_dir_all(root).unwrap();
}
