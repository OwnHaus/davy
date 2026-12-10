use super::cert::{Certificate, Served, Validity};
use super::check::{Checked, Clients, check};
use super::http::HttpTarget;
use super::name::Host;
use super::tls_testing::{
    Clock, Issued, intermediate, leaf, root, serve, serve_chain, trusting, utc,
};
use super::{CheckUrl, Expect, NewMonitor, Outcome, Reason, Target, TlsFailure, store};
use axum::{Router, response::Redirect, routing::get};
use rusqlite::Connection;
use rustls::time_provider::TimeProvider;
use std::{sync::Arc, time::Duration};

const NOW: &str = "2030-06-01T00:00:00";

fn ms(at: &str) -> i64 {
    utc(at).as_millisecond()
}

fn target(url: &str) -> HttpTarget {
    HttpTarget::get(
        CheckUrl::parse(url).unwrap(),
        Expect::Status,
        Duration::from_secs(30),
    )
}

/// Clients that reach `names` on loopback and trust `root` at the time
/// of `clock`.
fn clients(root: &Issued, names: &[&str], clock: &Arc<Clock>) -> Clients {
    let time: Arc<dyn TimeProvider> = clock.clone();
    Clients::with_tls(names, &trusting(root), &time).unwrap()
}

/// Checks `url` with `names` on loopback, trusting `root` at [`NOW`].
async fn checked(root: &Issued, names: &[&str], url: &str) -> Checked {
    check(&clients(root, names, &Clock::at(NOW)), &target(url)).await
}

/// A plain `http` site on a local port: `/ok` answers `200`, and `/to/N`
/// redirects to `https://tls.example.com:N/`.
async fn plain() -> u16 {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let app = Router::new().route("/ok", get(|| async { "ok" })).route(
        "/to/{port}",
        get(
            |axum::extract::Path(port): axum::extract::Path<u16>| async move {
                Redirect::to(&format!("https://tls.example.com:{port}/"))
            },
        ),
    );
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    port
}

/// A database with project 1 and an HTTP monitor of `url`.
fn monitor(url: &str) -> (Connection, i64) {
    let mut c = Connection::open_in_memory().unwrap();
    crate::store::init(&mut c).unwrap();
    crate::store::create_project(&c, "shop").unwrap();
    let m = NewMonitor::new("API", Target::Http(target(url)), None).unwrap();
    let id = store::add(&c, 1, &m, 0).unwrap().id;
    (c, id)
}

type Stored = (Option<i64>, Option<String>, Option<i64>, Option<i64>);

fn stored(c: &Connection, id: i64) -> Stored {
    c.query_row(
        "SELECT tls_expiry_s,tls_host,tls_valid_from,tls_not_after FROM monitors WHERE id=?1",
        [id],
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
    )
    .unwrap()
}

#[tokio::test]
async fn a_check_stores_the_certificate_its_answer_came_over() {
    let root = root("Davy Test Root");
    let cert = leaf(
        &root,
        "tls.example.com",
        "2030-05-01T00:00:00",
        "2030-07-30T12:00:00",
    );
    let port = serve(&cert, &root).await;
    let url = format!("https://tls.example.com:{port}/");
    let got = checked(&root, &["tls.example.com"], &url).await;
    let served = Served {
        host: format!("tls.example.com:{port}"),
        validity: Validity {
            not_before: ms("2030-05-01T00:00:00"),
            not_after: ms("2030-07-30T12:00:00"),
        },
    };
    assert_eq!(
        (&got.outcome, got.status, &got.certificate),
        (&Outcome::Up, Some(200), &Certificate::Read(served))
    );
    let (c, id) = monitor(&url);
    assert_eq!(stored(&c, id), (Some(1_209_600), None, None, None));
    assert!(store::checked(&c, id, 1_000, &got, false).unwrap());
    assert_eq!(
        stored(&c, id),
        (
            Some(1_209_600),
            Some(format!("tls.example.com:{port}")),
            Some(1_903_824_000_000),
            Some(1_911_643_200_000),
        )
    );
}

#[tokio::test]
async fn an_http_url_whose_host_is_no_dns_name_redirects_to_the_https_host_it_stores() {
    let root = root("Davy Test Root");
    let cert = leaf(
        &root,
        "tls.example.com",
        "2030-05-01T00:00:00",
        "2030-07-30T12:00:00",
    );
    let tls = serve(&cert, &root).await;
    let url = format!("http://a*b.example:{}/to/{tls}", plain().await);
    assert!(Host::of_url(&CheckUrl::parse(&url).unwrap()).is_err());
    let got = checked(&root, &["a*b.example", "tls.example.com"], &url).await;
    assert_eq!((&got.outcome, got.status), (&Outcome::Up, Some(200)));
    let (c, id) = monitor(&url);
    assert!(store::checked(&c, id, 1_000, &got, false).unwrap());
    assert_eq!(
        stored(&c, id),
        (
            Some(1_209_600),
            Some(format!("tls.example.com:{tls}")),
            Some(1_903_824_000_000),
            Some(1_911_643_200_000),
        )
    );
}

