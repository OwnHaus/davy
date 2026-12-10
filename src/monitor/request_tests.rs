//! What a check sends and which redirects it follows, against local
//! servers that record each request they get.

use super::check::{Checked, Clients, Due, check, check_and_store, readers};
use super::edit::{Edit, edit};
use super::http::{Body, Headers, HttpTarget, Method};
use super::{CheckUrl, Expect, NewMonitor, Outcome, Reason, RedirectFailure, Target, store};
use crate::net::{self, Reach};
use axum::{
    Router,
    body::Bytes,
    extract::Request,
    http::{HeaderMap, StatusCode, header::LOCATION},
    response::{IntoResponse, Response},
};
use std::sync::{Arc, Mutex};
use std::time::Duration;

const METHODS: [Method; 7] = [
    Method::Get,
    Method::Head,
    Method::Post,
    Method::Put,
    Method::Patch,
    Method::Delete,
    Method::Options,
];
const REDIRECTS: [u16; 5] = [301, 302, 303, 307, 308];

/// One request a server got, as `METHOD /path` without the query.
#[derive(Clone, Debug)]
struct Got {
    line: String,
    headers: HeaderMap,
    body: Bytes,
}

impl Got {
    fn header(&self, name: &str) -> &str {
        self.headers
            .get(name)
            .map_or("none", |v| v.to_str().unwrap())
    }
}

/// A local server. It answers `/status/<code>` with that status,
/// `/redirect/<code>?to=<url>` with that redirect to `url`, and any other
/// path with 200, and records every request.
struct Server {
    base: String,
    port: u16,
    got: Arc<Mutex<Vec<Got>>>,
}

impl Server {
    async fn start() -> Self {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let got = Arc::new(Mutex::new(Vec::new()));
        let log = Arc::clone(&got);
        let app = Router::new().fallback(move |request: Request| answer(Arc::clone(&log), request));
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        Self {
            base: format!("http://127.0.0.1:{port}"),
            port,
            got,
        }
    }

    /// What the server got since the last call.
    fn take(&self) -> Vec<Got> {
        std::mem::take(&mut *self.got.lock().unwrap())
    }

    fn lines(&self) -> Vec<String> {
        self.take().into_iter().map(|g| g.line).collect()
    }
}

async fn answer(log: Arc<Mutex<Vec<Got>>>, request: Request) -> Response {
    let (parts, body) = request.into_parts();
    let body = axum::body::to_bytes(body, 1 << 20).await.unwrap();
    let path = parts.uri.path().to_owned();
    log.lock().unwrap().push(Got {
        line: format!("{} {path}", parts.method),
        headers: parts.headers.clone(),
        body,
    });
    let code = |s: &str| StatusCode::from_u16(s.parse().unwrap()).unwrap();
    if let Some(s) = path.strip_prefix("/status/") {
        return code(s).into_response();
    }
    if let Some(s) = path.strip_prefix("/redirect/") {
        let to = parts.uri.query().unwrap().strip_prefix("to=").unwrap();
        return (code(s), [(LOCATION, to.to_owned())]).into_response();
    }
    "all good".into_response()
}

