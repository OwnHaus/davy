//! The PagerDuty resolves a project's removal keeps on its own channels:
//! what `davy project remove` says of them, and how the server's writer
//! sends them and then lets the channel and the project go.

use super::testing::{Server, cut};
use crate::{
    alert::{self, Destination, Secret, pagerduty::Region},
    store::Job,
};
use rusqlite::params;

/// Shop with a confirmed PagerDuty channel and a sent rule firing open
/// at it, about issue 3.
fn told(s: &Server) -> i64 {
    let to = Destination::PagerDuty {
        region: Region::Us,
        key: Secret::load("a".repeat(32)),
    };
    let shop = alert::store::add(&s.c, Some(1), &to, false, 0).unwrap().id;
    let rule = crate::rules::fixture::rule(
        &s.c,
        "issue.frequency",
        crate::rules::fixture::frequency(10, "1h"),
        &[shop],
        crate::rules::State::Live,
    );
    crate::rules::fixture::issue(&s.c, 3, "error", 1);
    s.c.execute(
        "INSERT INTO rule_firings(rule_id,issue_id,opened_at,value,outcome) VALUES(?1,3,1,10,'sent')",
        params![rule],
    )
    .unwrap();
    shop
}

#[test]
fn a_removal_says_which_resolves_keep_its_pagerduty_channels_and_until_when() {
    let s = Server::new("removal-resolves-shown");
    told(&s);
    let (_, err) = s.remove("shop", true, None).unwrap();
    assert!(
        err.contains("pagerduty: 1 resolve waits to go out, and keep its PagerDuty channels until sent or failed for good, by "),
        "{err}"
    );
    let (shown, err) = s.remove("shop", true, None).unwrap();
    assert_eq!(shown["state"], "removing");
    assert_eq!(shown["left"]["resolves"]["count"], 1);
    let by = shown["left"]["resolves"]["by"].as_str().unwrap();
    assert!(err.contains("  pagerduty: 1 resolve waits"), "{err}");
    assert!(err.contains(by), "{err}");
}

/// The notifier hands a send's result to the writer as a
/// [`Job::Delivery`]: the writer marks the kept row of a removed project
/// sent, as any row, and the sweep after it deletes the channel and, once
/// the logs and spans were cut, the project.
#[test]
fn a_kept_resolve_sent_through_the_writer_lets_the_channel_and_the_project_go() {
    let s = Server::new("removal-resolves-writer");
    let shop = told(&s);
    s.remove("shop", true, None).unwrap();
    s.sweep();
    let channels = "SELECT count(*) FROM channels WHERE project_id=1";
    assert_eq!(s.number(channels), 1);
    let row: i64 =
        s.c.query_row(
            "SELECT id FROM notifications WHERE channel_id=?1 AND project_id IS NULL",
            [shop],
            |r| r.get(0),
        )
        .unwrap();
    s.run(Job::Delivery {
        ids: vec![row],
        at: 2,
        result: Ok(None),
    });
    let sent = "SELECT sent_at FROM notifications WHERE id=?1";
    let at: Option<i64> = s.c.query_row(sent, [row], |r| r.get(0)).unwrap();
    assert_eq!(at, Some(2));
    s.sweep();
    assert_eq!(s.number(channels), 0);
    cut(&s.c, 1);
    s.sweep();
    let (shown, _) = s.remove("shop", true, None).unwrap();
    assert_eq!(shown["state"], "removed");
}
