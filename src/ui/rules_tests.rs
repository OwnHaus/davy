//! The contract of the Rules pages' routes and of an issue's tickets: the
//! answers, each change's ledger row, refusals, and every route gone
//! without `--unstable-rules`.

use super::{Defaults, NO_HASH_WAIT, Ui, build_with, status_cache, ui};
use crate::{
    rules::{Params, State, fixture},
    time,
};
use serde_json::{Value, json};

/// A UI with shop and blog, channels 1 to 3 of [`fixture::memory`], a
/// GitHub channel 4 of shop that holds a token, issue 3 of shop, a draft
/// rule 1 of shop, and ann, whose cookie it returns.
fn ruled() -> (Ui, String) {
    let s = ui();
    seed(&s);
    let cookie = s.person("ann@example.com", time::now_ms());
    (s, cookie)
}

fn seed(s: &Ui) {
    fixture::fill(&s.db);
    s.db.execute(
        "INSERT INTO channels(id,project_id,kind,url,secret,created_at,confirmed_at)
         VALUES (4,1,'github','https://api.github.com/repos/acme/shop/issues','github_pat_s3cret',1,1)",
        [],
    )
    .unwrap();
    fixture::issue(&s.db, 3, "error", time::now_ms());
    fixture::rule(&s.db, "issue.new", Params::default(), &[], State::Draft);
}

/// Each ledger row, oldest first, as `action outcome project target issue:
/// summary`, each checked to be ann's.
fn ledger(s: &Ui) -> Vec<String> {
    let mut rows: Vec<String> = crate::ledger::list(&s.db, None, None, 50)
        .unwrap()
        .into_iter()
        .map(|r| {
            assert_eq!(r.actor, "ann@example.com");
            format!(
                "{} {} {} {} {}: {}",
                r.action,
                format!("{:?}", r.outcome).to_lowercase(),
                r.project.unwrap_or_default(),
                r.target.unwrap_or_default(),
                r.issue.map(|i| i.to_string()).unwrap_or_default(),
                r.summary
            )
        })
        .collect();
    rows.reverse();
    rows
}

#[tokio::test]
async fn the_rules_are_listed_and_shown_with_their_firings() {
    let (s, cookie) = ruled();
    let header = [("cookie", cookie.as_str())];
    let r = s.get("/ui/api/rules", &header).await;
    assert_eq!(r.status, 200, "{}", r.body);
    assert_eq!(r.body["more"], false);
    let rule = &r.body["rules"][0];
    assert_eq!(
        (&rule["id"], &rule["project"], &rule["state"], &rule["kind"]),
        (
            &json!(1),
            &json!("shop"),
            &json!("draft"),
            &json!("issue.new")
        )
    );
    assert_eq!(rule["in_words"], "a new issue opens");
    for (query, count) in [
        ("?project=shop", 1),
        ("?project=blog", 0),
        ("?state=draft", 1),
        ("?state=live", 0),
        ("?project=shop&state=draft", 1),
    ] {
        let r = s.get(&format!("/ui/api/rules{query}"), &header).await;
        assert_eq!(r.body["rules"].as_array().unwrap().len(), count, "{query}");
    }
    let refused = [
        ("?project=nope", 404, "no project nope"),
        ("?state=gone", 400, ""),
        ("?limit=5", 400, ""),
    ];
    for (query, status, error) in refused {
        let r = s.get(&format!("/ui/api/rules{query}"), &header).await;
        assert_eq!(r.status, status, "{query} {}", r.body);
        if !error.is_empty() {
            assert_eq!(r.body, json!({ "error": error }));
        }
    }
    let one = s.get("/ui/api/rules/1", &header).await;
    assert_eq!(one.status, 200, "{}", one.body);
    assert_eq!(
        (
            &one.body["name"],
            &one.body["firings"],
            &one.body["firings_shown"]
        ),
        (&json!("checkout errors"), &json!([]), &json!(50))
    );
    for missing in ["9", "0", "-1", "x"] {
        let r = s.get(&format!("/ui/api/rules/{missing}"), &header).await;
        assert_eq!(r.status, 404, "{missing}");
    }
}

