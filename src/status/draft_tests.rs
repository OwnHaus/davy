use super::tests::{NOW, count, memory, page_with, slug, text, version};
use super::*;
use crate::{
    ledger::Who,
    status::{
        Author, Change, DAY_MS, Effect, Impact, Kind, MAX_DRAFTS, MAX_NOTICES, MAX_UPDATES,
        NoticeState,
    },
};

pub(super) const HOUR: i64 = 3_600_000;

pub(super) fn ana() -> Who {
    Who::Person("ana@acme.com".to_owned())
}

pub(super) fn bot() -> Who {
    Who::Token("triage-bot".to_owned())
}

pub(super) fn incident(component: i64) -> NewNotice {
    NewNotice {
        page: slug("acme"),
        kind: Kind::Incident,
        title: text("Slow API"),
        impact: Impact::Minor,
        components: vec![(component, Effect::DegradedPerformance)],
        state: NoticeState::Investigating,
        body: text("We are looking into slow responses."),
        window: None,
        started: None,
    }
}

pub(super) fn maintenance(component: i64, window: (i64, i64)) -> NewNotice {
    NewNotice {
        kind: Kind::Maintenance,
        title: text("Database upgrade"),
        impact: Impact::None,
        components: vec![(component, Effect::UnderMaintenance)],
        state: NoticeState::Scheduled,
        body: text("The database moves to a new version."),
        window: Some(window),
        ..incident(component)
    }
}

pub(super) fn update(notice: i64, state: NoticeState, body: &str) -> NewUpdate {
    NewUpdate {
        notice,
        state,
        body: text(body),
        change: Change::default(),
    }
}

/// Drafts `n` by `who` and publishes it from the CLI at `at`.
pub(super) fn published(c: &Connection, who: &Who, n: &NewNotice, at: i64) -> Preview {
    let p = draft_notice(c, who, at, n).unwrap().unwrap();
    publish(c, &Who::Cli, at, p.draft, &p.digest, false)
        .unwrap()
        .unwrap()
}

pub(super) fn says(c: &Connection, who: &Who, u: &NewUpdate, at: i64) -> Preview {
    let p = draft_update(c, who, at, u).unwrap().unwrap();
    publish(c, &Who::Cli, at, p.draft, &p.digest, false)
        .unwrap()
        .unwrap()
}

#[test]
fn a_draft_is_published_with_the_digest_of_its_preview() {
    let c = memory();
    let (page, ids) = page_with(&c, "acme", &["API"]);
    let before = version(&c, page);
    let p = draft_notice(&c, &bot(), NOW, &incident(ids[0]))
        .unwrap()
        .unwrap();
    assert_eq!(p.digest.len(), 16);
    assert!(p.digest.bytes().all(|b| b.is_ascii_hexdigit()));
    assert_eq!(drafts(&c, Some(page)).unwrap(), std::slice::from_ref(&p));
    assert_eq!(notice(&c, p.notice).unwrap().unwrap().published_at, None);
    assert_eq!(version(&c, page), before + 1);
    let at = NOW + 60_000;
    assert_eq!(
        publish(&c, &Who::Cli, at, p.draft, "0000000000000000", false).unwrap(),
        Err("the draft changed, read it again".to_owned())
    );
    publish(&c, &Who::Cli, at, p.draft, &p.digest, false)
        .unwrap()
        .unwrap();
    let n = notice(&c, p.notice).unwrap().unwrap();
    assert_eq!(
        (n.starts_at, n.ends_at, n.published_at),
        (at, None, Some(at))
    );
    assert_eq!(updates(&c, p.notice).unwrap()[0].published_at, Some(at));
    assert_eq!(drafts(&c, None).unwrap(), []);
    assert_eq!(version(&c, page), before + 2);
}

