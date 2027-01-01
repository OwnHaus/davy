//! PagerDuty's Events API v2: what a channel stores, the event the notifier
//! completes and sends, and the resolves that pausing a rule owes. See
//! "PagerDuty" in docs/design.md.

use super::{Failed, Kind, Notice, Secret, Sent, fired::Subject, store};
use crate::{event::Timestamp, text};
use anyhow::Result;
use rusqlite::{Connection, OptionalExtension as _};
use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};
use url::Url;

/// The events host of each region, with the path of its events page.
pub const US: &str = "https://events.pagerduty.com/v2/enqueue";
pub const EU: &str = "https://events.eu.pagerduty.com/v2/enqueue";
/// The most characters `payload.summary` takes.
const MAX_SUMMARY: usize = 1024;

/// Where a channel's events go, set with `--region`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Region {
    #[default]
    Us,
    Eu,
}

impl Region {
    #[must_use]
    pub fn url(self) -> &'static str {
        match self {
            Self::Us => US,
            Self::Eu => EU,
        }
    }

    /// The region of a stored URL, `None` for one Davy did not store.
    #[must_use]
    pub fn of(url: &str) -> Option<Self> {
        [Self::Us, Self::Eu].into_iter().find(|r| r.url() == url)
    }

    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Us => "us",
            Self::Eu => "eu",
        }
    }
}

#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
enum Action {
    Trigger,
    Resolve,
}

/// An event as its outbox row holds it: no key, and nothing from the
/// public URL, which the notifier adds when it sends.
#[derive(Debug, Serialize, Deserialize)]
struct Stored {
    event_action: Action,
    /// `firing-812`, `incident-40-1795164121000` or `test-7`, the end of
    /// the dedup key.
    dedup: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    summary: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    severity: Option<String>,
    /// A path such as `/ui/monitors/5`, or a whole URL.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    link: Option<Link>,
}

#[derive(Debug, Serialize, Deserialize)]
struct Link {
    href: String,
    text: String,
}

/// The stored event of `notice` for outbox row `id`, made at `at`. A firing
/// or a monitor that goes down triggers, and its end resolves the same
/// dedup key. An error for a notice a PagerDuty channel does not take,
/// which [`Kind::takes`] keeps from it.
pub(super) fn stored(
    notice: &Notice,
    id: i64,
    project: Option<&str>,
    at: Timestamp,
) -> serde_json::Result<String> {
    let trigger = |dedup: String, severity: &str, link: Option<Link>| {
        let line = text::printable(&notice.line(project, at), ' ').into_owned();
        Stored {
            event_action: Action::Trigger,
            dedup,
            summary: Some(line.chars().take(MAX_SUMMARY).collect()),
            severity: Some(severity.to_owned()),
            link,
        }
    };
    let resolve = |dedup: String| Stored {
        event_action: Action::Resolve,
        dedup,
        summary: None,
        severity: None,
        link: None,
    };
    let event = match notice {
        Notice::RuleFired(f) => trigger(
            format!("firing-{}", f.firing.id),
            f.rule.severity.as_str(),
            Some(Link {
                href: f.link.clone(),
                text: match (&f.subject, f.subject.issue()) {
                    (_, Some(issue)) => format!("Issue {} in Davy", issue.id),
                    (Subject::Spans(_), None) => "Rule in Davy".to_owned(),
                    (_, None) => "Logs in Davy".to_owned(),
                },
            }),
        ),
        Notice::RuleResolved(f) => resolve(format!("firing-{}", f.firing.id)),
        Notice::RuleClosed { firing } => resolve(format!("firing-{firing}")),
        Notice::MonitorDown(i) => trigger(
            incident_key(i),
            "critical",
            Some(Link {
                href: format!("/ui/monitors/{}", i.monitor),
                text: format!("Monitor {} in Davy", i.monitor),
            }),
        ),
        Notice::MonitorUp(i) => resolve(incident_key(i)),
        Notice::Test => trigger(format!("test-{id}"), "info", None),
        Notice::TestResolved { trigger } => resolve(format!("test-{trigger}")),
        other => {
            return Err(serde::ser::Error::custom(format_args!(
                "a PagerDuty channel takes no {}",
                other.kind()
            )));
        }
    };
    serde_json::to_string(&event)
}

/// The end of the dedup key of `incident`: its ID and its start, so an ID
/// SQLite gives again once the incident is gone (its monitor removed, or
/// the table emptied by retention) names another incident.
fn incident_key(incident: &super::Incident) -> String {
    format!("incident-{}-{}", incident.id, incident.started_at)
}

#[derive(Serialize)]
struct Event<'a> {
    routing_key: &'a str,
    #[serde(rename = "event_action")]
    action: Action,
    dedup_key: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    client: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    client_url: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    payload: Option<Payload<'a>>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    links: Vec<Link>,
}

#[derive(Serialize)]
struct Payload<'a> {
    summary: &'a str,
    source: &'a str,
    severity: &'a str,
}

