//! Linear's GraphQL API: a `tracker.open` row opens one issue in the
//! channel's team with an id Davy chose, a test reads the team, and every
//! try first asks for the issue by that id. See "GitHub and Linear" in
//! docs/design.md.

use super::{
    Failed, Secret, Sent,
    store::Due,
    tracker::{self, LINEAR_URL, Link, Stored},
    tracker_send::{MOST, Reach, Reply, call, wait},
};
use crate::event::Timestamp;
use reqwest::Method;
use serde::Deserialize;
use serde_json::json;

const CREATE: &str = "mutation($input: IssueCreateInput!) { issueCreate(input: $input) { success issue { id identifier url } } }";
const ISSUE: &str = "query($id: String!) { issue(id: $id) { id identifier url } }";
const TEAM: &str = "query($id: String!) { team(id: $id) { id } }";
const NOT_LINEAR: &str =
    "the stored URL is not Linear's API at api.linear.app, so the issue was not opened";
const UNREADABLE: &str = "the stored Linear row is not readable";

/// An answer: `data` when there is one, and the code of each error.
#[derive(Deserialize)]
struct Answer<T> {
    data: Option<T>,
    #[serde(default)]
    errors: Vec<Error>,
}

/// An error of an answer. Its message is read only to tell Linear's
/// "Entity not found" from other refusals, and never stored.
#[derive(Deserialize)]
struct Error {
    #[serde(default)]
    message: String,
    #[serde(default)]
    extensions: Option<Extensions>,
}

#[derive(Deserialize)]
struct Extensions {
    #[serde(default)]
    code: Option<String>,
}

impl<T> Answer<T> {
    fn has(&self, code: &str) -> bool {
        self.errors.iter().any(|e| {
            e.extensions
                .as_ref()
                .and_then(|x| x.code.as_deref())
                .is_some_and(|c| c.eq_ignore_ascii_case(code))
        })
    }

    /// Whether Linear says the entity asked for does not exist.
    fn not_found(&self) -> bool {
        self.errors.iter().any(|e| {
            e.message
                .get(..16)
                .is_some_and(|m| m.eq_ignore_ascii_case("entity not found"))
        })
    }
}

#[derive(Deserialize)]
struct Created {
    #[serde(rename = "issueCreate")]
    issue_create: Option<IssueCreate>,
}

#[derive(Deserialize)]
struct IssueCreate {
    success: bool,
    issue: Option<Issue>,
}

#[derive(Deserialize)]
struct Found {
    issue: Option<Issue>,
}

#[derive(Deserialize)]
struct TeamRead {
    team: Option<serde_json::Value>,
}

#[derive(Deserialize)]
struct Issue {
    identifier: String,
    #[serde(default)]
    url: Option<String>,
}

impl Issue {
    fn link(&self) -> Link {
        Link {
            url: self
                .url
                .as_deref()
                .and_then(|u| tracker::trusted(u, "linear.app")),
            id: self.identifier.chars().take(tracker::MAX_LINK).collect(),
        }
    }
}

/// Sends row `due` of a Linear channel of `team` at `now`: a test reads the
/// team, a ticket opens. The key goes only into the `Authorization`
/// header, as Linear wants a personal key, without `Bearer`.
pub(super) async fn send(
    reach: &Reach<'_>,
    (url, key, team): (&str, &Secret, &str),
    due: &Due,
    now: Timestamp,
) -> Sent {
    if url != LINEAR_URL {
        return Err(Failed::for_good(NOT_LINEAR));
    }
    let Some(stored) = Stored::parse(&due.payload) else {
        return Err(Failed::for_good(UNREADABLE));
    };
    let Stored::Open {
        title,
        body,
        id: Some(id),
        ..
    } = stored
    else {
        if stored != Stored::Read {
            return Err(Failed::for_good(UNREADABLE));
        }
        let (reply, answer) = ask::<TeamRead>(reach, key, TEAM, json!({"id": team})).await?;
        return match answer {
            Some(Answer {
                data: Some(TeamRead { team: Some(_) }),
                ..
            }) => Ok(None),
            answer => Err(failure(&reply, answer.as_ref(), now)),
        };
    };
    // Every create follows a lookup: an earlier try, or an earlier row of
    // this issue and channel, which sends the same id, may have opened the
    // issue without Davy storing it.
    if let Some(link) = lookup(reach, key, &id, now).await? {
        return Ok(Some(link));
    }
    let input = json!({"input": {"id": id, "teamId": team, "title": title, "description": body}});
    let (reply, answer) = ask::<Created>(reach, key, CREATE, input).await?;
    match answer {
        Some(Answer {
            data:
                Some(Created {
                    issue_create:
                        Some(IssueCreate {
                            success: true,
                            issue: Some(issue),
                        }),
                }),
            ..
        }) => Ok(Some(issue.link())),
        answer if refused(&reply, answer.as_ref()) => {
            // Linear refuses a create whose id it holds, so a refusal may
            // name the issue the lookup did not yet see: ask once more.
            let failed = failure(&reply, answer.as_ref(), now);
            match lookup(reach, key, &id, now).await? {
                Some(link) => Ok(Some(link)),
                None => Err(failed),
            }
        }
        answer => Err(failure(&reply, answer.as_ref(), now)),
    }
}

