//! Roles from the provider: the level a sign-in gets, the routes each level
//! reaches, and what a restart with another mapping does to a session.

use super::{NO_HASH_WAIT, Ui, build_on, oidc::provider, oidc::sso, status_cache};
use crate::{
    access::Level,
    oidc::{Config, config::Role, fake::EMAIL, fake::Fake},
    retention::Defaults,
    time, tokens,
};
use serde_json::{Value, json};

/// Three roles, one per level, and passwords off, which roles need.
fn mapped(c: &mut Config) {
    c.passwords = false;
    c.roles = vec![
        role("viewer", Level::Read),
        role("oncall", Level::Triage),
        role("admin", Level::Full),
    ];
}

fn role(name: &str, level: Level) -> Role {
    Role {
        name: name.to_owned(),
        level,
    }
}

impl Ui {
    /// Where a sign-in whose ID token carries `claims` sends the browser,
    /// and the session cookie it sets.
    async fn landing(&self, fake: &Fake, claims: Value) -> (String, String) {
        fake.with(|p| p.claims = claims.as_object().unwrap().clone());
        let (pending, callback) = self.started(fake, "/ui/").await;
        self.back(&pending, &callback).await
    }

    /// The session cookie of a sign-in that holds `roles`.
    async fn holding(&self, fake: &Fake, roles: &[&str]) -> String {
        let (to, session) = self.landing(fake, json!({ "roles": roles })).await;
        assert_eq!(to, "/ui/", "{roles:?}");
        session
    }

    async fn me(&self, session: &str) -> (u16, Value) {
        let r = self.get("/ui/api/me", &[("cookie", session)]).await;
        (r.status, r.body)
    }

    /// The same data directory served again with the provider `f` sets up.
    fn restarted(&self, fake: &Fake, f: impl FnOnce(&mut Config)) -> Ui {
        let data = std::path::Path::new(self.db.path().unwrap())
            .parent()
            .unwrap();
        build_on(
            data,
            NO_HASH_WAIT,
            Some(provider(fake, f)),
            Defaults::default(),
            status_cache(data),
        )
    }
}

/// The scope the start of a sign-in asks the provider for.
async fn scope(s: &Ui) -> String {
    let r = s.get("/ui/api/oidc/start?next=/ui/", &[]).await;
    let to = url::Url::parse(r.header("location")).unwrap();
    to.query_pairs()
        .find(|(k, _)| k == "scope")
        .unwrap()
        .1
        .into_owned()
}

#[tokio::test]
async fn a_mapped_role_gives_its_level_and_the_highest_one_wins() {
    let (s, fake) = sso(mapped).await;
    s.invite(EMAIL, time::now_ms());
    let cases: [(&[&str], &str); 4] = [
        (&["viewer"], "read"),
        (&["oncall"], "triage"),
        (&["viewer", "unmapped", "oncall"], "triage"),
        (&["oncall", "admin", "viewer"], "full"),
    ];
    for (roles, level) in cases {
        let session = s.holding(&fake, roles).await;
        assert_eq!(
            s.me(&session).await,
            (200, json!({"email": EMAIL, "level": level})),
            "{roles:?}"
        );
    }
}

#[tokio::test]
async fn a_token_without_a_mapped_role_is_refused_with_role() {
    let (s, fake) = sso(mapped).await;
    s.invite(EMAIL, time::now_ms());
    for claims in [
        json!({}),
        json!({"roles": null}),
        json!({"roles": []}),
        json!({"roles": ["Admin", "admin "]}),
    ] {
        let to = s.landing(&fake, claims.clone()).await.0;
        assert_eq!(to, "/ui/login?failed=role", "{claims}");
    }
}

#[tokio::test]
async fn malformed_roles_are_refused_as_a_bad_token() {
    let (s, fake) = sso(mapped).await;
    s.invite(EMAIL, time::now_ms());
    let many: Vec<String> = (0..101).map(|i| format!("r{i}")).collect();
    let cases = [
        json!("admin"),
        json!({"admin": true}),
        json!(["admin", 1]),
        json!(many),
        json!(["admin", ""]),
        json!(["admin", "a".repeat(256)]),
    ];
    for roles in cases {
        let to = s.landing(&fake, json!({ "roles": roles })).await.0;
        assert_eq!(to, "/ui/login?failed=token", "{roles}");
    }
    let hundred: Vec<String> = (0..99)
        .map(|i| format!("r{i}"))
        .chain(["admin".to_owned()])
        .collect();
    let longest = "a".repeat(255);
    for roles in [json!(hundred), json!(["admin", longest])] {
        let to = s.landing(&fake, json!({ "roles": roles })).await.0;
        assert_eq!(to, "/ui/", "{roles}");
    }
}

