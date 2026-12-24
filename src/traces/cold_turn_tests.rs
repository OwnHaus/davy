use super::super::{
    super::{Retention, State, StoredSpan, lock_dir, read_trace, tests::span},
    Columns, SpanFile,
    format::{Entry, Footer, HEADER, Header, RATES, TAGS, head},
    read::Blocks,
};
use crate::{
    logs::store::cold::{
        Kind,
        format::{checksum, put_varint},
        layout,
        turn::Step,
    },
    retention::TraceLock,
    test_support::scratch,
    time::{DAY_NS, day_of, midnight, now_ns},
    traces::{Span, SpanStatus},
};
use jiff::civil::Date;
use std::{collections::HashMap, path::Path};

/// Span `i` of the test day, of span id `i + 1`: project 1 or 2, trace
/// `i % 3`, every third a segment, every seventh failed.
pub(in crate::traces::store) fn nth(day: Date, i: u8) -> Span {
    let mut s = span(
        i + 1,
        midnight(day) + 3_600_000_000_000 + i64::from(i) * 1_000_000_007,
    );
    s.project_id = 1 + i64::from(i % 2);
    s.trace_id[15] = i % 3;
    s.segment = i.is_multiple_of(3);
    if i.is_multiple_of(7) {
        s.status = SpanStatus::Error;
    }
    s
}

/// A retention of 30 days on `root` that turns days older than 3 cold.
pub(in crate::traces::store) fn retention(root: &Path) -> Retention {
    std::fs::create_dir_all(lock_dir(root)).unwrap();
    let lock = TraceLock::default().with_dir(&lock_dir(root));
    Retention::new(30, || Ok(HashMap::new()), lock).with_hot_days(Some(3))
}

/// A day ten days back, and a state with 30 spans of two projects in it.
pub(in crate::traces::store) fn ten_days_back(
    name: &str,
) -> (std::path::PathBuf, State, Retention, Date) {
    let root = scratch(name);
    let day = day_of(now_ns() - 10 * DAY_NS);
    let mut state = State::new(root.clone());
    state.add((0..30).map(|i| nth(day, i)).collect()).unwrap();
    state.commit().unwrap();
    let r = retention(&root);
    (root, state, r, day)
}

/// Every trace of the test day, of each project, as reads find them.
pub(in crate::traces::store) fn read(root: &Path, day: Date) -> Vec<Vec<StoredSpan>> {
    let mut all = Vec::new();
    for project in [1, 2] {
        for t in 0..3 {
            let mut trace = span(1, 0).trace_id;
            trace[15] = t;
            all.push(read_trace(root, day, project, trace).unwrap());
        }
    }
    all
}

/// Rewrites each cold span file of `day` as `version` 1 or 2 wrote it:
/// the head and trailer of that version, and blocks without the columns it
/// did not write, [`TAGS`] and before version 2 [`RATES`] too. How many
/// files it rewrote.
pub(in crate::traces::store) fn as_version(root: &Path, day: Date, version: u32) -> usize {
    let mut n = 0;
    for seq in layout::segments(root, day).unwrap() {
        let dir = layout::segment_dir(root, day, seq);
        for (_, path) in layout::local_files(Kind::Spans, &dir).unwrap() {
            let old = path.with_extension("old");
            std::fs::write(&old, older(&path, version)).unwrap();
            std::fs::rename(&old, &path).unwrap();
            n += 1;
        }
    }
    n
}

