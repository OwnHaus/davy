//! A fake of PagerDuty's Events API v2 at `events.pagerduty.com`. It
//! answers `202` with the body PagerDuty sends, naming the event's
//! `dedup_key`, and `400`, `429` or `500` with theirs.

use super::{Request, Server};

pub(in crate::alert) const HOST: &str = "events.pagerduty.com";
pub(in crate::alert) const PATH: &str = "/v2/enqueue";

/// A fake on an ephemeral port.
pub(in crate::alert) async fn start() -> Server {
    Server::start(HOST, answer).await
}

fn answer(status: u16, request: &Request, _: &[(u16, Request)]) -> (u16, String, String) {
    let (headers, body) = reply(status, request);
    (status, headers, body)
}

fn reply(status: u16, request: &Request) -> (String, String) {
    let json = "content-type: application/json\r\n".to_owned();
    match status {
        202 => {
            let dedup = serde_json::from_str::<serde_json::Value>(&request.body)
                .ok()
                .and_then(|v| v["dedup_key"].as_str().map(str::to_owned))
                .unwrap_or_default();
            let body = serde_json::json!({
                "status": "success",
                "message": "Event processed",
                "dedup_key": dedup,
            });
            (json, body.to_string())
        }
        400 => (
            json,
            r#"{"status":"invalid event","message":"Event object is invalid","errors":["'routing_key' is invalid"]}"#
                .to_owned(),
        ),
        429 => (json, r#"{"status":"throttle event","message":"Too many requests"}"#.to_owned()),
        _ => (String::new(), String::new()),
    }
}
