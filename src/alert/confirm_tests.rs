use super::*;
use crate::alert::{
    Destination, EmailAddress, Kind, Notice, store,
    tests::{self, channel, public_url},
};

const HOUR: i64 = 1_795_600_800_000;

/// A database of a server that asks recipients, so a new e-mail channel
/// waits.
fn memory() -> Connection {
    let c = tests::memory();
    apply(&c, &Change::Ask { at: 0 }).unwrap().unwrap();
    c
}

/// Marks every channel as waiting, as a database written before a channel
/// was decided at insert could hold.
fn waiting_from_before(c: &Connection) {
    c.execute("UPDATE channels SET confirmed_at=NULL", [])
        .unwrap();
}

fn hash(token: &str) -> [u8; 32] {
    crate::tokens::hash(token)
}

/// Stores the mail of `token` for `channel` at `at`, as the server does
/// before it sends one.
fn issue(c: &Connection, channel: i64, token: &str, at: Timestamp) -> Outcome {
    issue_to(c, channel, "ops@example.com", token, at)
}

fn issue_to(c: &Connection, channel: i64, address: &str, token: &str, at: Timestamp) -> Outcome {
    apply(
        c,
        &Change::Issue {
            channel,
            address: address.into(),
            hash: hash(token),
            at,
        },
    )
    .unwrap()
}

fn mail_channel(c: &Connection, address: &str) -> i64 {
    let to = Destination::Email(EmailAddress::parse(address).unwrap());
    store::add(c, None, &to, false, 0).unwrap().id
}

fn open_link(c: &Connection, token: &str, at: Timestamp) -> Outcome {
    apply(
        c,
        &Change::Open {
            hash: hash(token),
            at,
        },
    )
    .unwrap()
}

fn due_channels(c: &Connection, at: Timestamp) -> Vec<i64> {
    store::due(c, at, &public_url(), false)
        .unwrap()
        .into_iter()
        .map(|d| d.channel)
        .collect()
}

fn confirmed(c: &Connection) -> Vec<bool> {
    store::list(c)
        .unwrap()
        .into_iter()
        .map(|ch| ch.confirmed)
        .collect()
}

#[test]
fn an_unconfirmed_recipient_gets_no_alert_until_the_link_is_opened() {
    let c = memory();
    let mail = channel(&c, Some(1), Kind::Email);
    let hook = channel(&c, Some(1), Kind::Webhook);
    store::notify(&c, 1, &Notice::Test, HOUR).unwrap();
    assert_eq!(due_channels(&c, HOUR), [hook]);
    assert_eq!(confirmed(&c), [false, true]);
    assert_eq!(
        wanted(&c, HOUR).unwrap(),
        [(mail, "ops@example.com".into())]
    );
    assert_eq!(issue(&c, mail, "t1", HOUR), Ok(()));
    assert_eq!(due_channels(&c, HOUR + 1), [hook]);
    assert_eq!(open_link(&c, "t1", HOUR + 2), Ok(()));
    assert_eq!(confirmed(&c), [true, true]);
    // Nothing was kept for the recipient before they agreed, so nothing
    // old arrives and nothing counts as lost; the next notice goes out.
    let listed = &store::list(&c).unwrap()[0];
    assert_eq!((listed.unsent, listed.dropped), (0, 0));
    assert_eq!(due_channels(&c, HOUR + 3), [hook]);
    store::notify(&c, 1, &Notice::Test, HOUR + 4).unwrap();
    let mut due = due_channels(&c, HOUR + 4);
    due.sort_unstable();
    assert_eq!(due, [mail, hook]);
    assert_eq!(wanted(&c, HOUR + 4).unwrap(), []);
}

#[test]
fn an_unconfirmed_recipient_gets_no_agent_feedback_either() {
    let c = memory();
    let to = Destination::Email(EmailAddress::parse("ops@example.com").unwrap());
    let mail = store::add(&c, None, &to, true, 0).unwrap().id;
    let feedback = crate::feedback::Feedback {
        client: None,
        tried: "search_logs".into(),
        happened: "nothing found".into(),
        fix: None,
    };
    crate::feedback::add(&c, &feedback, HOUR).unwrap();
    assert_eq!(due_channels(&c, HOUR), Vec::<i64>::new());
    assert_eq!(store::list(&c).unwrap()[0].unsent, 0);
    issue(&c, mail, "t1", HOUR).unwrap();
    open_link(&c, "t1", HOUR + 1).unwrap();
    crate::feedback::add(&c, &feedback, HOUR + 2).unwrap();
    assert_eq!(due_channels(&c, HOUR + 2), [mail]);
}

