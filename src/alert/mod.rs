//! Alert channels: where notices about issues and incidents go.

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
pub mod key;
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
/// e-mail channel a plain text message, Teams an Adaptive Card and
/// PagerDuty an event of its Events API v2.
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
        }
    }

    /// Whether a channel of this kind gets the rows stored under `lane`, a
    /// notice's type or `monitor.digest`. PagerDuty gets only what opens
    /// or closes an incident, and the test: no issue notice, digest, quota
    /// notice, expiry warning, cap notice or feedback.
    #[must_use]
    pub fn takes(self, lane: &str) -> bool {
        self != Self::PagerDuty
            || matches!(
                lane,
                "monitor.down" | "monitor.up" | "rule.fired" | "rule.resolved" | "test"
            )
    }

    /// The kinds that come with alert rules, which a server sends to only
    /// with `--unstable-rules`, and `davy channel add` adds only with it.
    #[must_use]
    pub fn unstable(self) -> bool {
        matches!(self, Self::Teams | Self::PagerDuty)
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
        }
    }

    /// The `url` column of the channel row. An address becomes a `mailto:`
    /// URL.
    fn url(&self) -> String {
        match self {
            Self::Webhook(url) | Self::Slack(url) | Self::Teams(url) => url.as_str().to_owned(),
            Self::Email(address) => format!("mailto:{}", address.as_str()),
            Self::PagerDuty { region, .. } => region.url().to_owned(),
        }
    }
}

/// Where a notification goes. The URLs of a webhook, Slack and Teams are
/// credentials, and so is a PagerDuty key. An address is not.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Channel {
    Webhook { url: String, secret: Secret },
    Slack { url: String },
    Email { to: String },
    Teams { url: String },
    PagerDuty { url: String, key: Secret },
}

/// Why a send failed, in words that hold no credential, and whether the
/// row is tried again on the retry schedule or fails at once.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Failed {
    pub error: String,
    pub again: bool,
}

impl Failed {
    /// A failure another try cannot fix.
    #[must_use]
    pub fn for_good(error: impl Into<String>) -> Self {
        Self {
            error: error.into(),
            again: false,
        }
    }
}

impl From<String> for Failed {
    fn from(error: String) -> Self {
        Self { error, again: true }
    }
}

impl From<&str> for Failed {
    fn from(error: &str) -> Self {
        error.to_owned().into()
    }
}

/// The result of one send.
pub type Sent = Result<(), Failed>;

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