/// The body sent for `stored` with `key`, from the server at `public_url`.
/// A stored event Davy cannot read fails for good, as no try can mend it.
/// The error never holds the key.
pub(super) fn event(stored: &str, key: &Secret, public_url: &Url) -> Result<String, Failed> {
    let unreadable = || Failed::for_good("the stored PagerDuty event is not readable");
    let s: Stored = serde_json::from_str(stored).map_err(|_not_an_event| unreadable())?;
    let base = public_url.as_str().trim_end_matches('/');
    let mut event = Event {
        routing_key: key.as_str(),
        action: Action::Resolve,
        dedup_key: format!("davy-{}-{}", server(base), s.dedup),
        client: None,
        client_url: None,
        payload: None,
        links: Vec::new(),
    };
    if s.event_action == Action::Trigger {
        let (Some(summary), Some(severity)) = (&s.summary, &s.severity) else {
            return Err(unreadable());
        };
        event.action = Action::Trigger;
        event.client = Some("Davy");
        event.client_url = Some(format!("{base}/ui/"));
        event.payload = Some(Payload {
            summary,
            source: public_url.host_str().unwrap_or("davy"),
            severity,
        });
        event.links = s
            .link
            .map(|Link { href, text }| Link {
                href: if href.starts_with('/') {
                    format!("{base}{href}")
                } else {
                    href
                },
                text,
            })
            .into_iter()
            .collect();
    }
    serde_json::to_string(&event).map_err(|_not_written| unreadable())
}

/// 16 hex characters of a hash of the server's public URL, so two servers
/// behind one integration key never share a dedup key.
fn server(base: &str) -> String {
    let hash = Sha256::digest(base.as_bytes());
    text::hex(hash.get(..8).unwrap_or_default())
}

/// What PagerDuty's answer of `status` means. `202` is sent; `400` fails
/// the row at once, as PagerDuty says not to retry it; anything else
/// follows the retry schedule. The words never hold the answer's body.
pub(super) fn answered(status: u16) -> Sent {
    match status {
        202 => Ok(None),
        400 => Err(Failed::for_good(
            "PagerDuty answered 400: it refused the event, which no retry can change",
        )),
        status => Err(format!("HTTP {status}").into()),
    }
}

/// The PagerDuty targets of rule ?1, through the key of `rule_targets`.
pub(crate) const TARGETS: &str = "SELECT ch.id FROM rule_targets t JOIN channels ch ON ch.id=t.channel_id
     WHERE t.rule_id=?1 AND ch.kind='pagerduty' AND ch.confirmed_at IS NOT NULL ORDER BY t.channel_id";
/// The open firings of rule ?1 that were sent, through the index of open
/// firings.
pub(crate) const OPEN_SENT: &str = "SELECT id FROM rule_firings INDEXED BY rule_firings_open
     WHERE rule_id=?1 AND closed_at IS NULL AND outcome='sent'";

/// The PagerDuty targets of rule `rule`.
pub(super) fn targets(c: &Connection, rule: i64) -> Result<Vec<i64>> {
    Ok(c.prepare_cached(TARGETS)?
        .query_map([rule], |r| r.get(0))?
        .collect::<rusqlite::Result<_>>()?)
}

/// The open firings of rule `rule` that were sent.
pub(super) fn open_sent(c: &Connection, rule: i64) -> Result<Vec<i64>> {
    Ok(c.prepare_cached(OPEN_SENT)?
        .query_map([rule], |r| r.get(0))?
        .collect::<rusqlite::Result<_>>()?)
}

/// Queues at `at` the resolve of each open firing of rule `rule` that was
/// sent, for each PagerDuty target of the rule, before pausing or removing
/// the rule closes them, so no incident stays open that Davy will never
/// close. Other kinds hear nothing, as they have nothing left open. Gives
/// how many resolves a full outbox dropped, which the command reports, see
/// [`super::resolves::dropped`]. A project being removed resolves its
/// rules' firings at once, see [`super::resolves::project_removed`].
pub fn closing(c: &Connection, rule: i64, at: Timestamp) -> Result<usize> {
    let Some((project, slug)) = c
        .prepare_cached(
            "SELECT r.project_id, p.slug FROM rules r JOIN projects p ON p.id=r.project_id
             WHERE r.id=?1",
        )?
        .query_row([rule], |r| {
            Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?))
        })
        .optional()?
    else {
        return Ok(0);
    };
    if !crate::removal::accepts(c, project)? {
        return Ok(0);
    }
    let targets = targets(c, rule)?;
    if targets.is_empty() {
        return Ok(0);
    }
    let mut lost = 0;
    for firing in open_sent(c, rule)? {
        let notice = Notice::RuleClosed { firing };
        for &channel in &targets {
            let queued = store::queue(
                c,
                channel,
                Kind::PagerDuty,
                Some((project, &slug)),
                &notice,
                at,
            )?;
            lost += usize::from(!queued);
        }
    }
    Ok(lost)
}