/// The bytes of the file at `path` as `version` would have written them.
pub(in crate::traces::store) fn older(path: &Path, version: u32) -> Vec<u8> {
    let f = SpanFile::open(path).unwrap();
    let mut head = head();
    head[8..].copy_from_slice(&version.to_le_bytes());
    let mut out = head.to_vec();
    let mut blocks = Vec::new();
    for (i, e) in f.footer.blocks.iter().enumerate() {
        let bytes = f.checked(i).unwrap();
        let (h, at) = (e.header, e.header.attributes_at());
        let mut columns =
            zstd::bulk::decompress(&bytes[HEADER..at], h.columns_raw as usize).unwrap();
        let (cut, bits) = cut(&Columns::decode(&columns, &h).unwrap(), version);
        columns.truncate(columns.len() - cut);
        let frame = zstd::bulk::compress(&columns, 3).unwrap();
        let header = Header {
            bits: h.bits & !bits,
            columns_raw: u32::try_from(columns.len()).unwrap(),
            columns_len: u32::try_from(frame.len()).unwrap(),
            ..h
        };
        let offset = out.len() as u64;
        header.encode(&mut out);
        out.extend_from_slice(&frame);
        out.extend_from_slice(&bytes[at..]);
        blocks.push(Entry {
            offset,
            len: u32::try_from(out.len() as u64 - offset).unwrap(),
            columns_checksum: checksum(&frame),
            header,
            ..e.clone()
        });
    }
    let footer = Footer {
        blocks,
        ..f.footer.clone()
    }
    .encode();
    out.extend_from_slice(&footer);
    out.extend_from_slice(&head);
    out.extend_from_slice(&u32::try_from(footer.len()).unwrap().to_le_bytes());
    out
}

/// How many bytes at the end of the columns `c` `version` did not write,
/// and the bits of those columns.
fn cut(c: &Columns, version: u32) -> (usize, u8) {
    let mut text = Vec::new();
    for t in [&c.releases, &c.environments] {
        for t in t.as_ref().unwrap().owned() {
            match t {
                None => put_varint(&mut text, 0),
                Some(t) => {
                    put_varint(&mut text, t.len() as u64 + 1);
                    text.extend_from_slice(t.as_bytes());
                }
            }
        }
    }
    match version {
        1 => (text.len() + 8 * c.len(), RATES | TAGS),
        2 => (text.len(), TAGS),
        _ => panic!("version {version}"),
    }
}

/// The span ids `read` finds, trace by trace.
fn ids(all: &[Vec<StoredSpan>]) -> Vec<Vec<u8>> {
    all.iter()
        .map(|t| t.iter().map(|s| s.span_id[0]).collect())
        .collect()
}

fn hot(root: &Path, day: Date) -> std::path::PathBuf {
    root.join(day.to_string())
}

#[test]
fn a_day_turns_cold_and_reads_as_it_did_hot() {
    let (root, mut state, mut r, day) = ten_days_back("span-cold-turn");
    let before = read(&root, day);
    assert_eq!(
        ids(&before),
        [
            vec![1, 7, 13, 19, 25],
            vec![5, 11, 17, 23, 29],
            vec![3, 9, 15, 21, 27],
            vec![4, 10, 16, 22, 28],
            vec![2, 8, 14, 20, 26],
            vec![6, 12, 18, 24, 30],
        ]
    );
    state.turn_cold(day, &mut r).unwrap();
    assert!(!hot(&root, day).exists());
    let seg = layout::segment_dir(&root, day, 1);
    let mut names: Vec<String> = std::fs::read_dir(&seg)
        .unwrap()
        .map(|e| e.unwrap().file_name().into_string().unwrap())
        .collect();
    names.sort();
    assert_eq!(names, ["1.dsc", "2.dsc"]);
    assert_eq!(read(&root, day), before);
    let mut errors = Vec::new();
    let blocks = super::super::read::scan(&root, day, Blocks::Errors, |project, c| {
        errors.extend((0..c.len()).map(|i| (project, c.span_ids[i][0])));
    });
    errors.sort_unstable();
    assert_eq!(blocks.unwrap(), 2, "an error block in each file");
    assert_eq!(errors, [(1, 1), (1, 15), (1, 29), (2, 8), (2, 22)]);
    state.close_all().unwrap();
}

