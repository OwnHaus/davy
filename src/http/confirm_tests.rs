//! The confirmation link against a real store writer.

use super::{Links, routes};
use crate::{
    alert::{self, Destination, EmailAddress, confirm},
    http::Keys,
    store, time,
    usage::Counter,
};
use axum::{
    Router,
    body::{Body, to_bytes},
    http::{Request, StatusCode, header},
};
use std::{path::PathBuf, sync::Arc};
use tower::ServiceExt;

const TOKEN: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

struct Server {
    app: Router,
    data: PathBuf,
    usage: Counter,
    /// The writer, or the queue of a full one, which lives as long as the
    /// server.
    _held: Box<dyn std::any::Any>,
}

/// A store with one unconfirmed e-mail channel, whose mail with [`TOKEN`]
/// went out a minute ago, and a real writer.
fn server() -> Server {
    let data = store_with_link();
    let writer = store::Writer::start(store::open(&data).unwrap(), 64).unwrap();
    let sender = writer.sender.clone();
    serve(data, sender, Box::new(writer))
}

/// [`server`] with a writer whose queue is always full, so every job
/// given to it is refused with a `429`.
fn full_server() -> Server {
    let (sender, queue) = crossbeam_channel::bounded(0);
    serve(store_with_link(), sender, Box::new(queue))
}

fn serve(data: PathBuf, writer: store::Sender, held: Box<dyn std::any::Any>) -> Server {
    let usage = Counter::default();
    let links = Links {
        keys: Arc::new(Keys::new(store::open(&data).unwrap())),
        writer,
        usage: usage.clone(),
    };
    Server {
        app: routes(links),
        data,
        usage,
        _held: held,
    }
}

fn store_with_link() -> PathBuf {
    let data = crate::test_support::scratch("http-confirm");
    let c = store::open(&data).unwrap();
    let to = Destination::Email(EmailAddress::parse("ops@example.com").unwrap());
    let now = time::now_ms();
    let ask = confirm::Change::Ask { at: now };
    confirm::apply(&c, &ask).unwrap().unwrap();
    let channel = alert::store::add(&c, None, &to, false, now).unwrap().id;
    let issued = confirm::Change::Issue {
        channel,
        address: "ops@example.com".into(),
        hash: crate::tokens::hash(TOKEN),
        at: now - 60_000,
    };
    confirm::apply(&c, &issued).unwrap().unwrap();
    data
}

impl Server {
    async fn call(&self, method: &str, path: &str) -> (StatusCode, String, Option<String>) {
        let req = Request::builder()
            .method(method)
            .uri(path)
            .body(Body::empty())
            .unwrap();
        let r = self.app.clone().oneshot(req).await.unwrap();
        let status = r.status();
        let referrer = r
            .headers()
            .get(header::REFERRER_POLICY)
            .map(|v| v.to_str().unwrap().to_owned());
        let body = to_bytes(r.into_body(), 100_000).await.unwrap();
        (status, String::from_utf8(body.to_vec()).unwrap(), referrer)
    }

    /// The busy refusals counted under no project.
    fn busy(&self) -> i64 {
        self.usage
            .gate()
            .take()
            .requests
            .into_iter()
            .filter(|r| r.reason == crate::quota::BUSY && r.project == crate::quota::NO_PROJECT)
            .map(|r| r.quantity)
            .sum()
    }

    fn confirmed(&self) -> bool {
        let c = store::open(&self.data).unwrap();
        alert::store::list(&c).unwrap()[0].confirmed
    }
}

#[tokio::test]
async fn a_wrong_malformed_or_missing_token_confirms_nothing_and_says_nothing() {
    let s = server();
    let wrong = format!("/confirm/{}", "f".repeat(64));
    let (status, refused, referrer) = s.call("POST", &wrong).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert!(refused.contains(confirm::NOT_VALID), "{refused}");
    assert_eq!(referrer.as_deref(), Some("no-referrer"));
    let upper = format!("/confirm/{}", TOKEN.to_uppercase());
    for path in [&wrong, &upper, "/confirm/short", "/confirm/..%2Fadmin"] {
        for method in ["GET", "POST"] {
            assert_eq!(
                s.call(method, path).await,
                (StatusCode::NOT_FOUND, refused.clone(), referrer.clone()),
                "{method} {path}"
            );
        }
    }
    assert_eq!(s.call("POST", "/confirm/").await.0, StatusCode::NOT_FOUND);
    assert!(!s.confirmed());
}

#[tokio::test]
async fn opening_the_link_shows_a_button_and_only_its_press_confirms_once() {
    let s = server();
    let path = format!("/confirm/{TOKEN}");
    let (status, page, referrer) = s.call("GET", &path).await;
    assert_eq!(status, StatusCode::OK);
    assert!(page.contains("<form method=\"post\">"), "{page}");
    assert_eq!(referrer.as_deref(), Some("no-referrer"));
    assert!(
        !s.confirmed(),
        "a scanner that follows the link confirms nothing"
    );
    let (status, done, _) = s.call("POST", &path).await;
    assert_eq!(status, StatusCode::OK, "{done}");
    assert!(s.confirmed());
    let (status, again, _) = s.call("POST", &path).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert!(again.contains(confirm::NOT_VALID));
}

#[tokio::test]
async fn a_used_link_shows_no_button_either() {
    let s = server();
    let path = format!("/confirm/{TOKEN}");
    assert_eq!(s.call("POST", &path).await.0, StatusCode::OK);
    let (status, page, _) = s.call("GET", &path).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert!(page.contains(confirm::NOT_VALID), "{page}");
}

#[tokio::test]
async fn a_guess_costs_no_place_in_the_writer_queue() {
    let s = full_server();
    let wrong = format!("/confirm/{}", "f".repeat(64));
    for _ in 0..3 {
        assert_eq!(s.call("POST", &wrong).await.0, StatusCode::NOT_FOUND);
    }
    assert_eq!(s.busy(), 0);
}

#[tokio::test]
async fn a_press_on_a_full_queue_asks_to_press_again_and_counts_as_busy() {
    let s = full_server();
    let (status, page, _) = s.call("POST", &format!("/confirm/{TOKEN}")).await;
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS);
    assert!(page.contains("press the button again"), "{page}");
    assert_eq!(s.busy(), 1);
    assert!(!s.confirmed());
}

#[tokio::test]
async fn a_press_the_writer_fails_shows_the_failure_not_an_invalid_link() {
    let s = server();
    let c = store::open(&s.data).unwrap();
    c.execute_batch(
        "CREATE TRIGGER broken BEFORE UPDATE ON channels BEGIN SELECT RAISE(ABORT, 'disk on fire'); END;",
    )
    .unwrap();
    let (status, page, _) = s.call("POST", &format!("/confirm/{TOKEN}")).await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    assert!(
        page.contains("The server failed. Try again later."),
        "{page}"
    );
    assert!(!page.contains(confirm::NOT_VALID), "{page}");
    c.execute_batch("DROP TRIGGER broken").unwrap();
    assert_eq!(
        s.call("POST", &format!("/confirm/{TOKEN}")).await.0,
        StatusCode::OK
    );
}
