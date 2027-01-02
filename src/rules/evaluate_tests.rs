use super::*;
use crate::rules::{
    Params, State, apply,
    fixture::{
        HOUR, MINUTE, events, fill, frequency, issue, number, on, plan, requests, rule, spans,
    },
};
use crate::self_report::{self, Sink};
use crate::store::Write;
use crate::test_support::scratch;
use crate::traces::view::fixture::write;
use std::path::Path;

const NOW: i64 = HOUR + 40 * MINUTE;

/// A data directory with the rows of [`fill`], and the writer's
/// connection to it.
fn data(name: &str) -> (PathBuf, Connection) {
    let dir = scratch(name);
    let c = store::open(&dir).unwrap();
    fill(&c);
    (dir, c)
}

fn evaluator(dir: &Path) -> Evaluator {
    Evaluator::new(crate::query::open(dir).unwrap(), dir)
}

/// Budgets that never run out.
fn ample() -> Budgets {
    Budgets {
        sqlite: Arc::new(|| false),
        logs: Duration::from_secs(60),
        spans: Duration::from_secs(60),
    }
}

/// Budgets spent before the pass starts.
fn spent() -> Budgets {
    Budgets {
        sqlite: Arc::new(|| true),
        logs: Duration::ZERO,
        spans: Duration::ZERO,
    }
}

/// A log count rule of shop.
fn logs(c: &Connection) -> i64 {
    let params = Params {
        threshold: Some(10),
        window: Some("5m".into()),
        ..Params::default()
    };
    rule(c, "log.count", params, &[1], State::Live)
}

/// The rules a pass found, in the order it read them.
fn order(found: &Found) -> Vec<(i64, bool)> {
    found
        .rules
        .iter()
        .map(|(id, r)| (*id, *r == Reading::Cut))
        .collect()
}

