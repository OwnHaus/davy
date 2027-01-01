//! Back-channel logout against the in-process fake provider: each refusal
//! rule of "Back-channel logout" in docs/design.md, and what a logout ends.

use super::oidc::sso;
use super::{NO_HASH_WAIT, Reply, Ui, build};
use crate::{
    oidc::{
        Config, Provider,
        fake::{CLIENT_ID, CLIENT_SECRET, EMAIL, Fake, Sign},
    },
    ui::oidc_logout::{MAX_BODY, ROUTE},
};
use axum::{
    body::{Body, Bytes},
    http::{Request, header},
};
use serde_json::{Value, json};
use std::sync::{
    Arc,
    atomic::{AtomicI64, Ordering},
};

const FORM: &str = "application/x-www-form-urlencoded";

#[path = "oidc_logout_busy_tests.rs"]
mod busy;

impl Ui {
    /// Posts `body` as the provider's server does: no cookie, no `Origin`.
    async fn post_form(&self, content_type: &str, body: String) -> Reply {
        let req = Request::builder()
            .method("POST")
            .uri(ROUTE)
            .header(header::HOST, "davy.example")
            .header(header::CONTENT_TYPE, content_type)
            .body(Body::from(body))
            .unwrap();
        self.send(req).await
    }

    async fn logout(&self, token: &str) -> Reply {
        self.post_form(FORM, format!("logout_token={token}")).await
    }

    /// A session opened through the provider, as the next ID token says.
    async fn signed_in(&self, fake: &Fake, claims: Value) -> String {
        fake.with(|p| p.claims = claims.as_object().unwrap().clone());
        let (pending, callback) = self.started(fake, "/ui/").await;
        let (to, session) = self.back(&pending, &callback).await;
        assert_eq!(to, "/ui/");
        session
    }

    async fn sign_in_fails(&self, fake: &Fake, claims: Value) -> String {
        fake.with(|p| p.claims = claims.as_object().unwrap().clone());
        let (pending, callback) = self.started(fake, "/ui/").await;
        self.back(&pending, &callback).await.0
    }

    fn sessions(&self) -> i64 {
        let count = "SELECT count(*) FROM sessions";
        self.db.query_row(count, [], |r| r.get(0)).unwrap()
    }
}