#[test]
fn the_digest_changes_after_a_discard_and_a_redraft() {
    let c = memory();
    let (_, ids) = page_with(&c, "acme", &["API"]);
    let read = draft_notice(&c, &bot(), NOW, &incident(ids[0]))
        .unwrap()
        .unwrap();
    discard(&c, &bot(), read.draft).unwrap().unwrap();
    assert_eq!(count(&c, "SELECT count(*) FROM status_notices"), 0);
    let again = draft_notice(&c, &bot(), NOW, &incident(ids[0]))
        .unwrap()
        .unwrap();
    assert_ne!(again.draft, read.draft);
    assert_ne!(again.digest, read.digest);
    assert_eq!(
        publish(&c, &Who::Cli, NOW, read.draft, &read.digest, false).unwrap(),
        Err(format!("no draft {}", read.draft))
    );
    assert_eq!(
        publish(&c, &Who::Cli, NOW, again.draft, &read.digest, false).unwrap(),
        Err("the draft changed, read it again".to_owned())
    );
}

#[test]
fn the_digest_changes_when_another_update_edits_the_notice() {
    let c = memory();
    let (_, ids) = page_with(&c, "acme", &["API", "Web"]);
    let p = published(&c, &Who::Cli, &incident(ids[0]), NOW);
    let read = draft_update(
        &c,
        &bot(),
        NOW,
        &update(p.notice, NoticeState::Identified, "Found it."),
    )
    .unwrap()
    .unwrap();
    let wider = NewUpdate {
        change: Change {
            components: Some(vec![
                (ids[0], Effect::MajorOutage),
                (ids[1], Effect::PartialOutage),
            ]),
            impact: Some(Impact::Major),
            window: None,
        },
        ..update(p.notice, NoticeState::Investigating, "Web is down too.")
    };
    says(&c, &ana(), &wider, NOW + 1);
    let now = preview(&c, read.draft).unwrap().unwrap();
    assert_ne!(now.digest, read.digest);
    assert_eq!(now.impact, Impact::Major);
    assert_eq!(now.components.len(), 2);
    assert_eq!(
        publish(&c, &Who::Cli, NOW + 2, read.draft, &read.digest, false).unwrap(),
        Err("the draft changed, read it again".to_owned())
    );
}

#[test]
fn a_stale_draft_is_refused_and_published_with_force_from_the_cli_only() {
    let c = memory();
    let (_, ids) = page_with(&c, "acme", &["API"]);
    let p = published(&c, &Who::Cli, &incident(ids[0]), NOW);
    let old = draft_update(
        &c,
        &bot(),
        NOW,
        &update(p.notice, NoticeState::Identified, "A cache."),
    )
    .unwrap()
    .unwrap();
    let newer = says(
        &c,
        &ana(),
        &update(p.notice, NoticeState::Monitoring, "Fixed, watching."),
        NOW + 1,
    );
    let old = preview(&c, old.draft).unwrap().unwrap();
    assert_eq!(old.newer, Some(newer.draft));
    let stale = format!(
        "update {} of notice {} was published after draft {}, so read it first; davy status \
         publish --force publishes the draft anyway",
        newer.draft, p.notice, old.draft
    );
    assert_eq!(
        publish(&c, &Who::Cli, NOW + 2, old.draft, &old.digest, false).unwrap(),
        Err(stale.clone())
    );
    for who in [ana(), bot()] {
        assert_eq!(
            publish(&c, &who, NOW + 2, old.draft, &old.digest, true).unwrap(),
            Err(stale.clone())
        );
    }
    publish(&c, &Who::Cli, NOW + 2, old.draft, &old.digest, true)
        .unwrap()
        .unwrap();
    let states: Vec<NoticeState> = updates(&c, p.notice)
        .unwrap()
        .iter()
        .map(|u| u.state)
        .collect();
    assert_eq!(
        states,
        [
            NoticeState::Investigating,
            NoticeState::Monitoring,
            NoticeState::Identified
        ]
    );
}

