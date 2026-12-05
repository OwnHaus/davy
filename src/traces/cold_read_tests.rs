use super::super::super::{read_trace, tests::TRACE};
use crate::{
    logs::store::cold::{
        layout,
        parts::{CHANGED, retrying},
    },
    test_support::scratch,
};
use jiff::civil::date;

#[test]
fn a_day_with_neither_index_nor_segment_holds_no_span() {
    let root = scratch("span-cold-read-none");
    assert_eq!(read_trace(&root, date(2026, 12, 1), 1, TRACE).unwrap(), []);
    std::fs::create_dir_all(layout::day_dir(&root, date(2026, 12, 1))).unwrap();
    assert_eq!(read_trace(&root, date(2026, 12, 1), 1, TRACE).unwrap(), []);
}

#[test]
fn a_read_that_saw_the_day_change_runs_once_more() {
    let tries = std::cell::Cell::new(0);
    let got = retrying(|| {
        tries.set(tries.get() + 1);
        if tries.get() == 1 {
            anyhow::bail!(CHANGED);
        }
        Ok(tries.get())
    });
    assert_eq!(got.unwrap(), 2);
    let tries = std::cell::Cell::new(0);
    let failed = retrying(|| -> anyhow::Result<()> {
        tries.set(tries.get() + 1);
        anyhow::bail!(CHANGED)
    });
    assert_eq!(failed.unwrap_err().to_string(), CHANGED);
    assert_eq!(tries.get(), 2, "once more, not forever");
}
