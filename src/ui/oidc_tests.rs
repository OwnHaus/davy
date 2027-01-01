//! The sign-in routes against the in-process fake provider: each refusal
//! fails when its rule is taken out.

use super::{NO_HASH_WAIT, PASSWORD, Ui, build};
use crate::{
    oidc::{
        Config, Provider,
        fake::{CLIENT_ID, CLIENT_SECRET, EMAIL, Fake},
    },
    ui::oidc::{MAX_NEXT, MAX_PENDING, SESSION_MS},
};
use serde_json::json;

pub(super) async fn sso(f: impl FnOnce(&mut Config)) -> (Ui, Fake) {
    let fake = Fake::start().await;
    let provider = provider(&fake, f);
    (build(NO_HASH_WAIT, Some(provider)), fake)
}

pub(super) fn provider(fake: &Fake, f: impl FnOnce(&mut Config)) -> Provider {
    let mut config = Config {
        issuer: fake.issuer.clone(),
        client_id: CLIENT_ID.to_owned(),
        label: "Test".to_owned(),
        domains: Vec::new(),
        new_people: false,
        passwords: true,
        roles: Vec::new(),
        scopes: Vec::new(),
        require_claim: None,
    };
    f(&mut config);
    let public_url = url::Url::parse("https://davy.example/").unwrap();
    Provider::new(config, CLIENT_SECRET.to_owned(), &public_url).unwrap()
}

impl Ui {
    /// Starts a sign-in to go to `next` and lets the provider grant it: the
    /// pending cookie and the callback the provider sends the browser to.
    pub(super) async fn started(&self, fake: &Fake, next: &str) -> (String, String) {
        let r = self
            .get(&format!("/ui/api/oidc/start?next={next}"), &[])
            .await;
        assert_eq!(r.status, 303, "{:?}", r.body);
        let (code, state) = fake.grant(r.header("location"));
        let callback = format!("/ui/api/oidc/callback?code={code}&state={state}");
        (r.cookie(), callback)
    }

    /// Where a callback with `cookie` sends the browser, and the session
    /// cookie it sets.
    pub(super) async fn back(&self, cookie: &str, callback: &str) -> (String, String) {
        let r = self.get(callback, &[("cookie", cookie)]).await;
        assert_eq!(r.status, 303);
        (r.header("location").to_owned(), r.cookie())
    }

    pub(super) async fn email_of(&self, session: &str) -> Option<String> {
        let me = self.get("/ui/api/me", &[("cookie", session)]).await;
        me.body["email"].as_str().map(str::to_owned)
    }
}

#[tokio::test]
async fn a_sign_in_through_the_provider_opens_a_12_hour_session() {
    let (s, fake) = sso(|_| {}).await;
    s.invite(EMAIL, crate::time::now_ms());
    let (pending, callback) = s.started(&fake, "/ui/issues").await;
    let r = s.get(&callback, &[("cookie", &pending)]).await;
    assert_eq!((r.status, r.header("location")), (303, "/ui/issues"));
    let cookies: Vec<_> = r.headers.get_all("set-cookie").iter().collect();
    let max_age = format!("Max-Age={}", SESSION_MS / 1000);
    let session = cookies[0].to_str().unwrap();
    host_only_secure_and_kept_from_scripts(session, "__Host-davy_session=", &max_age);
    assert!(
        cookies[1]
            .to_str()
            .unwrap()
            .starts_with("__Host-davy_oidc=;")
    );
    assert_eq!(s.email_of(&r.cookie()).await.as_deref(), Some(EMAIL));
}

#[tokio::test]
async fn a_state_or_a_callback_works_once() {
    let (s, fake) = sso(|_| {}).await;
    s.invite(EMAIL, crate::time::now_ms());
    let (pending, callback) = s.started(&fake, "/ui/").await;
    assert_eq!(s.back(&pending, &callback).await.0, "/ui/");
    let again = s.back(&pending, &callback).await;
    assert_eq!(again.0, "/ui/login?failed=expired");
    let (pending, callback) = s.started(&fake, "/ui/").await;
    let forged = callback.replace("&state=", "&state=x");
    assert_eq!(
        s.back(&pending, &forged).await.0,
        "/ui/login?failed=expired"
    );
    assert_eq!(
        s.back(&pending, &callback).await.0,
        "/ui/login?failed=expired"
    );
}

#[tokio::test]
async fn a_callback_this_browser_did_not_start_is_refused() {
    let (s, fake) = sso(|_| {}).await;
    s.invite(EMAIL, crate::time::now_ms());
    let (_, callback) = s.started(&fake, "/ui/").await;
    let r = s.get(&callback, &[]).await;
    assert_eq!(r.header("location"), "/ui/login?failed=expired");
    let (pending, _) = s.started(&fake, "/ui/").await;
    let denied = "/ui/api/oidc/callback?error=access_denied";
    assert_eq!(s.back(&pending, denied).await.0, "/ui/login?failed=expired");
}

