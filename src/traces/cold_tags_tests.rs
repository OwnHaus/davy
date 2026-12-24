//! Cold span files of version 3 hold each span's release and environment
//! as two columns; files of version 2 read as before.

use super::{
    Columns, SpanFile,
    block::{Builder, RowTags, attributes},
    convert::{self, SETTINGS},
    format::{BlockKind, MAX_FRAME_BYTES, TAGS},
    read::{Blocks, scan},
    turn::tests::as_version,
};
use crate::{
    cold_store::fake::Fake,
    logs::store::{
        cold::{
            Kind, layout,
            remote::{self, Remote},
            upload::Link,
        },
        open_day,
    },
    retention::TraceLock,
    test_support::scratch,
    traces::{
        AttrValue,
        store::{
            Retention, State, StoredSpan, lock_dir, rated_untagged, read_trace,
            tags_tests::{DAY, spans, want},
            tests::{MIDNIGHT, TRACE, span},
            write_cold,
        },
        tags,
    },
};
use std::{collections::HashMap, path::Path, sync::Arc};

/// By span id, the release and environment each row of `c` holds.
fn held(c: &Columns) -> Vec<(u8, [Option<String>; 2])> {
    let [releases, environments] = [&c.releases, &c.environments].map(|t| t.as_ref().unwrap());
    (0..c.len())
        .map(|i| {
            let tags = [releases.get(i), environments.get(i)].map(|t| t.map(str::to_owned));
            (c.span_ids[i][0], tags)
        })
        .collect()
}

/// What the columns of every block of the file at `path` hold, by span id.
fn file_held(path: &Path) -> Vec<(u8, [Option<String>; 2])> {
    let mut f = SpanFile::open(path).unwrap();
    let mut all = Vec::new();
    for i in 0..f.footer.blocks.len() {
        all.extend(held(&f.block(i).unwrap().0));
    }
    all.sort_by_key(|r| r.0);
    all
}

/// The stored spans of [`spans`], as the hot day hands them to the cold
/// writer.
fn stored() -> Vec<StoredSpan> {
    let root = scratch("span-cold-tags-stored");
    std::fs::create_dir_all(&root).unwrap();
    let mut state = State::new(root.clone());
    state.add(spans()).unwrap();
    state.close_all().unwrap();
    read_trace(&root, DAY, 1, TRACE).unwrap()
}

/// Turns `root`'s day cold under a retention of a century, so the fixed
/// day is never past it.
fn turn_cold(root: &Path, state: &mut State) -> TraceLock {
    std::fs::create_dir_all(lock_dir(root)).unwrap();
    let lock = TraceLock::default().with_dir(&lock_dir(root));
    let mut r = Retention::new(36_525, || Ok(HashMap::new()), lock);
    state.turn_cold(DAY, &mut r).unwrap();
    r.lock
}

#[test]
fn a_block_round_trips_each_span_s_release_and_environment() {
    let mut resource = span(7, MIDNIGHT + 7);
    // A resource's attributes are stored merged as `resource.<k>`.
    resource.attributes = vec![
        ("resource.sentry.release".to_owned(), "r".into()),
        (tags::ENVIRONMENT_KEY.to_owned(), "staging".into()),
    ];
    let mut spans = stored();
    let root = scratch("span-cold-tags-resource");
    write_cold(&root, vec![resource], DAY);
    spans.extend(read_trace(&root, DAY, 1, TRACE).unwrap());
    let mut b = Builder::default();
    for s in &spans {
        let a = serde_json::to_vec(&s.attributes).unwrap();
        let tags = RowTags::of(s);
        assert!(b.fits(s, &a, &tags));
        b.push(s, &a, &tags);
    }
    let (mut h, columns, attrs) = b.take(BlockKind::Segments);
    h.columns_raw = u32::try_from(columns.len()).unwrap();
    assert_eq!(h.bits & TAGS, TAGS);
    let c = Columns::decode(&columns, &h).unwrap();
    let mut wanted: Vec<_> = want().into();
    wanted.push((7, [None, Some("staging".to_owned())]));
    assert_eq!(held(&c), wanted, "a resource's release is not the span's");
    let back: Vec<StoredSpan> = (attributes(&attrs, h.rows).unwrap().into_iter())
        .enumerate()
        .map(|(i, a)| c.span(i, 1, a))
        .collect();
    assert_eq!(back, spans);
}

