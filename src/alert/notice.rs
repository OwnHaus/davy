//! What a notice says, and the body each channel kind gets for it.

use super::Kind;
use crate::{event::Timestamp, text, time};
use serde::{Deserialize, Serialize};

/// Slack shows a long title in full, so one event cannot fill a channel.
const MAX_TEXT_CHARS: usize = 200;
const DAY_MS: Timestamp = 24 * 3600 * 1000;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Issue {
    pub id: i64,
    pub title: String,
    pub culprit: Option<String>,
    pub level: String,
    pub release: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Incident {
    pub id: i64,
    pub monitor: i64,
    /// The monitor's name.
    pub name: String,
    pub reason: String,
    /// When the incident started: with its ID, the incident PagerDuty
    /// knows it by, which no later incident shares.
    pub started_at: Timestamp,
    /// Set on a `monitor.down` a maintenance window held and the sweep
    /// sent once the window's run ended.
    pub released: Option<Released>,
}

/// What a `monitor.down` sent late says of why.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Released {
    /// The maintenance window that held it.
    pub by: i64,
    /// When the incident started, which the late notice's `at` is not.
    pub started_at: Timestamp,
}

impl Released {
    /// ` (since 02:14 UTC, held by maintenance 3)` for a notice made at
    /// `at`, with the date as well when the incident started on another
    /// UTC day, as a one-off window holds for up to 7 days.
    fn since(self, at: Timestamp) -> String {
        let started = time::rfc3339_ms(self.started_at);
        let (date, clock) = (started.get(..10), started.get(11..16));
        let date = match date {
            Some(d) if self.started_at.div_euclid(DAY_MS) != at.div_euclid(DAY_MS) => {
                format!("{d} ")
            }
            _ => String::new(),
        };
        let clock = clock.unwrap_or(&started);
        format!(
            " (since {date}{clock} UTC, held by maintenance {})",
            self.by
        )
    }
}

/// A project's use of a daily quota, as an alert shows it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Quota {
    /// `errors`, `logs`, `spans` or `metrics`.
    pub signal: &'static str,
    /// Error events, log bytes, spans or metric points today, and the
    /// quota.
    pub used: u64,
    pub quota: u64,
    pub percent: u64,
    pub warn_percent: u8,
    /// The midnight UTC when the count starts again.
    pub resets_at: String,
}

impl Quota {
    /// `1.6 GB of 2.0 GB`, `4000 of 5000 events`, `4000 of 5000 spans` or
    /// `4000 of 5000 points`.
    fn amounts(&self) -> (String, String) {
        match self.signal {
            "logs" => (
                crate::usage::human(self.used),
                crate::usage::human(self.quota),
            ),
            "spans" => (self.used.to_string(), format!("{} spans", self.quota)),
            "metrics" => (self.used.to_string(), format!("{} points", self.quota)),
            _ => (self.used.to_string(), format!("{} events", self.quota)),
        }
    }

    /// `Logs`, `Spans`, `Metrics` or `Errors`.
    fn title(&self) -> &'static str {
        match self.signal {
            "logs" => "Logs",
            "spans" => "Spans",
            "metrics" => "Metrics",
            _ => "Errors",
        }
    }
}

/// A project reached the cap on new issues in an hour of receipt.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct IssueCap {
    /// The server's `--max-new-issues-per-hour`.
    pub per_hour: i64,
    /// The start of the next hour, when the project opens issues again.
    pub resets_at: String,
}

/// A certificate or a domain a monitor watches nears its end.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Expiring {
    pub monitor: i64,
    /// The monitor's name.
    pub name: String,
    pub what: What,
    /// The host the operator typed, with the port for a certificate on an
    /// `https` URL, or the domain. Never the host that served the
    /// certificate, which the answering server chooses.
    pub subject: String,
    pub expires_at: Timestamp,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum What {
    Certificate,
    Domain,
}

/// Whole days from `at` to `expires_at`, rounded down, so 0 in its last
/// day and -1 in the first day after it, as a notice counts them.
#[must_use]
pub fn days_left(expires_at: Timestamp, at: Timestamp) -> i64 {
    expires_at.saturating_sub(at).div_euclid(DAY_MS)
}

impl Expiring {
    /// [`days_left`] of its end.
    fn days_left(&self, at: Timestamp) -> i64 {
        days_left(self.expires_at, at)
    }

