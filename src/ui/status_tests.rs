//! The contract of the status routes: a person reads the pages and their
//! drafts, publishes a draft with the digest of the preview they read, and
//! discards drafts.

use super::{NO_HASH_WAIT, PROTECTED, Ui, build_on, request};
use crate::{
    access::Level,
    ledger::Who,
    monitor::{CheckUrl, Expect, NewMonitor, Target, store as monitors},
    status::{
        Effect, Impact, Kind, NoticeState, Slug, Text,
        cache::StatusCache,
        store::{self as pages, NewComponent, NewNotice, NewPage, NewUpdate, Preview},
    },
    store, time, tokens,
};
use axum::body::{Body, to_bytes};
use flate2::read::GzDecoder;
use rusqlite::Connection;
use serde_json::{Value, json};
use std::{io::Read, sync::Arc, time::Duration};
use tower::ServiceExt;

const ANN: &str = "ann@example.com";

/// The web UI with status pages, page `acme` and its component `API`
/// over a monitor, and a session of [`ANN`].
struct Site {
    data: std::path::PathBuf,
    ui: Ui,
    cache: Arc<StatusCache>,
    cookie: String,
    component: i64,
    monitor: i64,
}

async fn site() -> Site {
    let data = crate::test_support::scratch("ui-status");
    let (monitor, component) = acme(&store::open(&data).unwrap());
    let public = url::Url::parse("https://davy.example/").unwrap();
    let (db, notices) = (store::open(&data).unwrap(), store::open(&data).unwrap());
    let cache = StatusCache::new(db, notices, public, Box::new(time::now_ms));
    cache.refresh().await.unwrap();
    let defaults = crate::retention::Defaults::default();
    let ui = build_on(
        &data,
        NO_HASH_WAIT,
        None,
        defaults,
        Arc::clone(&cache),
        false,
    );
    let cookie = ui.person(ANN, time::now_ms());
    Site {
        data,
        ui,
        cache,
        cookie,
        component,
        monitor,
    }
}

/// Page `acme` with the component `API` over a new HTTP monitor of the
/// project `api`. Returns the monitor's id and the component's.
fn acme(c: &Connection) -> (i64, i64) {
    store::create_project(c, "api").unwrap();
    let page = NewPage {
        slug: Slug::parse("acme").unwrap(),
        title: Text::parse("Acme").unwrap(),
        host: None,
    };
    pages::add_page(c, time::now_ms(), "davy.example", &page)
        .unwrap()
        .unwrap();
    let target = Target::Http(crate::monitor::http::HttpTarget::get(
        CheckUrl::parse("https://acme.example/health").unwrap(),
        Expect::Status,
        Duration::from_secs(10),
    ));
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
    let component = pages::add_component(c, time::now_ms(), &component)
        .unwrap()
        .unwrap();
    (monitor, component)
}

impl Site {
    /// The incident "API down" drafted by `who`.
    fn incident(&self, who: &Who) -> Preview {
        let n = NewNotice {
            page: Slug::parse("acme").unwrap(),
            kind: Kind::Incident,
            title: Text::parse("API down").unwrap(),
            impact: Impact::Major,
            components: vec![(self.component, Effect::MajorOutage)],
            state: NoticeState::Investigating,
            body: Text::parse("We are looking into it.").unwrap(),
            window: None,
            started: None,
        };
        pages::draft_notice(&self.ui.db, who, time::now_ms(), &n)
            .unwrap()
            .unwrap()
    }

    /// An update of notice `notice` saying `body`, drafted by `who`.
    fn update(&self, who: &Who, notice: i64, body: &str) -> Preview {
        let u = NewUpdate {
            notice,
            state: NoticeState::Identified,
            body: Text::parse(body).unwrap(),
            change: crate::status::Change::default(),
        };
        pages::draft_update(&self.ui.db, who, time::now_ms(), &u)
            .unwrap()
            .unwrap()
    }

    async fn pages(&self) -> Value {
        let r = self
            .ui
            .get("/ui/api/status", &[("cookie", &self.cookie)])
            .await;
        assert_eq!(r.status, 200, "{}", r.body);
        r.body
    }

    async fn post(&self, uri: &str, body: &Value) -> (u16, Value) {
        let r = self.ui.post(uri, &[("cookie", &self.cookie)], body).await;
        (r.status, r.body)
    }

    async fn publish(&self, draft: i64, digest: &str) -> (u16, Value) {
        let uri = format!("/ui/api/status/drafts/{draft}/publish");
        self.post(&uri, &json!({ "digest": digest })).await
    }

    async fn discard(&self, draft: i64) -> (u16, Value) {
        let uri = format!("/ui/api/status/drafts/{draft}/discard");
        self.post(&uri, &json!({})).await
    }

