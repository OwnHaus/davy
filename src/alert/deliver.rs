//! Sends queued notifications over HTTP or SMTP. The rows are read here and
//! marked through the writer, like every other write in the server.

use super::{
    Channel, Failed, SEND_TIMEOUT, Sent,
    mail::Smtp,
    pagerduty,
    store::{self, Due},
};
use crate::{event::Timestamp, net, store::Job, tasks, time};
use rusqlite::Connection;
use std::time::Duration;
use url::Url;

const NO_SMTP: &str = "no SMTP server, set DAVY_SMTP_URL";
const NOT_EVENTS: &str =
    "the stored URL is not an events host of PagerDuty, so the event was not sent";
const NOT_HTTPS: &str = "the stored URL is not https, so the card was not sent";

/// What deliveries go out through.
#[derive(Clone, Debug)]
pub struct Transports {
    /// The client of the URLs operators type, with the server's reach.
    http: net::Client,
    /// The client of the fixed hosts of PagerDuty, GitHub and Linear:
    /// public addresses only, through
    /// no proxy and no redirect, whatever `--reach` says, or why there is
    /// none.
    fixed: Result<net::Client, String>,
    smtp: Option<Smtp>,
    /// The server's public URL: PagerDuty's events link to it, and its hash
    /// keeps the dedup keys of two servers apart.
    public_url: Url,
    /// Where PagerDuty events go instead of the stored events host, which
    /// is still checked first: a fake of it that only a test sets.
    events: Option<String>,
    /// The port of a fake that stands for GitHub's or Linear's API host,
    /// which only a test sets.
    trackers: Option<u16>,
}

impl Transports {
    /// A redirect is a failed send, so a receiver cannot bounce a signed body
    /// to another address. Without `smtp`, e-mail rows fail.
    pub fn new(reach: net::Reach, smtp: Option<Smtp>, public_url: Url) -> anyhow::Result<Self> {
        Ok(Self {
            http: net::Client::new(reach, 0)?,
            fixed: net::Client::new(net::Reach::Public, 0).map_err(|e| {
                format!(
                    "PagerDuty, GitHub and Linear are reached only at public addresses, and the addresses of this host were not read: {}",
                    e.root_cause()
                )
            }),
            smtp,
            public_url,
            events: None,
            trackers: None,
        })
    }

    /// Transports through `http` and `fixed`, clients a test made.
    #[cfg(test)]
    pub(crate) fn with(http: net::Client, fixed: net::Client, public_url: Url) -> Self {
        Self {
            http,
            fixed: Ok(fixed),
            smtp: None,
            public_url,
            events: None,
            trackers: None,
        }
    }

    /// These transports with each PagerDuty event that passes the host
    /// check sent to `url`, a fake of the events host.
    #[cfg(test)]
    pub(crate) fn sending_events_to(mut self, url: String) -> Self {
        self.events = Some(url);
        self
    }

    /// These transports with each tracker request, once its stored URL
    /// passed the check, sent to `port` of 127.0.0.1, a fake of the host.
    #[cfg(test)]
    pub(crate) fn sending_trackers_to(mut self, port: u16) -> Self {
        self.trackers = Some(port);
        self
    }

    /// Where an event for the stored events host `url` goes.
    fn events_host<'a>(&'a self, url: &'a str) -> &'a str {
        self.events.as_deref().unwrap_or(url)
    }
}

