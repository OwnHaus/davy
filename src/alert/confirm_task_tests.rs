//! What the confirmation task does on each poll, against a real writer.

use super::*;
use crate::alert::{Destination, EmailAddress, store};

const NOW: Timestamp = 1_795_600_800_000;

fn public_url() -> url::Url {
    url::Url::parse("https://davy.example/").unwrap()
}

/// A data directory with one e-mail channel, and a writer.
fn stored() -> (Connection, crate::store::Writer, i64) {
    let data = crate::test_support::scratch("confirm-task");
    let c = crate::store::open(&data).unwrap();
    let id = add(&c);
    let writer = crate::store::Writer::start(crate::store::open(&data).unwrap(), 64).unwrap();
    (c, writer, id)
}

fn add(c: &Connection) -> i64 {
    let to = Destination::Email(EmailAddress::parse("ops@example.com").unwrap());
    store::add(c, None, &to, false, NOW).unwrap().id
}

/// [`stored`] with a channel that waits on a server that never asked, as
/// a database written before the rule that decides at insert could hold.
fn from_before() -> (Connection, crate::store::Writer, i64) {
    let (c, writer, id) = stored();
    c.execute("UPDATE channels SET confirmed_at=NULL", [])
        .unwrap();
    (c, writer, id)
}

/// A data directory of a server that asks, with one e-mail channel that
/// waits, and a writer.
fn waiting() -> (Connection, crate::store::Writer, i64) {
    let (c, writer, _) = stored();
    confirm::apply(&c, &Change::Ask { at: NOW })
        .unwrap()
        .unwrap();
    let id = add(&c);
    (c, writer, id)
}

fn asking(confirm: bool) -> Mailing {
    Mailing {
        smtp: None,
        confirm,
    }
}

fn mail(channel: i64) -> Work {
    Work::Mail {
        channel,
        address: "ops@example.com".into(),
    }
}

fn confirmed(c: &Connection) -> bool {
    store::list(c).unwrap().last().unwrap().confirmed
}

/// An SMTP URL nothing listens on.
async fn closed_smtp() -> Smtp {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("smtp://{}", listener.local_addr().unwrap());
    drop(listener);
    Smtp::new(&url, "Davy <alerts@davy.example>").unwrap()
}

#[tokio::test]
async fn a_server_that_never_asked_confirms_what_waits() {
    let (c, writer, _) = from_before();
    assert_eq!(due(&c, false, false, NOW).unwrap(), [Work::Trust]);
    send(Work::Trust, None, writer.sender.clone(), public_url()).await;
    assert!(confirmed(&c));
    assert_eq!(due(&c, false, false, NOW).unwrap(), []);
}

#[tokio::test]
async fn a_channel_added_before_the_first_start_with_the_flag_stays_confirmed() {
    let (c, writer, _) = stored();
    start(&writer.sender, &asking(false)).await.unwrap();
    assert!(!confirm::asks(&c).unwrap());
    start(&writer.sender, &asking(true)).await.unwrap();
    assert!(confirm::asks(&c).unwrap());
    assert!(confirmed(&c));
    let later = add(&c);
    assert!(!confirmed(&c));
    assert_eq!(due(&c, true, true, NOW).unwrap(), [mail(later)]);
}

#[tokio::test]
async fn once_the_server_asked_a_start_without_the_flag_confirms_nobody() {
    let (c, writer, _) = stored();
    assert_eq!(due(&c, true, false, NOW).unwrap(), [Work::Ask]);
    send(Work::Ask, None, writer.sender.clone(), public_url()).await;
    let id = add(&c);
    assert_eq!(due(&c, true, true, NOW).unwrap(), [mail(id)]);
    assert_eq!(due(&c, false, false, NOW).unwrap(), []);
    // A Trust queued before the Ask was written changes nothing either.
    send(Work::Trust, None, writer.sender.clone(), public_url()).await;
    assert!(!confirmed(&c));
    // Only the operator confirms what waits, and --all stops the asking.
    assert_eq!(confirm::vouch(&c, None, NOW).unwrap(), Ok(1));
    assert!(confirmed(&c));
    assert!(!confirm::asks(&c).unwrap());
}

#[tokio::test]
async fn asking_without_smtp_warns_at_start() {
    assert_eq!(unmailed(&asking(false)), None);
    let warning = unmailed(&asking(true)).unwrap();
    assert!(
        warning.starts_with("--confirm-email-recipients mails no link without an SMTP server"),
        "{warning}"
    );
    let mailing = Mailing {
        smtp: Some(closed_smtp().await),
        confirm: true,
    };
    assert_eq!(unmailed(&mailing), None);
}

#[tokio::test]
async fn without_smtp_the_flag_mails_nothing_and_stores_no_link() {
    let (c, writer, id) = waiting();
    send(Work::Ask, None, writer.sender.clone(), public_url()).await;
    assert_eq!(due(&c, true, false, NOW).unwrap(), []);
    send(mail(id), None, writer.sender.clone(), public_url()).await;
    assert_eq!(confirm::wanted(&c, time::now_ms()).unwrap().len(), 1);
}

#[tokio::test]
async fn a_mail_the_smtp_server_refuses_gives_its_turn_back() {
    let (c, writer, id) = waiting();
    let smtp = closed_smtp().await;
    send(mail(id), Some(smtp), writer.sender.clone(), public_url()).await;
    let now = time::now_ms();
    let stored: (Option<i64>, Option<Vec<u8>>) = c
        .query_row("SELECT channel_id,hash FROM confirmations", [], |r| {
            Ok((r.get(0)?, r.get(1)?))
        })
        .unwrap();
    assert_eq!(
        stored,
        (None, None),
        "the link of a lost mail works for nobody"
    );
    assert_eq!(confirm::wanted(&c, now).unwrap(), []);
    assert_eq!(
        confirm::wanted(&c, now + confirm::RESEND_MS).unwrap(),
        [(id, "ops@example.com".into())]
    );
}