#[tokio::test]
async fn a_refusal_at_the_provider_is_denied() {
    let (s, fake) = sso(|_| {}).await;
    let (pending, callback) = s.started(&fake, "/ui/").await;
    let state = callback.split("&state=").nth(1).unwrap();
    let denied = format!("/ui/api/oidc/callback?error=access_denied&state={state}");
    assert_eq!(s.back(&pending, &denied).await.0, "/ui/login?failed=denied");
}

#[tokio::test]
async fn next_never_leaves_davy() {
    let (s, fake) = sso(|_| {}).await;
    s.invite(EMAIL, crate::time::now_ms());
    for next in [
        "https://evil.example/",
        "//evil.example/ui/",
        "/ui/../logout",
    ] {
        let encoded: String = url::form_urlencoded::byte_serialize(next.as_bytes()).collect();
        let (pending, callback) = s.started(&fake, &encoded).await;
        assert_eq!(s.back(&pending, &callback).await.0, "/ui/", "{next}");
    }
}

#[tokio::test]
async fn an_unknown_email_gets_a_user_only_when_new_people_may_join() {
    let (s, fake) = sso(|_| {}).await;
    let (pending, callback) = s.started(&fake, "/ui/").await;
    assert_eq!(
        s.back(&pending, &callback).await.0,
        "/ui/login?failed=unknown"
    );
    let (s, fake) = sso(|c| {
        c.domains = vec!["example.com".to_owned()];
        c.new_people = true;
    })
    .await;
    let (pending, callback) = s.started(&fake, "/ui/").await;
    let (to, session) = s.back(&pending, &callback).await;
    assert_eq!(to, "/ui/");
    assert_eq!(s.email_of(&session).await.as_deref(), Some(EMAIL));
}

#[tokio::test]
async fn a_second_account_with_the_same_email_is_refused() {
    let (s, fake) = sso(|_| {}).await;
    s.invite(EMAIL, crate::time::now_ms());
    let (pending, callback) = s.started(&fake, "/ui/").await;
    assert_eq!(s.back(&pending, &callback).await.0, "/ui/");
    fake.with(|p| p.claims = json!({"sub": "subject-2"}).as_object().unwrap().clone());
    let (pending, callback) = s.started(&fake, "/ui/").await;
    assert_eq!(
        s.back(&pending, &callback).await.0,
        "/ui/login?failed=linked"
    );
}

#[tokio::test]
async fn with_passwords_off_only_the_provider_signs_in() {
    let (s, fake) = sso(|c| c.passwords = false).await;
    let old = s.person(EMAIL, crate::time::now_ms());
    assert_eq!(s.email_of(&old).await, None, "a password session ends");
    let r = s.login(EMAIL, PASSWORD).await;
    assert_eq!(
        (r.status, r.body),
        (403, json!({"error": "This Davy signs in with Test only"}))
    );
    let options = s.get("/ui/api/sign-in", &[]).await;
    assert_eq!(
        options.body,
        json!({"provider": "Test", "passwords": false})
    );
    let (pending, callback) = s.started(&fake, "/ui/").await;
    let (_, session) = s.back(&pending, &callback).await;
    assert_eq!(s.email_of(&session).await.as_deref(), Some(EMAIL));
    let body = json!({"current": PASSWORD, "new": "another long password"});
    let r = s
        .post("/ui/api/account/password", &[("cookie", &session)], &body)
        .await;
    assert_eq!(r.status, 403);
}

#[tokio::test]
async fn without_a_provider_the_routes_say_so() {
    let s = super::ui();
    let options = s.get("/ui/api/sign-in", &[]).await;
    assert_eq!(options.body, json!({"provider": null, "passwords": true}));
    for uri in ["/ui/api/oidc/start", "/ui/api/oidc/callback?code=x&state=y"] {
        assert_eq!(s.get(uri, &[]).await.status, 404, "{uri}");
    }
}

#[tokio::test]
async fn started_sign_ins_are_capped_and_the_oldest_goes() {
    let (s, fake) = sso(|_| {}).await;
    s.invite(EMAIL, crate::time::now_ms());
    let sso = s.local.sso.as_ref().unwrap();
    let (first, first_back) = s.started(&fake, "/ui/").await;
    sso.age(1);
    let (second, second_back) = s.started(&fake, "/ui/").await;
    sso.fill(MAX_PENDING - 1, crate::time::now_ms() + 1000);
    assert_eq!(sso.pending(), MAX_PENDING);
    assert_eq!(
        s.back(&first, &first_back).await.0,
        "/ui/login?failed=expired"
    );
    assert_eq!(s.back(&second, &second_back).await.0, "/ui/");
}

