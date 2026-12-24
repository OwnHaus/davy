//! A fake of Linear's GraphQL API at `api.linear.app/graphql`. It answers
//! `issueCreate` with the issue it opened, numbered after the ones before
//! it, or with an error when an issue of that id exists, `issue(id:)` with the issue an earlier create opened with that id,
//! else Linear's error for an entity it does not know, and `team(id:)`
//! with the team. A test queues a status for an error, or one of the
//! answers below.

use super::{LOST, Request, Server};
use serde_json::{Value, json};

pub(in crate::alert) const HOST: &str = "api.linear.app";
pub(in crate::alert) const PATH: &str = "/graphql";
/// A `200` whose issue's `url` is on another host.
pub(in crate::alert) const FOREIGN: u16 = 901;
/// A `200` with `RATELIMITED` in `errors`, as Linear sends past its
/// complexity limit.
pub(in crate::alert) const LIMITED: u16 = 902;
/// A `200` with `AUTHENTICATION_ERROR` in `errors`.
pub(in crate::alert) const REFUSED: u16 = 903;
/// A `200` with `success: false`.
pub(in crate::alert) const UNSUCCESSFUL: u16 = 904;
/// Linear's error for an entity it does not know, to an `issue(id:)` of
/// an issue that exists, as when a lookup ran before a create showed.
pub(in crate::alert) const MISSED: u16 = 905;

/// A fake on an ephemeral port.
pub(in crate::alert) async fn start() -> Server {
    Server::start(HOST, answer).await
}

fn sent(request: &Request) -> Value {
    serde_json::from_str(&request.body).unwrap()
}

/// The id of the issue a request given `status` opened: one answered, or
/// one whose answer was lost after Linear took it.
fn opened(status: u16, request: &Request) -> Option<String> {
    let sent = sent(request);
    let creates = sent["query"].as_str()?.contains("issueCreate");
    let id = sent["variables"]["input"]["id"].as_str()?.to_owned();
    (creates && matches!(status, 202 | LOST | FOREIGN)).then_some(id)
}

fn issue(id: &str, number: usize, host: &str) -> Value {
    json!({
        "id": id,
        "identifier": format!("ENG-{number}"),
        "url": format!("https://{host}/acme/issue/ENG-{number}/boom"),
    })
}

/// Linear's answer to an `issue(id:)` of an id it does not know.
fn unknown() -> String {
    json!({
        "data": null,
        "errors": [{"message": "Entity not found: Issue", "extensions": {"code": "INVALID_INPUT"}}],
    })
    .to_string()
}

fn answer(status: u16, request: &Request, before: &[(u16, Request)]) -> (u16, String, String) {
    let json = "content-type: application/json; charset=utf-8\r\n".to_owned();
    let error = |code: &str| {
        json!({"errors": [{"message": "refused", "extensions": {"code": code}}]}).to_string()
    };
    let query = sent(request)["query"]
        .as_str()
        .unwrap_or_default()
        .to_owned();
    let mut created: Vec<String> = Vec::new();
    for id in before.iter().filter_map(|(s, r)| opened(*s, r)) {
        if !created.contains(&id) {
            created.push(id);
        }
    }
    let body = match status {
        202 | LOST | FOREIGN if query.contains("issueCreate") => {
            let id = opened(202, request).unwrap();
            if created.contains(&id) {
                let taken = json!({
                    "data": null,
                    "errors": [{"message": "Argument Validation Error", "extensions": {"code": "INVALID_INPUT"}}],
                });
                return (200, json, taken.to_string());
            }
            let host = if status == FOREIGN {
                "linear.app.evil.example"
            } else {
                "linear.app"
            };
            json!({"data": {"issueCreate": {"success": true, "issue": issue(&id, created.len() + 1, host)}}})
                .to_string()
        }
        202 if query.contains("issue(") => {
            let asked = sent(request)["variables"]["id"]
                .as_str()
                .unwrap()
                .to_owned();
            match created.iter().position(|id| *id == asked) {
                Some(i) => {
                    json!({"data": {"issue": issue(&asked, i + 1, "linear.app")}}).to_string()
                }
                None => unknown(),
            }
        }
        MISSED => unknown(),
        202 => json!({"data": {"team": {"id": sent(request)["variables"]["id"]}}}).to_string(),
        LIMITED => return (200, json, error("RATELIMITED")),
        REFUSED => return (200, json, error("AUTHENTICATION_ERROR")),
        UNSUCCESSFUL => {
            json!({"data": {"issueCreate": {"success": false, "issue": null}}}).to_string()
        }
        429 => {
            return (
                429,
                format!("{json}retry-after: 30\r\n"),
                error("RATELIMITED"),
            );
        }
        status => return (status, json, error("lin_api_leakedkey1234567890")),
    };
    (if status == LOST { LOST } else { 200 }, json, body)
}
