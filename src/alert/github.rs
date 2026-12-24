//! GitHub's REST API for issues: a `tracker.open` row opens one issue in
//! the channel's repository, a test reads its first issue, and every try
//! first looks for the issue by the marker its body holds. See "GitHub and
//! Linear" in docs/design.md.

use super::{
    Failed, Secret, Sent,
    store::Due,
    tracker::{self, Link, Repo, Stored},
    tracker_send::{MOST, MOST_LIST, Reach, Reply, call, wait},
};
use crate::{event::Timestamp, time};
use reqwest::Method;
use serde::{Deserialize, Serialize};

/// The headers GitHub asks every request to send, with the API version
/// Davy was written against.
const HEADERS: [(&str, &str); 2] = [
    ("accept", "application/vnd.github+json"),
    ("x-github-api-version", "2022-11-28"),
];
/// The issues a lookup lists in a page, and the pages it reads at most,
/// 300 issues. An issue's JSON is at most about 512 KiB, a body of 65,536
/// characters escaped and its other fields, so 15 fit the 8 MiB a page is
/// read up to.
const PER_PAGE: usize = 15;
const PAGES: u32 = 20;
/// The wait GitHub asks for after a secondary rate limit that names none.
const SECONDARY_WAIT: std::time::Duration = std::time::Duration::from_secs(60);
/// How far before the row's creation a lookup lists, so a clock of this
/// server that runs ahead of GitHub's misses no issue.
const SKEW_MS: i64 = 3_600_000;
const NOT_GITHUB: &str =
    "the stored URL is not an issues page of api.github.com, so the issue was not opened";
const UNREADABLE: &str = "the stored GitHub row is not readable";
const PAST_300: &str = "GitHub lists over 300 issues since this row was queued and none holds \
     its marker, so Davy opens none rather than risk a second: check the repository";
const MOVED: &str = "the repository was renamed or moved: remove the channel and add it again \
     with the new OWNER/REPO";

#[derive(Serialize)]
struct Create<'a> {
    title: &'a str,
    body: &'a str,
    #[serde(skip_serializing_if = "<[String]>::is_empty")]
    labels: &'a [String],
}

/// What Davy reads of an issue GitHub names: nothing else of it.
#[derive(Deserialize)]
struct Issue {
    number: u64,
    #[serde(default)]
    html_url: Option<String>,
    #[serde(default)]
    body: Option<String>,
    #[serde(default)]
    created_at: Option<String>,
}

/// What Davy reads of an error's body: only to tell a secondary rate
/// limit, never to store.
#[derive(Deserialize)]
struct Refusal {
    #[serde(default)]
    message: String,
    #[serde(default)]
    documentation_url: String,
}

impl Issue {
    fn link(&self) -> Link {
        Link {
            url: self
                .html_url
                .as_deref()
                .and_then(|u| tracker::trusted(u, "github.com")),
            id: format!("#{}", self.number),
        }
    }
}

/// Sends row `due` of a GitHub channel at `now`: a test reads, a ticket
/// opens. The token goes only into the `Authorization` header.
pub(super) async fn send(
    reach: &Reach<'_>,
    (url, token, labels): (&str, &Secret, &[String]),
    due: &Due,
    now: Timestamp,
) -> Sent {
    if Repo::of_url(url).is_none() {
        return Err(Failed::for_good(NOT_GITHUB));
    }
    let auth = format!("Bearer {}", token.as_str());
    let Some(stored) = Stored::parse(&due.payload) else {
        return Err(Failed::for_good(UNREADABLE));
    };
    let Stored::Open {
        title,
        body,
        created,
        marker: Some(marker),
        ..
    } = stored
    else {
        if stored != Stored::Read {
            return Err(Failed::for_good(UNREADABLE));
        }
        let read = format!("{url}?per_page=1");
        let reply = call(reach, (Method::GET, &read), &auth, &HEADERS, None, MOST).await?;
        return match reply.status {
            200 => Ok(None),
            status => Err(failure(status, &reply, now)),
        };
    };
    // Every create follows a lookup: an earlier try, or an earlier row of
    // this issue and channel, may have opened the issue without Davy
    // storing it, as a stop between the send and the writer leaves no
    // trace in the row.
    if let Some(link) = lookup(reach, (url, &auth), (created, &marker), now).await? {
        return Ok(Some(link));
    }
    let create = serde_json::to_string(&Create {
        title: &title,
        body: &body,
        labels,
    })
    .map_err(|_not_written| Failed::for_good(UNREADABLE))?;
    let reply = call(
        reach,
        (Method::POST, url),
        &auth,
        &HEADERS,
        Some(create),
        MOST,
    )
    .await?;
    match reply.status {
        // An answer Davy cannot read still opened the issue, so the row is
        // sent: another try would open a second one.
        201 => Ok(Some(reply.json::<Issue>().map_or_else(
            || Link {
                url: None,
                id: String::new(),
            },
            |issue| issue.link(),
        ))),
        status => Err(failure(status, &reply, now)),
    }
}

