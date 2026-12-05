use super::{SETTINGS, day};
use crate::{
    test_support::scratch,
    traces::{
        SpanStatus,
        store::{
            State, StoredSpan,
            cold::file::SpanFile,
            read_trace,
            tests::{MIDNIGHT, TRACE, span},
        },
    },
};
use jiff::civil::date;

#[test]
fn a_hot_day_turns_into_one_file_per_project_holding_what_it_held() {
    let root = scratch("span-cold-convert");
    std::fs::create_dir_all(&root).unwrap();
    let mut state = State::new(root.clone());
    let mut spans = Vec::new();
    for i in 0..300u16 {
        let mut s = span(
            u8::try_from(i % 250 + 1).unwrap(),
            MIDNIGHT + i64::from(i) * 1_000,
        );
        s.project_id = if i.is_multiple_of(3) { 9 } else { 2 };
        s.segment = i.is_multiple_of(10);
        s.status = if i % 50 == 1 {
            SpanStatus::Error
        } else {
            SpanStatus::Ok
        };
        spans.push(s);
    }
    state.add(spans).unwrap();
    state.close_all().unwrap();
    let d = date(2026, 12, 4);
    let hot = root.join(d.to_string());
    let out = root.join("out");
    std::fs::create_dir_all(&out).unwrap();
    let name = |p: u64| out.join(format!("{p}.dsc"));
    let done = day(&hot, d, 3, SETTINGS, &name, &|| false).unwrap();
    let rows: Vec<u64> = done.iter().map(|c| c.rows).collect();
    assert_eq!(rows, [200, 100]);
    for (project, c) in [(2, &done[0]), (9, &done[1])] {
        assert_eq!(c.path, name(project));
        assert_eq!(c.bytes, std::fs::metadata(&c.path).unwrap().len());
        let mut f = SpanFile::open(&c.path).unwrap();
        assert_eq!(
            (f.footer.meta.day, f.footer.meta.project, f.footer.meta.seq),
            (20_261_204, project, 3)
        );
        let mut cold: Vec<StoredSpan> = f.trace(&TRACE).unwrap().0;
        cold.sort_by_key(|s| (s.end, s.span_id));
        let hot = read_trace(&root, d, i64::try_from(project).unwrap(), TRACE).unwrap();
        assert_eq!(cold, hot);
    }
    let stopped = day(
        &hot,
        d,
        4,
        SETTINGS,
        &|p| out.join(format!("{p}.4")),
        &|| true,
    );
    assert_eq!(
        stopped.unwrap_err().to_string(),
        "the conversion of 2026-12-04 was stopped"
    );
}
