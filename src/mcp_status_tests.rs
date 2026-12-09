//! The status page tools on `/mcp`, against a real store writer: who sees
//! them, who drafts and who publishes, and the rows they leave.

use super::super::{
    access::tests::{ADMIN, READ_TOOLS, STATUS_TOOLS, Server, TRIAGE_TOOLS, server_with, sorted},
    ledger_rows,
};
use crate::{
    access::{Actor, Caller, Level},
    ledger::{self, Outcome, Who},
    monitor::{CheckUrl, Expect, NewMonitor, Target, store as monitors},
    status::{
        Effect, Impact, Kind, MAX_NOTICES, NoticeState, Slug, Text,
        job::{Change as StatusChange, Job as StatusJob},
        store::{self as pages, NewComponent, NewNotice, NewPage, NewUpdate, Preview},
    },
    store::{self, Job, Refused},
    time,
    tokens::{self, Change, NO_LONGER_PUBLISHING},
};
use rusqlite::Connection;
use serde_json::{Value, json};
use std::{
    sync::{Arc, OnceLock},
    time::Duration,
};

/// Page `acme` with the component `API` over a new HTTP monitor of the
/// project `api`, id 1. Returns the component's id.
fn acme(c: &Connection) -> i64 {
    let page = NewPage {
        slug: Slug::parse("acme").unwrap(),
        title: Text::parse("Acme").unwrap(),
        host: None,
    };
    pages::add_page(c, time::now_ms(), "davy.example", &page)
        .unwrap()
        .unwrap();
    let target = Target::Http {
        url: CheckUrl::parse("https://acme.example/health").unwrap(),
        expect: Expect::Status,
        timeout: Duration::from_secs(10),
    };
    let m = NewMonitor::new("API", target, Some(Duration::from_mins(1))).unwrap();
    let monitor = monitors::add(c, 1, &m, time::now_ms()).unwrap().id;
    let component = NewComponent {
        page: Slug::parse("acme").unwrap(),
        monitor,
        name: Text::parse("API").unwrap(),
        group: None,
        description: None,
        position: None,
        with_history: false,
    };
    pages::add_component(c, time::now_ms(), &component)
        .unwrap()
        .unwrap()
}

/// A server with the status tools and page `acme`, and its component.
fn status_server() -> (Server, i64) {
    let s = server_with(Some(ADMIN), true);
    let component = acme(&store::open(&s.data).unwrap());
    (s, component)
}

impl Server {
    /// Unlocks publishing for token `name`.
    fn unlock_publish(&self, name: &str) {
        let c = store::open(&self.data).unwrap();
        let unlock = Change::UnlockPublish {
            name: name.into(),
            by: "ann@example.com".into(),
            at: time::now_ms(),
        };
        tokens::apply(&c, &unlock).unwrap().unwrap();
    }

    /// A token of level full unlocked for publishing.
    fn publisher(&self, name: &str) -> String {
        let secret = self.token(name, Level::Full, false);
        self.unlock_publish(name);
        secret
    }

    /// A call that must succeed, as JSON.
    async fn ok(&self, token: &str, tool: &str, arguments: Value) -> Value {
        let (text, error) = self.call(token, tool, arguments).await;
        assert!(!error, "{tool}: {text}");
        serde_json::from_str(&text).unwrap()
    }

    /// Drafts the incident "API down" on `acme` over `component`.
    async fn incident(&self, token: &str, component: i64) -> Value {
        let draft = json!({
            "page": "acme", "kind": "incident", "title": "API down", "impact": "major",
            "components": [{"id": component}], "body": "We are looking into it.",
        });
        self.ok(token, "status_draft", draft).await
    }

    /// The actor, action, outcome, target and summary of each ledger row.
    fn ledger(&self) -> Vec<[String; 5]> {
        let c = store::open(&self.data).unwrap();
        let mut q = c
            .prepare("SELECT actor, action, outcome, coalesce(target,''), summary FROM ledger ORDER BY id")
            .unwrap();
        q.query_map([], |r| {
            Ok([r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?])
        })
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap()
    }
}

fn row(actor: &str, action: &str, outcome: &str, target: &str, summary: &str) -> [String; 5] {
    [actor, action, outcome, target, summary].map(str::to_owned)
}

fn count(s: &Server, sql: &str) -> i64 {
    let c = store::open(&s.data).unwrap();
    c.query_row(sql, [], |r| r.get(0)).unwrap()
}