#[tokio::test]
async fn an_answer_over_plain_http_clears_the_certificate_and_a_failure_keeps_it() {
    let root = root("Davy Test Root");
    let cert = leaf(
        &root,
        "tls.example.com",
        "2030-05-01T00:00:00",
        "2030-07-30T12:00:00",
    );
    let tls = serve(&cert, &root).await;
    let https = checked(
        &root,
        &["tls.example.com"],
        &format!("https://tls.example.com:{tls}/"),
    )
    .await;
    let url = format!("http://plain.example:{}/ok", plain().await);
    let (c, id) = monitor(&url);
    // As if the plain URL had redirected to the TLS one.
    let https = Checked {
        url: Some(url.clone()),
        ..https
    };
    assert!(store::checked(&c, id, 1_000, &https, false).unwrap());
    let failed = Checked {
        outcome: Outcome::Down(Reason::Timeout),
        status: None,
        ms: 30_000,
        certificate: Certificate::None,
        url: Some(url.clone()),
    };
    assert!(store::checked(&c, id, 61_000, &failed, false).unwrap());
    let host = Some(format!("tls.example.com:{tls}"));
    assert_eq!(
        stored(&c, id),
        (
            Some(1_209_600),
            host,
            Some(1_903_824_000_000),
            Some(1_911_643_200_000)
        )
    );
    let plain = checked(&root, &["plain.example"], &url).await;
    assert_eq!(
        (&plain.outcome, plain.status, &plain.certificate),
        (&Outcome::Up, Some(200), &Certificate::None)
    );
    assert!(store::checked(&c, id, 71_000, &plain, false).unwrap());
    assert_eq!(stored(&c, id), (Some(1_209_600), None, None, None));
}

/// What the platform's verifier says of a certificate expired and of one
/// not yet valid. Apple's gives both one code.
const OUT_OF_DATES: [(TlsFailure, &str); 2] = if cfg!(target_os = "macos") {
    [
        (
            TlsFailure::OutsideDates,
            "TLS failed: certificate expired or not yet valid",
        ),
        (
            TlsFailure::OutsideDates,
            "TLS failed: certificate expired or not yet valid",
        ),
    ]
} else {
    [
        (TlsFailure::Expired, "TLS failed: certificate expired"),
        (
            TlsFailure::NotYetValid,
            "TLS failed: certificate not yet valid",
        ),
    ]
};

#[tokio::test]
async fn a_certificate_out_of_its_dates_fails_the_check_with_davys_text() {
    let root = root("Davy Test Root");
    let dates = [
        ("2030-01-01T00:00:00", "2030-03-31T00:00:00"),
        ("2030-09-01T00:00:00", "2030-11-29T00:00:00"),
    ];
    for ((not_before, not_after), (failure, text)) in dates.into_iter().zip(OUT_OF_DATES) {
        let cert = leaf(&root, "tls.example.com", not_before, not_after);
        let port = serve(&cert, &root).await;
        let url = format!("https://tls.example.com:{port}/");
        let got = checked(&root, &["tls.example.com"], &url).await;
        let reason = Reason::Tls(failure);
        assert_eq!(reason.to_string(), text);
        assert_eq!(
            (got.outcome, got.status, got.certificate),
            (Outcome::Down(reason), None, Certificate::None),
            "{not_before}"
        );
    }
}

#[tokio::test]
async fn a_certificate_from_a_root_not_trusted_fails_the_check() {
    let trusted = root("Davy Test Root");
    let other = root("Davy Other Root");
    let cert = leaf(
        &other,
        "tls.example.com",
        "2030-05-01T00:00:00",
        "2030-07-30T12:00:00",
    );
    let port = serve(&cert, &other).await;
    let url = format!("https://tls.example.com:{port}/");
    let got = checked(&trusted, &["tls.example.com"], &url).await;
    assert_eq!(
        (got.outcome, got.status, got.certificate),
        (
            Outcome::Down(Reason::Tls(TlsFailure::UnknownIssuer)),
            None,
            Certificate::None
        )
    );
}

/// The dates `store::checked` keeps after `got`: the host and port, and
/// the dates in unix milliseconds.
fn kept(got: &Checked, url: &str) -> (Option<String>, Option<i64>, Option<i64>) {
    let (c, id) = monitor(url);
    assert!(store::checked(&c, id, 1_000, got, false).unwrap());
    let (_, host, from, after) = stored(&c, id);
    (host, from, after)
}

/// A client that resumed the server's session would see the certificate
/// of the session's first handshake, so a renewal would go unseen.
#[tokio::test]
async fn one_client_stores_a_renewed_certificate_at_its_next_check() {
    let root = root("Davy Test Root");
    let old = leaf(
        &root,
        "tls.example.com",
        "2030-05-01T00:00:00",
        "2030-07-30T12:00:00",
    );
    let renewed = leaf(
        &root,
        "tls.example.com",
        "2030-05-31T00:00:00",
        "2030-08-29T00:00:00",
    );
    let (port, presented) = serve_chain(&[&old, &root]).await;
    let url = format!("https://tls.example.com:{port}/");
    let clients = clients(&root, &["tls.example.com"], &Clock::at(NOW));
    let host = Some(format!("tls.example.com:{port}"));
    let first = check(&clients, &target(&url)).await;
    assert_eq!(
        kept(&first, &url),
        (
            host.clone(),
            Some(1_903_824_000_000),
            Some(1_911_643_200_000)
        )
    );
    presented.present(&[&renewed, &root]);
    let second = check(&clients, &target(&url)).await;
    assert_eq!(
        kept(&second, &url),
        (host, Some(1_906_416_000_000), Some(1_914_192_000_000))
    );
}

