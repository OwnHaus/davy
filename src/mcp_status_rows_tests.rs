//! What a status write leaves when it is refused or fails: whose drafts a
//! token publishes, which rows outlive a token's own churn, and how a
//! refusal reads apart from a writer that failed.

use super::{
    super::{Failure, NO_PREVIEW, written},
    *,
};

fn incident(component: i64) -> NewNotice {
    NewNotice {
        page: Slug::parse("acme").unwrap(),
        kind: Kind::Incident,
        title: Text::parse("API down").unwrap(),
        impact: Impact::Major,
        components: vec![(component, Effect::PartialOutage)],
        state: NoticeState::Investigating,
        body: Text::parse("Looking.").unwrap(),
        window: None,
        started: None,
    }
}

const PUBLISHED: &str = "SELECT count(*) FROM status_updates WHERE published_at IS NOT NULL";

/// A publish cannot be taken back, so its row is the record of who made
/// the text public: no number of the token's own later rows pushes it out.
#[test]
fn a_publish_row_outlives_the_publishers_own_churn() {
    let mut c = Connection::open_in_memory().unwrap();
    store::init(&mut c).unwrap();
    store::create_project(&c, "api").unwrap();
    let component = acme(&c);
    let name = tokens::Name::parse("ops").unwrap();
    let secret = tokens::create(&c, &name, Level::Full, time::now_ms())
        .unwrap()
        .unwrap()
        .1;
    let unlock = Change::UnlockPublish {
        name: "ops".into(),
        by: "ann@example.com".into(),
        at: time::now_ms(),
    };
    tokens::apply(&c, &unlock).unwrap().unwrap();
    let caller = caller(&c, &secret);
    let entry = |tool: &str, args: Value| {
        let args = args.as_object().unwrap();
        ledger_rows::entry(&caller, None, tool, args, Outcome::Done, None)
    };
    let drafted = apply(&mut c, StatusChange::Notice(incident(component)), None).unwrap();
    let args = json!({"draft": drafted.draft, "digest": drafted.digest});
    let publish = StatusChange::Publish {
        draft: drafted.draft,
        digest: drafted.digest.clone(),
        proof: Some(caller.publisher().unwrap()),
    };
    apply(&mut c, publish, Some(entry("status_publish", args)));
    let rows = |c: &Connection, sql: &str| c.query_row(sql, [], |r| r.get::<_, i64>(0)).unwrap();
    for _ in 0..2_500 {
        let draft = json!({"page": "acme", "kind": "incident", "title": "API down"});
        let notice = StatusChange::Notice(incident(component));
        let d = apply(&mut c, notice, Some(entry("status_draft", draft))).unwrap();
        let discard = StatusChange::Discard { draft: d.draft };
        apply(
            &mut c,
            discard,
            Some(entry("status_discard", json!({"draft": d.draft}))),
        );
    }
    assert_eq!(rows(&c, PUBLISHED), 1);
    let publishes = "SELECT count(*) FROM ledger WHERE actor='ops' AND action='status_publish' AND outcome='done' AND seq IS NULL";
    assert_eq!(rows(&c, publishes), 1);
    assert_eq!(
        rows(&c, "SELECT count(*) FROM ledger WHERE actor='ops'"),
        5_001
    );
}

/// A token may not discard a person's draft, so it may not publish one
/// either: the call is refused, its row says so, and nothing is public.
#[tokio::test]
async fn a_token_never_publishes_a_persons_draft() {
    let (s, component) = status_server();
    let publisher = s.publisher("ops");
    let c = store::open(&s.data).unwrap();
    let who = Who::Person("ann@example.com".into());
    let drafted = pages::draft_notice(&c, &who, time::now_ms(), &incident(component))
        .unwrap()
        .unwrap();
    let publish = json!({"draft": drafted.draft, "digest": drafted.digest});
    let (text, error) = s.call(&publisher, "status_publish", publish).await;
    assert!(error);
    let refused: Value = serde_json::from_str(&text).unwrap();
    assert_eq!(
        refused["refused"],
        format!(
            "draft {} is a person's, and a token publishes only drafts by tokens; a person publishes it with davy status publish",
            drafted.draft
        )
    );
    assert_eq!(count(&s, PUBLISHED), 0);
    let draft = format!("draft {}", drafted.draft);
    assert_eq!(
        s.ledger().last().unwrap(),
        &row(
            "ops",
            "status_publish",
            "error",
            &draft,
            "published; refused"
        )
    );
}