#[tokio::test]
async fn without_the_flag_no_status_tool_is_listed_or_found() {
    let s = server_with(Some(ADMIN), false);
    let publisher = s.publisher("ops");
    let tools = s.tools(&publisher).await;
    assert!(tools.iter().all(|t| !t.starts_with("status_")), "{tools:?}");
    let call = json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call",
                      "params": {"name": "status_pages", "arguments": {}}});
    let (status, body) = s.post(Some(&publisher), call).await;
    assert_eq!(status, 200);
    assert_eq!(body["error"]["message"], "tool not found");
}

#[tokio::test]
async fn with_the_flag_each_token_lists_the_status_tools_its_grant_reaches() {
    let (s, _) = status_server();
    let read = s.token("reader", Level::Read, false);
    let triage = s.token("triager", Level::Triage, false);
    let unlocked = s.token("trusted", Level::Full, true);
    let publisher = s.publisher("ops");
    let read_tools = sorted(&[&READ_TOOLS, &["status_pages"]]);
    assert_eq!(s.tools(&read).await, read_tools);
    let drafting = ["status_discard", "status_draft", "status_pages"];
    let triage_tools = sorted(&[&READ_TOOLS, &TRIAGE_TOOLS, &drafting]);
    assert_eq!(s.tools(&triage).await, triage_tools);
    let full = sorted(&[&READ_TOOLS, &TRIAGE_TOOLS, &drafting, &["set_retention"]]);
    assert_eq!(s.tools(ADMIN).await, full);
    let destructive = &["set_retention", "drop_rule_live"];
    assert_eq!(
        s.tools(&unlocked).await,
        sorted(&[&READ_TOOLS, &TRIAGE_TOOLS, &drafting, destructive])
    );
    assert_eq!(
        s.tools(&publisher).await,
        sorted(&[
            &READ_TOOLS,
            &TRIAGE_TOOLS,
            &STATUS_TOOLS,
            &["set_retention"]
        ])
    );
}

#[tokio::test]
async fn status_pages_shows_the_page_its_components_and_drafts() {
    let (s, component) = status_server();
    let triage = s.token("triager", Level::Triage, false);
    let read = s.token("reader", Level::Read, false);
    let empty = s.ok(&read, "status_pages", json!({"page": "acme"})).await;
    let page = &empty["pages"][0];
    assert_eq!(
        [&page["slug"], &page["title"], &page["url"], &page["state"]],
        [
            &json!("acme"),
            &json!("Acme"),
            &json!("https://davy.example/status/acme"),
            &json!("none")
        ]
    );
    assert_eq!(
        page["components"],
        json!([{"id": component, "name": "API", "group": null, "monitor": 1,
                "state": "no_data", "uptime_90d": null}])
    );
    assert_eq!(page["drafts"], json!([]));
    assert_eq!(empty["note"], super::NOTE);
    let drafted = s.incident(&triage, component).await;
    let all = s.ok(&read, "status_pages", json!({})).await;
    let draft = &all["pages"][0]["drafts"][0];
    assert_eq!(
        [
            &draft["draft"],
            &draft["title"],
            &draft["author_kind"],
            &draft["author"],
            &draft["digest"]
        ],
        [
            &drafted["draft"],
            &json!("API down"),
            &json!("token"),
            &json!("triager"),
            &drafted["digest"]
        ]
    );
    assert_eq!(all["pages"][0]["incidents"], json!([]));
    let (text, error) = s.call(&read, "status_pages", json!({"page": "nope"})).await;
    assert!(error);
    assert_eq!(text, "no status page nope");
}