/// The issue whose body holds `marker`, among those of the repository at
/// `url` opened since an hour before the row was `created`, the newest
/// first, at most 20 pages of 15. A page that reaches an issue opened
/// before that hour ends the search, and 300 issues without the marker
/// fail the row for good.
async fn lookup(
    reach: &Reach<'_>,
    (url, auth): (&str, &str),
    (created, marker): (Timestamp, &str),
    now: Timestamp,
) -> Result<Option<Link>, Failed> {
    let from = created.saturating_sub(SKEW_MS).div_euclid(1000) * 1000;
    let since = time::rfc3339_ms(from);
    for page in 1..=PAGES {
        let list = format!(
            "{url}?state=all&sort=created&direction=desc&since={since}&per_page={PER_PAGE}&page={page}"
        );
        let reply = call(reach, (Method::GET, &list), auth, &HEADERS, None, MOST_LIST).await?;
        if reply.status != 200 {
            return Err(failure(reply.status, &reply, now));
        }
        let issues: Vec<Issue> = reply
            .json()
            .ok_or("GitHub answered 200 with a list Davy cannot read")?;
        if let Some(found) = issues.iter().find(|i| {
            i.body
                .as_deref()
                .is_some_and(|b| tracker::marked(b, marker))
        }) {
            return Ok(Some(found.link()));
        }
        let older = issues.iter().any(|i| {
            i.created_at
                .as_deref()
                .and_then(time::parse)
                .is_some_and(|at| at.as_millisecond() < from)
        });
        if older || issues.len() < PER_PAGE {
            return Ok(None);
        }
    }
    Err(Failed::for_good(PAST_300))
}

/// What a status other than the one wanted means. A `403` or `429` with a
/// rate limit waits as long as it says, or a minute when its headers name
/// no wait, as GitHub asks after a secondary limit, which only the body's
/// words tell from a refusal; a redirect says the repository moved; the
/// statuses no try can change fail the row at once; any other is tried
/// again. The words never hold a byte of the answer.
fn failure(status: u16, reply: &Reply, now: Timestamp) -> Failed {
    let limited = || {
        reply.json::<Refusal>().is_some_and(|r| {
            r.message.to_ascii_lowercase().contains("rate limit")
                || r.documentation_url.contains("rate-limit")
        })
    };
    if matches!(status, 403 | 429)
        && let Some(wait) = wait(&reply.headers, now)
            .or_else(|| (status == 429 || limited()).then_some(SECONDARY_WAIT))
    {
        return Failed::after(
            format!(
                "GitHub answered {status}: its rate limit is reached, so Davy waits {} s",
                wait.as_secs()
            ),
            wait,
        );
    }
    if matches!(status, 301 | 302 | 307 | 308) {
        return Failed::for_good(format!("GitHub answered {status}: {MOVED}"));
    }
    let words = match status {
        400 => "it could not read the request",
        401 => "the token is wrong or has expired",
        403 => "the token may not open issues in this repository",
        404 => "no such repository, or the token cannot see it",
        410 => "the repository has issues turned off",
        422 => "it refused the issue, which no retry can change",
        status => return format!("GitHub answered {status}").into(),
    };
    Failed::for_good(format!("GitHub answered {status}: {words}"))
}
