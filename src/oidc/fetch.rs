//! Reads the provider's answers with a time limit and a size cap.

use reqwest::RequestBuilder;
use std::time::Duration;

/// How long one request to the provider may take, answer included.
pub const TIMEOUT: Duration = Duration::from_secs(10);
/// The cap on the discovery document and the token endpoint's answer.
pub const MAX_DOCUMENT: usize = 64 * 1024;
/// The cap on the key set.
pub const MAX_KEYS: usize = 256 * 1024;

/// An answer: its status and at most `cap` bytes of its body.
pub struct Answer {
    pub status: u16,
    pub body: Vec<u8>,
}

/// Sends `request` and reads its answer, or says in `what` terms why not.
/// The text never holds the URL or the body.
pub async fn send(request: RequestBuilder, cap: usize, what: &str) -> Result<Answer, String> {
    let read = async {
        let mut r = request
            .send()
            .await
            .map_err(|e| format!("{what}: {}", crate::net::error_text(e)))?;
        let status = r.status().as_u16();
        let too_long = || format!("{what} is longer than {} KiB", cap / 1024);
        if r.content_length().is_some_and(|n| n > cap as u64) {
            return Err(too_long());
        }
        let mut body = Vec::new();
        while let Some(chunk) = r
            .chunk()
            .await
            .map_err(|e| format!("{what}: {}", crate::net::error_text(e)))?
        {
            if body.len() + chunk.len() > cap {
                return Err(too_long());
            }
            body.extend_from_slice(&chunk);
        }
        Ok(Answer { status, body })
    };
    tokio::time::timeout(TIMEOUT, read)
        .await
        .map_err(|_elapsed| format!("{what} took longer than {} s", TIMEOUT.as_secs()))?
}

/// Sends `request` and parses a `200` answer as JSON.
pub async fn json<T: serde::de::DeserializeOwned>(
    request: RequestBuilder,
    cap: usize,
    what: &str,
) -> Result<T, String> {
    let answer = send(request, cap, what).await?;
    if answer.status != 200 {
        return Err(format!("{what} answered {}", answer.status));
    }
    // serde's text can quote the body, which is the provider's.
    serde_json::from_slice(&answer.body).map_err(|e| match e.classify() {
        serde_json::error::Category::Data => {
            format!("{what} lacks a field Davy needs, or has one of another type")
        }
        _ => format!("{what} is not JSON"),
    })
}