#[tokio::test]
async fn a_person_makes_a_rule_live_pauses_and_resumes_it_with_a_ledger_row_each() {
    let (s, cookie) = ruled();
    let header = [("cookie", cookie.as_str())];
    let change = async |body: Value| s.post("/ui/api/rules/1/state", &header, &body).await;
    let paused = change(json!({ "state": "paused" })).await;
    assert_eq!(
        (paused.status, paused.body),
        (
            409,
            json!({ "error": "rule 1 is a draft, which sends nothing: davy rule remove 1 removes it" })
        )
    );
    let live = change(json!({ "state": "live", "targets": [1, 3] })).await;
    assert_eq!(
        (live.status, &live.body),
        (
            200,
            &json!({ "summary": "made \"checkout errors\" live: a new issue opens, telling channel 1, 3" })
        )
    );
    let r = s.get("/ui/api/rules/1", &header).await;
    assert_eq!(r.body["state"], "live");
    assert_eq!(
        r.body["targets"],
        json!([{ "channel": 1, "kind": "webhook" }, { "channel": 3, "kind": "email" }])
    );
    assert!(!r.body.to_string().contains("hooks.example"), "{}", r.body);
    assert_eq!(change(json!({ "state": "paused" })).await.status, 200);
    assert_eq!(change(json!({ "state": "live" })).await.status, 200);
    let missing = s
        .post(
            "/ui/api/rules/9/state",
            &header,
            &json!({ "state": "live" }),
        )
        .await;
    assert_eq!(
        (missing.status, missing.body),
        (404, json!({ "error": "no rule 9" }))
    );
    let rows = ledger(&s);
    assert_eq!(
        rows[..],
        [
            "rule_pause error shop alert rule 1 : paused \"checkout errors\"; rule 1 is a draft, which sends nothing: davy rule remove 1 removes it",
            "rule_live done shop alert rule 1 : made \"checkout errors\" live: a new issue opens, telling channel 1, 3",
            "rule_pause done shop alert rule 1 : paused \"checkout errors\"",
            "rule_resume done shop alert rule 1 : resumed \"checkout errors\"",
            "rule_resume error  alert rule 9 : resumed rule 9; no rule 9",
        ]
    );
}

#[tokio::test]
async fn a_change_that_is_not_one_is_refused_before_the_writer() {
    let (s, cookie) = ruled();
    let header = [("cookie", cookie.as_str())];
    for (body, status) in [
        (json!({ "state": "paused", "targets": [1] }), 400),
        (json!({ "state": "live", "targets": [] }), 400),
        (json!({ "state": "live", "targets": [1, 1] }), 400),
        (
            json!({ "state": "live", "targets": [1, 2, 3, 5, 6, 7] }),
            400,
        ),
        (json!({ "state": "draft" }), 400),
        (json!({ "state": "live", "by": "bob@example.com" }), 400),
        (json!({ "state": "live", "name": "x".repeat(600) }), 413),
    ] {
        let r = s.post("/ui/api/rules/1/state", &header, &body).await;
        assert_eq!(r.status, status, "{body} {}", r.body);
    }
    for id in ["+1", "01", "0", "-1", "1x", "99999999999999999999"] {
        let no_rule = (404, json!({ "error": "no such rule" }));
        let r = s.get(&format!("/ui/api/rules/{id}"), &header).await;
        assert_eq!((r.status, r.body), no_rule, "{id}");
        let uri = format!("/ui/api/rules/{id}/state");
        let r = s.post(&uri, &header, &json!({ "state": "paused" })).await;
        assert_eq!((r.status, r.body), no_rule, "{id}");
        let uri = format!("/ui/api/issues/{id}/links");
        let r = s.post(&uri, &header, &json!({ "channel": 4 })).await;
        assert_eq!(
            (r.status, r.body),
            (404, json!({ "error": "no such issue" })),
            "{id}"
        );
    }
    assert_eq!(
        ledger(&s),
        Vec::<String>::new(),
        "nothing reached the writer"
    );
}

#[tokio::test]
async fn a_read_past_its_budget_is_a_503_that_says_to_narrow_it() {
    use axum::{body::Body, http::Request};
    use tower::ServiceExt;
    let (s, _) = ruled();
    let url = url::Url::parse("https://davy.example/").unwrap();
    let app = crate::ui::rules::routes_within(
        std::sync::Arc::clone(&s.reads),
        &url,
        std::time::Duration::ZERO,
    );
    for uri in ["/ui/api/rules", "/ui/api/rules/1"] {
        let req = Request::get(uri).body(Body::empty()).unwrap();
        let r = app.clone().oneshot(req).await.unwrap();
        assert_eq!(r.status(), 503, "{uri}");
        let body = axum::body::to_bytes(r.into_body(), 1 << 16).await.unwrap();
        let body: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(body, json!({ "error": crate::rules::read::SLOW }), "{uri}");
    }
}

