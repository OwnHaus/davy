//! Alert channels: where notices about issues and incidents go.

mod attempt;
pub mod cli;
#[cfg(test)]
mod cli_tests;
pub mod confirm;
pub mod confirm_task;
pub mod deliver;
#[cfg(test)]
mod deliver_tests;
pub mod digest;
#[cfg(test)]
mod digest_tests;
#[cfg(test)]
mod expiring_tests;
#[cfg(test)]
mod fake;
pub mod fired;
#[cfg(test)]
mod fired_tests;
pub mod github;
#[cfg(test)]
mod github_tests;
pub mod key;
pub mod linear;
#[cfg(test)]
mod linear_tests;
pub mod mail;
#[cfg(test)]
mod mail_tests;
mod monitor_digest;
mod notice;
pub mod pagerduty;
#[cfg(test)]
mod pagerduty_tests;
pub mod resolves;
#[cfg(test)]
mod resolves_tests;
pub mod rule_queue;
pub mod store;
mod teams;
#[cfg(test)]
mod teams_tests;
#[cfg(test)]
mod tests;
pub mod ticket;
#[cfg(test)]
mod ticket_tests;
pub mod tracker;
mod tracker_send;
#[cfg(test)]
mod tracker_tests;

pub(crate) use notice::slack;
pub use notice::{
    Expiring, Incident, Issue, IssueCap, Mail, Notice, Quota, Released, What, days_left,
};

use crate::{monitor::CheckUrl, secret, text::hex};
use anyhow::anyhow;
use hmac::{Hmac, KeyInit as _, Mac as _};
use sha2::Sha256;
use std::time::Duration;

const MAX_ADDRESS: usize = 254;
/// How long one webhook or SMTP delivery may take.
const SEND_TIMEOUT: Duration = Duration::from_secs(10);

/// A webhook gets a signed JSON body, Slack an incoming webhook message, an
/// e-mail channel a plain text message, Teams an Adaptive Card,
/// PagerDuty an event of its Events API v2, and GitHub and Linear an
/// issue opened in the tracker.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[serde(rename_all = "lowercase")]
pub enum Kind {
    Webhook,
    Slack,
    Email,
    Teams,
    #[serde(rename = "pagerduty")]
    PagerDuty,
    #[serde(rename = "github")]
    GitHub,
    Linear,
}

impl Kind {
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Webhook => "webhook",
            Self::Slack => "slack",
            Self::Email => "email",
            Self::Teams => "teams",
            Self::PagerDuty => "pagerduty",
            Self::GitHub => "github",
            Self::Linear => "linear",
        }
    }

    /// Whether a channel of this kind opens issues in a tracker.
    #[must_use]
    pub fn tracker(self) -> bool {
        matches!(self, Self::GitHub | Self::Linear)
    }

    /// Whether a channel of this kind gets the rows stored under `lane`, a
    /// notice's type or `monitor.digest`. PagerDuty gets only what opens
    /// or closes an incident, and the test: no issue notice, digest, quota
    /// notice, expiry warning, cap notice or feedback. A tracker gets only
    /// `tracker.open` and the test, and no other kind gets `tracker.open`.
    #[must_use]
    pub fn takes(self, lane: &str) -> bool {
        match self {
            Self::PagerDuty => matches!(
                lane,
                "monitor.down" | "monitor.up" | "rule.fired" | "rule.resolved" | "test"
            ),
            Self::GitHub | Self::Linear => matches!(lane, "tracker.open" | "test"),
            Self::Webhook | Self::Slack | Self::Email | Self::Teams => lane != "tracker.open",
        }
    }

    /// The kinds that come with alert rules, which a server sends to only
    /// with `--unstable-rules`, and `davy channel add` adds only with it.
    #[must_use]
    pub fn unstable(self) -> bool {
        matches!(
            self,
            Self::Teams | Self::PagerDuty | Self::GitHub | Self::Linear
        )
    }
}

/// One `user@domain` address of at most 254 bytes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EmailAddress(lettre::Address);

impl EmailAddress {
    pub fn parse(s: &str) -> Result<Self, String> {
        if s.len() > MAX_ADDRESS {
            return Err(format!("the address is longer than {MAX_ADDRESS} bytes"));
        }
        s.parse()
            .map(Self)
            .map_err(|e| format!("the address is not valid: {e}"))
    }

    #[must_use]
    pub fn as_str(&self) -> &str {
        self.0.as_ref()
    }
}

/// Where a new channel sends its notices.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Destination {
    Webhook(CheckUrl),
    Slack(CheckUrl),
    Email(EmailAddress),
    /// The URL of a Teams workflow, always `https`.
    Teams(CheckUrl),
    /// A PagerDuty service's integration key, sent to the events host of
    /// `region`.
    PagerDuty {
        region: pagerduty::Region,
        key: Secret,
    },
    /// A GitHub repository, opened issues in with a token, with the labels
    /// each issue gets.
    GitHub {
        repo: tracker::Repo,
        labels: Vec<String>,
        token: Secret,
    },
    /// A Linear team by its UUID, opened issues in with an API key.
    Linear {
        team: tracker::Team,
        key: Secret,
    },
}