    /// The actor, action, outcome, target and summary of each ledger row
    /// of a status draft, oldest first.
    fn ledger(&self) -> Vec<[String; 5]> {
        let mut q = self
            .ui
            .db
            .prepare(
                "SELECT actor, action, outcome, coalesce(target,''), summary FROM ledger
                 WHERE action LIKE 'status_%' ORDER BY id",
            )
            .unwrap();
        q.query_map([], |r| {
            Ok([r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?])
        })
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap()
    }
}

fn row(action: &str, outcome: &str, target: &str, summary: &str) -> [String; 5] {
    [ANN, action, outcome, target, summary].map(str::to_owned)
}

fn token(name: &str) -> Who {
    Who::Token(name.to_owned())
}

#[tokio::test]
async fn each_page_is_listed_as_its_readers_see_it_with_its_drafts() {
    let s = site().await;
    let d = s.incident(&token("ci"));
    let pages = s.pages().await;
    let page = &pages["pages"][0];
    assert_eq!(pages["pages"].as_array().unwrap().len(), 1);
    assert_eq!(
        [
            &page["slug"],
            &page["title"],
            &page["url"],
            &page["state"],
            &page["words"],
            &page["served"],
            &page["host_taken"],
            &page["notices"],
        ],
        [
            &json!("acme"),
            &json!("Acme"),
            &json!("https://davy.example/status/acme"),
            &json!("no_data"),
            &json!("No data yet"),
            &json!(true),
            &json!(null),
            &json!([]),
        ]
    );
    assert_eq!(
        page["components"],
        json!([{
            "id": s.component, "name": "API", "group": null, "monitor": s.monitor,
            "state": "no_data", "uptime_90d": null,
        }])
    );
    let draft = &page["drafts"][0];
    assert_eq!(page["drafts"].as_array().unwrap().len(), 1);
    assert_eq!(
        [
            &draft["draft"],
            &draft["kind"],
            &draft["title"],
            &draft["impact"],
            &draft["state"],
            &draft["body"],
            &draft["author_kind"],
            &draft["author"],
            &draft["digest"],
        ],
        [
            &json!(d.draft),
            &json!("incident"),
            &json!("API down"),
            &json!("major"),
            &json!("investigating"),
            &json!("We are looking into it."),
            &json!("token"),
            &json!("ci"),
            &json!(d.digest),
        ]
    );
    assert_eq!(
        draft["components"],
        json!([{"id": s.component, "name": "API", "effect": "major_outage"}])
    );
}

#[tokio::test]
async fn a_person_publishes_an_agents_draft_and_readers_see_it_at_once() {
    let s = site().await;
    let d = s.incident(&token("ci"));
    let url = format!("https://davy.example/status/acme/incidents/{}", d.notice);
    assert_eq!(
        s.publish(d.draft, &d.digest).await,
        (
            200,
            json!({"draft": d.draft, "notice": d.notice, "url": url})
        )
    );
    let page = &s.pages().await["pages"][0];
    assert_eq!(page["drafts"], json!([]));
    assert_eq!(
        page["notices"],
        json!([{
            "id": d.notice, "kind": "incident", "title": "API down",
            "state": "investigating", "words": "Investigating", "url": url,
        }])
    );
    assert_eq!(
        (&page["state"], &page["words"]),
        (&json!("major_outage"), &json!("Major outage"))
    );
    let served = s.cache.on_slug("acme").unwrap().unwrap();
    let readers = String::from_utf8(served.rendered.json.plain.to_vec()).unwrap();
    assert!(readers.contains("\"API down\""), "{readers}");
    let target = format!("draft {}", d.draft);
    assert_eq!(
        s.ledger(),
        [row("status_publish", "done", &target, "published")]
    );
}

#[tokio::test]
async fn a_changed_digest_answers_409_with_the_new_preview() {
    let s = site().await;
    let d = s.incident(&token("ci"));
    let (status, body) = s.publish(d.draft, "0123456789abcdef").await;
    assert_eq!(
        (status, &body["error"], &body["newer"]),
        (
            409,
            &json!("the draft changed, read it again"),
            &json!(null)
        )
    );
    assert_eq!(
        [
            &body["preview"]["draft"],
            &body["preview"]["title"],
            &body["preview"]["digest"]
        ],
        [&json!(d.draft), &json!("API down"), &json!(d.digest)]
    );
    let page = &s.pages().await["pages"][0];
    assert_eq!(
        (&page["notices"], &page["drafts"][0]["draft"]),
        (&json!([]), &json!(d.draft))
    );
    let (status, _) = s.publish(d.draft, &d.digest).await;
    assert_eq!(status, 200, "the digest of the new preview publishes it");
    let target = format!("draft {}", d.draft);
    assert_eq!(
        s.ledger(),
        [
            row(
                "status_publish",
                "error",
                &target,
                "published; the draft changed, read it again"
            ),
            row("status_publish", "done", &target, "published"),
        ]
    );
}

