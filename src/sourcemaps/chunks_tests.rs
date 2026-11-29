use super::{
    Assembly, ChunkId, Store,
    chunks::{CHUNK_AGE, SWEEP_EVERY},
};
use std::{
    fs,
    path::Path,
    time::{Duration, SystemTime},
};

const MINUTE: Duration = Duration::from_secs(60);

fn store(name: &str) -> (Store, std::path::PathBuf) {
    let data = crate::test_support::scratch(name);
    (Store::open(&data), data.join("chunks"))
}

/// Stores a chunk of `bytes` and backdates it by `age`.
fn chunk(store: &Store, bytes: &[u8], age: Duration) -> ChunkId {
    let id = ChunkId::of(bytes);
    store.put_chunk(&id, bytes).unwrap();
    backdate(&store.chunks.join(&id.0), age);
    id
}

fn backdate(path: &Path, age: Duration) {
    fs::File::open(path)
        .unwrap()
        .set_modified(SystemTime::now() - age)
        .unwrap();
}

fn names(dir: &Path) -> Vec<String> {
    let mut names: Vec<String> = fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    names
}

#[test]
fn a_fresh_chunk_is_kept_and_one_older_than_an_hour_is_removed() {
    let (store, dir) = store("chunks-age");
    let fresh = chunk(&store, b"fresh", CHUNK_AGE.checked_sub(MINUTE).unwrap());
    chunk(&store, b"old", CHUNK_AGE + MINUTE);
    assert_eq!(store.sweep_chunks(SystemTime::now()).unwrap().removed, 1);
    assert_eq!(names(&dir), [fresh.0]);
}

#[test]
fn no_chunk_goes_while_an_assemble_or_an_upload_uses_them() {
    let (store, dir) = store("chunks-in-use");
    let old = chunk(&store, b"old", CHUNK_AGE + MINUTE);
    let in_use = store.chunks_in_use.read().unwrap();
    assert_eq!(store.sweep_chunks(SystemTime::now()).unwrap().removed, 0);
    drop(in_use);
    assert_eq!(names(&dir), [old.0]);
    assert_eq!(store.sweep_chunks(SystemTime::now()).unwrap().removed, 1);
}

#[test]
fn a_chunk_an_assemble_names_waits_another_hour_for_the_missing_ones() {
    let (store, dir) = store("chunks-touched");
    let there = chunk(&store, b"there", CHUNK_AGE + MINUTE);
    let missing = ChunkId::of(b"missing");
    assert_eq!(
        store
            .assemble(&ChunkId::of(b"bundle"), &[there.clone(), missing.clone()])
            .unwrap(),
        Assembly::Missing(vec![missing])
    );
    assert_eq!(store.sweep_chunks(SystemTime::now()).unwrap().removed, 0);
    assert_eq!(names(&dir), [there.0]);
}

#[test]
fn the_sweep_leaves_symlinks_and_directories_alone() {
    let (store, dir) = store("chunks-links");
    chunk(&store, b"made the directory", Duration::ZERO);
    let outside = dir.with_file_name("outside");
    fs::write(&outside, b"not a chunk").unwrap();
    backdate(&outside, CHUNK_AGE * 2);
    std::os::unix::fs::symlink(&outside, dir.join("link")).unwrap();
    fs::create_dir(dir.join("nested")).unwrap();
    fs::write(dir.join("nested/inner"), b"inner").unwrap();
    backdate(&dir.join("nested/inner"), CHUNK_AGE * 2);
    backdate(&dir.join("nested"), CHUNK_AGE * 2);
    assert_eq!(
        store
            .sweep_chunks(SystemTime::now() + CHUNK_AGE * 3)
            .unwrap()
            .removed,
        1
    );
    assert_eq!(names(&dir), ["link", "nested"]);
    assert_eq!(fs::read(&outside).unwrap(), b"not a chunk");
    assert_eq!(names(&dir.join("nested")), ["inner"]);
}

#[test]
fn a_sweep_before_any_upload_finds_nothing() {
    let (store, _) = store("chunks-none");
    assert_eq!(store.sweep_chunks(SystemTime::now()).unwrap().removed, 0);
}