impl Destination {
    #[must_use]
    pub fn kind(&self) -> Kind {
        match self {
            Self::Webhook(_) => Kind::Webhook,
            Self::Slack(_) => Kind::Slack,
            Self::Email(_) => Kind::Email,
            Self::Teams(_) => Kind::Teams,
            Self::PagerDuty { .. } => Kind::PagerDuty,
            Self::GitHub { .. } => Kind::GitHub,
            Self::Linear { .. } => Kind::Linear,
        }
    }

    /// The `url` column of the channel row. An address becomes a `mailto:`
    /// URL.
    fn url(&self) -> String {
        match self {
            Self::Webhook(url) | Self::Slack(url) | Self::Teams(url) => url.as_str().to_owned(),
            Self::Email(address) => format!("mailto:{}", address.as_str()),
            Self::PagerDuty { region, .. } => region.url().to_owned(),
            Self::GitHub { repo, .. } => repo.url(),
            Self::Linear { .. } => tracker::LINEAR_URL.to_owned(),
        }
    }

    /// The `config` column of the channel row, JSON that holds no secret.
    fn config(&self) -> serde_json::Result<Option<String>> {
        let config = match self {
            Self::GitHub { labels, .. } => tracker::Config {
                labels: labels.clone(),
                team: None,
            },
            Self::Linear { team, .. } => tracker::Config {
                labels: Vec::new(),
                team: Some(team.as_str().to_owned()),
            },
            _ => return Ok(None),
        };
        serde_json::to_string(&config).map(Some)
    }
}

/// Where a notification goes. The URLs of a webhook, Slack and Teams are
/// credentials, and so are a PagerDuty key, a GitHub token and a Linear
/// key. An address is not.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Channel {
    Webhook {
        url: String,
        secret: Secret,
    },
    Slack {
        url: String,
    },
    Email {
        to: String,
    },
    Teams {
        url: String,
    },
    PagerDuty {
        url: String,
        key: Secret,
    },
    GitHub {
        url: String,
        token: Secret,
        labels: Vec<String>,
    },
    Linear {
        url: String,
        key: Secret,
        team: String,
    },
}

/// Why a send failed, in words that hold no credential, and whether the
/// row is tried again on the retry schedule or fails at once. `wait`,
/// which a tracker's rate limit sets, replaces the schedule's wait before
/// the next try.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Failed {
    pub error: String,
    pub again: bool,
    pub wait: Option<Duration>,
}

impl Failed {
    /// A failure another try cannot fix.
    #[must_use]
    pub fn for_good(error: impl Into<String>) -> Self {
        Self {
            error: error.into(),
            again: false,
            wait: None,
        }
    }

    /// A failure to try again after `wait`, which a rate limit named.
    #[must_use]
    pub fn after(error: impl Into<String>, wait: Duration) -> Self {
        Self {
            error: error.into(),
            again: true,
            wait: Some(wait),
        }
    }
}

impl From<String> for Failed {
    fn from(error: String) -> Self {
        Self {
            error,
            again: true,
            wait: None,
        }
    }
}

impl From<&str> for Failed {
    fn from(error: &str) -> Self {
        error.to_owned().into()
    }
}

/// The result of one send: for a tracker, the issue it opened or found.
pub type Sent = Result<Option<tracker::Link>, Failed>;

/// 32 random bytes as 64 lowercase hex characters. A webhook receiver checks
/// the signature of each delivery with it. A PagerDuty integration key is
/// kept as one too, so it never shows in debug output.
#[derive(Clone, PartialEq, Eq)]
pub struct Secret(String);

impl std::fmt::Debug for Secret {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Secret(..)")
    }
}

impl Secret {
    fn random() -> anyhow::Result<Self> {
        let hex = secret::random_hex().map_err(|e| anyhow!("no randomness for a secret: {e}"))?;
        Ok(Self(hex))
    }

    /// A secret read back from its channel row.
    #[must_use]
    pub fn load(s: String) -> Self {
        Self(s)
    }

    /// The `Davy-Signature` header of `body` sent at unix second `t`, the
    /// scheme Stripe uses. The key is the secret's 64 characters as text.
    pub fn sign(&self, t: i64, body: &str) -> anyhow::Result<String> {
        let mut mac = Hmac::<Sha256>::new_from_slice(self.0.as_bytes())
            .map_err(|e| anyhow!("HMAC refused the secret as a key: {e}"))?;
        mac.update(format!("{t}.").as_bytes());
        mac.update(body.as_bytes());
        Ok(format!("t={t},v1={}", hex(&mac.finalize().into_bytes())))
    }

    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// How long to wait after the `failures`-th failed delivery of a row, or
/// `None` when the row has failed for good: 30 s, then doubling to 8 min.
#[must_use]
pub fn retry_after(failures: u32) -> Option<Duration> {
    let doublings = failures.checked_sub(1).filter(|&d| d < 5)?;
    Some(Duration::from_secs(30 << doublings))
}