#[tokio::test]
async fn the_pending_cookie_is_host_only_secure_and_kept_from_scripts() {
    let (s, _fake) = sso(|_| {}).await;
    let r = s.get("/ui/api/oidc/start?next=/ui/", &[]).await;
    let set = r.header("set-cookie");
    host_only_secure_and_kept_from_scripts(set, "__Host-davy_oidc=", "Max-Age=600");
}

/// Checks that the cookie `set` holds a value after `name`, and has no
/// `Domain` and exactly the attributes that keep it on this host, over
/// TLS, from scripts and from other sites' posts, for `max_age`.
#[track_caller]
fn host_only_secure_and_kept_from_scripts(set: &str, name: &str, max_age: &str) {
    let mut attributes: Vec<&str> = set.split("; ").collect();
    let value = attributes.remove(0);
    assert!(value.starts_with(name) && value.len() > 30, "{set}");
    attributes.sort_unstable();
    assert_eq!(
        attributes,
        ["HttpOnly", max_age, "Path=/", "SameSite=Lax", "Secure"]
    );
}

#[tokio::test]
async fn a_long_next_becomes_the_home_page() {
    let (s, fake) = sso(|_| {}).await;
    s.invite(EMAIL, crate::time::now_ms());
    let longest = format!("/ui/{}", "a".repeat(MAX_NEXT - 4));
    let (pending, callback) = s.started(&fake, &longest).await;
    assert_eq!(s.back(&pending, &callback).await.0, longest);
    let longer = format!("{longest}a");
    let (pending, callback) = s.started(&fake, &longer).await;
    assert_eq!(s.back(&pending, &callback).await.0, "/ui/");
    // Counted once made whole: 700 "é" are 1,400 bytes, 4,200 encoded.
    let accents = format!("/ui/{}", "\u{e9}".repeat(700));
    let encoded: String = url::form_urlencoded::byte_serialize(accents.as_bytes()).collect();
    let (pending, callback) = s.started(&fake, &encoded).await;
    assert_eq!(s.back(&pending, &callback).await.0, "/ui/");
}

#[tokio::test]
async fn a_failed_sign_in_is_logged_once_per_10_seconds() {
    let (s, _fake) = sso(|_| {}).await;
    let sso = s.local.sso.as_ref().unwrap();
    assert_eq!(sso.warned.may(0), Some(0));
    assert_eq!(sso.warned.may(1), None);
    assert_eq!(sso.warned.may(9_999), None);
    assert_eq!(sso.warned.may(10_000), Some(2));
    assert_eq!(sso.warned.may(10_001), None);
}

#[tokio::test]
async fn a_start_with_passwords_off_ends_password_sessions() {
    let (s, fake) = sso(|_| {}).await;
    let old = s.person(EMAIL, crate::time::now_ms());
    assert_eq!(s.email_of(&old).await.as_deref(), Some(EMAIL));
    let db = rusqlite::Connection::open(s.db.path().unwrap()).unwrap();
    let restarted = super::Local::new(db, s.writer.ui.clone())
        .with_sso(Some(provider(&fake, |c| c.passwords = false)))
        .unwrap();
    drop(restarted);
    let count = "SELECT count(*) FROM sessions WHERE ends_at IS NULL";
    let left: i64 = s.db.query_row(count, [], |r| r.get(0)).unwrap();
    assert_eq!(left, 0);
}

#[tokio::test]
async fn a_start_without_the_provider_or_with_another_issuer_ends_its_sessions() {
    let (s, fake) = sso(|_| {}).await;
    s.invite(EMAIL, crate::time::now_ms());
    let password = s.person("bob@example.com", crate::time::now_ms());
    let restart = |provider: Option<Provider>| {
        let db = rusqlite::Connection::open(s.db.path().unwrap()).unwrap();
        drop(super::Local::new(db, s.writer.ui.clone()).with_sso(provider));
    };
    let (pending, callback) = s.started(&fake, "/ui/").await;
    let session = s.back(&pending, &callback).await.1;
    restart(Some(provider(&fake, |c| {
        c.label = "Same issuer".to_owned();
    })));
    assert_eq!(s.email_of(&session).await.as_deref(), Some(EMAIL));
    restart(Some(provider(&fake, |c| {
        c.issuer = "https://login.example.com".to_owned();
    })));
    assert_eq!(s.email_of(&session).await, None);
    let (pending, callback) = s.started(&fake, "/ui/").await;
    let session = s.back(&pending, &callback).await.1;
    assert_eq!(s.email_of(&session).await.as_deref(), Some(EMAIL));
    restart(None);
    assert_eq!(s.email_of(&session).await, None);
    let bob = s.email_of(&password).await;
    assert_eq!(bob.as_deref(), Some("bob@example.com"));
}

