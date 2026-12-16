//! How people sign in, set a password, and end their sessions.

use super::{PASSWORD, ui};
use crate::{accounts::INVITE_MS, time, ui::account::next_page};
use serde_json::json;

#[tokio::test]
async fn login_answers_a_wrong_password_like_an_unknown_email() {
    let s = ui();
    s.person("ann@example.com", time::now_ms());
    let wrong = s.login("ann@example.com", "not the password").await;
    let unknown = s.login("nobody@example.com", PASSWORD).await;
    assert_eq!((wrong.status, &wrong.body), (unknown.status, &unknown.body));
    assert_eq!(wrong.body, json!({ "error": "wrong e-mail or password" }));
    assert_eq!(wrong.header("set-cookie"), "");
}

#[tokio::test]
async fn login_sets_a_host_only_cookie_and_keeps_next_inside_the_ui() {
    let s = ui();
    s.person("ann@example.com", time::now_ms());
    let body =
        json!({ "email": " Ann@Example.com", "password": PASSWORD, "next": "/ui/issues/5?x=1" });
    let r = s.post("/ui/api/login", &[], &body).await;
    assert_eq!(
        (r.status, &r.body),
        (
            200,
            &json!({ "email": "ann@example.com", "next": "/ui/issues/5?x=1" })
        )
    );
    let set = r.header("set-cookie");
    assert!(set.starts_with("__Host-davy_session="), "{set}");
    assert!(
        set.ends_with("; Path=/; Secure; HttpOnly; SameSite=Lax; Max-Age=7776000"),
        "{set}"
    );
    let me = s.get("/ui/api/me", &[("cookie", &r.cookie())]).await;
    assert_eq!(me.status, 200);
}

#[test]
fn next_is_ignored_unless_it_is_a_path_under_ui() {
    for (next, page) in [
        (None, "/ui/"),
        (Some("/ui/issues/5?x=1#top"), "/ui/issues/5?x=1#top"),
        (Some("/ui/"), "/ui/"),
        (Some("//evil.example/ui/"), "/ui/"),
        (Some("/\\evil.example/ui/"), "/ui/"),
        (Some("https://evil.example/ui/"), "/ui/"),
        (Some("/ui/../admin"), "/ui/"),
        (Some("/ui/%2e%2e/admin"), "/ui/"),
        (Some("javascript:alert(1)"), "/ui/"),
        (Some("/uix"), "/ui/"),
        (Some(""), "/ui/"),
    ] {
        assert_eq!(next_page(next), page, "{next:?}");
    }
}

#[tokio::test]
async fn a_welcome_link_works_once_and_for_a_day() {
    let s = ui();
    let now = time::now_ms();
    let secret = s.invite("ann@example.com", now);
    let welcome = |secret: &str, password: &str| json!({ "secret": secret, "password": password });
    let short = s
        .post("/ui/api/welcome", &[], &welcome(&secret.encode(), "short"))
        .await;
    assert_eq!(short.status, 400);
    let r = s
        .post("/ui/api/welcome", &[], &welcome(&secret.encode(), PASSWORD))
        .await;
    assert_eq!(
        (r.status, &r.body),
        (200, &json!({ "email": "ann@example.com" }))
    );
    assert_eq!(
        s.get("/ui/api/me", &[("cookie", &r.cookie())]).await.status,
        200
    );
    let again = s
        .post("/ui/api/welcome", &[], &welcome(&secret.encode(), PASSWORD))
        .await;
    assert_eq!(again.status, 410);
    let old = s.invite("bob@example.com", now - INVITE_MS - 1000);
    let late = s
        .post("/ui/api/welcome", &[], &welcome(&old.encode(), PASSWORD))
        .await;
    assert_eq!(late.status, 410);
    let bad = s
        .post("/ui/api/welcome", &[], &welcome("not-a-secret", PASSWORD))
        .await;
    assert_eq!(bad.status, 410);
    assert_eq!(s.login("ann@example.com", PASSWORD).await.status, 200);
}

#[tokio::test]
async fn a_new_password_ends_the_other_sessions() {
    let s = ui();
    let mine = s.person("ann@example.com", time::now_ms());
    let other = s.login("ann@example.com", PASSWORD).await.cookie();
    let cookie = [("cookie", mine.as_str())];
    let right = json!({ "current": PASSWORD, "new": "a new long password" });
    assert_eq!(
        s.post("/ui/api/account/password", &cookie, &right)
            .await
            .status,
        204
    );
    assert_eq!(s.get("/ui/api/me", &cookie).await.status, 200);
    assert_eq!(s.get("/ui/api/me", &[("cookie", &other)]).await.status, 401);
    let again = s.post("/ui/api/account/password", &cookie, &right).await;
    assert_eq!(
        (again.status, &again.body),
        (400, &json!({ "error": "the current password is wrong" }))
    );
    let r = s.post("/ui/api/account/password", &cookie, &right).await;
    assert_eq!(
        (r.status, r.header("retry-after")),
        (429, "1"),
        "the wrong current password counts as a failed attempt"
    );
    let r = s.login("ann@example.com", "a new long password").await;
    assert_eq!(r.status, 200, "a failed change does not count for login");
}

#[tokio::test]
async fn logout_ends_this_session_and_logout_others_the_rest() {
    let s = ui();
    let mine = s.person("ann@example.com", time::now_ms());
    let other = s.login("ann@example.com", PASSWORD).await.cookie();
    let cookie = [("cookie", mine.as_str())];
    let r = s
        .post("/ui/api/account/logout-others", &cookie, &json!({}))
        .await;
    assert_eq!(r.status, 204);
    assert_eq!(s.get("/ui/api/me", &[("cookie", &other)]).await.status, 401);
    let r = s.post("/ui/api/logout", &cookie, &json!({})).await;
    assert_eq!(r.status, 204);
    assert!(
        r.header("set-cookie").ends_with("Max-Age=0"),
        "{}",
        r.header("set-cookie")
    );
    assert_eq!(s.get("/ui/api/me", &cookie).await.status, 401);
}