#[tokio::test]
async fn a_triage_token_and_the_admin_token_draft_and_each_draft_leaves_its_row() {
    let (s, component) = status_server();
    let triage = s.token("triager", Level::Triage, false);
    let drafted = s.incident(&triage, component).await;
    let (draft, digest) = (
        drafted["draft"].as_i64().unwrap(),
        drafted["digest"].as_str().unwrap(),
    );
    assert_eq!(digest.len(), 16);
    assert!(digest.bytes().all(|b| b.is_ascii_hexdigit()), "{digest}");
    assert_eq!(
        drafted["publish"],
        format!("davy status publish {draft} --digest {digest}")
    );
    let preview = &drafted["preview"];
    assert_eq!(
        [
            &preview["kind"],
            &preview["impact"],
            &preview["state"],
            &preview["body"]
        ],
        [
            &json!("incident"),
            &json!("major"),
            &json!("investigating"),
            &json!("We are looking into it.")
        ]
    );
    assert_eq!(
        preview["components"],
        json!([{"id": component, "name": "API", "effect": "partial_outage"}])
    );
    let by_admin = s.incident(ADMIN, component).await;
    assert_eq!(by_admin["preview"]["author"], "admin token");
    let maintenance = json!({
        "page": "acme", "kind": "maintenance", "title": "DB upgrade",
        "components": [{"id": component}], "body": "Planned.",
        "starts_at": "2099-01-01T10:00:00Z", "ends_at": "2099-01-01T11:00:00Z",
    });
    let planned = s.ok(&triage, "status_draft", maintenance).await;
    assert_eq!(
        [
            &planned["preview"]["state"],
            &planned["preview"]["components"][0]["effect"]
        ],
        [&json!("scheduled"), &json!("under_maintenance")]
    );
    let missing =
        json!({"page": "acme", "kind": "incident", "title": "x", "body": "y", "components": []});
    let (text, error) = s.call(&triage, "status_draft", missing).await;
    assert_eq!(
        (text.as_str(), error),
        ("a new incident needs an impact", true)
    );
    let rows = [
        ("triager", "done", "drafted the incident \"API down\""),
        ("admin token", "done", "drafted the incident \"API down\""),
        ("triager", "done", "drafted the maintenance \"DB upgrade\""),
        ("triager", "error", "drafted the incident \"x\"; tool error"),
    ];
    let rows = rows.map(|(who, outcome, summary)| {
        row(who, "status_draft", outcome, "status page acme", summary)
    });
    assert_eq!(s.ledger(), rows);
}

#[tokio::test]
async fn an_update_is_drafted_only_for_a_published_notice_of_its_page() {
    let (s, component) = status_server();
    let publisher = s.publisher("ops");
    let drafted = s.incident(&publisher, component).await;
    let publish = json!({"draft": drafted["draft"], "digest": drafted["digest"]});
    let notice = s.ok(&publisher, "status_publish", publish).await["notice"]["id"].clone();
    let update = |notice: &Value| json!({"page": "acme", "notice": notice, "state": "identified", "body": "Found it."});
    let drafted = s.ok(&publisher, "status_draft", update(&notice)).await;
    assert_eq!(
        [
            &drafted["preview"]["notice"],
            &drafted["preview"]["state"],
            &drafted["preview"]["title"]
        ],
        [&notice, &json!("identified"), &json!("API down")]
    );
    let (text, error) = s.call(&publisher, "status_draft", update(&json!(99))).await;
    assert_eq!(
        (text.as_str(), error),
        ("status page acme has no notice 99", true)
    );
    let retitled = json!({"page": "acme", "notice": notice, "title": "New", "state": "identified", "body": "x"});
    let (text, _) = s.call(&publisher, "status_draft", retitled).await;
    assert_eq!(text, "an update keeps its notice's kind and title");
    let notice = notice.as_i64().unwrap();
    assert_eq!(
        s.ledger()[2],
        row(
            "ops",
            "status_draft",
            "done",
            &format!("notice {notice}"),
            "drafted an update"
        )
    );
}

#[tokio::test]
async fn only_a_token_unlocked_for_publishing_publishes() {
    let (s, component) = status_server();
    let cache = s.status.clone().unwrap();
    cache.refresh().await.unwrap();
    let before = cache.on_slug("acme").unwrap().unwrap().version;
    let triage = s.token("triager", Level::Triage, false);
    let full = s.token("locked", Level::Full, false);
    let unlocked = s.token("trusted", Level::Full, true);
    let publisher = s.publisher("ops");
    let drafted = s.incident(&triage, component).await;
    let publish = json!({"draft": drafted["draft"], "digest": drafted["digest"]});
    let refusal = |name: &str, held: &str| {
        format!(
            "status_publish needs level full with publishing unlocked, and the token \"{name}\" holds {held}. A person changes a token's level, and unlocks publishing, on the Tokens page of the web UI or with davy token unlock --publish."
        )
    };
    for (token, want) in [
        (triage.as_str(), refusal("triager", "triage")),
        (full.as_str(), refusal("locked", "full")),
        (unlocked.as_str(), refusal("trusted", "full with destructive changes unlocked")),
        (ADMIN, "status_publish needs level full with publishing unlocked, and the admin token holds full. The admin token never publishes: a person publishes with the CLI or the web UI, or unlocks publishing for an agent token of level full.".to_owned()),
    ] {
        assert_eq!(s.call(token, "status_publish", publish.clone()).await, (want, true));
    }
    assert_eq!(
        count(
            &s,
            "SELECT count(*) FROM status_updates WHERE published_at IS NOT NULL"
        ),
        0
    );
    let answer = s.ok(&publisher, "status_publish", publish).await;
    let notice = &answer["notice"];
    assert_eq!(
        [&notice["title"], &notice["impact"], &notice["status"]],
        [&json!("API down"), &json!("major"), &json!("investigating")]
    );
    assert_eq!(notice["updates"][0]["body"], "We are looking into it.");
    // The page cache was rebuilt before the answer.
    assert!(cache.on_slug("acme").unwrap().unwrap().version > before);
    let draft = format!("draft {}", drafted["draft"]);
    let denied = |actor: &str, held: &str| {
        row(
            actor,
            "status_publish",
            "denied",
            &draft,
            &format!("published; needs full with publishing unlocked, holds {held}"),
        )
    };
    assert_eq!(
        &s.ledger()[1..],
        [
            denied("triager", "triage"),
            denied("locked", "full"),
            denied("trusted", "full with destructive changes unlocked"),
            denied("admin token", "full"),
            row("ops", "status_publish", "done", &draft, "published"),
        ]
    );
}