#[test]
fn a_pass_reads_the_counted_rules_that_are_not_paused() {
    let (dir, c) = data("rules-pass");
    let frequent = rule(
        &c,
        "issue.frequency",
        frequency(3, "10m"),
        &[1],
        State::Live,
    );
    let paused = rule(
        &c,
        "issue.frequency",
        frequency(3, "10m"),
        &[1],
        State::Paused,
    );
    let draft = rule(
        &c,
        "issue.frequency",
        frequency(3, "10m"),
        &[1],
        State::Draft,
    );
    rule(&c, "issue.new", Params::default(), &[1], State::Live);
    let counted = logs(&c);
    issue(&c, 1, "error", NOW);
    events(&c, 1, &[NOW - MINUTE; 4]);
    let found = evaluator(&dir).pass(NOW, &ample()).unwrap();
    let over = frequency::Read {
        over: vec![(1, 3)],
        ..frequency::Read::default()
    };
    assert_eq!(
        found,
        Found {
            at: NOW,
            rules: vec![
                (frequent, Reading::Frequency(over.clone())),
                (draft, Reading::Frequency(over)),
                (counted, Reading::Rule(0)),
            ],
        }
    );
    assert!(!found.rules.iter().any(|(id, _)| *id == paused));
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn a_zero_budget_changes_nothing_and_sets_cut_at() {
    let (dir, c) = data("rules-zero");
    let id = rule(
        &c,
        "issue.frequency",
        frequency(3, "10m"),
        &[1],
        State::Live,
    );
    let counted = logs(&c);
    issue(&c, 1, "error", NOW);
    events(&c, 1, &[NOW - MINUTE; 4]);
    let found = evaluator(&dir).pass(NOW, &spent()).unwrap();
    assert_eq!(order(&found), [(id, true), (counted, true)]);
    apply::apply(&c, &found, Some(&on())).unwrap();
    assert_eq!(number(&c, "SELECT count(*) FROM rule_firings"), 0);
    assert_eq!(number(&c, "SELECT count(*) FROM notifications"), 0);
    let cut = "SELECT count(*) FROM rules WHERE cut_at=1795603200000 AND evaluated_at IS NULL";
    assert_eq!(number(&c, cut), 2);
    std::fs::remove_dir_all(dir).unwrap();
}

/// Budgets whose SQLite deadline passes after `n` reads, and whose log and
/// span budgets do not run out.
fn fits(n: usize) -> Budgets {
    let asked = std::sync::atomic::AtomicUsize::new(0);
    Budgets {
        sqlite: Arc::new(move || asked.fetch_add(1, std::sync::atomic::Ordering::Relaxed) >= n),
        logs: Duration::from_secs(60),
        spans: Duration::from_secs(60),
    }
}

/// `n` frequency rules of shop, by id.
fn frequent(c: &Connection, n: usize) -> Vec<i64> {
    (0..n)
        .map(|_| rule(c, "issue.frequency", frequency(3, "10m"), &[1], State::Live))
        .collect()
}

/// The passes `ev` takes, each with `budgets`, until every rule in
/// `rules` was read at least once; at most `most`.
fn passes_until_read(
    ev: &mut Evaluator,
    rules: &[i64],
    budgets: fn() -> Budgets,
    most: i64,
) -> i64 {
    let mut unread: std::collections::BTreeSet<i64> = rules.iter().copied().collect();
    for n in 1..=most {
        let found = ev.pass(NOW + n * MINUTE, &budgets()).unwrap();
        for (id, cut) in order(&found) {
            if !cut {
                unread.remove(&id);
            }
        }
        if unread.is_empty() {
            return n;
        }
    }
    panic!("rules {unread:?} were not read in {most} passes");
}

#[test]
fn each_kind_turns_on_its_own_from_where_its_last_turn_stopped() {
    let (dir, c) = data("rules-rotation");
    let first = frequent(&c, 1)[0];
    let second = logs(&c);
    let third = logs(&c);
    let mut ev = evaluator(&dir);
    // The SQLite read fits, the log reads do not.
    let sqlite_only = Budgets {
        sqlite: Arc::new(|| false),
        logs: Duration::ZERO,
        spans: Duration::ZERO,
    };
    let found = ev.pass(NOW, &sqlite_only).unwrap();
    assert_eq!(
        order(&found),
        [(first, false), (second, true), (third, true)]
    );
    // The first log rule tried was cut, so the next turn starts after it.
    let found = ev.pass(NOW + MINUTE, &sqlite_only).unwrap();
    assert_eq!(
        order(&found),
        [(first, false), (third, true), (second, true)]
    );
    let found = ev.pass(NOW + 2 * MINUTE, &ample()).unwrap();
    assert_eq!(
        order(&found),
        [(first, false), (second, false), (third, false)]
    );
    // That turn finished with the last log rule, so the next starts over.
    let found = ev.pass(NOW + 3 * MINUTE, &ample()).unwrap();
    assert_eq!(
        order(&found),
        [(first, false), (second, false), (third, false)]
    );
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn a_turn_starts_after_the_last_rule_read_before_the_first_cut() {
    let (dir, c) = data("rules-rotation-cut");
    let ids = frequent(&c, 3);
    let (a, b, d) = (ids[0], ids[1], ids[2]);
    let mut ev = evaluator(&dir);
    // A rule whose read alone overruns the budget is cut as the first of
    // its turn, so the next turn starts after it rather than at it.
    let found = ev.pass(NOW, &fits(0)).unwrap();
    assert_eq!(order(&found), [(a, true), (b, true), (d, true)]);
    let found = ev.pass(NOW + MINUTE, &fits(1)).unwrap();
    assert_eq!(order(&found), [(b, false), (d, true), (a, true)]);
    let found = ev.pass(NOW + 2 * MINUTE, &fits(1)).unwrap();
    assert_eq!(order(&found), [(d, false), (a, true), (b, true)]);
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn a_budget_that_fits_some_rules_reads_every_rule_in_a_few_passes() {
    let (dir, c) = data("rules-rotation-some");
    let ids = frequent(&c, 30);
    let mut ev = evaluator(&dir);
    // 12 of 30 a pass: every rule is read by the third.
    assert_eq!(passes_until_read(&mut ev, &ids, || fits(12), 10), 3);
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn log_rules_that_fit_do_not_push_frequency_rules_out_of_their_turn() {
    let (dir, c) = data("rules-rotation-mixed");
    let ids = frequent(&c, 30);
    let counted: Vec<i64> = (0..10).map(|_| logs(&c)).collect();
    let mut ev = evaluator(&dir);
    assert_eq!(passes_until_read(&mut ev, &ids, || fits(12), 10), 3);
    // And the log rules are read in every pass.
    let found = ev.pass(NOW + 20 * MINUTE, &fits(12)).unwrap();
    let read: Vec<i64> = order(&found)
        .into_iter()
        .filter(|(_, cut)| !cut)
        .map(|(id, _)| id)
        .collect();
    assert_eq!(read.len(), 22);
    assert!(counted.iter().all(|id| read.contains(id)), "{read:?}");
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn a_pass_reads_the_span_rules_and_a_cut_one_proves_nothing() {
    let (dir, c) = data("rules-spans");
    // 19 requests of 100 ms and one of 900 ms, 2 of them failed.
    write(&dir, requests(1, NOW - MINUTE, 20, 2));
    let slow = rule(&c, "span.latency", spans(100, 20), &[1], State::Live);
    let failing = rule(&c, "span.error_rate", spans(10, 20), &[1], State::Draft);
    let too_few = rule(&c, "span.error_rate", spans(10, 21), &[1], State::Live);
    let mut ev = evaluator(&dir);
    let found = ev.pass(NOW, &ample()).unwrap();
    // The live rules go first.
    assert_eq!(
        found.rules,
        [
            (slow, Reading::Rule(100)),
            (too_few, Reading::Rule(0)),
            (failing, Reading::Rule(10)),
        ]
    );
    let only_spans_spent = Budgets {
        spans: Duration::ZERO,
        ..ample()
    };
    let found = ev.pass(NOW, &only_spans_spent).unwrap();
    assert_eq!(
        order(&found),
        [(slow, true), (too_few, true), (failing, true)]
    );
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn a_span_rule_closes_after_its_hold_once_its_service_falls_silent() {
    let (dir, c) = data("rules-spans-silent");
    write(&dir, requests(1, NOW - MINUTE, 20, 2));
    let id = rule(&c, "span.error_rate", spans(10, 20), &[1], State::Live);
    let mut ev = evaluator(&dir);
    for at in [0, 10, 19, 20] {
        let found = ev.pass(NOW + at * MINUTE, &ample()).unwrap();
        apply::apply(&c, &found, Some(&on())).unwrap();
        let open = "SELECT count(*) FROM rule_firings WHERE closed_at IS NULL";
        // Under the threshold from 10 on, and the hold is the window of 10
        // min.
        assert_eq!(number(&c, open), i64::from(at < 20), "{at}");
    }
    let value = format!("SELECT value FROM rule_firings WHERE rule_id={id}");
    assert_eq!(number(&c, &value), 10);
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn a_rule_whose_read_fails_is_left_out_and_the_pass_goes_on() {
    let (dir, c) = data("rules-read-fails");
    frequent(&c, 2);
    let counted = logs(&c);
    let mut ev = evaluator(&dir);
    // The frequency reads fail, the log read does not.
    c.execute_batch("ALTER TABLE issues RENAME TO issues_gone")
        .unwrap();
    let _lock = self_report::install_lock();
    let (sink, lines) = Sink::unlimited(64);
    let installed = self_report::install(&sink);
    let found = ev.pass(NOW, &ample()).unwrap();
    drop(installed);
    assert_eq!(order(&found), [(counted, false)]);
    let failed = lines
        .try_iter()
        .filter(|l| l.message.contains("as its read failed"))
        .count();
    assert_eq!(failed, 2);
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn a_firing_holds_its_window_through_a_restart() {
    let (dir, c) = data("rules-restart");
    let id = rule(
        &c,
        "issue.frequency",
        frequency(3, "10m"),
        &[1],
        State::Live,
    );
    issue(&c, 1, "error", NOW);
    events(&c, 1, &[NOW - MINUTE; 3]);
    let pass = |ev: &mut Evaluator, at| {
        let found = ev.pass(at, &ample()).unwrap();
        apply::apply(&c, &found, Some(&on())).unwrap();
    };
    let mut ev = evaluator(&dir);
    pass(&mut ev, NOW);
    pass(&mut ev, NOW + 10 * MINUTE);
    drop(ev);
    // The server starts again: the hold is in the store.
    let mut ev = evaluator(&dir);
    pass(&mut ev, NOW + 19 * MINUTE);
    let closed = "SELECT count(*) FROM rule_firings WHERE closed_at IS NOT NULL";
    assert_eq!(number(&c, closed), 0);
    pass(&mut ev, NOW + 20 * MINUTE);
    assert_eq!(number(&c, closed), 1);
    let types = "SELECT group_concat(type, ' ') FROM notifications WHERE channel_id=1";
    let told: String = c.query_row(types, [], |r| r.get(0)).unwrap();
    assert_eq!(told, "rule.fired rule.resolved");
    assert_eq!(id, 1);
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn a_rule_cut_five_passes_in_a_row_is_reported_once() {
    let (dir, c) = data("rules-cut-report");
    let id = logs(&c);
    let mut ev = evaluator(&dir);
    let _lock = self_report::install_lock();
    let (sink, lines) = Sink::unlimited(64);
    let installed = self_report::install(&sink);
    for n in 0..8 {
        ev.pass(NOW + n * MINUTE, &spent()).unwrap();
    }
    // A read that is not cut starts the count again.
    ev.pass(NOW + 8 * MINUTE, &ample()).unwrap();
    for n in 9..13 {
        ev.pass(NOW + n * MINUTE, &spent()).unwrap();
    }
    drop(installed);
    let warned: Vec<String> = lines
        .try_iter()
        .filter(|l| l.component == "rules")
        .map(|l| l.message)
        .collect();
    assert_eq!(
        warned,
        [format!(
            "rule {id} was not read in 5 passes in a row, as its reads ran out of time; it opens and closes no firing until a pass reads it"
        )]
    );
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn an_index_that_fails_is_reported_once_until_it_reads_again() {
    let (dir, c) = data("rules-index-fails");
    let counted = logs(&c);
    let slow = rule(&c, "span.latency", spans(100, 20), &[1], State::Live);
    let mut ev = evaluator(&dir);
    let roots = [crate::logs::dir(&dir), crate::traces::store::dir(&dir)];
    let _lock = self_report::install_lock();
    let (sink, lines) = Sink::unlimited(64);
    let installed = self_report::install(&sink);
    let mut reported = Vec::new();
    // A file where the index keeps its days, for 6 passes, then none, then
    // the file again.
    for (broken, passes) in [(true, 6), (false, 1), (true, 2)] {
        for root in &roots {
            if broken {
                std::fs::write(root, "").unwrap();
            } else {
                std::fs::remove_file(root).unwrap();
            }
        }
        for _ in 0..passes {
            let found = ev.pass(NOW, &ample()).unwrap();
            assert_eq!(order(&found), [(counted, broken), (slow, broken)]);
        }
        let of = |id: i64, index: &str| {
            let text = format!("rule {id} was not read, as the {index} index failed: ");
            move |l: &String| l.starts_with(&text)
        };
        let warned: Vec<String> = lines
            .try_iter()
            .filter(|l| l.component == "rules")
            .map(|l| l.message)
            .collect();
        reported.push((
            warned.len(),
            warned.iter().filter(|l| of(counted, "log")(l)).count(),
            warned.iter().filter(|l| of(slow, "span")(l)).count(),
        ));
    }
    assert_eq!(reported, [(2, 1, 1), (0, 0, 0), (2, 1, 1)]);
    // The index reads again, and then the time runs out: the error does not
    // hide that.
    for root in &roots {
        std::fs::remove_file(root).unwrap();
    }
    for _ in 0..5 {
        ev.pass(NOW, &spent()).unwrap();
    }
    drop(installed);
    let out_of_time = lines
        .try_iter()
        .filter(|l| l.message.contains("as its reads ran out of time"))
        .count();
    assert_eq!(out_of_time, 2);
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn the_rules_of_a_pass_are_read_without_a_sort() {
    let (dir, c) = data("rules-due-plan");
    let plan = plan(&c, DUE);
    assert!(!plan.iter().any(|l| l.contains("TEMP B-TREE")), "{plan:?}");
    std::fs::remove_dir_all(dir).unwrap();
}

/// The clock of the loop's passes.
fn now() -> Timestamp {
    NOW
}

/// A writer that applies the first `answered` jobs it is sent and then
/// stops, as a writer that stopped does. Joined, it gives the jobs of the
/// rules it applied.
fn writer(
    inbox: crossbeam_channel::Receiver<Write>,
    answered: usize,
) -> std::thread::JoinHandle<usize> {
    std::thread::spawn(move || {
        let mut rules = 0;
        for w in inbox.iter().take(answered) {
            rules += usize::from(matches!(w.job, Job::Rules(_)));
            w.done.send(Ok(())).unwrap();
        }
        rules
    })
}

#[tokio::test(start_paused = true)]
async fn the_loop_sends_a_pass_a_minute_until_the_writer_stops() {
    let (dir, c) = data("rules-loop");
    rule(
        &c,
        "issue.frequency",
        frequency(3, "10m"),
        &[1],
        State::Live,
    );
    let (sender, inbox) = crossbeam_channel::bounded(8);
    let answering = writer(inbox, 3);
    let started = tokio::time::Instant::now();
    // The clock is paused: it moves only to the next tick, so the passes
    // run at 0, 60 and 120 s, and the one at 180 s finds the writer
    // stopped and ends the loop.
    run(
        evaluator(&dir),
        opener(dir.clone()),
        sender,
        RULES_EVERY,
        (now, ample),
    )
    .await;
    assert_eq!(answering.join().unwrap(), 3);
    assert_eq!(started.elapsed(), 3 * RULES_EVERY);
    std::fs::remove_dir_all(dir).unwrap();
}

/// The lines about passes of the rules reported while `f` ran.
#[expect(
    clippy::await_holding_lock,
    reason = "the lock keeps other tests' sinks out while `f` runs, and no task of this runtime takes it"
)]
async fn reported<F: Future>(f: F) -> (F::Output, Vec<String>) {
    let _lock = self_report::install_lock();
    let (sink, lines) = Sink::unlimited(64);
    let installed = self_report::install(&sink);
    let out = f.await;
    drop(installed);
    let rules = lines
        .try_iter()
        .filter(|l| l.component == "rules" && l.message.starts_with("a pass of the rules"))
        .map(|l| l.message)
        .collect();
    (out, rules)
}

static PANICKED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// A clock whose first call panics, as a pass with a bug would.
fn panics_once() -> Timestamp {
    assert!(
        PANICKED.swap(true, std::sync::atomic::Ordering::Relaxed),
        "a pass with a bug"
    );
    NOW
}

/// A clock that panics at every call.
fn panics() -> Timestamp {
    panic!("a pass with a bug")
}

#[tokio::test(start_paused = true)]
async fn a_pass_that_panicked_is_reported_and_the_next_reads_again() {
    let (dir, c) = data("rules-loop-panic");
    frequent(&c, 1);
    let (sender, inbox) = crossbeam_channel::bounded(8);
    let answering = writer(inbox, 2);
    let started = tokio::time::Instant::now();
    let looped = run(
        evaluator(&dir),
        opener(dir.clone()),
        sender,
        RULES_EVERY,
        (panics_once, ample),
    );
    let ((), lines) = reported(looped).await;
    // The pass at 0 s panicked, the ones at 60 and 120 s were applied,
    // and the one at 180 s found the writer stopped.
    assert_eq!(answering.join().unwrap(), 2);
    assert_eq!(started.elapsed(), 3 * RULES_EVERY);
    assert_eq!(lines.len(), 1, "{lines:?}");
    assert!(
        lines[0].ends_with("the next pass reads with a new connection"),
        "{lines:?}"
    );
    std::fs::remove_dir_all(dir).unwrap();
}

#[tokio::test(start_paused = true)]
async fn passes_that_panic_in_a_row_end_the_loop() {
    let (dir, c) = data("rules-loop-panics");
    frequent(&c, 1);
    let (sender, inbox) = crossbeam_channel::bounded(8);
    let started = tokio::time::Instant::now();
    let looped = run(
        evaluator(&dir),
        opener(dir.clone()),
        sender,
        RULES_EVERY,
        (panics, ample),
    );
    let ((), lines) = reported(looped).await;
    assert_eq!(started.elapsed(), 2 * RULES_EVERY);
    assert_eq!(inbox.try_iter().count(), 0);
    assert_eq!(lines.len(), 3, "{lines:?}");
    assert!(
        lines[2].ends_with("so no rule is evaluated until Davy starts again"),
        "{lines:?}"
    );
    std::fs::remove_dir_all(dir).unwrap();
}

#[tokio::test(start_paused = true)]
async fn a_pass_that_failed_is_reported_and_the_next_one_runs() {
    let (dir, c) = data("rules-loop-failed");
    frequent(&c, 1);
    // Every pass fails, as the rules it reads are not there.
    c.execute_batch("ALTER TABLE removed_projects RENAME TO removed_gone")
        .unwrap();
    let (sender, inbox) = crossbeam_channel::bounded(8);
    let looped = run(
        evaluator(&dir),
        opener(dir.clone()),
        sender,
        RULES_EVERY,
        (now, ample),
    );
    // Passes at 0, 60, 120 and 180 s; the loop runs on.
    let (ended, lines) = reported(tokio::time::timeout(RULES_EVERY * 7 / 2, looped)).await;
    assert!(ended.is_err());
    assert_eq!(inbox.try_iter().count(), 0);
    assert_eq!(lines.len(), 4, "{lines:?}");
    assert!(
        lines
            .iter()
            .all(|l| l.starts_with("a pass of the rules failed: ")),
        "{lines:?}"
    );
    std::fs::remove_dir_all(dir).unwrap();
}

static PASSES: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

/// A clock that counts the passes.
fn counted() -> Timestamp {
    PASSES.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    NOW
}

#[tokio::test(start_paused = true)]
async fn a_full_queue_skips_the_pass_and_the_next_one_runs() {
    let (dir, c) = data("rules-loop-full");
    frequent(&c, 1);
    let (sender, inbox) = crossbeam_channel::bounded(1);
    let (done, _applied) = tokio::sync::oneshot::channel();
    let job = Job::Rules(Found {
        at: NOW,
        rules: Vec::new(),
    });
    sender.send(Write { job, done }).unwrap();
    let looped = run(
        evaluator(&dir),
        opener(dir.clone()),
        sender,
        RULES_EVERY,
        (counted, ample),
    );
    let (ended, lines) = reported(tokio::time::timeout(RULES_EVERY * 5 / 2, looped)).await;
    // Passes at 0, 60 and 120 s, each skipped quietly.
    assert!(ended.is_err());
    assert_eq!(PASSES.load(std::sync::atomic::Ordering::Relaxed), 3);
    assert_eq!(inbox.try_iter().count(), 1);
    assert_eq!(lines, Vec::<String>::new());
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn drafts_are_read_after_the_live_rules_and_never_take_their_turn() {
    let (dir, c) = data("rules-drafts-last");
    let drafts: Vec<i64> = (0..5)
        .map(|_| {
            rule(
                &c,
                "issue.frequency",
                frequency(3, "10m"),
                &[],
                State::Draft,
            )
        })
        .collect();
    let live = frequent(&c, 1)[0];
    let mut ev = evaluator(&dir);
    // The budget fits one read: the live rule's, though every draft is
    // older.
    let found = ev.pass(NOW, &fits(1)).unwrap();
    let cut: Vec<(i64, bool)> = drafts.iter().map(|&id| (id, true)).collect();
    assert_eq!(order(&found), [vec![(live, false)], cut].concat());
    // The drafts turn among themselves with what the live rules leave.
    let found = ev.pass(NOW + MINUTE, &fits(2)).unwrap();
    assert_eq!(order(&found)[..2], [(live, false), (drafts[1], false)]);
    std::fs::remove_dir_all(dir).unwrap();
}