#[test]
fn an_unconfirmed_channel_refuses_a_test_notice() {
    let c = memory();
    let mail = channel(&c, Some(1), Kind::Email);
    assert_eq!(
        store::test(&c, mail, HOUR).unwrap(),
        Err(format!(
            "channel {mail} gets nothing until its recipient opens the confirmation link: \
             davy channel resend {mail} sends a new one, davy channel confirm {mail} confirms it \
             for an address you vouch for"
        ))
    );
    assert_eq!(store::list(&c).unwrap()[0].unsent, 0);
}

#[test]
fn a_link_works_once_and_not_after_a_day() {
    let c = memory();
    let first = channel(&c, Some(1), Kind::Email);
    let second = channel(&c, None, Kind::Email);
    issue(&c, first, "used", HOUR).unwrap();
    assert_eq!(open_link(&c, "used", HOUR + 1), Ok(()));
    assert_eq!(open_link(&c, "used", HOUR + 2), Err(NOT_VALID.into()));
    let later = HOUR + RESEND_MS;
    issue(&c, second, "late", later).unwrap();
    assert_eq!(
        open_link(&c, "late", later + LINK_MS),
        Err(NOT_VALID.into())
    );
    assert_eq!(open_link(&c, "never sent", later), Err(NOT_VALID.into()));
    assert_eq!(confirmed(&c), [true, false]);
    // A link that expired, perhaps never mailed, is mailed once more.
    let expired = later + LINK_MS;
    assert_eq!(
        wanted(&c, expired).unwrap(),
        [(second, "ops@example.com".into())]
    );
    assert_eq!(issue(&c, second, "again", expired), Ok(()));
    assert_eq!(open_link(&c, "late", expired), Err(NOT_VALID.into()));
    // After AUTO_LINKS only the operator's resend mails it.
    assert_eq!(wanted(&c, expired + 2 * LINK_MS).unwrap(), []);
    assert!(issue(&c, second, "third", expired + 2 * LINK_MS).is_err());
    assert!(resend(&c, second, expired + 2 * LINK_MS).unwrap().is_ok());
    assert_eq!(wanted(&c, expired + 2 * LINK_MS).unwrap().len(), 1);
}

#[test]
fn an_address_gets_one_mail_an_hour_whatever_channels_name_it() {
    let c = memory();
    let first = channel(&c, Some(1), Kind::Email);
    let second = channel(&c, None, Kind::Email);
    issue(&c, first, "a", HOUR).unwrap();
    assert_eq!(wanted(&c, HOUR + 1).unwrap(), []);
    assert!(issue(&c, second, "b", HOUR + 1).is_err());
    // Removing and adding the channel does not send another, and after the
    // hour the mailbox gets one mail however many channels name it.
    store::remove(&c, first).unwrap();
    let again = channel(&c, Some(1), Kind::Email);
    assert_eq!(wanted(&c, HOUR + RESEND_MS).unwrap().len(), 1);
    assert_eq!(wanted(&c, HOUR + RESEND_MS - 1).unwrap(), []);
    assert_eq!(open_link(&c, "a", HOUR + 2), Err(NOT_VALID.into()));
    assert!(issue(&c, again, "c", HOUR + RESEND_MS).is_ok());
}

#[test]
fn spellings_of_one_mailbox_share_its_limit() {
    assert_eq!(key("Ops+Alerts@Example.COM"), "ops@example.com");
    assert_eq!(key("ops@Bücher.example"), "ops@xn--bcher-kva.example");
    assert_eq!(key("Ops.Team+x@GoogleMail.com"), "opsteam@gmail.com");
    assert_eq!(key("o.p.s.team@gmail.com"), "opsteam@gmail.com");
    assert_eq!(key("ops.team@example.com"), "ops.team@example.com");
    let c = memory();
    let plain = mail_channel(&c, "ops@example.com");
    let tagged = mail_channel(&c, "Ops+alerts@EXAMPLE.com");
    let unicode = mail_channel(&c, "ops@bücher.example");
    assert_eq!(
        wanted(&c, HOUR).unwrap(),
        [
            (plain, "ops@example.com".into()),
            (unicode, "ops@bücher.example".into())
        ]
    );
    issue(&c, plain, "a", HOUR).unwrap();
    assert_eq!(
        wanted(&c, HOUR + 1).unwrap(),
        [(unicode, "ops@bücher.example".into())]
    );
    assert!(issue_to(&c, tagged, "Ops+alerts@EXAMPLE.com", "b", HOUR + 1).is_err());
    assert!(issue_to(&c, unicode, "ops@bücher.example", "c", HOUR + 1).is_ok());
}