#[tokio::test]
async fn without_a_mapping_everyone_is_full_and_no_roles_are_asked_for() {
    let (s, fake) = sso(|_| {}).await;
    s.invite(EMAIL, time::now_ms());
    assert_eq!(scope(&s).await, "openid email");
    for claims in [
        json!({}),
        json!({"roles": "not a list"}),
        json!({"roles": ["viewer"]}),
    ] {
        let (to, session) = s.landing(&fake, claims.clone()).await;
        assert_eq!(to, "/ui/", "{claims}");
        assert_eq!(
            s.me(&session).await,
            (200, json!({"email": EMAIL, "level": "full"}))
        );
    }
}

#[tokio::test]
async fn a_mapping_asks_for_openid_email_and_only_the_scopes_given() {
    let (s, _fake) = sso(mapped).await;
    assert_eq!(scope(&s).await, "openid email");
    let (s, _fake) = sso(|c| {
        mapped(c);
        c.scopes = vec!["roles".to_owned()];
    })
    .await;
    assert_eq!(scope(&s).await, "openid email roles");
}

#[tokio::test]
async fn each_level_reaches_the_routes_of_its_level() {
    let (s, fake) = sso(mapped).await;
    s.invite(EMAIL, time::now_ms());
    let triage = "/ui/api/issues/status";
    let full = "/ui/api/retention";
    let refused = |need: &str, have: &str| {
        (
            403,
            json!({"error": format!("This needs {need}; you have {have}")}),
        )
    };
    let cases = [
        ("viewer", refused("triage", "read"), refused("full", "read")),
        (
            "oncall",
            (
                400,
                json!({"error": "missing field `issues` at line 1 column 2"}),
            ),
            refused("full", "triage"),
        ),
        (
            "admin",
            (
                400,
                json!({"error": "missing field `issues` at line 1 column 2"}),
            ),
            (
                400,
                json!({"error": "missing field `project` at line 1 column 2"}),
            ),
        ),
    ];
    for (role, at_triage, at_full) in cases {
        let session = s.holding(&fake, &[role]).await;
        let cookie = [("cookie", session.as_str())];
        let r = s.post(triage, &cookie, &json!({})).await;
        assert_eq!((r.status, r.body), at_triage, "{role} {triage}");
        let r = s.post(full, &cookie, &json!({})).await;
        assert_eq!((r.status, r.body), at_full, "{role} {full}");
        assert_eq!(s.get("/ui/api/issues", &cookie).await.status, 200, "{role}");
        let r = s
            .post("/ui/api/account/logout-others", &cookie, &json!({}))
            .await;
        assert_eq!(r.status, 204, "{role} may end their other sessions");
    }
}

#[tokio::test]
async fn a_person_gives_a_token_no_more_than_their_own_level() {
    let (s, fake) = sso(mapped).await;
    s.invite(EMAIL, time::now_ms());
    let name = tokens::Name::parse("ci").unwrap();
    tokens::create(&s.db, &name, Level::Triage, time::now_ms())
        .unwrap()
        .unwrap();
    let post = async |session: &str, body: Value| {
        let r = s
            .post("/ui/api/tokens", &[("cookie", session)], &body)
            .await;
        (r.status, r.body["error"].clone())
    };
    let refused =
        |need: &str, have: &str| (403, json!(format!("This needs {need}; you have {have}")));
    let viewer = s.holding(&fake, &["viewer"]).await;
    assert_eq!(
        post(&viewer, json!({"do": "lock", "name": "ci"})).await,
        refused("triage", "read")
    );
    let oncall = s.holding(&fake, &["oncall"]).await;
    assert_eq!(
        post(
            &oncall,
            json!({"do": "level", "name": "ci", "level": "full"})
        )
        .await,
        refused("full", "triage")
    );
    assert_eq!(
        post(
            &oncall,
            json!({"do": "level", "name": "ci", "level": "read"})
        )
        .await,
        (200, Value::Null)
    );
    assert_eq!(
        post(
            &oncall,
            json!({"do": "level", "name": "ci", "level": "triage"})
        )
        .await,
        (200, Value::Null)
    );
    assert_eq!(
        post(&oncall, json!({"do": "lock", "name": "ci"})).await,
        (200, Value::Null)
    );
    for asked in ["unlock", "unlock_publish", "revoke"] {
        let body = json!({"do": asked, "name": "ci"});
        assert_eq!(
            post(&oncall, body).await,
            refused("full", "triage"),
            "{asked}"
        );
    }
    let admin = s.holding(&fake, &["admin"]).await;
    assert_eq!(
        post(
            &admin,
            json!({"do": "level", "name": "ci", "level": "full"})
        )
        .await,
        (200, Value::Null)
    );
    for asked in ["unlock", "unlock_publish", "revoke"] {
        let body = json!({"do": asked, "name": "ci"});
        assert_eq!(post(&admin, body).await, (200, Value::Null), "{asked}");
    }
}