fn target(url: &str, method: Method, headers: &[&str], statuses: Option<&str>) -> HttpTarget {
    let body = method
        .takes_body()
        .then(|| Body::parse(br#"{"ping":1}"#.to_vec()).unwrap());
    let mut headers = headers.to_vec();
    if body.is_some() {
        headers.push("Content-Type: application/json");
    }
    HttpTarget::new(
        CheckUrl::parse(url).unwrap(),
        method,
        Headers::parse(&headers).unwrap(),
        body,
        Expect::Status,
        statuses.map(|s| super::http::Statuses::parse(s).unwrap()),
        true,
        Duration::from_secs(30),
    )
    .unwrap()
}

/// `t` with `--no-redirects`.
fn first_answer(t: &HttpTarget) -> HttpTarget {
    let mut lines: Vec<String> = Vec::new();
    for (name, value) in t.headers().reveal() {
        lines.push(format!("{name}: {value}"));
    }
    HttpTarget::new(
        t.url().clone(),
        t.method(),
        Headers::parse(&lines.iter().map(String::as_str).collect::<Vec<_>>()).unwrap(),
        t.body().cloned(),
        t.expect().clone(),
        t.statuses().cloned(),
        false,
        t.timeout(),
    )
    .unwrap()
}

fn any() -> Clients {
    Clients::new(Reach::Any).unwrap()
}

async fn judged(clients: &Clients, t: &HttpTarget) -> (Outcome, Option<u16>) {
    let Checked {
        outcome, status, ..
    } = check(clients, t).await;
    (outcome, status)
}

#[tokio::test]
async fn each_method_goes_out_with_its_headers_and_body() {
    let s = Server::start().await;
    let mut seen = Vec::new();
    for m in METHODS {
        let t = target(&format!("{}/ok", s.base), m, &["X-Api-Key: k1"], None);
        assert_eq!(judged(&any(), &t).await, (Outcome::Up, Some(200)), "{m:?}");
        let [got] = <[Got; 1]>::try_from(s.take()).unwrap();
        seen.push(format!(
            "{} key={} type={} body={}",
            got.line,
            got.header("x-api-key"),
            got.header("content-type"),
            String::from_utf8(got.body.to_vec()).unwrap()
        ));
    }
    assert_eq!(
        seen,
        [
            "GET /ok key=k1 type=none body=",
            "HEAD /ok key=k1 type=none body=",
            r#"POST /ok key=k1 type=application/json body={"ping":1}"#,
            r#"PUT /ok key=k1 type=application/json body={"ping":1}"#,
            r#"PATCH /ok key=k1 type=application/json body={"ping":1}"#,
            r#"DELETE /ok key=k1 type=application/json body={"ping":1}"#,
            "OPTIONS /ok key=k1 type=none body=",
        ]
    );
}

#[tokio::test]
async fn a_check_sends_the_davy_user_agent_unless_the_monitor_sets_one() {
    let s = Server::start().await;
    let url = format!("{}/ok", s.base);
    judged(&any(), &target(&url, Method::Get, &[], None)).await;
    let got = s.take();
    assert_eq!(
        got[0].header("user-agent"),
        concat!("Davy/", env!("CARGO_PKG_VERSION"))
    );
    assert_eq!(net::USER_AGENT, got[0].header("user-agent"));
    judged(
        &any(),
        &target(&url, Method::Get, &["user-agent: probe/1"], None),
    )
    .await;
    let got = s.take();
    let agents: Vec<_> = got[0].headers.get_all("user-agent").iter().collect();
    assert_eq!(agents, ["probe/1"]);
}

#[tokio::test]
async fn get_head_and_options_follow_a_redirect_and_the_other_methods_do_not() {
    let (a, b) = (Server::start().await, Server::start().await);
    let mut rows = Vec::new();
    for m in METHODS {
        let mut row = Vec::new();
        for code in REDIRECTS {
            let url = format!("{}/redirect/{code}?to={}/ok", a.base, b.base);
            let (outcome, status) = judged(&any(), &target(&url, m, &[], None)).await;
            row.push(match outcome {
                Outcome::Up => b.lines().join(" "),
                Outcome::Down(reason) => format!("{reason} {status:?} {:?}", b.lines()),
            });
            a.take();
        }
        rows.push(format!("{}: {}", m.as_str(), row.join(", ")));
    }
    let refused = |m: &str| {
        let one = format!("redirect not followed for {m}");
        format!(
            "{m}: {one} Some(301) [], {one} Some(302) [], {one} Some(303) [], {one} Some(307) [], {one} Some(308) []"
        )
    };
    assert_eq!(
        rows,
        [
            "GET: GET /ok, GET /ok, GET /ok, GET /ok, GET /ok".to_owned(),
            "HEAD: HEAD /ok, HEAD /ok, HEAD /ok, HEAD /ok, HEAD /ok".to_owned(),
            refused("POST"),
            refused("PUT"),
            refused("PATCH"),
            refused("DELETE"),
            "OPTIONS: OPTIONS /ok, OPTIONS /ok, GET /ok, OPTIONS /ok, OPTIONS /ok".to_owned(),
        ]
    );
}

#[tokio::test]
async fn the_expected_statuses_and_no_redirects_judge_the_first_answer() {
    let (a, b) = (Server::start().await, Server::start().await);
    let to = format!("?to={}/ok", b.base);
    let up = |status| (Outcome::Up, Some(status));
    let down = |reason, status| (Outcome::Down(reason), Some(status));
    let not_followed = |m| Reason::Redirect(RedirectFailure::Method(m));
    let cases = [
        (Method::Get, "/status/204", None, true, up(204)),
        (Method::Get, "/status/399", None, true, up(399)),
        (
            Method::Get,
            "/status/400",
            None,
            true,
            down(Reason::Status(400), 400),
        ),
        (
            Method::Get,
            "/status/404",
            Some("200-299,404"),
            true,
            up(404),
        ),
        (
            Method::Get,
            "/status/200",
            Some("500"),
            true,
            down(Reason::Status(200), 200),
        ),
        (Method::Get, "/status/503", Some("500-599"), true, up(503)),
        (Method::Get, "/redirect/302", None, false, up(302)),
        (
            Method::Get,
            "/redirect/302",
            Some("200"),
            false,
            down(Reason::Status(302), 302),
        ),
        (Method::Head, "/redirect/301", Some("301"), false, up(301)),
        (Method::Post, "/redirect/307", None, false, up(307)),
        (
            Method::Post,
            "/redirect/303",
            Some("200-299,303"),
            true,
            up(303),
        ),
        (Method::Delete, "/redirect/308", Some("308"), true, up(308)),
        (
            Method::Delete,
            "/redirect/308",
            Some("200"),
            true,
            down(not_followed(Method::Delete), 308),
        ),
        (
            Method::Put,
            "/status/301",
            None,
            true,
            down(not_followed(Method::Put), 301),
        ),
    ];
    for (m, path, statuses, redirects, want) in cases {
        let query = if path.starts_with("/redirect/") {
            to.as_str()
        } else {
            ""
        };
        let mut t = target(&format!("{}{path}{query}", a.base), m, &[], statuses);
        if !redirects {
            t = first_answer(&t);
        }
        assert_eq!(judged(&any(), &t).await, want, "{m:?} {path} {statuses:?}");
    }
    assert_eq!(b.lines(), [] as [String; 0]);
}

#[tokio::test]
async fn a_monitor_with_a_header_off_the_safe_list_follows_only_within_its_origin() {
    let (a, b) = (Server::start().await, Server::start().await);
    let hop = |to: &str| format!("{}/redirect/302?to={to}", a.base);
    let other = (
        Outcome::Down(Reason::Redirect(RedirectFailure::OtherOrigin)),
        None,
    );
    let elsewhere = [
        format!("{}/ok", b.base),
        format!("http://localhost:{}/ok", a.port),
    ];
    for header in [
        "Authorization: Bearer sk_live_51secret",
        "X-Api-Key: sk_live_51secret",
        "X-Trace: 1",
    ] {
        for to in &elsewhere {
            let t = target(&hop(to), Method::Get, &[header], None);
            let checked = check(&any(), &t).await;
            assert_eq!(
                (checked.outcome.clone(), checked.status),
                other,
                "{header} {to}"
            );
            assert_eq!(a.lines(), ["GET /redirect/302"], "{header} {to}");
        }
    }
    assert_eq!(b.lines(), [] as [String; 0]);
    assert_eq!(
        Reason::Redirect(RedirectFailure::OtherOrigin).to_string(),
        "redirect to another origin, not followed with credentials"
    );
    let auth = ["Authorization: Bearer sk_live_51secret"];
    let within = target(&hop(&format!("{}/ok", a.base)), Method::Get, &auth, None);
    assert_eq!(judged(&any(), &within).await, (Outcome::Up, Some(200)));
    let got: Vec<_> = a
        .take()
        .iter()
        .map(|g| format!("{} {}", g.line, g.header("authorization")))
        .collect();
    assert_eq!(
        got,
        [
            "GET /redirect/302 Bearer sk_live_51secret",
            "GET /ok Bearer sk_live_51secret"
        ]
    );
    let safe = ["Accept: application/json", "User-Agent: probe/1"];
    let across = target(&hop(&format!("{}/ok", b.base)), Method::Get, &safe, None);
    assert_eq!(judged(&any(), &across).await, (Outcome::Up, Some(200)));
    let got: Vec<_> = b
        .take()
        .iter()
        .map(|g| {
            format!(
                "{} {} {}",
                g.line,
                g.header("accept"),
                g.header("user-agent")
            )
        })
        .collect();
    assert_eq!(got, ["GET /ok application/json probe/1"]);
}

#[tokio::test]
async fn a_monitor_with_credentials_does_not_follow_a_redirect_to_another_scheme() {
    let s = Server::start().await;
    let to = format!("https://127.0.0.1:{}/ok", s.port);
    let url = format!("{}/redirect/302?to={to}", s.base);
    let t = target(&url, Method::Get, &["X-Api-Key: sk_live_51secret"], None);
    let other = Outcome::Down(Reason::Redirect(RedirectFailure::OtherOrigin));
    assert_eq!(judged(&any(), &t).await, (other, None));
    assert_eq!(s.lines(), ["GET /redirect/302"]);
}

#[tokio::test]
async fn a_monitor_with_credentials_stops_at_a_later_hop_to_another_origin() {
    let (a, b) = (Server::start().await, Server::start().await);
    let url = format!(
        "{}/redirect/301?to={}/redirect/302?to={}/ok",
        a.base, a.base, b.base
    );
    let t = target(&url, Method::Get, &["X-Api-Key: sk_live_51secret"], None);
    let other = Outcome::Down(Reason::Redirect(RedirectFailure::OtherOrigin));
    assert_eq!(judged(&any(), &t).await, (other, None));
    assert_eq!(a.lines(), ["GET /redirect/301", "GET /redirect/302"]);
    assert_eq!(b.lines(), [] as [String; 0]);
}

#[tokio::test]
async fn a_monitor_with_credentials_follows_up_to_five_redirects_within_its_origin() {
    let s = Server::start().await;
    let chain = |hops: usize| {
        (0..hops).fold(format!("{}/ok", s.base), |to, _| {
            format!("{}/redirect/302?to={to}", s.base)
        })
    };
    let auth = ["Authorization: Bearer sk_live_51secret"];
    let five = target(&chain(5), Method::Get, &auth, None);
    assert_eq!(judged(&any(), &five).await, (Outcome::Up, Some(200)));
    assert_eq!(s.lines().len(), 6);
    let six = target(&chain(6), Method::Get, &auth, None);
    let failed = judged(&any(), &six).await;
    assert_eq!(
        failed,
        (
            Outcome::Down(Reason::Connect(
                "error following redirect: too many redirects".to_owned()
            )),
            None
        )
    );
    assert_eq!(s.lines().len(), 6);
}

#[tokio::test]
async fn a_failed_request_with_credentials_keeps_them_out_of_its_reason() {
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    // Answers the request head with bytes that are not HTTP.
    let server = tokio::spawn(async move {
        let (mut conn, _) = listener.accept().await.unwrap();
        let mut head = Vec::new();
        while !head.ends_with(b"\r\n\r\n") {
            let mut byte = [0];
            conn.read_exact(&mut byte).await.unwrap();
            head.push(byte[0]);
        }
        conn.write_all(b"not http\r\n\r\n").await.unwrap();
        String::from_utf8(head).unwrap()
    });
    let url = format!("http://127.0.0.1:{port}/ok");
    let t = target(&url, Method::Get, &["X-Api-Key: sk_live_51secret"], None);
    let (Outcome::Down(reason), None) = judged(&any(), &t).await else {
        panic!("an answer that is not HTTP is down without a status");
    };
    let head = server.await.unwrap();
    assert!(head.contains("x-api-key: sk_live_51secret\r\n"), "{head}");
    assert_eq!(
        reason.to_string(),
        "connection failed: error sending request: client error (SendRequest): invalid HTTP version parsed"
    );
}

#[tokio::test]
async fn a_public_reach_judges_the_first_request_and_every_hop_of_each_client() {
    let s = Server::start().await;
    let public =
        Clients::resolving(Reach::Public, "site.test", ([127, 0, 0, 1], s.port).into()).unwrap();
    let stand_in = format!("http://site.test:{}", s.port);
    let refused = (Outcome::Down(Reason::NotPublic), None);
    let auth: &[&str] = &["Authorization: Bearer sk_live_51secret"];
    for (m, headers) in [
        (Method::Get, &[][..]),
        (Method::Get, auth),
        (Method::Post, &[][..]),
    ] {
        let local = target(&format!("{}/ok", s.base), m, headers, None);
        assert_eq!(judged(&public, &local).await, refused, "{m:?} {headers:?}");
        assert_eq!(judged(&public, &first_answer(&local)).await, refused);
        let stood_in = target(&format!("{stand_in}/ok"), m, headers, None);
        assert_eq!(judged(&public, &stood_in).await, (Outcome::Up, Some(200)));
        assert_eq!(s.lines(), [format!("{} /ok", m.as_str())]);
    }
    // A name is judged when it resolves, so the origin rule stops a hop to
    // `localhost` with credentials first. No request reaches it either way.
    let other = (
        Outcome::Down(Reason::Redirect(RedirectFailure::OtherOrigin)),
        None,
    );
    for (headers, by_name) in [(&[][..], refused.clone()), (auth, other)] {
        for (to, want) in [
            (format!("{}/ok", s.base), &refused),
            (format!("http://localhost:{}/ok", s.port), &by_name),
        ] {
            let url = format!("{stand_in}/redirect/302?to={to}");
            let hop = target(&url, Method::Get, headers, None);
            assert_eq!(&judged(&public, &hop).await, want, "{headers:?} {to}");
            assert_eq!(s.lines(), ["GET /redirect/302"]);
        }
        let url = format!("{stand_in}/redirect/302?to={stand_in}/ok");
        let within = target(&url, Method::Get, headers, None);
        assert_eq!(judged(&public, &within).await, (Outcome::Up, Some(200)));
        assert_eq!(s.lines(), ["GET /redirect/302", "GET /ok"]);
    }
}

#[tokio::test]
async fn the_checker_sends_what_the_row_holds_when_the_check_starts() {
    let s = Server::start().await;
    let dir = crate::test_support::scratch("check-row");
    let c = crate::store::open(&dir).unwrap();
    crate::store::create_project(&c, "shop").unwrap();
    // 8 KiB of names and values, and a 16 KiB body.
    let (key, sig) = ("k".repeat(4096), "s".repeat(4046));
    let lines = [
        format!("X-Api-Key: {key}"),
        format!("X-Sig: {sig}"),
        "Content-Type: application/octet-stream".to_owned(),
    ];
    let t = HttpTarget::new(
        CheckUrl::parse(&format!("{}/ok", s.base)).unwrap(),
        Method::Post,
        Headers::parse(&lines.iter().map(String::as_str).collect::<Vec<_>>()).unwrap(),
        Some(Body::parse(vec![b'b'; 16 * 1024]).unwrap()),
        Expect::Status,
        None,
        true,
        Duration::from_secs(10),
    )
    .unwrap();
    let m = NewMonitor::new("API", Target::Http(t), None).unwrap();
    let id = store::add(&c, 1, &m, 0).unwrap().id;
    assert_eq!(store::due(&c, 0, false).unwrap(), [Due { id }]);
    // Edited after it was due, it is checked as it is now.
    let moved = Edit {
        url: Some(CheckUrl::parse(&format!("{}/status/503", s.base)).unwrap()),
        ..Edit::default()
    };
    edit(&c, id, &moved, 0).unwrap();
    let writer = crate::store::Writer::start(crate::store::open(&dir).unwrap(), 8);
    let readers = Arc::new(readers(&dir).unwrap());
    check_and_store(
        any(),
        Arc::clone(&readers),
        Due { id },
        (writer.sender.clone(), false),
    )
    .await;
    let [got] = <[Got; 1]>::try_from(s.take()).unwrap();
    assert_eq!(got.line, "POST /status/503");
    assert_eq!(
        (got.header("x-api-key"), got.header("x-sig")),
        (key.as_str(), sig.as_str())
    );
    assert_eq!(got.header("content-type"), "application/octet-stream");
    assert_eq!(got.body, vec![b'b'; 16 * 1024]);
    let checks = || -> Vec<(bool, Option<i64>)> {
        c.prepare("SELECT ok,status FROM checks WHERE monitor_id=?1")
            .unwrap()
            .query_map([id], |r| Ok((r.get(0)?, r.get(1)?)))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap()
    };
    assert_eq!(checks(), [(false, Some(503))]);
    // Removed after it was due, it is not checked.
    assert!(store::remove(&c, id).unwrap());
    check_and_store(any(), readers, Due { id }, (writer.sender.clone(), false)).await;
    assert_eq!(s.lines(), [] as [String; 0]);
    drop(writer.sender);
    drop(writer.ui);
    tokio::task::spawn_blocking(move || writer.thread.join().unwrap())
        .await
        .unwrap();
    std::fs::remove_dir_all(dir).unwrap();
}