#[test]
fn the_server_sends_at_most_its_hourly_number_of_mails() {
    let c = memory();
    let channels: Vec<i64> = (0..=MAILS_PER_HOUR)
        .map(|i| mail_channel(&c, &format!("user{i}@example.com")))
        .collect();
    let first = wanted(&c, HOUR).unwrap();
    assert_eq!(first.len(), usize::try_from(MAILS_PER_HOUR).unwrap());
    for (n, (id, address)) in first.iter().enumerate() {
        assert_eq!(issue_to(&c, *id, address, &format!("t{n}"), HOUR), Ok(()));
    }
    let last = *channels.last().unwrap();
    let address = format!("user{MAILS_PER_HOUR}@example.com");
    assert_eq!(wanted(&c, HOUR + 1).unwrap(), []);
    assert!(issue_to(&c, last, &address, "over", HOUR + 1).is_err());
    assert_eq!(
        wanted(&c, HOUR + RESEND_MS).unwrap(),
        [(last, address.clone())]
    );
    assert_eq!(
        issue_to(&c, last, &address, "over", HOUR + RESEND_MS),
        Ok(())
    );
}

#[test]
fn a_resend_replaces_the_link_at_most_once_an_hour() {
    let c = memory();
    let mail = channel(&c, Some(1), Kind::Email);
    let hook = channel(&c, Some(1), Kind::Webhook);
    issue(&c, mail, "old", HOUR).unwrap();
    let early = resend(&c, mail, HOUR + RESEND_MS - 60_000).unwrap();
    assert_eq!(
        early,
        Err("a confirmation mail went to ops@example.com less than an hour ago and its link still works, try again in 1 min".into())
    );
    assert_eq!(
        resend(&c, mail, HOUR + RESEND_MS).unwrap(),
        Ok("a running server with --confirm-email-recipients mails the new link to ops@example.com now".into())
    );
    assert_eq!(
        open_link(&c, "old", HOUR + RESEND_MS),
        Err(NOT_VALID.into())
    );
    assert_eq!(
        wanted(&c, HOUR + RESEND_MS).unwrap(),
        [(mail, "ops@example.com".into())]
    );
    assert_eq!(
        resend(&c, hook, HOUR).unwrap(),
        Err(format!("channel {hook} is not an e-mail channel"))
    );
    assert_eq!(resend(&c, 99, HOUR).unwrap(), Err("no channel 99".into()));
}

#[test]
fn a_resend_says_the_link_works_only_when_this_channel_has_one() {
    let c = memory();
    let mail = channel(&c, Some(1), Kind::Email);
    let other = channel(&c, None, Kind::Email);
    issue(&c, mail, "used", HOUR).unwrap();
    open_link(&c, "used", HOUR).unwrap();
    let not_sent = "a confirmation mail went to ops@example.com less than an hour ago for this or another channel, try again in 60 min";
    assert_eq!(resend(&c, other, HOUR).unwrap(), Err(not_sent.into()));
}

#[test]
fn a_mail_the_smtp_server_refused_leaves_resend_free_and_the_hour_unspent() {
    let c = memory();
    let mail = channel(&c, Some(1), Kind::Email);
    issue(&c, mail, "lost", HOUR).unwrap();
    apply(&c, &Change::Unsent { channel: mail })
        .unwrap()
        .unwrap();
    // The server's own tries for the mailbox stay an hour apart.
    assert_eq!(wanted(&c, HOUR + 1).unwrap(), []);
    assert_eq!(sent_this_hour(&c, HOUR + 1).unwrap().0, 0);
    assert!(resend(&c, mail, HOUR + 1).unwrap().is_ok());
    assert_eq!(
        wanted(&c, HOUR + 1).unwrap(),
        [(mail, "ops@example.com".into())]
    );
    assert_eq!(issue(&c, mail, "again", HOUR + 1), Ok(()));
}