#[tokio::test]
async fn a_person_opens_and_forgets_an_issues_ticket_by_hand() {
    let (s, cookie) = ruled();
    let header = [("cookie", cookie.as_str())];
    let page = s.get("/ui/api/issues/3", &header).await;
    assert_eq!(page.status, 200, "{}", page.body);
    assert_eq!(page.body["links"], json!([]));
    assert_eq!(
        page.body["trackers"],
        json!([{ "channel": 4, "kind": "github", "to": "acme/shop" }])
    );
    let open = async |channel: i64| {
        s.post(
            "/ui/api/issues/3/links",
            &header,
            &json!({ "channel": channel }),
        )
        .await
    };
    let opened = open(4).await;
    assert_eq!(
        (opened.status, opened.body),
        (200, json!({ "summary": "opened a ticket in GitHub" }))
    );
    let page = s.get("/ui/api/issues/3", &header).await;
    assert_eq!(page.body["trackers"], json!([]));
    let link = &page.body["links"][0];
    let fields = [
        &link["channel"],
        &link["tracker"],
        &link["state"],
        &link["by"],
    ];
    assert_eq!(
        json!(fields),
        json!([4, "github", "opening", "ann@example.com"])
    );
    assert!(!page.body.to_string().contains("s3cret"), "{}", page.body);
    assert_eq!(open(4).await.status, 409);
    assert_eq!(open(1).await.status, 409, "a webhook opens no tickets");
    let unlink = async |issue: i64| {
        s.post(
            &format!("/ui/api/issues/{issue}/links/remove"),
            &header,
            &json!({ "channel": 4 }),
        )
        .await
    };
    assert_eq!(unlink(3).await.status, 409, "still opening");
    s.db.execute(
        "UPDATE issue_links SET state='open',url='https://github.com/acme/shop/issues/7',external_id='#7'",
        [],
    )
    .unwrap();
    let page = s.get("/ui/api/issues/3", &header).await;
    let link = &page.body["links"][0];
    let fields = [&link["url"], &link["id"]];
    assert_eq!(
        json!(fields),
        json!(["https://github.com/acme/shop/issues/7", "#7"])
    );
    let done = unlink(3).await;
    assert_eq!(
        (done.status, done.body),
        (200, json!({ "summary": "forgot the ticket in GitHub" }))
    );
    let missing = unlink(9).await;
    assert_eq!(
        (missing.status, missing.body),
        (404, json!({ "error": "no issue 9" }))
    );
    let rows = ledger(&s);
    assert_eq!(
        rows[0],
        "tracker_open done shop channel 4 3: opened a ticket in GitHub"
    );
    assert_eq!(
        rows[4],
        "tracker_unlink done shop channel 4 3: forgot the ticket in GitHub"
    );
    assert_eq!(rows.len(), 6, "{rows:#?}");
}

#[tokio::test]
async fn without_the_flag_there_are_no_rules_routes_and_no_tickets_on_an_issue() {
    let data = crate::test_support::scratch("ui-rules-off");
    let status = status_cache(&data);
    let s = build_with(
        &data,
        (NO_HASH_WAIT, None),
        Defaults::default(),
        status,
        false,
    );
    seed(&s);
    let cookie = s.person("ann@example.com", time::now_ms());
    let header = [("cookie", cookie.as_str())];
    let me = s.get("/ui/api/me", &header).await;
    assert_eq!(me.body["rules"], false);
    for uri in ["/ui/api/rules", "/ui/api/rules/1"] {
        let r = s.get(uri, &header).await;
        assert_eq!(
            (r.status, &r.body),
            (404, &json!({ "error": "no such route" })),
            "{uri}"
        );
    }
    for uri in [
        "/ui/api/rules/1/state",
        "/ui/api/issues/3/links",
        "/ui/api/issues/3/links/remove",
    ] {
        let r = s
            .post(uri, &header, &json!({ "state": "paused", "channel": 4 }))
            .await;
        assert_eq!(r.status, 404, "{uri}");
    }
    let page = s.get("/ui/api/issues/3", &header).await;
    assert_eq!(page.status, 200);
    assert!(page.body.get("links").is_none() && page.body.get("trackers").is_none());
    assert_eq!(ledger(&s), Vec::<String>::new());
}
