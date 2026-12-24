//! A fake of GitHub's REST API for issues at `api.github.com`. A `POST`
//! opens an issue, numbered after the ones before it, and answers `201`
//! with its `number` and `html_url`; a `GET` lists the issues opened so
//! far, the newest first, each opened at [`NOW_S`]. A test queues a status for an error, or one of
//! the answers below.

use super::{LOST, Request, Server};
use serde_json::json;

pub(in crate::alert) const HOST: &str = "api.github.com";
pub(in crate::alert) const PATH: &str = "/repos/acme/shop/issues";
/// A `201` whose `html_url` is on another host.
pub(in crate::alert) const FOREIGN: u16 = 901;
/// A `201` with a body that is no JSON.
pub(in crate::alert) const GARBLED: u16 = 902;
/// A full page of 15 issues of someone else, none with a marker.
pub(in crate::alert) const CROWDED: u16 = 903;
/// A `403` of the primary rate limit, which resets 600 s after
/// [`NOW_S`].
pub(in crate::alert) const LIMITED: u16 = 904;
/// A `403` of a secondary rate limit, which names no wait.
pub(in crate::alert) const SECONDARY: u16 = 905;
/// A full page of 15 issues of someone else, the last opened two hours
/// before [`NOW_S`].
pub(in crate::alert) const STALE: u16 = 906;
/// The time the tests send at, in unix seconds.
pub(in crate::alert) const NOW_S: i64 = 1_900_000_000;
/// [`NOW_S`] as GitHub writes a time.
const NOW: &str = "2030-03-17T17:46:40Z";

/// A fake on an ephemeral port.
pub(in crate::alert) async fn start() -> Server {
    Server::start(HOST, answer).await
}

/// Whether a request given `status` opened an issue: one answered, or one
/// whose answer was lost after GitHub took it.
fn opened(status: u16, request: &Request) -> bool {
    request.method == "POST" && matches!(status, 202 | LOST | FOREIGN | GARBLED)
}

fn answer(status: u16, request: &Request, before: &[(u16, Request)]) -> (u16, String, String) {
    let json = "content-type: application/json; charset=utf-8\r\n".to_owned();
    match status {
        202 | LOST | FOREIGN | GARBLED if request.method == "POST" => {
            let number = before.iter().filter(|(s, r)| opened(*s, r)).count() + 1;
            let host = if status == FOREIGN {
                "github.com.evil.example"
            } else {
                "github.com"
            };
            let body = json!({
                "number": number,
                "html_url": format!("https://{host}/acme/shop/issues/{number}"),
                "title": "ignored",
            });
            let body = if status == GARBLED {
                "<html>".to_owned()
            } else {
                body.to_string()
            };
            (if status == LOST { LOST } else { 201 }, json, body)
        }
        202 => {
            let mut issues: Vec<serde_json::Value> = before
                .iter()
                .filter(|(s, r)| opened(*s, r))
                .enumerate()
                .map(|(i, (_, r))| {
                    let sent: serde_json::Value = serde_json::from_str(&r.body).unwrap();
                    json!({
                        "number": i + 1,
                        "html_url": format!("https://github.com/acme/shop/issues/{}", i + 1),
                        "body": sent["body"],
                        "created_at": NOW,
                    })
                })
                .collect();
            issues.reverse();
            (200, json, serde_json::Value::from(issues).to_string())
        }
        CROWDED | STALE => {
            let issues: Vec<serde_json::Value> = (1..=15)
                .map(|n| {
                    let at = if status == STALE && n == 15 {
                        "2030-03-17T15:46:40Z"
                    } else {
                        NOW
                    };
                    json!({"number": 1000 + n, "body": "someone else's", "created_at": at})
                })
                .collect();
            (200, json, serde_json::Value::from(issues).to_string())
        }
        SECONDARY => (
            403,
            json,
            r#"{"message":"You have exceeded a secondary rate limit. Please wait a few minutes before you try again.","documentation_url":"https://docs.github.com/rest/overview/rate-limits-for-the-rest-api#about-secondary-rate-limits"}"#
                .to_owned(),
        ),
        LIMITED => (
            403,
            format!(
                "{json}x-ratelimit-remaining: 0\r\nx-ratelimit-reset: {}\r\n",
                NOW_S + 600
            ),
            r#"{"message":"API rate limit exceeded"}"#.to_owned(),
        ),
        429 => (
            429,
            format!("{json}retry-after: 120\r\n"),
            r#"{"message":"You have exceeded a secondary rate limit"}"#.to_owned(),
        ),
        status => (
            status,
            json,
            r#"{"message":"Bad credentials ghp_leakedtoken1234567890"}"#.to_owned(),
        ),
    }
}
