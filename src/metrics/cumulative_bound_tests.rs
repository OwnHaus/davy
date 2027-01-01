//! The bound of the whole state over many projects, the room an emptied
//! project gives back, and records whose entry is gone.

use super::*;

#[test]
fn past_the_whole_budget_the_largest_of_many_projects_is_evicted() {
    let mut s = Streams::new(1_003 * ENTRY);
    let start = NOW - 30 * SECOND;
    for project in 10..1_010 {
        take_in(&mut s, project, vec![sum(1, start, NOW, 1.0)], NOW);
    }
    let three = (1..=3).map(|id| sum(id, start, NOW, 1.0)).collect();
    take_in(&mut s, 9_000, three, NOW);
    assert_eq!(s.bytes(), 1_003 * ENTRY);
    let len = |s: &Streams| [17, 5_000, 9_000].map(|p| s.len(p));
    take_in(&mut s, 17, vec![sum(2, start, NOW, 1.0)], NOW);
    assert_eq!(len(&s), [2, 0, 2], "the largest lost one");
    take_in(&mut s, 5_000, vec![sum(1, start, NOW, 1.0)], NOW);
    assert_eq!(len(&s), [1, 1, 2], "of equals, the lowest id");
    assert_eq!(s.bytes(), 1_003 * ENTRY);
    assert_eq!((10..1_010).map(|p| s.len(p)).sum::<usize>(), 1_000);
}

#[test]
fn an_emptied_project_gives_its_table_back_and_keeps_its_horizon() {
    let mut s = Streams::default();
    let start = NOW - 30 * SECOND;
    let drafts = (0..2_000).map(|id| sum(id, start, NOW, 1.0)).collect();
    take(&mut s, drafts, NOW);
    assert!(s.projects[&P].entries.capacity() >= 2_000);
    let later = NOW + 3 * DAY;
    take(&mut s, vec![], later);
    assert_eq!((s.len(P), s.bytes()), (0, 0));
    assert!(s.projects[&P].entries.capacity() < 64);
    assert!(s.sizes.is_empty(), "an empty project is no candidate");
    assert!(s.horizon(P).is_some(), "the project keeps its horizon");
}

#[test]
fn a_record_whose_entry_is_gone_is_passed_over() {
    let mut s = Streams::new(4 * ENTRY);
    let start = NOW - 30 * SECOND;
    take(&mut s, vec![sum(1, start, NOW, 1.0)], NOW);
    let p = s.projects.get_mut(&P).expect("project");
    p.victims.insert((false, i64::MIN, 99));
    p.expiry.insert((NOW - 1, 99));
    s.expiry.insert((NOW - 1, P, 99));
    s.expiry.insert((NOW - 1, 2, 98));
    let drafts = (2..12).map(|id| sum(id, start, NOW, 1.0)).collect();
    take(&mut s, drafts, NOW);
    assert_eq!(s.len(P), 2, "the project's half of the budget");
    assert!(s.bytes() <= 4 * ENTRY);
    let p = &s.projects[&P];
    assert!(!p.victims.iter().any(|&(_, _, id)| id == 99));
    assert!(!p.expiry.iter().any(|&(_, id)| id == 99));
    // Past the whole budget the stale records of the state go the same way.
    take_in(&mut s, 3, vec![sum(1, start, NOW, 1.0)], NOW);
    take_in(&mut s, 3, vec![sum(2, start, NOW, 1.0)], NOW);
    take_in(&mut s, 3, vec![sum(3, start, NOW, 1.0)], NOW);
    assert!(s.bytes() <= 4 * ENTRY);
}

#[test]
fn a_fourth_reset_within_ten_minutes_marks_the_point_noisy() {
    let mut s = aged();
    let start = NOW - 30 * SECOND;
    take(&mut s, vec![sum(1, start, NOW, 10.0)], NOW);
    let mut noisy = Vec::new();
    // Each point falls below the last: a reset a minute, four of them.
    for (i, value) in [(1, 5.0), (2, 4.0), (3, 3.0), (4, 2.0), (12, 1.0)] {
        let drafts = vec![sum(1, start, minute(i), value)];
        s.take(P, drafts, minute(i), |batch| {
            noisy.push(!batch.noisy.is_empty());
            Ok::<_, Infallible>(())
        })
        .unwrap_or_else(|e| match e {});
    }
    assert_eq!(
        noisy,
        [false, false, false, true, false],
        "the fourth in ten minutes is noisy; at minute 12 only three are left in the last ten"
    );
}