#[test]
fn a_block_of_200_character_values_fills_to_the_frame_limit() {
    // Each value is cut to 200 characters of four bytes, and a long name
    // makes the columns, not the attributes, fill first. The room the
    // last row leaves differs with the name's length, so over these a
    // count that left the values out would pass the limit at least once.
    let long = "\u{1d11e}".repeat(250);
    let mut s = span(1, MIDNIGHT);
    s.attributes = vec![
        (tags::RELEASE_KEY.to_owned(), AttrValue::from(long.as_str())),
        (
            tags::ENVIRONMENT_KEY.to_owned(),
            AttrValue::from(long.as_str()),
        ),
    ];
    let root = scratch("span-cold-tags-long");
    write_cold(&root, vec![s], DAY);
    let mut row = read_trace(&root, DAY, 1, TRACE).unwrap().remove(0);
    assert_eq!(tags::release(&row.attributes).unwrap().len(), 800);
    let json = serde_json::to_vec(&row.attributes).unwrap();
    let cut = "\u{1d11e}".repeat(200);
    let max = MAX_FRAME_BYTES as usize;
    for name in (0..16).map(|k| 4_000 + 173 * k) {
        row.name = "n".repeat(name);
        let tags = RowTags::of(&row);
        let mut block = Builder::default();
        while block.fits(&row, &json, &tags) {
            block.push(&row, &json, &tags);
        }
        let (mut h, columns, _) = block.take(BlockKind::Segments);
        h.columns_raw = u32::try_from(columns.len()).unwrap();
        let most = name + 2 * 802 + 60;
        assert!(columns.len() <= max, "name {name}: {} bytes", columns.len());
        assert!(
            columns.len() > max - 2 * most,
            "name {name}: {} bytes",
            columns.len()
        );
        let c = Columns::decode(&columns, &h).unwrap();
        assert_eq!(c.len(), h.rows as usize);
        assert!(
            held(&c)
                .iter()
                .all(|(_, t)| *t == [Some(cut.clone()), Some(cut.clone())])
        );
    }
}

#[test]
fn a_day_made_before_the_fields_turns_cold_with_its_columns_filled() {
    let root = scratch("span-cold-tags-old-day");
    std::fs::create_dir_all(&root).unwrap();
    drop(open_day(&root, DAY, rated_untagged()).unwrap());
    let mut state = State::new(root.clone());
    state.add(spans()).unwrap();
    state.close_all().unwrap();
    let out = root.join("out");
    std::fs::create_dir_all(&out).unwrap();
    let name = |p: u64| out.join(format!("{p}.dsc"));
    let hot = root.join(DAY.to_string());
    let done = convert::day(&hot, DAY, 1, SETTINGS, &name, &|| false).unwrap();
    assert_eq!(done.len(), 1);
    assert_eq!(file_held(&done[0].path), want());
}

#[test]
fn a_file_of_version_2_reads_as_before() {
    let root = scratch("span-cold-tags-v2");
    write_cold(&root, spans(), DAY);
    let before = read_trace(&root, DAY, 1, TRACE).unwrap();
    assert_eq!(as_version(&root, DAY, 2), 1);
    let seg = layout::segment_dir(&root, DAY, 1);
    let (_, path) = layout::local_files(Kind::Spans, &seg).unwrap().remove(0);
    let f = SpanFile::open(&path).unwrap();
    assert!(f.footer.blocks.iter().all(|e| e.header.bits & TAGS == 0));
    assert_eq!(read_trace(&root, DAY, 1, TRACE).unwrap(), before);
    let mut blocks = 0;
    scan(&root, DAY, Blocks::All, |_, c| {
        assert_eq!((c.releases.as_ref(), c.environments.as_ref()), (None, None));
        assert!(c.rates.is_some());
        blocks += 1;
    })
    .unwrap();
    assert!(blocks > 0);
}

#[test]
fn a_stub_of_a_version_3_file_reads_its_columns_from_the_store() {
    let root = scratch("span-cold-tags-stub");
    let mut state = State::new(root.clone());
    state.add(spans()).unwrap();
    state.commit().unwrap();
    let lock = turn_cold(&root, &mut state);
    let before = read_trace(&root, DAY, 1, TRACE).unwrap();
    let fake = Fake::start();
    let remote: Arc<Remote> = remote::fake_of(&fake, "davy", Kind::Spans);
    remote::register(&root, Arc::clone(&remote));
    state.cold.remote = Some(Arc::clone(&remote));
    let (link, mut up) = Link::inline(&root, remote, lock.clone()).unwrap();
    state.cold.upload = Some(link);
    up.pass().unwrap();
    state.settle_uploads(&lock).unwrap();
    let seg = layout::segment_dir(&root, DAY, 1);
    let names: Vec<_> = std::fs::read_dir(&seg)
        .unwrap()
        .map(|e| e.unwrap().file_name().into_string().unwrap())
        .collect();
    assert_eq!(names, ["1.dsr"]);
    assert_eq!(read_trace(&root, DAY, 1, TRACE).unwrap(), before);
    let mut all = Vec::new();
    scan(&root, DAY, Blocks::All, |_, c| all.extend(held(c))).unwrap();
    all.sort_by_key(|r| r.0);
    assert_eq!(all, want());
    assert!(fake.counts().ranges > 0);
    state.close_all().unwrap();
}