#[test]
fn a_token_cannot_discard_a_persons_draft() {
    let c = memory();
    let (_, ids) = page_with(&c, "acme", &["API", "Web"]);
    let by_ana = draft_notice(&c, &ana(), NOW, &incident(ids[0]))
        .unwrap()
        .unwrap();
    let by_cli = draft_notice(&c, &Who::Cli, NOW, &incident(ids[1]))
        .unwrap()
        .unwrap();
    for draft in [by_ana.draft, by_cli.draft] {
        for who in [bot(), Who::Admin] {
            assert_eq!(
                discard(&c, &who, draft).unwrap(),
                Err(format!(
                    "draft {draft} is a person's, and a token discards only drafts by tokens"
                ))
            );
        }
    }
    let by_bot = draft_notice(&c, &bot(), NOW, &incident(ids[0]))
        .unwrap()
        .unwrap();
    let by_admin = draft_notice(&c, &Who::Admin, NOW, &incident(ids[0]))
        .unwrap()
        .unwrap();
    discard(&c, &Who::Token("other".to_owned()), by_bot.draft)
        .unwrap()
        .unwrap();
    discard(&c, &bot(), by_admin.draft).unwrap().unwrap();
    discard(&c, &Who::Cli, by_ana.draft).unwrap().unwrap();
    assert_eq!(drafts(&c, None).unwrap().len(), 1);
    assert_eq!(
        discard(&c, &Who::Cli, by_bot.draft).unwrap(),
        Err(format!("no draft {}", by_bot.draft))
    );
}