#[tokio::test]
async fn a_restart_with_a_narrower_mapping_lowers_the_level() {
    let (s, fake) = sso(mapped).await;
    s.invite(EMAIL, time::now_ms());
    let session = s.holding(&fake, &["admin"]).await;
    let narrowed = s.restarted(&fake, |c| {
        mapped(c);
        c.roles[2].level = Level::Read;
    });
    assert_eq!(
        narrowed.me(&session).await,
        (200, json!({"email": EMAIL, "level": "read"}))
    );
}

#[tokio::test]
async fn a_restart_that_adds_a_mapping_ends_the_sessions_of_the_provider() {
    let (s, fake) = sso(|c| c.passwords = false).await;
    s.invite(EMAIL, time::now_ms());
    let session = s.holding(&fake, &["admin"]).await;
    assert_eq!(s.me(&session).await.0, 200);
    let restarted = s.restarted(&fake, mapped);
    assert_eq!(
        restarted.me(&session).await,
        (401, json!({"error": "log in first"}))
    );
    let unmapped = s.restarted(&fake, |c| c.passwords = false);
    assert_eq!(
        unmapped.me(&session).await,
        (200, json!({"email": EMAIL, "level": "full"}))
    );
}

#[tokio::test]
async fn a_restart_whose_mapping_holds_none_of_the_roles_ends_the_session() {
    let (s, fake) = sso(mapped).await;
    s.invite(EMAIL, time::now_ms());
    let session = s.holding(&fake, &["oncall"]).await;
    let restarted = s.restarted(&fake, |c| {
        mapped(c);
        c.roles.remove(1);
    });
    assert_eq!(
        restarted.me(&session).await,
        (401, json!({"error": "log in first"}))
    );
}

#[tokio::test]
#[expect(
    clippy::await_holding_lock,
    reason = "the lock keeps other tests' sinks out for the whole test, and no task of this runtime takes it"
)]
async fn a_sign_in_without_a_mapped_role_is_logged() {
    let _lock = crate::self_report::install_lock();
    let (sink, lines) = crate::self_report::Sink::unlimited(64);
    let _installed = crate::self_report::install(&sink);
    let (mut s, fake) = sso(mapped).await;
    s.app = super::connected(s.app, "192.0.2.5");
    s.invite(EMAIL, time::now_ms());
    let to = s.landing(&fake, json!({"roles": ["unmapped"]})).await.0;
    assert_eq!(to, "/ui/login?failed=role");
    let issuer = format!("{:?}", fake.issuer);
    let logged: Vec<String> = lines
        .try_iter()
        .filter(|l| l.component == "oidc" && l.message.contains(&issuer))
        .map(|l| l.message)
        .collect();
    assert_eq!(
        logged,
        [format!(
            "a sign-in from 192.0.2.5 through {issuer} was refused (role): the token holds no role the setting maps"
        )]
    );
}

#[tokio::test]
async fn a_triage_person_cannot_change_the_level_of_a_full_token() {
    let (s, fake) = sso(mapped).await;
    s.invite(EMAIL, time::now_ms());
    let name = tokens::Name::parse("deploy").unwrap();
    tokens::create(&s.db, &name, Level::Full, time::now_ms())
        .unwrap()
        .unwrap();
    let oncall = s.holding(&fake, &["oncall"]).await;
    let cookie = [("cookie", oncall.as_str())];
    for level in ["read", "triage"] {
        let body = json!({"do": "level", "name": "deploy", "level": level});
        let r = s.post("/ui/api/tokens", &cookie, &body).await;
        assert_eq!(
            (r.status, r.body),
            (403, json!({"error": "This needs full; you have triage"})),
            "{level}"
        );
    }
    let t = tokens::one(&s.db, "deploy").unwrap().unwrap();
    assert_eq!(t.level, Level::Full);
    let r = s
        .post(
            "/ui/api/tokens",
            &cookie,
            &json!({"do": "lock_publish", "name": "deploy"}),
        )
        .await;
    assert_eq!(r.status, 200, "{:?}", r.body);
}

#[tokio::test]
async fn roles_from_another_issuer_do_not_count() {
    let (s, fake) = sso(mapped).await;
    s.invite(EMAIL, time::now_ms());
    let session = s.holding(&fake, &["admin"]).await;
    let set_issuer = |issuer: &str| {
        let hash = crate::accounts::sso::issuer_hash(issuer);
        s.db.execute("UPDATE sessions SET roles_issuer=?1", [hash.as_slice()])
            .unwrap();
    };
    set_issuer("https://login.example.com");
    assert_eq!(
        s.me(&session).await,
        (401, json!({"error": "log in first"}))
    );
    set_issuer(&fake.issuer);
    assert_eq!(
        s.me(&session).await,
        (200, json!({"email": EMAIL, "level": "full"}))
    );
}