#[test]
fn a_crash_after_any_step_loses_and_doubles_nothing() {
    for step in [Step::Sealed, Step::Written, Step::Renamed, Step::Trashed] {
        let (root, mut state, mut r, day) = ten_days_back("span-cold-crash");
        let before = read(&root, day);
        state.cold.crash = Some(step);
        let turned = state.turn_cold(day, &mut r);
        assert_eq!(turned.is_err(), step == Step::Sealed, "{step:?}");
        assert_eq!(read(&root, day), before, "read after a crash at {step:?}");
        drop(state);

        let mut state = State::new(root.clone());
        state.recover_cold(&r.lock).unwrap();
        let cold = matches!(step, Step::Renamed | Step::Trashed);
        assert_eq!(hot(&root, day).exists(), !cold, "{step:?}");
        assert_eq!(layout::seal(&hot(&root, day)).unwrap(), None);
        let want: &[u32] = if cold { &[1] } else { &[] };
        assert_eq!(layout::segments(&root, day).unwrap(), want, "{step:?}");
        assert_eq!(layout::temps(&root, day).unwrap(), Vec::<u32>::new());
        assert_eq!(
            read(&root, day),
            before,
            "read after recovery from {step:?}"
        );

        if !cold {
            state.turn_cold(day, &mut r).unwrap();
            assert!(!hot(&root, day).exists());
            assert_eq!(layout::segments(&root, day).unwrap(), [1]);
            assert_eq!(read(&root, day), before, "read once cold after {step:?}");
        }
        state.close_all().unwrap();
    }
}

#[test]
fn a_span_for_a_cold_day_is_kept_hot_and_turns_cold_as_the_next_segment() {
    let (root, mut state, mut r, day) = ten_days_back("span-cold-late");
    state.turn_cold(day, &mut r).unwrap();
    let late = nth(day, 30);
    state.add(vec![late]).unwrap();
    state.commit().unwrap();
    let before = read(&root, day);
    assert_eq!(ids(&before)[0], [1, 7, 13, 19, 25, 31]);
    assert!(hot(&root, day).exists());

    state.turn_cold(day, &mut r).unwrap();
    assert!(!hot(&root, day).exists());
    assert_eq!(layout::segments(&root, day).unwrap(), [1, 2]);
    assert_eq!(read(&root, day), before);
    state.close_all().unwrap();
}

#[test]
fn a_span_for_a_day_turning_cold_keeps_it_hot() {
    let (root, mut state, mut r, day) = ten_days_back("span-cold-unseal");
    state.start_job(day).unwrap();
    state.add(vec![nth(day, 30)]).unwrap();
    state.commit().unwrap();
    assert_eq!(layout::seal(&hot(&root, day)).unwrap(), None);
    // Ending the job waits for its thread.
    let _stopped = state.end_job(&mut r);
    assert!(!state.cold.busy(day));
    assert!(!state.cold.failed.contains(&day), "it may turn cold later");
    assert!(hot(&root, day).exists());
    assert_eq!(layout::segments(&root, day).unwrap(), Vec::<u32>::new());
    assert_eq!(layout::temps(&root, day).unwrap(), Vec::<u32>::new());
    assert_eq!(ids(&read(&root, day))[0], [1, 7, 13, 19, 25, 31]);
    state.close_all().unwrap();
}

#[test]
fn the_tick_turns_old_days_cold_and_leaves_expired_ones_to_retention() {
    let (root, mut state, _, ten) = ten_days_back("span-cold-tick");
    let twenty = day_of(now_ns() - 20 * DAY_NS);
    let two = day_of(now_ns() - 2 * DAY_NS);
    state.add(vec![nth(twenty, 1), nth(two, 2)]).unwrap();
    state.commit().unwrap();
    state.close_all().unwrap();

    let mut state = State::new(root.clone());
    let lock = TraceLock::default().with_dir(&lock_dir(&root));
    let mut r = Retention::new(15, || Ok(HashMap::new()), lock).with_hot_days(Some(3));
    assert_eq!(state.next_cold(&r, now_ns()).unwrap(), Some(ten));
    state.cold_tick(&mut r, now_ns()).unwrap();
    assert!(state.cold.busy(ten));
    // What the next tick does once the thread is done, without waiting
    // for a tick to see it done.
    state.end_job(&mut r).unwrap();
    state.cold_tick(&mut r, now_ns()).unwrap();
    assert!(state.cold.job.is_none(), "no other day to turn cold");
    assert!(!hot(&root, ten).exists());
    assert_eq!(layout::segments(&root, ten).unwrap(), [1]);
    assert!(hot(&root, twenty).exists(), "retention deletes it");
    assert!(hot(&root, two).exists(), "still hot");
    assert_eq!(state.next_cold(&r, now_ns()).unwrap(), None);
}
