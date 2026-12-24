use super::testing::{Server, cut, held, key, keyed, seed, seeded};
use super::*;
use crate::store::Job;
use serde_json::json;

#[test]
fn removing_a_project_deletes_its_data_in_every_store_and_leaves_the_others() {
    let s = Server::new("removal-every-store");
    for id in [1, 2] {
        s.ingest(id, &["timeout", "refused"]);
        seed(&s.c, id);
    }
    let api = held(&s.c, 2);
    let all = seeded();
    assert_eq!(held(&s.c, 1), all);
    assert_eq!(api, all);

    let (shown, summary) = s.remove("shop", true, None).unwrap();
    assert_eq!(shown["state"], "removing");
    assert_eq!(
        (&shown["id"], &shown["project"]),
        (&json!(1), &json!("shop"))
    );
    assert_eq!(shown["left"]["rows"]["events"], 2);
    assert!(
        summary.starts_with("project \"shop\" (id 1) holds:\n  channels: 1\n"),
        "{summary}"
    );
    assert!(
        summary.contains("\n  events: 2\n  expiry_warnings: 1\n  issue_caps: 1\n  issues: 2\n"),
        "{summary}"
    );
    assert!(
        summary.contains(
            "\n  logs on hot days: 3 records, 2.0 KB\n  logs on cold days: 0 records, 0 B\n"
        ),
        "{summary}"
    );
    assert!(
        summary.ends_with("source maps stay: they are stored by debug ID, for every project\n"),
        "{summary}"
    );
    // The key and the drop rules go at once, the rest with the sweep.
    assert_eq!(store::project_for_key(&s.c, &key(&s.c, 1)).unwrap(), None);
    assert_eq!(
        s.number("SELECT count(*) FROM drop_rules WHERE project_id=1"),
        0
    );
    let mut after = seeded();
    after.remove("drop_rules");
    assert_eq!(held(&s.c, 1), after);

    // Its logs are on the disk until retention cuts them, so it stays
    // removing, and says what is left.
    s.expire();
    assert_eq!(held(&s.c, 1), BTreeMap::from([("log_days".to_owned(), 1)]));
    let (shown, _) = s.remove("shop", false, None).unwrap();
    assert_eq!(
        shown,
        json!({"id": 1, "project": "shop", "state": "removing", "left": {
            "rows": {"log_days": 1},
            "hot": {"records": 3, "bytes": 2048},
            "cold": {"records": 0, "bytes": 0},
            "logs_cut": false,
        }})
    );
    cut(&s.c, 1);
    s.expire();
    assert_eq!(held(&s.c, 1), BTreeMap::new());
    assert_eq!(s.number("SELECT count(*) FROM projects WHERE id=1"), 0);
    assert_eq!(s.number("SELECT id FROM id_floor WHERE name='issues'"), 2);
    assert_eq!(held(&s.c, 2), api);
    assert_eq!(
        store::project_for_key(&s.c, &key(&s.c, 2)).unwrap(),
        Some(2)
    );
    let (shown, summary) = s.remove("shop", false, None).unwrap();
    assert_eq!(
        shown,
        json!({"id": 1, "project": "shop", "state": "removed"})
    );
    assert_eq!(summary, "");
    // Its id stays at 0 days for good, so log retention cuts a late log
    // of it that ingest never counted.
    assert_eq!(crate::retention::log_days(&s.c).unwrap().get(&1), Some(&0));
}