#[tokio::test]
async fn a_start_with_another_issuer_ends_a_session_with_roles_of_a_person_linked_to_both() {
    let (s, fake) = sso(mapped).await;
    s.invite(EMAIL, time::now_ms());
    let session = s.holding(&fake, &["viewer"]).await;
    let other = Fake::start().await;
    s.db.execute(
        "INSERT INTO identities(user_id,issuer,subject,created_at) SELECT id,?1,'other',0 FROM users",
        [&other.issuer],
    )
    .unwrap();
    let restarted = s.restarted(&other, |_| {});
    assert_eq!(
        restarted.me(&session).await,
        (401, json!({"error": "log in first"}))
    );
}

#[tokio::test]
async fn a_password_session_is_refused_under_a_mapping() {
    let (s, _fake) = sso(|_| {}).await;
    let session = s.person(EMAIL, time::now_ms());
    assert_eq!(s.me(&session).await.0, 200);
    let fake = Fake::start().await;
    let restarted = s.restarted(&fake, mapped);
    assert_eq!(
        restarted.me(&session).await,
        (401, json!({"error": "log in first"}))
    );
}

/// A method, a path, and the answers to a read, a triage and a full
/// person.
type Case = (&'static str, &'static str, [(u16, Value); 3]);

/// What a person of each level gets from each write of
/// [`super::PROTECTED`], an unknown write, and a method a route does not
/// answer, sent with the body `{}`.
fn write_cases() -> Vec<Case> {
    let refused = |need: &str, have: &str| {
        (
            403,
            json!({"error": format!("This needs {need}; you have {have}")}),
        )
    };
    // A route of triage, then one of full, each with what a person who
    // reaches it gets.
    let triage = |full: (u16, Value)| [refused("triage", "read"), full.clone(), full];
    let full = |full: (u16, Value)| [refused("full", "read"), refused("full", "triage"), full];
    let all = |answer: (u16, Value)| [answer.clone(), answer.clone(), answer];
    let bad = |field: &str| {
        (
            400,
            json!({"error": format!("missing field `{field}` at line 1 column 2")}),
        )
    };
    let no_draft = (404, json!({"error": "no draft 1"}));
    vec![
        (
            "POST",
            "/ui/api/account/password",
            all((403, json!({"error": "This Davy signs in with Test only"}))),
        ),
        ("POST", "/ui/api/issues/status", triage(bad("issues"))),
        ("POST", "/ui/api/tokens", triage(bad("do"))),
        ("POST", "/ui/api/retention", full(bad("project"))),
        (
            "POST",
            "/ui/api/status/drafts/1/publish",
            full(bad("digest")),
        ),
        ("POST", "/ui/api/status/drafts/1/discard", triage(no_draft)),
        ("POST", "/ui/api/rules/1/state", full(bad("state"))),
        ("POST", "/ui/api/issues/1/links", full(bad("channel"))),
        (
            "POST",
            "/ui/api/issues/1/links/remove",
            full(bad("channel")),
        ),
        (
            "POST",
            "/ui/api/nowhere",
            all((404, json!({"error": "no such route"}))),
        ),
        ("PUT", "/ui/api/retention", full((405, Value::Null))),
        ("DELETE", "/ui/api/retention", full((405, Value::Null))),
    ]
}

#[tokio::test]
async fn every_write_answers_each_level_as_the_table_says() {
    let (s, fake) = sso(mapped).await;
    s.invite(EMAIL, time::now_ms());
    let cases = write_cases();
    let writes: std::collections::BTreeSet<_> = super::PROTECTED
        .iter()
        .filter(|(method, _)| *method != "GET")
        .map(|(_, uri)| *uri)
        .collect();
    // Ending one's other sessions would end the sessions of this test, all
    // of one person; each_level_reaches_the_routes_of_its_level sends it.
    let covered: std::collections::BTreeSet<_> = cases
        .iter()
        .filter(|(method, uri, _)| *method == "POST" && *uri != "/ui/api/nowhere")
        .map(|(_, uri, _)| *uri)
        .chain(["/ui/api/account/logout-others"])
        .collect();
    assert_eq!(covered, writes);
    let sessions = [
        s.holding(&fake, &["viewer"]).await,
        s.holding(&fake, &["oncall"]).await,
        s.holding(&fake, &["admin"]).await,
    ];
    for (method, uri, answers) in cases {
        for ((level, session), want) in ["read", "triage", "full"]
            .iter()
            .zip(&sessions)
            .zip(answers)
        {
            let req = super::request(method, uri, &[("cookie", session)])
                .body(axum::body::Body::from("{}"))
                .unwrap();
            let r = s.send(req).await;
            assert_eq!((r.status, r.body), want, "{method} {uri} {level}");
        }
    }
}
