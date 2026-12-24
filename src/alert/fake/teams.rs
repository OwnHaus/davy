//! A fake of a Teams workflow URL. It answers `202` with no body, as a
//! workflow that took the card does, or `429` with `Retry-After` when
//! throttled.

use super::{Request, Server};

pub(in crate::alert) const HOST: &str = "teams.example";
/// The path of the workflow, which is part of the credential.
pub(in crate::alert) const PATH: &str = "/workflows/secret-path/triggers/manual/paths/invoke";

/// A fake on an ephemeral port.
pub(in crate::alert) async fn start() -> Server {
    Server::start(HOST, answer).await
}

fn answer(status: u16, _: &Request, _: &[(u16, Request)]) -> (u16, String, String) {
    match status {
        429 => (status, "retry-after: 1\r\n".to_owned(), String::new()),
        _ => (status, String::new(), String::new()),
    }
}