#[tokio::test]
async fn a_changed_draft_is_refused_with_its_new_preview_and_a_token_discards_only_its_own() {
    let (s, component) = status_server();
    let publisher = s.publisher("ops");
    let drafted = s.incident(&publisher, component).await;
    let stale = json!({"draft": drafted["draft"], "digest": "0000000000000000"});
    let (text, error) = s.call(&publisher, "status_publish", stale).await;
    assert!(error);
    let refused: Value = serde_json::from_str(&text).unwrap();
    assert_eq!(refused["refused"], "the draft changed, read it again");
    assert_eq!(refused["preview"]["digest"], drafted["digest"]);
    assert_eq!(refused["newer"], Value::Null);
    let discard = json!({"draft": drafted["draft"]});
    assert_eq!(
        s.ok(&publisher, "status_discard", discard.clone()).await,
        json!({"discarded": drafted["draft"]})
    );
    assert_eq!(count(&s, "SELECT count(*) FROM status_notices"), 0);
    let (text, error) = s.call(&publisher, "status_discard", discard).await;
    assert!(error);
    assert_eq!(text, format!("no draft {}", drafted["draft"]));
    let draft = format!("draft {}", drafted["draft"]);
    assert_eq!(
        &s.ledger()[1..],
        [
            row(
                "ops",
                "status_publish",
                "error",
                &draft,
                "published; refused"
            ),
            row("ops", "status_discard", "done", &draft, "discarded"),
            row(
                "ops",
                "status_discard",
                "error",
                &draft,
                "discarded; refused"
            ),
        ]
    );
}

#[tokio::test]
async fn at_a_thousand_notices_an_agent_publish_is_refused() {
    let (s, component) = status_server();
    let publisher = s.publisher("ops");
    let drafted = s.incident(&publisher, component).await;
    let c = store::open(&s.data).unwrap();
    c.execute(
        "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i+1 FROM n WHERE i<?1)
         INSERT INTO status_notices(page_id,kind,title,impact,starts_at,ends_at,published_at,created_at)
         SELECT 1,'incident','Old','minor',i,i,i,0 FROM n",
        [MAX_NOTICES],
    )
    .unwrap();
    let publish = json!({"draft": drafted["draft"], "digest": drafted["digest"]});
    let (text, error) = s.call(&publisher, "status_publish", publish).await;
    assert!(error);
    let refused: Value = serde_json::from_str(&text).unwrap();
    assert_eq!(
        refused["refused"],
        "the page holds 1,000 notices, ask a person to publish"
    );
    assert_eq!(
        count(
            &s,
            "SELECT count(*) FROM status_notices WHERE published_at IS NOT NULL"
        ),
        MAX_NOTICES
    );
}

/// The caller of `secret`, as the token check finds it.
fn caller(c: &Connection, secret: &str) -> Caller {
    let found = tokens::find(c, &tokens::hash(secret), time::now_ms())
        .unwrap()
        .unwrap();
    Caller {
        actor: Actor::Token {
            id: found.id,
            name: found.name,
        },
        grant: found.grant,
    }
}

fn job(name: &str, change: StatusChange) -> Job {
    Job::Status(StatusJob {
        who: Who::Token(name.into()),
        at: time::now_ms(),
        change,
        reply: Arc::new(OnceLock::new()),
    })
}