#[test]
fn a_removal_is_one_ledger_row_and_a_rerun_shows_what_is_left() {
    let s = Server::new("removal-rerun");
    s.ingest(1, &["timeout"]);
    s.remove("shop", true, None).unwrap();
    let (shown, summary) = s.remove("shop", true, None).unwrap();
    assert_eq!(shown["state"], "removing");
    assert_eq!(
        shown["left"]["rows"],
        json!({"event_hourly": 1, "events": 1, "issue_caps": 1, "issues": 1, "releases": 1})
    );
    assert!(summary.starts_with("project \"shop\" (id 1) is being removed, and still holds:\n  event_hourly: 1\n  events: 1\n  issue_caps: 1\n  issues: 1\n  releases: 1\n"), "{summary}");
    let row: (String, String, String, String, String, String) = s
        .c
        .query_row(
            "SELECT actor_kind, action, project, target, outcome, summary FROM ledger WHERE action='project_remove'",
            [],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?)),
        )
        .unwrap();
    assert_eq!(row.1, "project_remove");
    assert_eq!((row.2.as_str(), row.3.as_str()), ("shop", "project 1"));
    assert_eq!(row.5, "removed the project and its data");
    assert_eq!(
        s.number("SELECT count(*) FROM ledger WHERE action='project_remove'"),
        1
    );
    // The writer stores nothing more for it, and goes on for the others.
    s.ingest(1, &["late"]);
    s.ingest(2, &["timeout"]);
    assert_eq!(
        s.number("SELECT count(*) FROM events WHERE project_id=1"),
        1
    );
    assert_eq!(
        s.number("SELECT count(*) FROM events WHERE project_id=2"),
        1
    );
    s.sweep();
    let (shown, summary) = s.remove("shop", true, None).unwrap();
    assert_eq!(
        shown["left"],
        json!({"rows": {}, "hot": {"records": 0, "bytes": 0}, "cold": {"records": 0, "bytes": 0}, "logs_cut": false})
    );
    assert!(
        summary.contains(
            "\n  logs: cut by the first full log retention pass on a UTC day after the removal\n"
        ),
        "{summary}"
    );
    cut(&s.c, 1);
    s.sweep();
    assert_eq!(s.remove("shop", true, None).unwrap().0["state"], "removed");
    assert_eq!(
        s.number("SELECT count(*) FROM ledger WHERE action='project_remove'"),
        1
    );
}

#[test]
fn davys_own_project_is_refused() {
    let s = Server::new("removal-own");
    let mut c = store::open(&s.root).unwrap();
    let (own, _) = self_report::own::find_or_create(&mut c).unwrap();
    let refused = s.remove(&own.slug, true, None).unwrap_err();
    assert!(
        refused.starts_with(&format!("project {:?} is Davy's own", own.slug)),
        "{refused}"
    );
    assert!(accepts(&s.c, own.id).unwrap());
}

#[test]
fn without_a_terminal_it_takes_yes_and_on_one_it_asks() {
    let s = Server::new("removal-ask");
    let refused = s.remove("shop", false, None).unwrap_err();
    assert_eq!(
        refused,
        "davy project remove asks before it deletes, and there is no terminal to ask on: add --yes to remove project \"shop\""
    );
    assert_eq!(
        s.remove("shop", false, Some("n\n")).unwrap_err(),
        "project \"shop\" stays"
    );
    assert_eq!(
        s.remove("shop", false, Some("\n")).unwrap_err(),
        "project \"shop\" stays"
    );
    assert!(accepts(&s.c, 1).unwrap());
    let (shown, summary) = s.remove("shop", false, Some("y\n")).unwrap();
    assert_eq!(shown["state"], "removing");
    assert!(
        summary.ends_with("remove project \"shop\" and all of the above? [y/N] "),
        "{summary}"
    );
    assert!(!accepts(&s.c, 1).unwrap());
}

#[test]
fn an_unknown_project_is_refused() {
    let s = Server::new("removal-unknown");
    assert_eq!(
        s.remove("nope", true, None).unwrap_err(),
        "unknown project \"nope\""
    );
}

#[test]
fn a_slug_is_taken_again_only_once_removed_and_never_with_the_old_id() {
    let s = Server::new("removal-slug");
    s.remove("api", true, None).unwrap();
    let refused = store::create_project(&s.c, "api").unwrap_err().to_string();
    assert!(
        refused.starts_with("project \"api\" is being removed"),
        "{refused}"
    );
    cut(&s.c, 2);
    s.sweep();
    let (id, key) = store::create_project(&s.c, "api").unwrap();
    assert_eq!(id, 3);
    assert_eq!(store::project_for_key(&s.c, &key).unwrap(), Some(3));
    let (shown, _) = s.remove("api", true, None).unwrap();
    assert_eq!(
        (&shown["id"], &shown["state"]),
        (&json!(3), &json!("removing"))
    );
}