/// Sends one notification at `now`. Any HTTP status but `2xx` is an error,
/// and for PagerDuty any but `202`. An error never holds the URL or a key,
/// because both are credentials.
pub async fn send(transports: &Transports, due: &Due, now: Timestamp) -> Sent {
    let to = due.to.as_ref().map_err(|e| Failed::for_good(e.as_str()))?;
    let (client, url, body, signed) = match to {
        Channel::Webhook { url, secret } => {
            let signature = secret
                .sign(now.div_euclid(1000), &due.payload)
                .map_err(|e| e.to_string())?;
            (
                &transports.http,
                url.as_str(),
                due.payload.clone(),
                Some(signature),
            )
        }
        Channel::Teams { url } if !url.starts_with("https://") => {
            return Err(Failed::for_good(NOT_HTTPS));
        }
        Channel::Slack { url } | Channel::Teams { url } => {
            (&transports.http, url.as_str(), due.payload.clone(), None)
        }
        Channel::PagerDuty { url, .. } if pagerduty::Region::of(url).is_none() => {
            return Err(Failed::for_good(NOT_EVENTS));
        }
        Channel::PagerDuty { url, key } => {
            let fixed = transports.fixed.as_ref().map_err(String::as_str)?;
            let event = pagerduty::event(&due.payload, key, &transports.public_url)?;
            (fixed, transports.events_host(url), event, None)
        }
        Channel::Email { to } => {
            let smtp = transports.smtp.as_ref().ok_or(NO_SMTP)?;
            return smtp
                .send(to, &due.payload)
                .await
                .map(|()| None)
                .map_err(Failed::from);
        }
        Channel::GitHub { .. } | Channel::Linear { .. } => {
            let reach = super::tracker_send::Reach {
                client: transports.fixed.as_ref().map_err(String::as_str)?,
                port: transports.trackers,
            };
            return super::tracker_send::send(&reach, to, due, now).await;
        }
    };
    let mut request = client
        .request(reqwest::Method::POST, url)
        .map_err(|e| e.to_string())?;
    if let Some(signature) = signed {
        request = request
            .header("davy-delivery", due.id)
            .header("davy-signature", signature);
    }
    let response = request
        .timeout(SEND_TIMEOUT)
        .header(reqwest::header::CONTENT_TYPE, "application/json")
        .body(body)
        .send()
        .await
        .map_err(|e| {
            if net::not_public(&e) {
                net::NotPublic.to_string()
            } else {
                net::error_text(e)
            }
        })?;
    let status = response.status().as_u16();
    match to {
        Channel::PagerDuty { .. } => pagerduty::answered(status),
        _ if response.status().is_success() => Ok(None),
        _ => Err(format!("HTTP {status}").into()),
    }
}

/// Every `period`, sends the due rows from `c`, one at a time per channel,
/// and marks each through `writer`. A channel stays busy until its result is
/// stored, so a row is not sent twice by one server. A digest links to the
/// web UI at the public URL of `transports`. Rules' notices, and every row
/// of a Teams, PagerDuty, GitHub or Linear channel, go out only with
/// `rules`. Runs until
/// aborted.
pub async fn run(
    c: Connection,
    transports: Transports,
    writer: crate::store::Sender,
    period: Duration,
    rules: bool,
) {
    let public_url = transports.public_url.clone();
    tasks::poll(
        "notifier",
        period,
        usize::MAX,
        move || store::due(&c, time::now_ms(), &public_url, rules),
        |due| due.channel,
        |due| deliver(transports.clone(), due, writer.clone()),
    )
    .await;
}

async fn deliver(transports: Transports, due: Due, writer: crate::store::Sender) {
    let result = send(&transports, &due, time::now_ms()).await;
    let job = Job::Delivery {
        ids: std::iter::once(due.id).chain(due.merged).collect(),
        at: time::now_ms(),
        result,
    };
    crate::store::queue_and_wait(&writer, job).await;
}

/// The line `davy serve` logs of where its channels may connect, with the
/// Teams channels among those that follow `reach` once `rules` adds them.
#[must_use]
pub fn reach_line(reach: net::Reach, rules: bool) -> &'static str {
    match (reach, rules) {
        (net::Reach::Any, false) => {
            "--reach any: checks, webhooks and Slack channels may connect to any address"
        }
        (net::Reach::Public, false) => {
            "--reach public: checks, webhooks and Slack channels connect only to public addresses that are not this host's own"
        }
        (net::Reach::Any, true) => {
            "--reach any: checks, webhooks, Slack and Teams channels may connect to any address; PagerDuty, GitHub and Linear only to public addresses"
        }
        (net::Reach::Public, true) => {
            "--reach public: checks, webhooks, Slack and Teams channels connect only to public addresses that are not this host's own; PagerDuty, GitHub and Linear too"
        }
    }
}