#[test]
fn the_admin_tokens_draft_is_labeled_as_such_and_it_cannot_publish() {
    let c = memory();
    let (_, ids) = page_with(&c, "acme", &["API"]);
    let p = draft_notice(&c, &Who::Admin, NOW, &incident(ids[0]))
        .unwrap()
        .unwrap();
    assert_eq!(p.author, Author::Admin);
    assert!(!p.author.is_person());
    let stored: (String, String) = c
        .query_row(
            "SELECT author_kind, author FROM status_updates WHERE id=?1",
            [p.draft],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert_eq!(stored, ("admin".to_owned(), "admin token".to_owned()));
    assert_eq!(
        publish(&c, &Who::Admin, NOW, p.draft, &p.digest, false).unwrap(),
        Err(
            "the admin token cannot publish, a person publishes with davy status publish"
                .to_owned()
        )
    );
    let by_bot = draft_notice(&c, &bot(), NOW, &incident(ids[0]))
        .unwrap()
        .unwrap();
    assert_eq!(
        by_bot.author,
        Author::Token {
            name: "triage-bot".to_owned()
        }
    );
}

#[test]
fn a_later_publish_keeps_the_order_of_updates_under_a_clock_that_stepped_back() {
    let c = memory();
    let (_, ids) = page_with(&c, "acme", &["API"]);
    let p = published(&c, &Who::Cli, &incident(ids[0]), NOW);
    let back = NOW - HOUR;
    let second = says(
        &c,
        &ana(),
        &update(p.notice, NoticeState::Identified, "A bad deploy."),
        back,
    );
    let third = says(
        &c,
        &ana(),
        &update(p.notice, NoticeState::Resolved, "Rolled back."),
        back,
    );
    let order: Vec<(i64, Option<i64>)> = updates(&c, p.notice)
        .unwrap()
        .iter()
        .map(|u| (u.id, u.published_at))
        .collect();
    assert_eq!(
        order,
        [
            (p.draft, Some(NOW)),
            (second.draft, Some(NOW + 1)),
            (third.draft, Some(NOW + 2))
        ]
    );
    let n = notice(&c, p.notice).unwrap().unwrap();
    assert_eq!((n.starts_at, n.ends_at), (NOW, Some(NOW + 2)));
}

#[test]
fn a_forced_stale_draft_under_a_clock_that_stepped_back_is_the_newest() {
    let c = memory();
    let (_, ids) = page_with(&c, "acme", &["API"]);
    let p = published(&c, &Who::Cli, &incident(ids[0]), NOW);
    let old = draft_update(
        &c,
        &bot(),
        NOW,
        &update(p.notice, NoticeState::Resolved, "Fixed."),
    )
    .unwrap()
    .unwrap();
    let newer = says(
        &c,
        &ana(),
        &update(p.notice, NoticeState::Monitoring, "Fixed, watching."),
        NOW,
    );
    let old = preview(&c, old.draft).unwrap().unwrap();
    publish(&c, &Who::Cli, NOW - HOUR, old.draft, &old.digest, true)
        .unwrap()
        .unwrap();
    let order: Vec<(i64, NoticeState, Option<i64>)> = updates(&c, p.notice)
        .unwrap()
        .iter()
        .map(|u| (u.id, u.state, u.published_at))
        .collect();
    assert_eq!(
        order,
        [
            (p.draft, NoticeState::Investigating, Some(NOW)),
            (newer.draft, NoticeState::Monitoring, Some(NOW + 1)),
            (old.draft, NoticeState::Resolved, Some(NOW + 2))
        ]
    );
    let n = notice(&c, p.notice).unwrap().unwrap();
    assert_eq!(n.ends_at, Some(NOW + 2));
}

#[test]
fn an_incident_is_open_until_resolved_and_opens_again() {
    let c = memory();
    let (_, ids) = page_with(&c, "acme", &["API"]);
    let p = published(&c, &Who::Cli, &incident(ids[0]), NOW);
    says(
        &c,
        &ana(),
        &update(p.notice, NoticeState::Resolved, "Fixed."),
        NOW + HOUR,
    );
    assert_eq!(
        notice(&c, p.notice).unwrap().unwrap().ends_at,
        Some(NOW + HOUR)
    );
    says(
        &c,
        &ana(),
        &update(p.notice, NoticeState::Investigating, "It is back."),
        NOW + 2 * HOUR,
    );
    assert_eq!(notice(&c, p.notice).unwrap().unwrap().ends_at, None);
}

#[test]
fn only_a_person_dates_an_incident_back_and_no_more_than_29_days() {
    let c = memory();
    let (_, ids) = page_with(&c, "acme", &["API"]);
    let dated = |at: i64| NewNotice {
        started: Some(at),
        ..incident(ids[0])
    };
    let back = NOW - 2 * HOUR;
    assert_eq!(
        draft_notice(&c, &bot(), NOW, &dated(back)).unwrap(),
        Err("only a person gives an incident's start".to_owned())
    );
    assert_eq!(
        draft_notice(&c, &ana(), NOW, &dated(NOW - 29 * DAY_MS - 1)).unwrap(),
        Err("an incident's start is at most 29 days back".to_owned())
    );
    assert_eq!(
        draft_notice(&c, &ana(), NOW, &dated(NOW + 1)).unwrap(),
        Err("an incident's start is not in the future".to_owned())
    );
    let p = draft_notice(&c, &ana(), NOW, &dated(back))
        .unwrap()
        .unwrap();
    assert_eq!(p.started, Some(back));
    publish(&c, &Who::Cli, NOW + HOUR, p.draft, &p.digest, false)
        .unwrap()
        .unwrap();
    let n = notice(&c, p.notice).unwrap().unwrap();
    assert_eq!((n.starts_at, n.published_at), (back, Some(NOW + HOUR)));
}

#[test]
fn a_notice_takes_only_states_effects_and_components_of_its_own() {
    let c = memory();
    let (_, ids) = page_with(&c, "acme", &["API"]);
    let (_, theirs) = page_with(&c, "beta", &["Web"]);
    let wrong_state = NewNotice {
        state: NoticeState::Scheduled,
        ..incident(ids[0])
    };
    assert_eq!(
        draft_notice(&c, &bot(), NOW, &wrong_state).unwrap(),
        Err("an incident cannot be scheduled".to_owned())
    );
    assert_eq!(
        draft_notice(&c, &bot(), NOW, &incident(theirs[0])).unwrap(),
        Err(format!("component {} is not on this page", theirs[0]))
    );
    let windowed = NewNotice {
        window: Some((NOW, NOW + HOUR)),
        ..incident(ids[0])
    };
    assert_eq!(
        draft_notice(&c, &bot(), NOW, &windowed).unwrap(),
        Err("only a maintenance has a window".to_owned())
    );
    let unplanned = NewNotice {
        window: None,
        ..maintenance(ids[0], (0, 0))
    };
    assert_eq!(
        draft_notice(&c, &bot(), NOW, &unplanned).unwrap(),
        Err("a maintenance needs a window".to_owned())
    );
    assert_eq!(
        draft_notice(&c, &bot(), NOW, &maintenance(ids[0], (NOW + HOUR, NOW))).unwrap(),
        Err("a maintenance window ends after it starts".to_owned())
    );
    let p = published(&c, &Who::Cli, &incident(ids[0]), NOW);
    let wrong = update(p.notice, NoticeState::Completed, "Done.");
    assert_eq!(
        draft_update(&c, &bot(), NOW, &wrong).unwrap(),
        Err("an incident cannot be completed".to_owned())
    );
    assert_eq!(count(&c, "SELECT count(*) FROM status_updates"), 1);
}

#[test]
fn a_draft_notice_takes_no_second_update() {
    let c = memory();
    let (_, ids) = page_with(&c, "acme", &["API"]);
    let p = draft_notice(&c, &bot(), NOW, &incident(ids[0]))
        .unwrap()
        .unwrap();
    assert_eq!(
        draft_update(
            &c,
            &bot(),
            NOW,
            &update(p.notice, NoticeState::Identified, "x")
        )
        .unwrap(),
        Err(format!(
            "notice {} is a draft, publish or discard its first update first",
            p.notice
        ))
    );
    assert_eq!(
        draft_update(&c, &bot(), NOW, &update(999, NoticeState::Identified, "x")).unwrap(),
        Err("no notice 999".to_owned())
    );
}

#[test]
fn a_notice_holds_fifty_updates() {
    let c = memory();
    let (_, ids) = page_with(&c, "acme", &["API"]);
    let p = published(&c, &Who::Cli, &incident(ids[0]), NOW);
    for _ in 1..MAX_UPDATES {
        c.execute(
            "INSERT INTO status_updates(notice_id,state,body,author_kind,author,created_at,published_at)
             VALUES(?1,'monitoring','Still fine.','cli','cli',?2,?2)",
            rusqlite::params![p.notice, NOW],
        )
        .unwrap();
    }
    assert_eq!(
        draft_update(
            &c,
            &ana(),
            NOW,
            &update(p.notice, NoticeState::Resolved, "Done.")
        )
        .unwrap(),
        Err("a notice holds at most 50 updates".to_owned())
    );
}

#[test]
fn token_drafts_do_not_block_a_persons_update() {
    let c = memory();
    let (_, ids) = page_with(&c, "acme", &["API"]);
    let p = published(&c, &Who::Cli, &incident(ids[0]), NOW);
    for _ in 1..MAX_UPDATES - 1 {
        c.execute(
            "INSERT INTO status_updates(notice_id,state,body,author_kind,author,created_at,published_at)
             VALUES(?1,'monitoring','Still fine.','cli','cli',?2,?2)",
            rusqlite::params![p.notice, NOW],
        )
        .unwrap();
    }
    let still = update(p.notice, NoticeState::Monitoring, "Still fine.");
    let drafts: Vec<i64> = (0..MAX_DRAFTS)
        .map(|_| {
            draft_update(&c, &bot(), NOW, &still)
                .unwrap()
                .unwrap()
                .draft
        })
        .collect();
    // 49 published and 20 drafts: a person may still draft the 50th.
    let last = draft_update(&c, &ana(), NOW, &still).unwrap().unwrap();
    publish(&c, &ana(), NOW, last.draft, &last.digest, false)
        .unwrap()
        .unwrap();
    // The 51st is refused at publish, also for a draft made before.
    let d = preview(&c, drafts[0]).unwrap().unwrap();
    assert_eq!(
        publish(&c, &Who::Cli, NOW, d.draft, &d.digest, true).unwrap(),
        Err("a notice holds at most 50 updates".to_owned())
    );
    assert_eq!(
        draft_update(&c, &ana(), NOW, &still).unwrap(),
        Err("a notice holds at most 50 updates".to_owned())
    );
}

#[test]
fn people_and_tokens_each_hold_twenty_drafts_of_a_page() {
    let c = memory();
    let (_, ids) = page_with(&c, "acme", &["API"]);
    for _ in 0..MAX_DRAFTS / 2 {
        draft_notice(&c, &bot(), NOW, &incident(ids[0]))
            .unwrap()
            .unwrap();
        draft_notice(&c, &Who::Admin, NOW, &incident(ids[0]))
            .unwrap()
            .unwrap();
    }
    let full = "the page holds 20 drafts by tokens, publish or discard one first".to_owned();
    assert_eq!(
        draft_notice(&c, &bot(), NOW, &incident(ids[0])).unwrap(),
        Err(full)
    );
    for i in 0..MAX_DRAFTS {
        let who = if i % 2 == 0 { ana() } else { Who::Cli };
        draft_notice(&c, &who, NOW, &incident(ids[0]))
            .unwrap()
            .unwrap();
    }
    assert_eq!(
        draft_notice(&c, &ana(), NOW, &incident(ids[0])).unwrap(),
        Err("the page holds 20 drafts by people, publish or discard one first".to_owned())
    );
    // Another page has room of its own.
    let (_, beta) = page_with(&c, "beta", &["Web"]);
    let theirs = NewNotice {
        page: slug("beta"),
        ..incident(beta[0])
    };
    assert!(draft_notice(&c, &bot(), NOW, &theirs).unwrap().is_ok());
}

/// Fills page 1 with `MAX_NOTICES` published incidents, resolved at
/// `NOW`, the first published earliest.
fn fill(c: &Connection, component: i64) {
    c.execute(
        "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i+1 FROM n WHERE i<?1)
         INSERT INTO status_notices(page_id,kind,title,impact,starts_at,ends_at,published_at,created_at)
         SELECT 1,'incident','Old','minor',?2+i,?2+i,?2+i,?2 FROM n",
        rusqlite::params![MAX_NOTICES, NOW - DAY_MS],
    )
    .unwrap();
    c.execute(
        "INSERT INTO status_notice_components SELECT id,?1,'major_outage' FROM status_notices",
        [component],
    )
    .unwrap();
}

#[test]
fn at_a_thousand_notices_an_agent_is_refused_and_a_person_pushes_out_the_oldest_closed() {
    let c = memory();
    let (_, ids) = page_with(&c, "acme", &["API"]);
    fill(&c, ids[0]);
    c.execute("UPDATE status_notices SET ends_at=NULL WHERE id=1", [])
        .unwrap();
    let by_bot = draft_notice(&c, &bot(), NOW, &incident(ids[0]))
        .unwrap()
        .unwrap();
    let refused = "the page holds 1,000 notices, ask a person to publish".to_owned();
    assert_eq!(
        publish(&c, &bot(), NOW, by_bot.draft, &by_bot.digest, false).unwrap(),
        Err(refused)
    );
    publish(&c, &ana(), NOW, by_bot.draft, &by_bot.digest, false)
        .unwrap()
        .unwrap();
    let ids_left: Vec<i64> = c
        .prepare("SELECT id FROM status_notices ORDER BY id LIMIT 2")
        .unwrap()
        .query_map([], |r| r.get(0))
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap();
    // Notice 1 is open, so notice 2 went.
    assert_eq!(ids_left, [1, 3]);
    assert_eq!(
        count(&c, "SELECT count(*) FROM status_notices"),
        MAX_NOTICES
    );
    // An update of a published notice adds none, so the agent may add it.
    let follow = update(by_bot.notice, NoticeState::Identified, "Found it.");
    let p = draft_update(&c, &bot(), NOW, &follow).unwrap().unwrap();
    assert!(
        publish(&c, &bot(), NOW, p.draft, &p.digest, false)
            .unwrap()
            .is_ok()
    );
}