#[tokio::test]
async fn a_certificate_that_expires_between_two_checks_fails_the_second() {
    let root = root("Davy Test Root");
    let cert = leaf(
        &root,
        "tls.example.com",
        "2030-05-01T00:00:00",
        "2030-07-30T12:00:00",
    );
    let port = serve(&cert, &root).await;
    let url = format!("https://tls.example.com:{port}/");
    let clock = Clock::at("2030-07-30T11:00:00");
    let clients = clients(&root, &["tls.example.com"], &clock);
    let first = check(&clients, &target(&url)).await;
    assert_eq!((first.outcome, first.status), (Outcome::Up, Some(200)));
    clock.set("2030-07-30T13:00:00");
    let second = check(&clients, &target(&url)).await;
    let (expired, _) = OUT_OF_DATES[0].clone();
    assert_eq!(
        (second.outcome, second.status, second.certificate),
        (Outcome::Down(Reason::Tls(expired)), None, Certificate::None)
    );
}

#[tokio::test]
async fn a_certificate_for_another_name_fails_the_check() {
    let root = root("Davy Test Root");
    let cert = leaf(
        &root,
        "other.example",
        "2030-05-01T00:00:00",
        "2030-07-30T12:00:00",
    );
    let port = serve(&cert, &root).await;
    let url = format!("https://tls.example.com:{port}/");
    let got = checked(&root, &["tls.example.com"], &url).await;
    let reason = Reason::Tls(TlsFailure::OtherName);
    assert_eq!(
        reason.to_string(),
        "TLS failed: certificate for another name"
    );
    assert_eq!(
        (got.outcome, got.status, got.certificate),
        (Outcome::Down(reason), None, Certificate::None)
    );
}

/// The dates stored are the leaf's, not those of the intermediate the
/// server sends with it.
#[tokio::test]
async fn the_dates_of_the_leaf_are_read_from_a_chain_with_an_intermediate() {
    let root = root("Davy Test Root");
    let middle = intermediate(&root, "Davy Test Intermediate");
    let cert = leaf(
        &middle,
        "tls.example.com",
        "2030-05-01T00:00:00",
        "2030-07-30T12:00:00",
    );
    let (port, _) = serve_chain(&[&cert, &middle, &root]).await;
    let url = format!("https://tls.example.com:{port}/");
    let got = checked(&root, &["tls.example.com"], &url).await;
    assert_eq!((&got.outcome, got.status), (&Outcome::Up, Some(200)));
    assert_eq!(
        kept(&got, &url),
        (
            Some(format!("tls.example.com:{port}")),
            Some(1_903_824_000_000),
            Some(1_911_643_200_000)
        )
    );
}

#[tokio::test]
async fn an_expired_certificate_behind_a_redirect_fails_the_check() {
    let root = root("Davy Test Root");
    let cert = leaf(
        &root,
        "tls.example.com",
        "2030-01-01T00:00:00",
        "2030-03-31T00:00:00",
    );
    let tls = serve(&cert, &root).await;
    let url = format!("http://plain.example:{}/to/{tls}", plain().await);
    let got = checked(&root, &["plain.example", "tls.example.com"], &url).await;
    let (expired, _) = OUT_OF_DATES[0].clone();
    assert_eq!(
        (got.outcome, got.status, got.certificate),
        (Outcome::Down(Reason::Tls(expired)), None, Certificate::None)
    );
}

/// An answer over `https` whose certificate cannot be read says nothing
/// of its dates, so the stored ones stay.
#[test]
fn an_unreadable_certificate_keeps_the_stored_one() {
    let (c, id) = monitor("https://tls.example.com/");
    let answer = |certificate| Checked {
        outcome: Outcome::Up,
        status: Some(200),
        ms: 20,
        certificate,
        url: Some("https://tls.example.com/".to_owned()),
    };
    let served = Served {
        host: "tls.example.com:443".into(),
        validity: Validity {
            not_before: 1_903_824_000_000,
            not_after: 1_911_643_200_000,
        },
    };
    let read = answer(Certificate::Read(served));
    assert!(store::checked(&c, id, 1_000, &read, false).unwrap());
    let unreadable = answer(Certificate::Unreadable);
    assert!(store::checked(&c, id, 61_000, &unreadable, false).unwrap());
    assert_eq!(
        stored(&c, id),
        (
            Some(1_209_600),
            Some("tls.example.com:443".into()),
            Some(1_903_824_000_000),
            Some(1_911_643_200_000)
        )
    );
}
