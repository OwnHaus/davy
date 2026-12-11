//! The flags of a monitor's domain on `davy monitor add` and `edit`, and
//! the hint `add` prints for a host of two labels ("Domain expiry" in
//! `docs/design.md`).

use super::{
    NewMonitor,
    edit::Edit,
    expiry::DEFAULT_DOMAIN,
    name::{DomainName, Host},
};
use crate::time;
use clap::Args;
use std::time::Duration;

/// How long before its registration ends a domain warns, `None` for `off`.
#[derive(Clone, Copy, Debug)]
pub struct DomainThreshold(Option<Duration>);

fn domain_expiry(s: &str) -> Result<DomainThreshold, String> {
    if s == "off" {
        return Ok(DomainThreshold(None));
    }
    let d = time::duration(s).ok_or_else(|| format!("expected 30d or off, got {s:?}"))?;
    Ok(DomainThreshold(Some(d)))
}

/// The domain flags of `add`. clap leaves `requires` unchecked for a
/// flattened flag, so `--domain-expiry` without `--domain` is refused in
/// [`DomainFlags::apply`].
#[derive(Args)]
pub struct DomainFlags {
    /// Warn before the registration of this domain ends, as its registry's
    /// RDAP service says. The monitor's host or a parent of it, such as
    /// example.com for api.example.com.
    #[arg(long, hide = true, value_parser = DomainName::parse, conflicts_with = "heartbeat")]
    domain: Option<DomainName>,
    /// Warn this long before the domain's registration ends, 1d to 90d,
    /// or `off`. Default 30d.
    #[arg(long, hide = true, value_parser = domain_expiry, conflicts_with = "heartbeat")]
    domain_expiry: Option<DomainThreshold>,
}

impl DomainFlags {
    /// The first flag given, as each needs `--unstable-uptime`.
    pub(super) fn given(&self) -> Option<&'static str> {
        [
            (self.domain.is_some(), "--domain"),
            (self.domain_expiry.is_some(), "--domain-expiry"),
        ]
        .into_iter()
        .find_map(|(given, flag)| given.then_some(flag))
    }

    /// `m` watching the domain given, with the threshold given or 30 days.
    pub(super) fn apply(&self, m: NewMonitor) -> anyhow::Result<NewMonitor> {
        let threshold = self.domain_expiry.map(|DomainThreshold(t)| t);
        let Some(name) = &self.domain else {
            anyhow::ensure!(threshold.is_none(), "--domain-expiry needs --domain");
            return Ok(m);
        };
        m.with_domain(Some((
            name.clone(),
            threshold.unwrap_or(Some(DEFAULT_DOMAIN)),
        )))
        .map_err(anyhow::Error::msg)
    }

    /// The hint for a monitor `m` added without `--domain` whose host has
    /// exactly two labels, so it is likely the registered domain itself.
    /// A longer host gets none, as its registered part cannot be told
    /// without the Public Suffix List, and so does a special-use name such
    /// as `db.internal`, which no registry holds.
    pub(super) fn hint(&self, m: &NewMonitor) -> Option<String> {
        if self.domain.is_some() {
            return None;
        }
        let Some(Host::Name(host)) = m.host() else {
            return None;
        };
        if host.is_special_use() {
            return None;
        }
        let name = DomainName::parse(host.as_str()).ok()?;
        (name.as_str().matches('.').count() == 1).then(|| {
            format!(
                "note: add --domain {name} to warn 30 days before the registration of {name} ends"
            )
        })
    }

    /// The note for a `--domain` that may not be a registered domain.
    pub(super) fn note(&self) -> Option<String> {
        self.domain.as_ref().and_then(note)
    }
}

/// Second-level labels under which many country registries sell names,
/// as in `co.uk`, `com.au` or `ac.jp`.
const SECOND_LEVEL: [&str; 11] = [
    "ac", "co", "com", "edu", "go", "gov", "mil", "ne", "net", "or", "org",
];

/// A note when `name` does not look like a registered domain, whose
/// registry may then not know it and answer no data: a name below one,
/// such as `api.example.com`, or a public suffix itself, such as `co.uk`.
/// A name looks like a public suffix when it is a label of
/// [`SECOND_LEVEL`] and a top-level label of two letters, a guess without
/// the Public Suffix List that can be wrong both ways.
fn note(name: &DomainName) -> Option<String> {
    let labels: Vec<&str> = name.as_str().split('.').collect();
    let suffix = match labels.as_slice() {
        [.., second, top] if top.len() == 2 && SECOND_LEVEL.contains(second) => 2,
        _ => 1,
    };
    (labels.len() != suffix + 1).then(|| {
        format!(
            "note: {name} may not be a registered domain such as example.com or example.co.uk, \
             and a registry may not know a name below the registered domain"
        )
    })
}

/// The domain flags of `edit`.
#[derive(Args)]
pub struct DomainEditFlags {
    /// The domain whose registration the monitor watches, as add --domain.
    #[arg(long, hide = true, value_parser = DomainName::parse, conflicts_with = "no_domain")]
    domain: Option<DomainName>,
    /// How long before the domain's registration ends the monitor warns,
    /// as add --domain-expiry.
    #[arg(long, hide = true, value_parser = domain_expiry, conflicts_with = "no_domain")]
    domain_expiry: Option<DomainThreshold>,
    /// Stop watching the domain's registration.
    #[arg(long, hide = true)]
    no_domain: bool,
}

impl DomainEditFlags {
    /// The first flag given, as each needs `--unstable-uptime`.
    pub(super) fn given(&self) -> Option<&'static str> {
        [
            (self.domain.is_some(), "--domain"),
            (self.domain_expiry.is_some(), "--domain-expiry"),
            (self.no_domain, "--no-domain"),
        ]
        .into_iter()
        .find_map(|(given, flag)| given.then_some(flag))
    }

    /// The note for a `--domain` that may not be a registered domain.
    pub(super) fn note(&self) -> Option<String> {
        self.domain.as_ref().and_then(note)
    }

    /// `e` with the change of these flags.
    pub(super) fn change(&self, e: Edit) -> Edit {
        let domain = if self.no_domain {
            Some(None)
        } else {
            self.domain.clone().map(Some)
        };
        Edit {
            domain,
            domain_expiry: self.domain_expiry.map(|DomainThreshold(t)| t),
            ..e
        }
    }
}