#[test]
fn a_resend_past_the_servers_mails_of_the_hour_says_when_it_goes_out() {
    let c = memory();
    for n in 0..MAILS_PER_HOUR {
        let address = format!("user{n}@example.com");
        let id = mail_channel(&c, &address);
        issue_to(&c, id, &address, &format!("t{n}"), HOUR + n * 60_000).unwrap();
    }
    let late = channel(&c, Some(1), Kind::Email);
    assert_eq!(
        resend(&c, late, HOUR + 30 * 60_000).unwrap(),
        Ok(format!(
            "the server sent its {MAILS_PER_HOUR} confirmation mails of the last hour, \
             so a running server mails the new link to ops@example.com in 30 min at the soonest"
        ))
    );
}

#[test]
fn without_the_server_asking_a_new_channel_is_confirmed_and_takes_a_test_at_once() {
    let c = tests::memory();
    let mail = channel(&c, Some(1), Kind::Email);
    assert_eq!(confirmed(&c), [true]);
    assert_eq!(store::test(&c, mail, HOUR).unwrap(), Ok(()));
    assert_eq!(due_channels(&c, HOUR), [mail]);
    assert_eq!(wanted(&c, HOUR).unwrap(), []);
}

#[test]
fn once_the_server_asks_a_new_channel_waits_and_one_from_before_stays_confirmed() {
    let c = tests::memory();
    channel(&c, Some(1), Kind::Email);
    apply(&c, &Change::Ask { at: HOUR }).unwrap().unwrap();
    let later = channel(&c, None, Kind::Email);
    assert_eq!(confirmed(&c), [true, false]);
    assert_eq!(
        wanted(&c, HOUR).unwrap(),
        [(later, "ops@example.com".into())]
    );
}

#[test]
fn a_channel_waiting_from_before_is_confirmed_by_any_start() {
    let c = tests::memory();
    let mail = channel(&c, Some(1), Kind::Email);
    waiting_from_before(&c);
    issue(&c, mail, "pending", HOUR).unwrap();
    assert!(pending(&c).unwrap());
    apply(&c, &Change::Trust { at: HOUR }).unwrap().unwrap();
    assert!(!pending(&c).unwrap());
    assert_eq!(confirmed(&c), [true]);
    assert_eq!(open_link(&c, "pending", HOUR + 1), Err(NOT_VALID.into()));
    // The first start with the flag confirms it too, and so does a test.
    waiting_from_before(&c);
    apply(&c, &Change::Ask { at: HOUR }).unwrap().unwrap();
    assert_eq!(confirmed(&c), [true]);
    vouch(&c, None, HOUR).unwrap().unwrap();
    waiting_from_before(&c);
    assert_eq!(store::test(&c, mail, HOUR).unwrap(), Ok(()));
    assert_eq!(confirmed(&c), [true]);
}

#[test]
fn once_the_server_asked_only_a_recipient_or_the_operator_confirms() {
    let c = memory();
    let first = channel(&c, Some(1), Kind::Email);
    channel(&c, None, Kind::Email);
    apply(&c, &Change::Ask { at: HOUR }).unwrap().unwrap();
    apply(&c, &Change::Trust { at: HOUR }).unwrap().unwrap();
    assert_eq!(confirmed(&c), [false, false]);
    assert_eq!(vouch(&c, Some(first), HOUR).unwrap(), Ok(1));
    assert_eq!(
        vouch(&c, Some(first), HOUR).unwrap(),
        Err(format!("channel {first} is confirmed"))
    );
    assert_eq!(
        vouch(&c, Some(99), HOUR).unwrap(),
        Err("no channel 99".into())
    );
    assert!(asks(&c).unwrap());
    assert_eq!(vouch(&c, None, HOUR).unwrap(), Ok(1));
    assert_eq!(confirmed(&c), [true, true]);
    assert!(!asks(&c).unwrap());
}

#[test]
fn a_mail_not_sent_is_wanted_again_when_its_address_may_have_one() {
    let c = memory();
    let mail = channel(&c, Some(1), Kind::Email);
    issue(&c, mail, "lost", HOUR).unwrap();
    apply(&c, &Change::Unsent { channel: mail })
        .unwrap()
        .unwrap();
    assert_eq!(wanted(&c, HOUR + 1).unwrap(), []);
    assert_eq!(wanted(&c, HOUR + RESEND_MS).unwrap().len(), 1);
}