#[tokio::test]
async fn a_draft_older_than_a_published_update_answers_409_with_that_update() {
    let s = site().await;
    let first = s.incident(&Who::Person(ANN.to_owned()));
    let (status, _) = s.publish(first.draft, &first.digest).await;
    assert_eq!(status, 200);
    let stale = s.update(&token("ci"), first.notice, "The database is slow.");
    let newer = s.update(&Who::Cli, first.notice, "A disk filled up.");
    let (status, _) = s.publish(newer.draft, &newer.digest).await;
    assert_eq!(status, 200);
    let (status, body) = s.publish(stale.draft, &stale.digest).await;
    let refused = format!(
        "update {} of notice {} was published after draft {}, so read it first; \
         davy status publish --force publishes the draft anyway",
        newer.draft, first.notice, stale.draft
    );
    assert_eq!(
        (status, &body["error"], &body["preview"]),
        (409, &json!(refused), &json!(null))
    );
    assert_eq!(
        [
            &body["newer"]["id"],
            &body["newer"]["state"],
            &body["newer"]["words"],
            &body["newer"]["body"],
        ],
        [
            &json!(newer.draft),
            &json!("identified"),
            &json!("Identified"),
            &json!("A disk filled up."),
        ]
    );
    assert!(body["newer"]["published"].is_string(), "{body}");
    let drafts = &s.pages().await["pages"][0]["drafts"];
    assert_eq!(drafts[0]["draft"], stale.draft, "the stale draft is kept");
    assert_eq!(drafts[0]["newer"], newer.draft);
}

#[tokio::test]
async fn a_person_discards_any_draft() {
    let s = site().await;
    let theirs = s.incident(&token("ci"));
    let mine = s.incident(&Who::Person(ANN.to_owned()));
    assert_eq!(s.discard(theirs.draft).await, (204, Value::Null));
    assert_eq!(s.discard(mine.draft).await, (204, Value::Null));
    assert_eq!(s.pages().await["pages"][0]["drafts"], json!([]));
    let gone = format!("no draft {}", mine.draft);
    assert_eq!(s.discard(mine.draft).await, (404, json!({"error": gone})));
    assert_eq!(
        s.publish(mine.draft, &mine.digest).await,
        (404, json!({"error": gone}))
    );
    let (status, _) = s.post("/ui/api/status/drafts/x/discard", &json!({})).await;
    assert_eq!(status, 404);
    let (status, _) = s
        .post(
            &format!("/ui/api/status/drafts/{}/publish", theirs.draft),
            &json!({"digest": "0123456789abcdef", "force": true}),
        )
        .await;
    assert_eq!(status, 400, "the web UI has no force");
    let (t, m) = (
        format!("draft {}", theirs.draft),
        format!("draft {}", mine.draft),
    );
    let error = format!("discarded; {gone}");
    assert_eq!(
        s.ledger(),
        [
            row("status_discard", "done", &t, "discarded"),
            row("status_discard", "done", &m, "discarded"),
            row("status_discard", "error", &m, &error),
            row("status_publish", "error", &m, &format!("published; {gone}")),
        ]
    );
}

#[tokio::test]
async fn the_status_routes_need_a_person() {
    let s = site().await;
    let status: Vec<_> = PROTECTED
        .iter()
        .filter(|(_, uri)| uri.starts_with("/ui/api/status"))
        .collect();
    assert_eq!(status.len(), 3);
    for (method, uri) in &status {
        let req = request(method, uri, &[]).body(Body::from("{}")).unwrap();
        let r = s.ui.send(req).await;
        assert_eq!(
            (r.status, r.body),
            (401, json!({"error": "log in first"})),
            "{uri}"
        );
    }
}

#[tokio::test]
async fn a_writer_that_cannot_write_answers_503_to_try_again() {
    let s = site().await;
    let d = s.incident(&token("ci"));
    let (writes, gone) = crossbeam_channel::bounded(1);
    drop(gone);
    let local = super::Local::new(store::open(&s.data).unwrap(), writes.clone());
    let reads = super::super::issues::Reads::new(
        store::open(&s.data).unwrap(),
        s.data.clone(),
        crate::http::body::Budget::new(1 << 20),
        writes,
        Arc::clone(&s.cache),
    );
    let app = super::super::router(
        Arc::new(local),
        Arc::new(reads),
        &url::Url::parse("https://davy.example/").unwrap(),
        crate::retention::Defaults::default(),
    );
    let stopped = Ui { app, ..s.ui };
    let uri = format!("/ui/api/status/drafts/{}/publish", d.draft);
    let r = stopped
        .post(&uri, &[("cookie", &s.cookie)], &json!({"digest": d.digest}))
        .await;
    let error = "the server could not make the change now, so nothing changed: try again";
    assert_eq!(
        (r.status, r.header("retry-after"), &r.body),
        (503, "1", &json!({ "error": error }))
    );
}