/// A refusal is the change's own; a busy, stopped or failed writer is an
/// error the same call may pass later, also when the change had been
/// refused or done before its transaction rolled back.
#[test]
fn only_the_changes_own_refusal_reads_as_refused() {
    let refused = Some(Err("no draft 3".to_owned()));
    let done = Some(Ok(None));
    let failed = |e: &str| Err(Refused::Failed(e.to_owned()));
    let error = |e: &str| Err(Failure::Error(e.to_owned()));
    assert_eq!(written(Ok(()), done.as_ref()), Ok(None));
    assert_eq!(written(Ok(()), None), error(NO_PREVIEW));
    assert_eq!(
        written(Err(Refused::Full), None),
        error("the writer is busy, try again")
    );
    assert_eq!(
        written(Err(Refused::Stopped), None),
        error("the writer stopped")
    );
    assert_eq!(
        written(failed("no draft 3"), refused.as_ref()),
        Err(Failure::Refused("no draft 3".to_owned()))
    );
    assert_eq!(
        written(failed("database is locked"), refused.as_ref()),
        error("database is locked")
    );
    assert_eq!(
        written(failed("database is locked"), done.as_ref()),
        error("database is locked")
    );
    assert_eq!(written(failed("no draft 3"), None), error("no draft 3"));
}

/// A database that fails the publish is an error, not a refusal of the
/// draft, and leaves nothing public.
#[tokio::test]
async fn a_failed_write_reads_as_an_error_and_not_a_refusal() {
    let (s, component) = status_server();
    let publisher = s.publisher("ops");
    let drafted = s.incident(&publisher, component).await;
    let c = store::open(&s.data).unwrap();
    c.execute_batch(
        "CREATE TRIGGER fails BEFORE UPDATE OF published_at ON status_updates
         BEGIN SELECT RAISE(ABORT, 'the disk failed'); END",
    )
    .unwrap();
    let publish = json!({"draft": drafted["draft"], "digest": drafted["digest"]});
    let (text, error) = s.call(&publisher, "status_publish", publish).await;
    assert_eq!((text.as_str(), error), ("the disk failed", true));
    assert_eq!(count(&s, PUBLISHED), 0);
}

/// Once the text is public, a read of the answer that fails still says
/// it was published, so the agent does not publish it again.
#[tokio::test]
async fn a_publish_that_landed_says_so_when_its_answer_cannot_be_read() {
    let (s, component) = status_server();
    let publisher = s.publisher("ops");
    let drafted = s.incident(&publisher, component).await;
    let c = store::open(&s.data).unwrap();
    // The page moves to another slug in the publishing transaction, so
    // the answer's read by slug finds no page.
    c.execute_batch(
        "CREATE TRIGGER moves AFTER UPDATE OF published_at ON status_updates
         BEGIN UPDATE status_pages SET slug='moved'; END",
    )
    .unwrap();
    let publish = json!({"draft": drafted["draft"], "digest": drafted["digest"]});
    let answer = s.ok(&publisher, "status_publish", publish).await;
    assert_eq!(
        answer,
        json!({
            "published": true,
            "draft": drafted["draft"],
            "notice": 1,
            "read": "published, but the notice could not be read again: no status page acme",
            "note": super::super::NOTE,
        })
    );
    assert_eq!(count(&s, PUBLISHED), 1);
}
