//! The flags of a DNS check on `davy monitor add` and `edit`, and the note
//! `add` prints about the resolver a check without `--resolver` asks
//! ("DNS checks" and "Reaching targets" in `docs/design.md`).

use super::{
    DEFAULT_TIMEOUT, Target,
    dns::{DNS_PORT, DnsValue, RecordType, parse_resolver},
    dns_check,
    edit::Edit,
    name::DnsName,
};
use crate::net::{self, Reach};
use clap::Args;
use std::{net::SocketAddr, path::Path, time::Duration};

/// The resolver the notes name, one that answers anyone on port 53.
const PUBLIC_RESOLVER: &str = "9.9.9.9";

/// The targets of `add` other than `--dns`.
const OTHER_TARGETS: [&str; 3] = ["url", "heartbeat", "tcp"];

/// The DNS flags of `add`. Each but `--dns` needs `--dns`: clap leaves
/// `requires` unchecked for a flattened flag here, so each refuses the
/// other targets and the target group, which takes one, leaves `--dns`.
#[derive(Args)]
pub struct DnsFlags {
    /// Ask a resolver for the records of NAME. Up when it answers with at
    /// least one record of --type that holds every --expect value.
    #[arg(long, hide = true, value_parser = DnsName::parse)]
    pub dns: Option<DnsName>,
    /// The record type of --dns: A, AAAA, CNAME, MX, NS or TXT. Default A.
    #[arg(long = "type", hide = true, conflicts_with_all = OTHER_TARGETS, value_parser = RecordType::parse)]
    record: Option<RecordType>,
    /// A value that must be among the records of --dns, as 192.0.2.1 or
    /// "10 mx.example.com". Give it again for more.
    #[arg(long = "expect", hide = true, conflicts_with_all = OTHER_TARGETS)]
    expect: Vec<String>,
    /// The resolver --dns asks, as IP[:PORT]. Default the first nameserver
    /// of /etc/resolv.conf.
    #[arg(long, hide = true, conflicts_with_all = OTHER_TARGETS, value_parser = parse_resolver)]
    resolver: Option<SocketAddr>,
}

impl DnsFlags {
    /// The flag given that `--unstable-uptime` turns on.
    pub(super) fn given(&self) -> Option<&'static str> {
        self.dns.as_ref().map(|_| "--dns")
    }

    /// The DNS check these flags give with `timeout`, or None without
    /// `--dns`.
    pub(super) fn target(&self, timeout: Option<Duration>) -> anyhow::Result<Option<Target>> {
        let Some(name) = &self.dns else {
            return Ok(None);
        };
        let record = self.record.unwrap_or(RecordType::A);
        let values: Vec<&str> = self.expect.iter().map(String::as_str).collect();
        Ok(Some(Target::Dns {
            name: name.clone(),
            record,
            expect: DnsValue::parse_all(record, &values).map_err(anyhow::Error::msg)?,
            resolver: self.resolver,
            timeout: timeout.unwrap_or(DEFAULT_TIMEOUT),
        }))
    }

    /// The note of `add` about the resolver: a given one off port 53, or
    /// the first nameserver of `resolv_conf` when that is not public.
    pub(super) fn note(&self, resolv_conf: &Path) -> Option<String> {
        self.dns.as_ref()?;
        match self.resolver {
            Some(resolver) => given_note(resolver),
            None => resolver_note(resolv_conf),
        }
    }
}

/// The DNS flags of `edit`.
#[derive(Args)]
pub struct DnsEditFlags {
    /// The name a DNS check asks for.
    #[arg(long, hide = true, value_parser = DnsName::parse)]
    dns: Option<DnsName>,
    /// The record type a DNS check asks for.
    #[arg(long = "type", hide = true, value_parser = RecordType::parse)]
    record: Option<RecordType>,
    /// The values a DNS check expects, in place of the stored ones.
    #[arg(long = "expect", hide = true, conflicts_with = "no_expect")]
    expect: Vec<String>,
    /// Expect no value, so any record of the type is up.
    #[arg(long, hide = true)]
    no_expect: bool,
    /// The resolver a DNS check asks, as IP[:PORT].
    #[arg(long, hide = true, value_parser = parse_resolver, conflicts_with = "no_resolver")]
    resolver: Option<SocketAddr>,
    /// Ask the first nameserver of /etc/resolv.conf again.
    #[arg(long, hide = true)]
    no_resolver: bool,
}

impl DnsEditFlags {
    /// The first flag given, as each needs `--unstable-uptime`.
    pub(super) fn given(&self) -> Option<&'static str> {
        [
            (self.dns.is_some(), "--dns"),
            (self.record.is_some(), "--type"),
            (!self.expect.is_empty(), "--expect"),
            (self.no_expect, "--no-expect"),
            (self.resolver.is_some(), "--resolver"),
            (self.no_resolver, "--no-resolver"),
        ]
        .into_iter()
        .find_map(|(given, flag)| given.then_some(flag))
    }

    /// The change of these flags alone.
    pub(super) fn change(&self) -> Edit {
        let expect = if self.no_expect {
            Some(Vec::new())
        } else {
            (!self.expect.is_empty()).then(|| self.expect.clone())
        };
        let resolver = if self.no_resolver {
            Some(None)
        } else {
            self.resolver.map(Some)
        };
        Edit {
            dns: self.dns.clone(),
            record: self.record,
            dns_expect: expect,
            resolver,
            ..Edit::default()
        }
    }
}

/// The note for a check that asks `resolver` on a port other than 53,
/// which a server run with `--reach public` refuses whatever the address,
/// with the same reason as an address that is not public. A resolver given
/// on port 53 gets none, as it was chosen.
fn given_note(resolver: SocketAddr) -> Option<String> {
    (resolver.port() != DNS_PORT).then(|| {
        format!(
            "note: a server run with --reach public asks a resolver only on port 53, so it \
             fails this check as \"address is not public\". Give --resolver {PUBLIC_RESOLVER} \
             to ask a public resolver"
        )
    })
}

/// The note for a check that asks the first nameserver of `resolv_conf`,
/// when that is not an address a server run with `--reach public` lets a
/// check ask, or there is none. The CLI cannot read the running server's
/// flags, so it warns whatever the reach.
#[must_use]
pub fn resolver_note(resolv_conf: &Path) -> Option<String> {
    let fix = format!("Give --resolver {PUBLIC_RESOLVER} to ask a public resolver");
    let Some(resolver) = dns_check::system_resolver(resolv_conf) else {
        return Some(format!(
            "note: without --resolver this check asks the first nameserver of {}, and it names \
             none, so the check fails. {fix}",
            dns_check::RESOLV_CONF
        ));
    };
    let host = net::host_addrs().unwrap_or_default();
    Reach::Public.refuses_resolver(resolver, &host).then(|| {
        format!(
            "note: without --resolver this check asks the first nameserver of {}, here {}, \
             which is not public. A server run with --reach public fails the check as \
             \"address is not public\". {fix}",
            dns_check::RESOLV_CONF,
            resolver.ip()
        )
    })
}