/// The issue of `id`, `None` only when Linear says it has no such
/// entity. Any other answer without the issue ends the try as the same
/// answer to the create would.
async fn lookup(
    reach: &Reach<'_>,
    key: &Secret,
    id: &str,
    now: Timestamp,
) -> Result<Option<Link>, Failed> {
    let (reply, answer) = ask::<Found>(reach, key, ISSUE, json!({"id": id})).await?;
    match answer {
        Some(Answer {
            data: Some(Found { issue: Some(issue) }),
            ..
        }) => Ok(Some(issue.link())),
        Some(a) if a.not_found() && !halts(&reply, &a) => Ok(None),
        answer => Err(failure(&reply, answer.as_ref(), now)),
    }
}

/// Sends the GraphQL `query` with `variables`, and reads the answer as
/// `T` when it is one.
async fn ask<T: serde::de::DeserializeOwned>(
    reach: &Reach<'_>,
    key: &Secret,
    query: &str,
    variables: serde_json::Value,
) -> Result<(Reply, Option<Answer<T>>), Failed> {
    let body = json!({"query": query, "variables": variables}).to_string();
    let reply = call(
        reach,
        (Method::POST, LINEAR_URL),
        key.as_str(),
        &[],
        Some(body),
        MOST,
    )
    .await?;
    let answer = reply.json();
    Ok((reply, answer))
}

/// Whether an answer says nothing about the issue asked for: a rate limit,
/// a key Linear refuses or an error of its own.
fn halts<T>(reply: &Reply, answer: &Answer<T>) -> bool {
    matches!(reply.status, 401 | 403 | 429 | 500..)
        || ["RATELIMITED", "AUTHENTICATION_ERROR", "FORBIDDEN"]
            .iter()
            .any(|code| answer.has(code))
}

/// Whether an answer without the wanted data is a refusal of the request
/// itself: no rate limit, no refused key, no error of Linear's own.
fn refused<T>(reply: &Reply, answer: Option<&Answer<T>>) -> bool {
    reply.status < 500 && answer.is_some_and(|a| !halts(reply, a))
}

/// What an answer without the wanted data means. A rate limit waits as
/// long as `Retry-After` says, or as the schedule says; a `5xx` or an
/// answer that is not GraphQL's is tried again; a refusal of the key or of
/// the request fails the row at once. The words never hold a byte of the
/// answer.
fn failure<T>(reply: &Reply, answer: Option<&Answer<T>>, now: Timestamp) -> Failed {
    let status = reply.status;
    let has = |code| answer.is_some_and(|a| a.has(code));
    if status == 429 || has("RATELIMITED") {
        let error = format!("Linear answered {status}: its rate limit is reached");
        return match wait(&reply.headers, now) {
            Some(wait) => {
                Failed::after(format!("{error}, so Davy waits {} s", wait.as_secs()), wait)
            }
            None => error.into(),
        };
    }
    if status == 401 || has("AUTHENTICATION_ERROR") {
        return Failed::for_good(format!(
            "Linear answered {status}: the API key is wrong or was revoked"
        ));
    }
    if status == 403 || has("FORBIDDEN") {
        return Failed::for_good(format!(
            "Linear answered {status}: the API key may not open issues in this team"
        ));
    }
    if status >= 500 || answer.is_none() {
        return format!("Linear answered {status}").into();
    }
    Failed::for_good(format!(
        "Linear answered {status}: it refused the request, which no retry can change"
    ))
}
