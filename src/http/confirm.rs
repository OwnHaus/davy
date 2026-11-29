//! `/confirm/{token}`, the link a recipient of an e-mail channel opens,
//! see `crate::alert::confirm`. The token is the credential.

use super::{Failure, Keys, internal, limit};
use crate::{
    alert::confirm::{self, Change, NOT_VALID},
    store::{self, Job, Refused},
    time, usage,
};
use axum::{
    Router,
    extract::{Path, State},
    http::{HeaderValue, StatusCode, header},
    response::{Html, IntoResponse as _, Response},
    routing::get,
};
use std::sync::Arc;

const TOKEN_CHARS: usize = 64;

/// What the routes use: the read connection that looks a token up, the
/// writer that confirms, and the counter of busy refusals.
#[derive(Clone)]
pub(super) struct Links {
    pub keys: Arc<Keys>,
    pub writer: store::Sender,
    pub usage: usage::Counter,
}

pub(super) fn routes(links: Links) -> Router {
    Router::new()
        .route("/confirm/{token}", get(page).post(open))
        .with_state(links)
}

/// A mail scanner opens every link it finds, so the link itself confirms
/// nothing: the page asks for a press of its button, which posts. The page
/// shows only for a token that would confirm, which only the one who got
/// the mail can know: the token is 256 random bits.
async fn page(State(links): State<Links>, Path(token): Path<String>) -> Response {
    match known(&links.keys, &token) {
        Ok(_) => reply(
            StatusCode::OK,
            "Confirm alerts from Davy",
            "<p>Press the button to receive this Davy server's alerts at the address this link was sent to.</p>\
             <form method=\"post\"><button>Confirm</button></form>",
        ),
        Err(failure) => refused(failure),
    }
}

/// Every refusal looks the same, so the answer tells nothing about other
/// tokens or channels. A token is read before it is written, so a flood of
/// guesses costs reads and never a place in the writer's queue.
async fn open(State(links): State<Links>, Path(token): Path<String>) -> Response {
    match limit::busy_of(&links.usage, None, press(&links, &token).await) {
        Ok(()) => reply(
            StatusCode::OK,
            "Confirmed",
            "<p>This address gets this Davy server's alerts from now on.</p>",
        ),
        Err(failure) => refused(failure),
    }
}

async fn press(links: &Links, token: &str) -> Result<(), Failure> {
    let hash = known(&links.keys, token)?;
    let change = Change::Open {
        hash,
        at: time::now_ms(),
    };
    match store::submit(&links.writer, Job::Confirm(change)).await {
        // Used or expired since it was read.
        Err(Refused::Failed(e)) if e == NOT_VALID => Err(gone()),
        Err(Refused::Failed(e)) => Err(internal(format!("confirming a link: {e}"))),
        done => Ok(done?),
    }
}

/// The hash of `token` when it would confirm a channel now, else the `404`
/// every refusal gets.
fn known(keys: &Keys, token: &str) -> Result<[u8; 32], Failure> {
    if !well_formed(token) {
        return Err(gone());
    }
    let hash = crate::tokens::hash(token);
    let reading = |e: &dyn std::fmt::Display| internal(format!("reading a link: {e}"));
    let db = keys.db.lock().map_err(|e| reading(&e))?;
    if confirm::live(&db, &hash, time::now_ms()).map_err(|e| reading(&e))? {
        Ok(hash)
    } else {
        Err(gone())
    }
}

fn gone() -> Failure {
    (StatusCode::NOT_FOUND, NOT_VALID.to_owned())
}

fn refused((status, error): Failure) -> Response {
    match status {
        StatusCode::NOT_FOUND => reply(
            StatusCode::NOT_FOUND,
            "Not valid",
            &format!("<p>{NOT_VALID}</p>"),
        ),
        StatusCode::INTERNAL_SERVER_ERROR => {
            crate::self_report::error("confirm", &error);
            reply(
                status,
                "Failed",
                "<p>The server failed. Try again later.</p>",
            )
        }
        _ => reply(
            status,
            "Busy",
            "<p>The server is busy. Go back and press the button again.</p>",
        ),
    }
}

fn well_formed(token: &str) -> bool {
    token.len() == TOKEN_CHARS
        && token
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// The token is in the address, so the page sends no referrer.
fn reply(status: StatusCode, title: &str, body: &str) -> Response {
    let html = format!(
        "<!doctype html><html lang=\"en\"><meta charset=\"utf-8\">\
         <meta name=\"viewport\" content=\"width=device-width\"><title>{title}</title>\
         <h1>{title}</h1>{body}</html>"
    );
    let mut response = (status, Html(html)).into_response();
    response.headers_mut().insert(
        header::REFERRER_POLICY,
        HeaderValue::from_static("no-referrer"),
    );
    response
}

#[cfg(test)]
#[path = "confirm_tests.rs"]
mod tests;