/// A session of [`EMAIL`] from `fake`, whose person is linked to
/// `https://login.example.com` too, and a start with that issuer after
/// `before` changed the data.
async fn linked_to_both_then_restarted(before: &str) -> Option<String> {
    let (s, fake) = sso(|_| {}).await;
    s.invite(EMAIL, crate::time::now_ms());
    let (pending, callback) = s.started(&fake, "/ui/").await;
    let session = s.back(&pending, &callback).await.1;
    s.db.execute(
        "INSERT INTO identities(user_id,issuer,subject,created_at) SELECT id,'https://login.example.com','other',0 FROM users",
        [],
    )
    .unwrap();
    s.db.execute_batch(before).unwrap();
    let db = rusqlite::Connection::open(s.db.path().unwrap()).unwrap();
    drop(
        super::Local::new(db, s.writer.ui.clone()).with_sso(Some(provider(&fake, |c| {
            c.issuer = "https://login.example.com".to_owned();
        }))),
    );
    s.email_of(&session).await
}

#[tokio::test]
async fn a_start_with_another_issuer_ends_its_sessions_of_a_person_linked_to_both() {
    assert_eq!(linked_to_both_then_restarted("").await, None);
}

#[tokio::test]
async fn a_start_with_another_issuer_keeps_a_session_without_an_issuer_of_a_person_linked_to_both()
{
    let opened_by_0_12_0 = "UPDATE sessions SET roles_issuer=NULL";
    let kept = linked_to_both_then_restarted(opened_by_0_12_0).await;
    assert_eq!(kept.as_deref(), Some(EMAIL));
}

#[tokio::test]
async fn a_callback_waits_in_the_queue_of_password_logins() {
    let (s, fake) = sso(|_| {}).await;
    s.invite(EMAIL, crate::time::now_ms());
    let (pending, callback) = s.started(&fake, "/ui/").await;
    let all = u32::try_from(crate::ui::session::HASH_QUEUE).unwrap();
    let held = s.local.queue.try_acquire_many(all).unwrap();
    assert_eq!(s.back(&pending, &callback).await.0, "/ui/login?failed=busy");
    assert_eq!(fake.with(|p| p.token_requests), 0);
    drop(held);
}

#[tokio::test]
#[expect(
    clippy::await_holding_lock,
    reason = "the lock keeps other tests' sinks out for the whole test, and no task of this runtime takes it"
)]
async fn sign_ins_and_people_turned_away_are_logged() {
    let _lock = crate::self_report::install_lock();
    let (sink, lines) = crate::self_report::Sink::unlimited(64);
    let _installed = crate::self_report::install(&sink);
    let (mut s, fake) = sso(|_| {}).await;
    s.app = super::connected(s.app, "192.0.2.5");
    let back = async |claims: serde_json::Value| {
        fake.with(|p| p.claims = claims.as_object().unwrap().clone());
        let (pending, callback) = s.started(&fake, "/ui/").await;
        s.back(&pending, &callback).await.0
    };
    assert_eq!(back(json!({})).await, "/ui/login?failed=unknown");
    s.invite(EMAIL, crate::time::now_ms());
    assert_eq!(back(json!({})).await, "/ui/");
    let other = json!({"sub": "subject-2"});
    assert_eq!(back(other).await, "/ui/login?failed=linked");
    let unverified = json!({"email_verified": false});
    assert_eq!(back(unverified).await, "/ui/login?failed=unverified");
    let issuer = format!("{:?}", fake.issuer);
    let logged: Vec<String> = lines
        .try_iter()
        .filter(|l| l.component == "oidc" && l.message.contains(&issuer))
        .map(|l| l.message)
        .collect();
    let refused = format!("a sign-in from 192.0.2.5 through {issuer} was refused");
    assert_eq!(
        logged,
        [
            format!("{refused} (unknown): no user has this e-mail"),
            format!("a person signed in from 192.0.2.5 through {issuer}"),
            format!("{refused} (linked): the user signs in as another account of the provider"),
            format!("{refused} (unverified): the token has no verified e-mail"),
        ]
    );
    let bans: Vec<_> = logged.iter().map(|l| super::banned("oidc", l)).collect();
    let host = Some("192.0.2.5".to_owned());
    assert_eq!(bans, [host.clone(), None, host.clone(), host]);
}