/// Davy with the fake provider and a wall clock that runs ahead by the
/// milliseconds the returned value holds.
async fn walled() -> (Ui, Fake, Arc<AtomicI64>) {
    let fake = Fake::start().await;
    let config = Config {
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
    let skew = Arc::new(AtomicI64::new(0));
    let ahead = Arc::clone(&skew);
    let wall = Box::new(move || crate::time::now_ms() + ahead.load(Ordering::Relaxed));
    let public_url = url::Url::parse("https://davy.example/").unwrap();
    let provider =
        Provider::with_wall(config, CLIENT_SECRET.to_owned(), &public_url, wall).unwrap();
    (build(NO_HASH_WAIT, Some(provider)), fake, skew)
}

fn token(fake: &Fake, changes: &Value) -> String {
    fake.with(|p| p.logout_token(changes))
}

#[track_caller]
fn refused(r: &Reply, case: &str) {
    assert_eq!(
        (r.status, &r.body, r.header("cache-control")),
        (400, &json!({"error": "invalid_request"}), "no-store"),
        "{case}"
    );
}

#[tokio::test]
async fn a_logout_token_that_breaks_a_rule_is_refused() {
    let (s, fake) = sso(|_| {}).await;
    s.invite(EMAIL, crate::time::now_ms());
    let session = s.signed_in(&fake, json!({})).await;
    let now = crate::time::now_ms() / 1000;
    let event = "http://schemas.openid.net/event/backchannel-logout";
    let cases = [
        (
            "another issuer",
            json!({"iss": "https://login.example.com"}),
        ),
        ("another audience", json!({"aud": "another-client"})),
        ("issued in the future", json!({"iat": now + 120})),
        ("issued too long ago", json!({"iat": now - 700})),
        ("expired", json!({"exp": now - 120})),
        ("no jti", json!({"jti": null})),
        ("an empty jti", json!({"jti": ""})),
        ("no events", json!({"events": null})),
        (
            "another event",
            json!({"events": {"https://example.com/other": {}}}),
        ),
        (
            "an event that is no object",
            json!({"events": {event: true}}),
        ),
        ("neither sub nor sid", json!({"sub": null})),
        ("a sub that is no string", json!({"sub": 7})),
        ("an empty sid", json!({"sid": ""})),
        ("a nonce", json!({"nonce": "n"})),
        ("another azp", json!({"azp": "another-client"})),
        ("an azp that is no string", json!({"azp": 7})),
        (
            "several audiences and no azp",
            json!({"aud": [CLIENT_ID, "another-client"]}),
        ),
        ("not before the future", json!({"nbf": now + 120})),
        ("an nbf that is a string", json!({"nbf": now.to_string()})),
        ("an nbf that is no number", json!({"nbf": true})),
        ("no exp", json!({"exp": null})),
        ("no iat", json!({"iat": null})),
        ("a jti of 256 characters", json!({"jti": "j".repeat(256)})),
        ("a sub of 256 characters", json!({"sub": "s".repeat(256)})),
        ("a sid of 256 characters", json!({"sid": "s".repeat(256)})),
        ("a sid that is no string", json!({"sid": 7})),
    ];
    for (case, changes) in cases {
        refused(&s.logout(&token(&fake, &changes)).await, case);
    }
    assert_eq!(s.email_of(&session).await.as_deref(), Some(EMAIL));
}

#[tokio::test]
async fn a_logout_token_whose_header_or_signature_is_wrong_is_refused() {
    let (s, fake) = sso(|_| {}).await;
    s.invite(EMAIL, crate::time::now_ms());
    let session = s.signed_in(&fake, json!({})).await;
    let kinds = [
        ("typ at+jwt", json!("at+jwt"), Sign::Ec(0)),
        (
            "typ application/jose",
            json!("application/jose"),
            Sign::Ec(0),
        ),
        ("typ that is no string", json!(7), Sign::Ec(0)),
        ("unsigned", json!("logout+jwt"), Sign::Unsigned),
        (
            "HS256 with the RSA key",
            json!("logout+jwt"),
            Sign::HmacWithRsa(0),
        ),
    ];
    for (case, typ, sign) in kinds {
        let signed = fake.with(|p| {
            p.logout_typ = typ;
            p.sign = sign;
            p.logout_token(&json!({}))
        });
        refused(&s.logout(&signed).await, case);
    }
    fake.with(|p| {
        p.logout_typ = json!("logout+jwt");
        p.sign = Sign::Rsa(0);
    });
    let good = token(&fake, &json!({}));
    let (signed, signature) = good.rsplit_once('.').unwrap();
    let flipped = if signature.starts_with('A') { 'B' } else { 'A' };
    let forged = format!("{signed}.{flipped}{}", &signature[1..]);
    refused(&s.logout(&forged).await, "a forged signature");
    let id_token = fake.with(|p| p.token("n"));
    refused(&s.logout(&id_token).await, "an ID token");
    assert_eq!(s.email_of(&session).await.as_deref(), Some(EMAIL));
}

#[tokio::test]
async fn a_logout_token_of_each_allowed_shape_is_taken() {
    let (s, fake) = sso(|_| {}).await;
    let typs = [
        json!(null),
        json!("logout+jwt"),
        json!("application/logout+jwt"),
        json!("LOGOUT+JWT"),
        json!("JWT"),
        json!("jwt"),
        json!("application/jwt"),
    ];
    for typ in typs {
        let signed = fake.with(|p| {
            p.logout_typ = typ.clone();
            p.logout_token(&json!({}))
        });
        assert_eq!(s.logout(&signed).await.status, 200, "typ {typ}");
    }
    fake.with(|p| p.logout_typ = json!("logout+jwt"));
    let claims = [
        json!({"aud": [CLIENT_ID]}),
        json!({"aud": [CLIENT_ID, "another-client"], "azp": CLIENT_ID}),
        json!({"azp": CLIENT_ID}),
        json!({"sid": "s".repeat(255), "jti": "j".repeat(255)}),
    ];
    for changes in claims {
        let r = s.logout(&token(&fake, &changes)).await;
        assert_eq!(r.status, 200, "{changes}");
    }
}

#[tokio::test]
async fn a_logout_token_whose_optional_claims_are_null_is_taken() {
    let (s, fake) = sso(|_| {}).await;
    let cases = [
        ("sid", json!({})),
        ("azp", json!({})),
        ("nbf", json!({})),
        ("sub", json!({"sid": "sid-1"})),
    ];
    for (null, changes) in cases {
        let signed = fake.with(|p| {
            p.nulls = vec![null];
            p.logout_token(&changes)
        });
        assert_eq!(s.logout(&signed).await.status, 200, "{null} is null");
    }
}

#[tokio::test]
async fn a_logout_token_with_a_null_nonce_or_only_null_subjects_is_refused() {
    let (s, fake) = sso(|_| {}).await;
    let cases = [
        ("a nonce that is null", vec!["nonce"]),
        ("sub and sid that are null", vec!["sub", "sid"]),
    ];
    for (case, nulls) in cases {
        let signed = fake.with(|p| {
            p.nulls = nulls;
            p.logout_token(&json!({}))
        });
        refused(&s.logout(&signed).await, case);
    }
}

#[tokio::test]
async fn a_body_that_is_not_one_logout_token_in_a_form_is_refused() {
    let (s, fake) = sso(|_| {}).await;
    let good = token(&fake, &json!({}));
    let json_body = json!({"logout_token": good}).to_string();
    refused(&s.post_form("application/json", json_body).await, "JSON");
    refused(
        &s.post_form(FORM, "token=x".to_owned()).await,
        "no logout_token",
    );
    let two = format!("logout_token={good}&logout_token={good}");
    refused(&s.post_form(FORM, two).await, "two logout_tokens");
    let padding = "a".repeat(MAX_BODY);
    let big = format!("logout_token={good}&padding={padding}");
    refused(&s.post_form(FORM, big.clone()).await, "larger than 16 KiB");
    let chunks: Vec<Result<Bytes, std::io::Error>> = big
        .into_bytes()
        .chunks(1024)
        .map(|c| Ok(Bytes::copy_from_slice(c)))
        .collect();
    let chunked = Request::builder()
        .method("POST")
        .uri(ROUTE)
        .header(header::HOST, "davy.example")
        .header(header::CONTENT_TYPE, FORM)
        .body(Body::from_stream(futures::stream::iter(chunks)))
        .unwrap();
    assert_eq!(chunked.headers().get(header::CONTENT_LENGTH), None);
    refused(&s.send(chunked).await, "chunked, larger than 16 KiB");
    assert_eq!(s.logout(&good).await.status, 200, "the token was not taken");
}

#[tokio::test]
async fn a_logout_by_subject_ends_every_provider_session_of_that_person_only() {
    let (s, fake) = sso(|_| {}).await;
    let password = s.person(EMAIL, crate::time::now_ms());
    let first = s.signed_in(&fake, json!({})).await;
    let second = s.signed_in(&fake, json!({})).await;
    s.invite("bob@example.com", crate::time::now_ms());
    let bob = json!({"sub": "subject-2", "email": "bob@example.com"});
    let bob = s.signed_in(&fake, bob).await;
    let r = s.logout(&token(&fake, &json!({}))).await;
    assert_eq!(
        (r.status, &r.body, r.header("cache-control")),
        (200, &Value::Null, "no-store")
    );
    assert_eq!(s.email_of(&first).await, None);
    assert_eq!(s.email_of(&second).await, None);
    assert_eq!(s.email_of(&password).await.as_deref(), Some(EMAIL));
    let bob = s.email_of(&bob).await;
    assert_eq!(bob.as_deref(), Some("bob@example.com"));
}

#[tokio::test]
async fn with_passwords_off_a_logout_by_subject_ends_password_sessions_too() {
    let (s, fake) = sso(|c| c.passwords = false).await;
    s.person(EMAIL, crate::time::now_ms());
    s.signed_in(&fake, json!({})).await;
    assert_eq!(s.sessions(), 2);
    assert_eq!(s.logout(&token(&fake, &json!({}))).await.status, 200);
    assert_eq!(s.sessions(), 0);
}

#[tokio::test]
async fn a_logout_by_session_id_ends_only_that_session() {
    let (s, fake) = sso(|_| {}).await;
    s.invite(EMAIL, crate::time::now_ms());
    let first = s.signed_in(&fake, json!({"sid": "sid-1"})).await;
    let second = s.signed_in(&fake, json!({"sid": "sid-2"})).await;
    let r = s.logout(&token(&fake, &json!({"sid": "sid-1"}))).await;
    assert_eq!(r.status, 200);
    assert_eq!(s.email_of(&first).await, None);
    assert_eq!(s.email_of(&second).await.as_deref(), Some(EMAIL));
    let r = s
        .logout(&token(&fake, &json!({"sub": null, "sid": "sid-2"})))
        .await;
    assert_eq!(r.status, 200);
    assert_eq!(s.email_of(&second).await, None);
}

#[tokio::test]
async fn a_logout_for_no_session_is_taken() {
    let (s, fake) = sso(|_| {}).await;
    let r = s.logout(&token(&fake, &json!({"sub": "nobody"}))).await;
    assert_eq!((r.status, r.body), (200, Value::Null));
}

#[tokio::test]
async fn a_logout_token_works_once() {
    let (s, fake) = sso(|_| {}).await;
    let once = token(&fake, &json!({}));
    assert_eq!(s.logout(&once).await.status, 200);
    refused(&s.logout(&once).await, "replayed");
}

#[tokio::test]
async fn one_logout_token_posted_twice_at_once_is_taken_once() {
    let (s, fake) = sso(|_| {}).await;
    let once = token(&fake, &json!({}));
    let (a, b) = tokio::join!(s.logout(&once), s.logout(&once));
    let mut statuses = [a.status, b.status];
    statuses.sort_unstable();
    assert_eq!(statuses, [200, 400]);
}

#[tokio::test]
async fn a_logout_whose_write_failed_can_be_sent_again() {
    let (s, fake) = sso(|_| {}).await;
    s.invite(EMAIL, crate::time::now_ms());
    let session = s.signed_in(&fake, json!({})).await;
    let keep =
        "CREATE TRIGGER keep BEFORE DELETE ON sessions BEGIN SELECT RAISE(ABORT, 'kept'); END";
    s.db.execute_batch(keep).unwrap();
    let once = token(&fake, &json!({}));
    let r = s.logout(&once).await;
    assert_eq!(
        (r.status, &r.body),
        (
            500,
            &json!({"error": "internal error, the server log says more"})
        )
    );
    assert_eq!(s.email_of(&session).await.as_deref(), Some(EMAIL));
    s.db.execute_batch("DROP TRIGGER keep").unwrap();
    assert_eq!(s.logout(&once).await.status, 200);
    assert_eq!(s.email_of(&session).await, None);
}

#[tokio::test]
async fn a_logout_by_subject_and_sid_ends_that_persons_sessions_without_sid() {
    let (s, fake) = sso(|_| {}).await;
    let password = s.person(EMAIL, crate::time::now_ms());
    let old = s.signed_in(&fake, json!({})).await;
    let other = s.signed_in(&fake, json!({"sid": "sid-2"})).await;
    s.invite("bob@example.com", crate::time::now_ms());
    let bob = json!({"sub": "subject-2", "email": "bob@example.com"});
    let bob = s.signed_in(&fake, bob).await;
    let r = s.logout(&token(&fake, &json!({"sid": "sid-1"}))).await;
    assert_eq!(r.status, 200);
    assert_eq!(s.email_of(&old).await, None);
    assert_eq!(s.email_of(&other).await.as_deref(), Some(EMAIL));
    assert_eq!(s.email_of(&password).await.as_deref(), Some(EMAIL));
    let bob = s.email_of(&bob).await;
    assert_eq!(bob.as_deref(), Some("bob@example.com"));
}

#[tokio::test]
async fn a_logout_by_subject_and_sid_of_another_person_ends_nothing() {
    let (s, fake) = sso(|_| {}).await;
    s.invite(EMAIL, crate::time::now_ms());
    let alice = s.signed_in(&fake, json!({"sid": "sid-a"})).await;
    s.invite("bob@example.com", crate::time::now_ms());
    let bob = json!({"sub": "subject-2", "email": "bob@example.com", "sid": "sid-1"});
    let bob = s.signed_in(&fake, bob).await;
    let r = s.logout(&token(&fake, &json!({"sid": "sid-1"}))).await;
    assert_eq!(r.status, 200);
    assert_eq!(s.email_of(&alice).await.as_deref(), Some(EMAIL));
    let bob = s.email_of(&bob).await;
    assert_eq!(bob.as_deref(), Some("bob@example.com"));
}

#[tokio::test]
async fn an_id_token_whose_sid_is_not_a_short_string_is_refused() {
    let (s, fake) = sso(|_| {}).await;
    s.invite(EMAIL, crate::time::now_ms());
    for sid in [json!(7), json!(""), json!("s".repeat(256))] {
        let failed = s.sign_in_fails(&fake, json!({"sid": sid})).await;
        assert_eq!(failed, "/ui/login?failed=token", "{sid}");
    }
    assert_eq!(s.sessions(), 0);
}

#[track_caller]
fn later(r: &Reply, retry_after: &str, case: &str) {
    assert_eq!(
        (r.status, &r.body, r.header("retry-after")),
        (
            503,
            &json!({"error": "temporarily_unavailable"}),
            retry_after
        ),
        "{case}"
    );
}

#[tokio::test]
async fn a_provider_that_cannot_be_read_answers_503() {
    let (s, fake) = sso(|_| {}).await;
    fake.with(|p| p.document = Some(json!({"issuer": "https://elsewhere.example"})));
    let once = token(&fake, &json!({}));
    later(&s.logout(&once).await, "30", "no discovery");
}

#[tokio::test]
async fn an_unknown_kid_fetches_the_keys_again_once_per_30_seconds() {
    let (s, fake, skew) = walled().await;
    assert_eq!(s.logout(&token(&fake, &json!({}))).await.status, 200);
    assert_eq!(fake.with(|p| p.key_fetches), 1);
    let rotated = fake.with(|p| {
        p.published.push("ec-2".to_owned());
        p.sign = Sign::Ec(1);
        p.logout_token(&json!({}))
    });
    later(&s.logout(&rotated).await, "30", "within 30 seconds");
    assert_eq!(fake.with(|p| p.key_fetches), 1);
    skew.store(30_000, Ordering::Relaxed);
    assert_eq!(s.logout(&rotated).await.status, 200);
    assert_eq!(fake.with(|p| p.key_fetches), 2);
    let unknown = fake.with(|p| {
        p.kid = Some("nobody-has-it".to_owned());
        p.logout_token(&json!({}))
    });
    later(
        &s.logout(&unknown).await,
        "30",
        "an unknown kid within 30 s",
    );
    assert_eq!(fake.with(|p| p.key_fetches), 2);
    skew.store(60_000, Ordering::Relaxed);
    refused(&s.logout(&unknown).await, "an unknown kid after a fetch");
    assert_eq!(fake.with(|p| p.key_fetches), 3);
}

#[tokio::test]
async fn a_key_the_provider_dropped_stops_signing_logouts_within_the_hour() {
    let (s, fake, skew) = walled().await;
    assert_eq!(s.logout(&token(&fake, &json!({}))).await.status, 200);
    fake.with(|p| {
        p.published = vec!["rsa-2".to_owned()];
        p.skew_s = 61 * 60;
    });
    skew.store(61 * 60 * 1000, Ordering::Relaxed);
    let dropped = token(&fake, &json!({}));
    refused(&s.logout(&dropped).await, "a dropped key after an hour");
    assert_eq!(fake.with(|p| p.key_fetches), 2);
}

#[tokio::test]
async fn keys_older_than_an_hour_sign_no_logout_while_their_fetch_fails() {
    let (s, fake, skew) = walled().await;
    assert_eq!(s.logout(&token(&fake, &json!({}))).await.status, 200);
    fake.with(|p| {
        p.keys_padding = 256 * 1024;
        p.skew_s = 61 * 60;
    });
    skew.store(61 * 60 * 1000, Ordering::Relaxed);
    let first = token(&fake, &json!({}));
    later(&s.logout(&first).await, "30", "the fetch fails");
    let again = token(&fake, &json!({}));
    later(&s.logout(&again).await, "30", "before the next fetch");
    assert_eq!(fake.with(|p| p.key_fetches), 2);
}

#[tokio::test]
async fn a_logout_token_without_kid_is_refused_when_two_cached_keys_fit() {
    let (s, fake) = sso(|_| {}).await;
    fake.with(|p| p.published.push("rsa-2".to_owned()));
    assert_eq!(s.logout(&token(&fake, &json!({}))).await.status, 200);
    let bare = fake.with(|p| {
        p.no_kid = true;
        p.logout_token(&json!({}))
    });
    refused(&s.logout(&bare).await, "no kid and two RSA keys");
    assert_eq!(fake.with(|p| p.key_fetches), 1);
}

#[tokio::test]
async fn an_id_token_issued_before_a_logout_by_subject_is_refused() {
    let (s, fake) = sso(|_| {}).await;
    s.invite(EMAIL, crate::time::now_ms());
    let now = crate::time::now_ms() / 1000;
    let r = s.logout(&token(&fake, &json!({"iat": now + 30}))).await;
    assert_eq!(r.status, 200);
    let before = json!({"iat": now});
    let failed = s.sign_in_fails(&fake, before).await;
    assert_eq!(failed, "/ui/login?failed=ended");
    assert_eq!(s.sessions(), 0);
    s.signed_in(&fake, json!({"iat": now + 31})).await;
}

#[tokio::test]
async fn an_id_token_with_a_session_id_a_logout_ended_is_refused() {
    let (s, fake) = sso(|_| {}).await;
    s.invite(EMAIL, crate::time::now_ms());
    let r = s.logout(&token(&fake, &json!({"sid": "sid-1"}))).await;
    assert_eq!(r.status, 200);
    let failed = s.sign_in_fails(&fake, json!({"sid": "sid-1"})).await;
    assert_eq!(failed, "/ui/login?failed=ended");
    s.signed_in(&fake, json!({"sid": "sid-2"})).await;
}

#[tokio::test]
async fn a_logout_refuses_id_tokens_for_721_seconds() {
    let (s, fake, skew) = walled().await;
    s.invite(EMAIL, crate::time::now_ms());
    let ended = json!({"sid": "sid-1"});
    assert_eq!(s.logout(&token(&fake, &ended)).await.status, 200);
    let later = |ms: i64| {
        skew.store(ms, Ordering::Relaxed);
        fake.with(|p| p.skew_s = ms / 1000);
    };
    later(720_000);
    let failed = s.sign_in_fails(&fake, ended.clone()).await;
    assert_eq!(failed, "/ui/login?failed=ended");
    later(721_000);
    s.signed_in(&fake, ended).await;
}

#[tokio::test]
async fn only_a_post_to_the_logout_route_passes_the_write_guard() {
    let (s, _fake) = sso(|_| {}).await;
    let guard = json!({"error": "a write needs Content-Type: application/json and Origin: https://davy.example"});
    let cases = [
        ("PUT", ROUTE.to_owned()),
        ("DELETE", ROUTE.to_owned()),
        ("PATCH", ROUTE.to_owned()),
        ("POST", format!("{ROUTE}/")),
        ("POST", format!("{ROUTE}/x")),
        ("POST", "/ui/api/oidc/backchannel-logoutx".to_owned()),
        ("POST", "/ui/api/logout".to_owned()),
        ("POST", "/ui/api/login".to_owned()),
    ];
    for (method, uri) in cases {
        let req = Request::builder()
            .method(method)
            .uri(&uri)
            .header(header::HOST, "davy.example")
            .header(header::CONTENT_TYPE, FORM)
            .body(Body::from("logout_token=x"))
            .unwrap();
        let r = s.send(req).await;
        assert_eq!((r.status, &r.body), (403, &guard), "{method} {uri}");
    }
}

#[tokio::test]
async fn without_a_provider_the_logout_route_is_absent() {
    let s = super::ui();
    let r = s.post_form(FORM, "logout_token=x".to_owned()).await;
    assert_eq!(r.status, 403);
    let r = s.post(ROUTE, &[], &json!({})).await;
    assert_eq!((r.status, r.body), (401, json!({"error": "log in first"})));
}

#[tokio::test]
#[expect(
    clippy::await_holding_lock,
    reason = "the lock keeps other tests' sinks out for the whole test, and no task of this runtime takes it"
)]
async fn logouts_taken_and_refused_are_logged_and_not_banned() {
    let _lock = crate::self_report::install_lock();
    let (sink, lines) = crate::self_report::Sink::unlimited(64);
    let _installed = crate::self_report::install(&sink);
    let (mut s, fake) = sso(|_| {}).await;
    s.app = super::connected(s.app, "192.0.2.5");
    s.invite(EMAIL, crate::time::now_ms());
    s.signed_in(&fake, json!({})).await;
    let once = token(&fake, &json!({}));
    assert_eq!(s.logout(&once).await.status, 200);
    refused(&s.logout(&once).await, "replayed");
    let issuer = format!("{:?}", fake.issuer);
    let logged: Vec<String> = lines
        .try_iter()
        .filter(|l| l.message.contains(&issuer) || l.message.contains("192.0.2.5"))
        .map(|l| l.message)
        .collect();
    assert_eq!(
        logged,
        [
            format!("a person signed in from 192.0.2.5 through {issuer}"),
            format!("a logout from {issuer} ended 1 sessions"),
            "a logout from 192.0.2.5 was refused: its jti was taken before".to_owned(),
        ]
    );
    let bans: Vec<_> = logged.iter().map(|l| super::banned("oidc", l)).collect();
    assert_eq!(bans, [None, None, None]);
}

#[tokio::test]
#[expect(
    clippy::await_holding_lock,
    reason = "the lock keeps other tests' sinks out for the whole test, and no task of this runtime takes it"
)]
async fn refused_logouts_do_not_hide_a_failed_sign_in_from_the_log() {
    let _lock = crate::self_report::install_lock();
    let (sink, lines) = crate::self_report::Sink::unlimited(64);
    let _installed = crate::self_report::install(&sink);
    let (mut s, fake) = sso(|_| {}).await;
    s.app = super::connected(s.app, "192.0.2.5");
    s.invite(EMAIL, crate::time::now_ms());
    refused(&s.logout("junk").await, "junk");
    refused(&s.logout("junk").await, "junk again");
    let failed = s
        .sign_in_fails(&fake, json!({"aud": "another-client"}))
        .await;
    assert_eq!(failed, "/ui/login?failed=token");
    let logged: Vec<String> = lines
        .try_iter()
        .filter(|l| l.message.contains("192.0.2.5"))
        .map(|l| l.message)
        .collect();
    assert_eq!(
        logged,
        [
            "a logout from 192.0.2.5 was refused: its header cannot be read",
            "a sign-in from 192.0.2.5 failed: the ID token: aud does not hold the client id",
        ]
    );
}