#[test]
fn a_chunk_that_cannot_go_does_not_keep_the_others() {
    use std::os::unix::fs::PermissionsExt;
    let (store, dir) = store("chunks-stuck");
    chunk(&store, b"one", CHUNK_AGE + MINUTE);
    chunk(&store, b"two", CHUNK_AGE + MINUTE);
    // A directory nobody may write keeps both chunks: each fails on its
    // own and the sweep still answers.
    fs::set_permissions(&dir, fs::Permissions::from_mode(0o555)).unwrap();
    let swept = store.sweep_chunks(SystemTime::now());
    fs::set_permissions(&dir, fs::Permissions::from_mode(0o755)).unwrap();
    let swept = swept.unwrap();
    assert_eq!((swept.removed, swept.failed), (0, 2));
    assert_eq!(
        swept.error.map(|e| e.kind()),
        Some(std::io::ErrorKind::PermissionDenied)
    );
    assert_eq!(store.sweep_chunks(SystemTime::now()).unwrap().removed, 2);
}

#[test]
fn an_assemble_does_not_touch_what_a_symlink_named_as_a_chunk_points_to() {
    let (store, dir) = store("chunks-touch-link");
    chunk(&store, b"made the directory", Duration::ZERO);
    let outside = dir.with_file_name("outside");
    fs::write(&outside, b"not a chunk").unwrap();
    backdate(&outside, CHUNK_AGE * 2);
    let before = fs::metadata(&outside).unwrap().modified().unwrap();
    let named = ChunkId::of(b"named");
    std::os::unix::fs::symlink(&outside, dir.join(&named.0)).unwrap();
    assert_eq!(
        store
            .assemble(&ChunkId::of(b"bundle"), std::slice::from_ref(&named))
            .unwrap(),
        Assembly::Missing(vec![named])
    );
    assert_eq!(fs::metadata(&outside).unwrap().modified().unwrap(), before);
}

#[test]
fn an_assemble_names_a_fifo_missing_without_waiting_for_a_reader() {
    let (store, dir) = store("chunks-touch-fifo");
    chunk(&store, b"made the directory", Duration::ZERO);
    let named = ChunkId::of(b"named");
    let made = std::process::Command::new("mkfifo")
        .arg(dir.join(&named.0))
        .status()
        .unwrap();
    assert!(made.success());
    assert_eq!(
        store
            .assemble(&ChunkId::of(b"bundle"), std::slice::from_ref(&named))
            .unwrap(),
        Assembly::Missing(vec![named])
    );
}

#[test]
fn a_chunk_an_assemble_cannot_keep_is_named_missing() {
    use std::os::unix::fs::PermissionsExt;
    let (store, dir) = store("chunks-touch-fails");
    let stuck = chunk(&store, b"stuck", Duration::ZERO);
    fs::set_permissions(dir.join(&stuck.0), fs::Permissions::from_mode(0o444)).unwrap();
    assert_eq!(
        store
            .assemble(&ChunkId::of(b"bundle"), std::slice::from_ref(&stuck))
            .unwrap(),
        Assembly::Missing(vec![stuck])
    );
}

#[test]
fn uploads_sweep_once_a_minute_and_warn_of_a_failure_once() {
    use std::os::unix::fs::PermissionsExt;
    let (store, dir) = store("chunks-sweep-due");
    let start = std::time::Instant::now();
    let now = SystemTime::now();
    chunk(&store, b"one", CHUNK_AGE + MINUTE);
    assert_eq!(store.sweep_due(now, start), None);
    assert_eq!(names(&dir), Vec::<String>::new());
    // Within the minute nothing is swept.
    chunk(&store, b"two", CHUNK_AGE + MINUTE);
    assert_eq!(
        store.sweep_due(now, start + SWEEP_EVERY.checked_sub(MINUTE / 60).unwrap()),
        None
    );
    assert_eq!(names(&dir).len(), 1);
    // A failure warns once, however many sweeps it lasts.
    fs::set_permissions(&dir, fs::Permissions::from_mode(0o555)).unwrap();
    let first = store.sweep_due(now, start + SWEEP_EVERY);
    let again = store.sweep_due(now, start + SWEEP_EVERY * 2);
    fs::set_permissions(&dir, fs::Permissions::from_mode(0o755)).unwrap();
    assert!(first.is_some_and(|w| w.starts_with("1 old chunks not removed, the first: ")));
    assert_eq!(again, None);
    // A sweep that goes through ends it, so the next failure warns again.
    assert_eq!(store.sweep_due(now, start + SWEEP_EVERY * 3), None);
    assert_eq!(names(&dir), Vec::<String>::new());
    chunk(&store, b"three", CHUNK_AGE + MINUTE);
    fs::set_permissions(&dir, fs::Permissions::from_mode(0o555)).unwrap();
    let later = store.sweep_due(now, start + SWEEP_EVERY * 4);
    fs::set_permissions(&dir, fs::Permissions::from_mode(0o755)).unwrap();
    assert!(later.is_some());
}