#[tokio::test]
async fn a_person_unlocks_and_locks_publishing_for_a_token() {
    let s = site().await;
    let name = tokens::Name::parse("ci").unwrap();
    tokens::create(&s.ui.db, &name, Level::Triage, time::now_ms())
        .unwrap()
        .unwrap();
    let change = async |body: Value| s.post("/ui/api/tokens", &body).await;
    assert_eq!(
        change(json!({"do": "unlock_publish", "name": "ci"})).await,
        (
            409,
            json!({"error": "token \"ci\" has level triage: only a token of level full can be unlocked for publishing"})
        )
    );
    change(json!({"do": "level", "name": "ci", "level": "full"})).await;
    let (status, all) = change(json!({"do": "unlock_publish", "name": "ci"})).await;
    assert_eq!(
        (
            status,
            &all[0]["publish"],
            &all[0]["publish_unlocked_by"],
            &all[0]["destructive"]
        ),
        (200, &json!(true), &json!(ANN), &json!(false))
    );
    let (_, all) = change(json!({"do": "lock_publish", "name": "ci"})).await;
    assert_eq!(all[0]["publish"], false);
    change(json!({"do": "unlock", "name": "ci"})).await;
    change(json!({"do": "unlock_publish", "name": "ci"})).await;
    let (_, all) = change(json!({"do": "lock", "name": "ci"})).await;
    assert_eq!(
        (&all[0]["publish"], &all[0]["destructive"]),
        (&json!(false), &json!(false))
    );
    let mut q = s
        .ui
        .db
        .prepare("SELECT action, outcome, summary FROM ledger WHERE target='token ci' ORDER BY id")
        .unwrap();
    let rows: Vec<[String; 3]> = q
        .query_map([], |r| Ok([r.get(0)?, r.get(1)?, r.get(2)?]))
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap();
    let refused = "unlocked publishing; token \"ci\" has level triage: only a token of level full can be unlocked for publishing";
    assert_eq!(
        rows,
        [
            ["token_unlock", "error", refused],
            ["token_level", "done", "set level full"],
            ["token_unlock", "done", "unlocked publishing"],
            ["token_lock", "done", "locked publishing"],
            ["token_unlock", "done", "unlocked destructive changes"],
            ["token_unlock", "done", "unlocked publishing"],
            [
                "token_lock",
                "done",
                "locked destructive changes and publishing"
            ],
        ]
        .map(|r| r.map(str::to_owned))
    );
}

#[path = "status_list_tests.rs"]
mod list;

/// The status poll with `Accept-Encoding` set to `encoding`: its
/// `Content-Encoding`, its `Vary` and its body's bytes.
async fn poll(s: &Site, encoding: &str) -> (Option<String>, String, Vec<u8>) {
    let headers = [("cookie", s.cookie.as_str()), ("accept-encoding", encoding)];
    let req = request("GET", "/ui/api/status", &headers).body(Body::empty());
    let r = s.ui.app.clone().oneshot(req.unwrap()).await.unwrap();
    assert_eq!(r.status(), 200);
    let header = |name| {
        r.headers()
            .get(name)
            .map(|v| v.to_str().unwrap().to_owned())
    };
    let (coding, vary) = (header("content-encoding"), header("vary").unwrap());
    let body = to_bytes(r.into_body(), 1 << 20).await.unwrap().to_vec();
    (coding, vary, body)
}

#[tokio::test]
async fn the_status_poll_comes_gzipped_when_the_browser_accepts_it() {
    let s = site().await;
    for _ in 0..6 {
        s.incident(&token("ci"));
    }
    let (coding, vary, plain) = poll(&s, "identity").await;
    assert_eq!((coding, vary.as_str()), (None, "Accept-Encoding"));
    assert!(
        plain.len() >= 1024,
        "{} bytes is below gzip's floor",
        plain.len()
    );
    let (coding, vary, packed) = poll(&s, "gzip, deflate, br").await;
    assert_eq!(
        (coding.as_deref(), vary.as_str()),
        (Some("gzip"), "Accept-Encoding")
    );
    assert!(
        packed.len() < plain.len(),
        "{} of {}",
        packed.len(),
        plain.len()
    );
    let mut unpacked = Vec::new();
    GzDecoder::new(packed.as_slice())
        .read_to_end(&mut unpacked)
        .unwrap();
    let parse = |b: &[u8]| serde_json::from_slice::<Value>(b).unwrap();
    assert_eq!(parse(&unpacked), parse(&plain));
    let (coding, _, _) = poll(&s, "gzip;q=0").await;
    assert_eq!(coding, None);
}