    /// `certificate for api.example.com expires in 13 days (2026-12-22)`,
    /// without the port 443.
    #[must_use]
    pub fn text(&self, at: Timestamp) -> String {
        let what = match self.what {
            What::Certificate => {
                let host = self.subject.strip_suffix(":443").unwrap_or(&self.subject);
                format!("certificate for {host}")
            }
            What::Domain => format!("domain {}", self.subject),
        };
        let date = time::rfc3339_ms(self.expires_at);
        let date = date.get(..10).unwrap_or(&date);
        let when = if self.expires_at <= at {
            match (at - self.expires_at) / DAY_MS {
                0 => "expired less than a day ago".to_owned(),
                1 => "expired 1 day ago".to_owned(),
                days => format!("expired {days} days ago"),
            }
        } else {
            match self.days_left(at) {
                0 => "expires within a day".to_owned(),
                1 => "expires in 1 day".to_owned(),
                days => format!("expires in {days} days"),
            }
        };
        format!("{what} {when} ({date})")
    }

    /// What a domain's notice says besides its line, in Slack and e-mail:
    /// a registrar that renews on the day the domain expires warns once a
    /// year without any fault.
    #[must_use]
    pub fn hint(&self) -> Option<&'static str> {
        (self.what == What::Domain).then_some(
            "check the registrar's auto-renew, as many renew a domain only on the day it expires",
        )
    }
}

/// A change a team hears about. It holds what the body shows, read in the
/// same transaction as the change.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Notice {
    IssueNew(Issue),
    IssueRegressed(Issue),
    MonitorDown(Incident),
    MonitorUp(Incident),
    MonitorExpiring(Expiring),
    /// A project's use reached the warn percent of a daily quota.
    QuotaWarn(Quota),
    /// A project's use reached a daily quota, refused until midnight UTC.
    QuotaReached(Quota),
    /// The first event of an hour the cap on new issues kept out.
    IssueCap(IssueCap),
    /// What an agent reported with `submit_feedback`, row `id`.
    Feedback {
        id: i64,
        feedback: crate::feedback::Feedback,
    },
    Test,
    /// The resolve of the test notice of row `trigger`, which `davy channel
    /// test` queues after it for a PagerDuty channel, so the test incident
    /// closes.
    TestResolved {
        trigger: i64,
    },
    /// A rule fired for the event that opened or reopened an issue.
    RuleFired(Box<super::fired::Fired>),
    /// A firing of a rule that counts is over.
    RuleResolved(Box<super::fired::Fired>),
    /// An open firing that pausing or removing its rule closed, which only
    /// a PagerDuty target hears of, as only there it opened an incident.
    RuleClosed {
        firing: i64,
    },
    /// A rule fired for an issue, and a tracker channel among its targets
    /// opens one ticket for it. `id` is the ticket's id of the issue and
    /// channel, see `tracker::ticket_id`: a Linear channel sends it as the
    /// issue's own id, and a GitHub channel puts it in its marker.
    TrackerOpen {
        fired: Box<super::fired::Fired>,
        id: String,
    },
}

/// The payload of an e-mail row: what the notifier puts in the message.
#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Mail {
    pub subject: String,
    pub text: String,
    /// `<row id>.<created ms>`, the local part of the `Message-ID` after
    /// `davy.`, so a repeat after a restart has the same ID.
    pub message_id: String,
}

#[derive(Serialize)]
struct Webhook<'a> {
    id: i64,
    #[serde(rename = "type")]
    kind: &'static str,
    project: Option<&'a str>,
    at: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    issue: Option<&'a Issue>,
    #[serde(skip_serializing_if = "Option::is_none")]
    monitor: Option<Monitor<'a>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    incident: Option<IncidentBody<'a>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    expiring: Option<ExpiringBody<'a>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    feedback: Option<FeedbackBody<'a>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    quota: Option<&'a Quota>,
    #[serde(skip_serializing_if = "Option::is_none")]
    issue_cap: Option<&'a IssueCap>,
    #[serde(skip_serializing_if = "Option::is_none")]
    rule: Option<&'a super::fired::Rule>,
    #[serde(skip_serializing_if = "Option::is_none")]
    firing: Option<&'a super::fired::Firing>,
    #[serde(skip_serializing_if = "Option::is_none")]
    link: Option<&'a str>,
}