#[test]
fn the_log_writer_keeps_a_removed_projects_logs_0_days() {
    let s = Server::new("removal-log-days");
    s.c.execute(
        "UPDATE projects SET log_retention_days=30 WHERE id IN (1, 2)",
        [],
    )
    .unwrap();
    s.remove("shop", true, None).unwrap();
    let days = crate::retention::log_days(&s.c).unwrap();
    assert_eq!(days, [(1, 0), (2, 30)].into());
    // Its id stays once its row is gone, so a late log of it that ingest
    // did not count is cut too.
    cut(&s.c, 1);
    s.sweep();
    assert_eq!(s.number("SELECT count(*) FROM projects WHERE id=1"), 0);
    assert_eq!(days, crate::retention::log_days(&s.c).unwrap());
}

#[test]
fn every_table_of_a_project_is_swept() {
    let mut c = Connection::open_in_memory().unwrap();
    store::init(&mut c).unwrap();
    let mut swept: Vec<&str> = OWNED.iter().map(|o| o.table).collect();
    swept.extend(FIRST);
    swept.sort_unstable();
    assert_eq!(
        keyed(&c, "project_id"),
        swept,
        "a table with a project_id column needs its place in OWNED"
    );
    // What points at an issue, which the issue step deletes or unlinks,
    // but `event_hourly`, which is swept by project.
    assert_eq!(
        keyed(&c, "issue_id"),
        [
            "event_hourly",
            "events",
            "issue_days",
            "issue_hourly",
            "issue_link_rounds",
            "issue_links",
            "issue_tags",
            "latest_payloads",
            "rule_firings",
            "user_feedback"
        ]
    );
}

#[test]
fn a_row_left_in_a_table_outside_owned_keeps_the_project_and_the_writer_going() {
    let s = Server::new("removal-pinned");
    s.c.execute_batch(
        "CREATE TABLE pins(project_id_of INTEGER REFERENCES projects(id)); INSERT INTO pins VALUES (1);",
    )
    .unwrap();
    s.remove("shop", true, None).unwrap();
    cut(&s.c, 1);
    let at = time::now_ms();
    s.sweep_at(at);
    assert_eq!(s.number("SELECT count(*) FROM projects WHERE id=1"), 1);
    let (shown, summary) = s.remove("shop", true, None).unwrap();
    assert_eq!(shown["left"]["stuck"], "rows in pins point at the project");
    assert!(
        summary.contains("\n  stuck: rows in pins point at the project\n"),
        "{summary}"
    );
    s.ingest(2, &["timeout"]);
    assert_eq!(
        s.number("SELECT count(*) FROM events WHERE project_id=2"),
        1
    );
    // It waits an hour before it checks every table again.
    s.c.execute("DELETE FROM pins", []).unwrap();
    s.sweep_at(at + 60_000);
    assert_eq!(s.number("SELECT count(*) FROM projects WHERE id=1"), 1);
    s.sweep_at(at + 3_600_000);
    assert_eq!(s.number("SELECT count(*) FROM projects WHERE id=1"), 0);
}

#[test]
fn a_row_that_holds_an_issue_keeps_the_project_and_says_so() {
    let s = Server::new("removal-pinned-issue");
    s.ingest(1, &["timeout"]);
    s.c.execute_batch(
        "CREATE TABLE notes(issue INTEGER REFERENCES issues(id)); INSERT INTO notes SELECT id FROM issues;",
    )
    .unwrap();
    s.remove("shop", true, None).unwrap();
    assert_eq!(
        s.outcome(Job::Sweep {
            at: time::now_ms(),
            error_days: crate::retention::Days::new(90).unwrap().into(),
        }),
        Ok(())
    );
    let left = left(&s.c, &s.root, 1, 0).unwrap();
    assert_eq!(left.rows, BTreeMap::from([("issues", 1)]));
    assert_eq!(
        left.stuck.as_deref(),
        Some("rows in notes point at its issue 1")
    );
}

#[test]
fn a_missing_store_is_not_made() {
    let root = crate::test_support::scratch("removal-no-store");
    let args = Args {
        slug: "shop".to_owned(),
        data: root.clone(),
        yes: true,
    };
    let refused = run(&mut Vec::new(), &mut Vec::new(), None, &args).unwrap_err();
    assert!(refused.to_string().contains("davy serve"), "{refused:#}");
    assert!(!root.join("davy.sqlite").exists());
    drop(std::fs::remove_dir_all(&root));
}