#[tokio::test]
async fn a_lock_while_the_publish_waits_for_the_writer_refuses_it() {
    let (s, component) = status_server();
    let publisher = s.publisher("ops");
    let drafted = s.incident(&publisher, component).await;
    let c = store::open(&s.data).unwrap();
    // The call made its proof, then a person locked publishing before the
    // writer took the job.
    let proof = caller(&c, &publisher).publisher().unwrap();
    tokens::apply(&c, &Change::LockPublish { name: "ops".into() })
        .unwrap()
        .unwrap();
    let publish = StatusChange::Publish {
        draft: drafted["draft"].as_i64().unwrap(),
        digest: drafted["digest"].as_str().unwrap().to_owned(),
        proof: Some(proof),
    };
    let done = store::submit(&s.writer.sender, job("ops", publish)).await;
    assert!(matches!(done, Err(Refused::Failed(why)) if why == NO_LONGER_PUBLISHING));
    let without = StatusChange::Publish {
        draft: drafted["draft"].as_i64().unwrap(),
        digest: drafted["digest"].as_str().unwrap().to_owned(),
        proof: None,
    };
    let done = store::submit(&s.writer.sender, job("ops", without)).await;
    assert!(matches!(done, Err(Refused::Failed(why)) if why == crate::status::job::NO_PROOF));
    assert_eq!(
        count(
            &s,
            "SELECT count(*) FROM status_updates WHERE published_at IS NOT NULL"
        ),
        0
    );
}

/// Applies `change` by token `ops` in the writer's transaction, with the
/// row `entry` when given, and returns the preview it left.
fn apply(
    c: &mut Connection,
    change: StatusChange,
    entry: Option<ledger::Entry>,
) -> Option<Preview> {
    let reply = Arc::new(OnceLock::new());
    let mut job = Job::Status(StatusJob {
        who: Who::Token("ops".into()),
        at: time::now_ms(),
        change,
        reply: Arc::clone(&reply),
    });
    if let Some(entry) = entry {
        job = Job::Recorded {
            job: Box::new(job),
            entry,
        };
    }
    let done = tokio::sync::oneshot::channel().0;
    assert_eq!(
        store::write_batch(c, &[store::Write { job, done }]),
        [Ok(())]
    );
    reply.get().cloned()?.ok().flatten()
}

#[test]
fn two_thousand_publishes_leave_the_destructive_budget_whole() {
    let mut c = Connection::open_in_memory().unwrap();
    store::init(&mut c).unwrap();
    store::create_project(&c, "api").unwrap();
    let component = acme(&c);
    let name = tokens::Name::parse("ops").unwrap();
    let secret = tokens::create(&c, &name, Level::Full, time::now_ms())
        .unwrap()
        .unwrap()
        .1;
    let by = "ann@example.com".to_owned();
    for unlock in [
        Change::Unlock {
            name: "ops".into(),
            by: by.clone(),
            at: time::now_ms(),
        },
        Change::UnlockPublish {
            name: "ops".into(),
            by,
            at: time::now_ms(),
        },
    ] {
        tokens::apply(&c, &unlock).unwrap().unwrap();
    }
    let caller = caller(&c, &secret);
    let (unlocked, publisher) = (caller.unlocked().unwrap(), caller.publisher().unwrap());
    let publish = |c: &mut Connection, p: Preview| {
        let args = json!({"draft": p.draft, "digest": p.digest});
        let entry = ledger_rows::entry(
            &caller,
            None,
            "status_publish",
            args.as_object().unwrap(),
            Outcome::Done,
            None,
        );
        let change = StatusChange::Publish {
            draft: p.draft,
            digest: p.digest,
            proof: Some(publisher),
        };
        apply(c, change, Some(entry)).unwrap().notice
    };
    // 50 notices of 40 updates each: the first publishes the notice.
    for _ in 0..50 {
        let new = NewNotice {
            page: Slug::parse("acme").unwrap(),
            kind: Kind::Incident,
            title: Text::parse("API down").unwrap(),
            impact: Impact::Major,
            components: vec![(component, Effect::PartialOutage)],
            state: NoticeState::Investigating,
            body: Text::parse("Looking.").unwrap(),
            window: None,
            started: None,
        };
        let drafted = apply(&mut c, StatusChange::Notice(new), None).unwrap();
        let notice = publish(&mut c, drafted);
        for _ in 1..40 {
            let update = NewUpdate {
                notice,
                state: NoticeState::Identified,
                body: Text::parse("Still on it.").unwrap(),
                change: crate::status::Change::default(),
            };
            let drafted = apply(&mut c, StatusChange::Update(update), None).unwrap();
            publish(&mut c, drafted);
        }
    }
    let rows = "SELECT count(*) FROM ledger WHERE action='status_publish' AND outcome='done' AND destructive=0";
    assert_eq!(
        c.query_row(rows, [], |r| r.get::<_, i64>(0)).unwrap(),
        2_000
    );
    assert_eq!(tokens::refusal(&c, unlocked).unwrap(), None);
}

#[path = "mcp_status_rows_tests.rs"]
mod rows;