#[derive(Serialize)]
struct FeedbackBody<'a> {
    id: i64,
    #[serde(flatten)]
    feedback: &'a crate::feedback::Feedback,
}

#[derive(Serialize)]
struct Monitor<'a> {
    id: i64,
    name: &'a str,
}

#[derive(Serialize)]
struct ExpiringBody<'a> {
    what: &'static str,
    name: &'a str,
    expires_at: String,
    days_left: i64,
}

#[derive(Serialize)]
struct IncidentBody<'a> {
    id: i64,
    reason: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    held_by: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    started_at: Option<String>,
}

impl Notice {
    /// The `type` field of a webhook body and the `type` column of its row.
    #[must_use]
    pub fn kind(&self) -> &'static str {
        match self {
            Self::IssueNew(_) => "issue.new",
            Self::IssueRegressed(_) => "issue.regressed",
            Self::MonitorDown(_) => "monitor.down",
            Self::MonitorUp(_) => "monitor.up",
            Self::MonitorExpiring(_) => "monitor.expiring",
            Self::QuotaWarn(_) => "quota.warn",
            Self::QuotaReached(_) => "quota.reached",
            Self::IssueCap(_) => "issue.cap",
            Self::Feedback { .. } => "feedback",
            Self::Test | Self::TestResolved { .. } => "test",
            Self::RuleFired(_) => "rule.fired",
            Self::RuleResolved(_) | Self::RuleClosed { .. } => "rule.resolved",
            Self::TrackerOpen { .. } => "tracker.open",
        }
    }

    /// The JSON body sent to a channel of `kind` for notification row `id`.
    /// `project` is `None` for a test notice to a channel of every project.
    pub fn render(
        &self,
        kind: Kind,
        id: i64,
        project: Option<&str>,
        at: Timestamp,
    ) -> serde_json::Result<String> {
        match kind {
            Kind::Webhook => serde_json::to_string(&self.webhook(id, project, at)),
            Kind::Slack => serde_json::to_string(&serde_json::json!({
                "text": slack(&self.chat(project, at)),
                "unfurl_links": false,
                "unfurl_media": false,
            })),
            Kind::Email => serde_json::to_string(&self.mail(id, project, at)),
            Kind::Teams => super::teams::notice(self, project, at),
            Kind::PagerDuty => super::pagerduty::stored(self, id, project, at),
            Kind::GitHub | Kind::Linear => super::tracker::stored(self, kind, project, at),
        }
    }

    /// The line of a Slack message, its control characters replaced so a
    /// title cannot start a line of its own, and below it a domain's hint
    /// or a rule's severity and link.
    pub(crate) fn chat(&self, project: Option<&str>, at: Timestamp) -> String {
        let line = text::printable(&self.line(project, at), ' ').into_owned();
        let hint = match self {
            Self::MonitorExpiring(e) => e.hint().map(str::to_owned),
            Self::RuleFired(f) | Self::RuleResolved(f) | Self::TrackerOpen { fired: f, .. } => {
                Some(f.below())
            }
            _ => None,
        };
        match hint {
            Some(hint) => format!("{line}\n{hint}"),
            None => line,
        }
    }

    fn mail(&self, id: i64, project: Option<&str>, at: Timestamp) -> Mail {
        let line = text::printable(&self.line(project, at), ' ').into_owned();
        let details = self
            .details(at)
            .into_iter()
            .map(|(name, value)| format!("{name}: {value}"))
            .collect::<Vec<_>>()
            .join("\n");
        let text = format!("{line}\n\n{details}\n");
        Mail {
            subject: line,
            text,
            message_id: format!("{id}.{at}"),
        }
    }

    /// The `name: value` lines of an e-mail body.
    fn details(&self, at: Timestamp) -> Vec<(&'static str, String)> {
        let mut lines = match self {
            Self::IssueNew(issue) | Self::IssueRegressed(issue) => {
                let mut lines = vec![
                    ("title", one_line(&issue.title)),
                    ("issue_id", issue.id.to_string()),
                    ("level", issue.level.clone()),
                ];
                lines.extend(issue.culprit.as_deref().map(|c| ("culprit", one_line(c))));
                lines.extend(issue.release.as_deref().map(|r| ("release", one_line(r))));
                lines
            }
            Self::MonitorDown(i) | Self::MonitorUp(i) => {
                let mut lines = vec![
                    ("monitor", i.name.clone()),
                    ("monitor_id", i.monitor.to_string()),
                    ("incident_id", i.id.to_string()),
                    ("reason", cut(&i.reason)),
                ];
                if let Some(r) = i.released {
                    lines.push(("started_at", time::rfc3339_ms(r.started_at)));
                    lines.push(("held_by", r.by.to_string()));
                }
                lines
            }
            Self::MonitorExpiring(e) => {
                let mut lines = vec![
                    ("monitor", e.name.clone()),
                    ("monitor_id", e.monitor.to_string()),
                    ("what", e.what.as_str().to_owned()),
                    ("name", e.subject.clone()),
                    ("expires_at", time::rfc3339_ms(e.expires_at)),
                    ("days_left", e.days_left(at).to_string()),
                ];
                lines.extend(e.hint().map(|h| ("renewal", h.to_owned())));
                lines
            }
            Self::Feedback { id, feedback } => {
                let mut lines = vec![
                    ("feedback_id", id.to_string()),
                    ("client", client(feedback).to_owned()),
                    ("tried", feedback.tried.clone()),
                    ("happened", feedback.happened.clone()),
                ];
                lines.extend(feedback.fix.clone().map(|f| ("fix", f)));
                lines
            }
            Self::QuotaWarn(q) | Self::QuotaReached(q) => vec![
                ("signal", q.signal.to_owned()),
                ("used", q.used.to_string()),
                ("quota", q.quota.to_string()),
                ("percent", q.percent.to_string()),
                ("warn_percent", q.warn_percent.to_string()),
                ("resets_at", q.resets_at.clone()),
            ],
            Self::IssueCap(cap) => vec![
                ("per_hour", cap.per_hour.to_string()),
                ("resets_at", cap.resets_at.clone()),
            ],
            Self::Test => Vec::new(),
            Self::TestResolved { trigger } => vec![("test_id", trigger.to_string())],
            Self::RuleFired(f) | Self::RuleResolved(f) | Self::TrackerOpen { fired: f, .. } => {
                f.details()
            }
            Self::RuleClosed { firing } => vec![("firing_id", firing.to_string())],
        };
        lines.push(("at", time::rfc3339_ms(at)));
        lines
    }

    fn webhook<'a>(&'a self, id: i64, project: Option<&'a str>, at: Timestamp) -> Webhook<'a> {
        let (issue, incident) = match self {
            Self::IssueNew(issue) | Self::IssueRegressed(issue) => (Some(issue), None),
            Self::RuleFired(f) | Self::RuleResolved(f) | Self::TrackerOpen { fired: f, .. } => {
                (f.subject.issue(), None)
            }
            Self::MonitorDown(incident) | Self::MonitorUp(incident) => (None, Some(incident)),
            Self::Feedback { .. }
            | Self::MonitorExpiring(_)
            | Self::QuotaWarn(_)
            | Self::QuotaReached(_)
            | Self::IssueCap(_)
            | Self::Test
            | Self::TestResolved { .. }
            | Self::RuleClosed { .. } => (None, None),
        };
        let feedback = match self {
            Self::Feedback { id, feedback } => Some(FeedbackBody { id: *id, feedback }),
            _ => None,
        };
        let quota = match self {
            Self::QuotaWarn(q) | Self::QuotaReached(q) => Some(q),
            _ => None,
        };
        let expiring = match self {
            Self::MonitorExpiring(e) => Some(e),
            _ => None,
        };
        let fired = match self {
            Self::RuleFired(f) | Self::RuleResolved(f) | Self::TrackerOpen { fired: f, .. } => {
                Some(f.as_ref())
            }
            _ => None,
        };
        let monitor = incident
            .map(|i| (i.monitor, i.name.as_str()))
            .or(expiring.map(|e| (e.monitor, e.name.as_str())));
        Webhook {
            id,
            kind: self.kind(),
            project,
            at: time::rfc3339_ms(at),
            issue,
            monitor: monitor.map(|(id, name)| Monitor { id, name }),
            incident: incident.map(|i| IncidentBody {
                id: i.id,
                reason: &i.reason,
                held_by: i.released.map(|r| r.by),
                started_at: i.released.map(|r| time::rfc3339_ms(r.started_at)),
            }),
            expiring: expiring.map(|e| ExpiringBody {
                what: e.what.as_str(),
                name: &e.subject,
                expires_at: time::rfc3339_ms(e.expires_at),
                days_left: e.days_left(at),
            }),
            feedback,
            quota,
            issue_cap: match self {
                Self::IssueCap(cap) => Some(cap),
                _ => None,
            },
            rule: fired.map(|f| &f.rule),
            firing: fired.map(|f| &f.firing),
            link: fired.map(|f| f.link.as_str()),
        }
    }

    /// The firing a notice tells of, stored with its outbox rows.
    #[must_use]
    pub fn firing(&self) -> Option<i64> {
        match self {
            Self::RuleFired(f) | Self::RuleResolved(f) | Self::TrackerOpen { fired: f, .. } => {
                Some(f.firing.id)
            }
            Self::RuleClosed { firing } => Some(*firing),
            _ => None,
        }
    }

    /// The issue of an issue notice, which waits for a digest. A rule's
    /// notice has its issue too, and is not digested.
    #[must_use]
    pub fn issue(&self) -> Option<&Issue> {
        match self {
            Self::IssueNew(issue) | Self::IssueRegressed(issue) => Some(issue),
            _ => None,
        }
    }

    /// One line such as `[shop] API is down: HTTP 503`, for a notice made
    /// at `at`.
    pub(super) fn line(&self, project: Option<&str>, at: Timestamp) -> String {
        let text = match self {
            // Said as the design says it, `shop: "name" fired: ...`.
            Self::RuleFired(f) | Self::TrackerOpen { fired: f, .. } => {
                return f.line(project, false);
            }
            Self::RuleResolved(f) => return f.line(project, true),
            Self::IssueNew(issue) => format!("New issue: {}", cut(&issue.title)),
            Self::IssueRegressed(issue) => format!("Issue regressed: {}", cut(&issue.title)),
            Self::MonitorDown(i) => {
                let held = i.released.map(|r| r.since(at)).unwrap_or_default();
                format!("{} is down: {}{held}", i.name, cut(&i.reason))
            }
            Self::MonitorUp(i) => format!("{} is up again", i.name),
            Self::MonitorExpiring(e) => format!("{}: {}", e.name, e.text(at)),
            Self::Feedback { feedback, .. } => format!(
                "Feedback from {}: {}",
                client(feedback),
                cut(&feedback.happened)
            ),
            Self::QuotaWarn(q) => {
                let (used, quota) = q.amounts();
                format!(
                    "{} at {}% of the daily quota: {used} of {quota}",
                    q.title(),
                    q.percent
                )
            }
            Self::QuotaReached(q) => format!(
                "{} reached the daily quota of {}, refused until midnight UTC",
                q.title(),
                q.amounts().1
            ),
            Self::IssueCap(cap) => format!(
                "Reached the cap of {} new issues an hour: errors that would open another are not stored until {}",
                cap.per_hour, cap.resets_at
            ),
            Self::Test => "Test notice from Davy".to_owned(),
            Self::TestResolved { .. } => "Test notice from Davy, resolved".to_owned(),
            Self::RuleClosed { firing } => {
                format!("Firing {firing} closed, as its rule was paused or removed")
            }
        };
        match project {
            Some(project) => format!("[{project}] {text}"),
            None => text,
        }
    }
}

impl What {
    fn as_str(self) -> &'static str {
        match self {
            Self::Certificate => "certificate",
            Self::Domain => "domain",
        }
    }
}

fn client(feedback: &crate::feedback::Feedback) -> &str {
    feedback.client.as_deref().unwrap_or("an agent")
}

pub(super) fn cut(s: &str) -> String {
    s.chars().take(MAX_TEXT_CHARS).collect()
}

/// A sender's text as the value of one `name: value` line of an e-mail
/// body: cut, with every control character a space, so a newline in it
/// cannot start a line of its own, such as `link:`.
pub(super) fn one_line(s: &str) -> String {
    text::printable(&cut(s), ' ').into_owned()
}

/// Escaped so a title from an event cannot mention `@channel` or hide a link.
pub(crate) fn slack(line: &str) -> String {
    line.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}
