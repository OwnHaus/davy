use super::*;
use crate::alert::Kind;

const D: &str = "/var/lib/davy";

fn channel(id: i64, kind: Kind, to: &str, confirmed: bool) -> Listed {
    Listed {
        id,
        project: None,
        kind,
        to: to.to_owned(),
        feedback: false,
        unsent: 0,
        failed: 0,
        dropped: 0,
        sdk_dropped: 0,
        confirmed,
    }
}

#[test]
fn confirmed_channels_are_ok() {
    assert_eq!(
        check(&[], false, true, D),
        ok(NAME, "no channel, alerts go nowhere")
    );
    let one = [channel(1, Kind::Email, "ops@example.com", true)];
    assert_eq!(
        check(&one, false, true, D),
        ok(NAME, "1 channel, confirmed")
    );
    let two = [
        channel(1, Kind::Email, "ops@example.com", true),
        channel(2, Kind::Webhook, "hooks.example.com", true),
    ];
    assert_eq!(
        check(&two, false, true, D),
        ok(NAME, "2 channels, all confirmed")
    );
}

#[test]
fn an_unconfirmed_recipient_warns_with_the_command_that_mails_a_new_link() {
    let channels = [
        channel(1, Kind::Webhook, "hooks.example.com", true),
        channel(4, Kind::Email, "ops@example.com", false),
        channel(7, Kind::Email, "cto@example.com", false),
    ];
    assert_eq!(
        check(&channels, true, true, D),
        not_ok(
            NAME,
            Status::Warn,
            "2 of 3 channels get no alert until their recipient opens the confirmation link: 4 (ops@example.com), 7 (cto@example.com)",
            "ask the recipient to open the link, send a new one with davy channel resend 4 --data /var/lib/davy, \
             or confirm it yourself with davy channel confirm 4 --data /var/lib/davy",
        )
    );
}

#[test]
fn a_channel_waiting_on_a_server_that_never_asked_is_not_sent_to_its_recipient() {
    let channels = [channel(4, Kind::Email, "ops@example.com", false)];
    assert_eq!(
        check(&channels, false, true, D),
        not_ok(
            NAME,
            Status::Warn,
            "1 of 1 channels wait, though the server never asked their recipient: 4 (ops@example.com)",
            "start davy serve, which confirms them, or confirm them with davy channel confirm --all --data /var/lib/davy",
        )
    );
}

#[test]
fn without_an_smtp_server_the_warning_says_no_link_goes_out() {
    let channels = [channel(4, Kind::Email, "ops@example.com", false)];
    assert_eq!(
        check(&channels, true, false, D),
        not_ok(
            NAME,
            Status::Warn,
            "no SMTP URL in /var/lib/davy/smtp-url, so a server without DAVY_SMTP_URL mails no confirmation link, \
             and 1 of 1 channels get no alert until their recipient opens it: 4 (ops@example.com)",
            "write the SMTP URL to /var/lib/davy/smtp-url and run davy setup with --mail-from (docs/install.md, step 5), \
             then restart the server, or confirm it yourself with davy channel confirm 4 --data /var/lib/davy",
        )
    );
}

#[test]
fn a_data_directory_without_a_database_has_no_channel() {
    let dir = crate::test_support::scratch("doctor-channels");
    assert_eq!(channels(&dir, D), ok(NAME, "no channel, alerts go nowhere"));
}

#[test]
fn a_channel_added_later_is_read_from_the_database_with_its_address() {
    let dir = crate::test_support::scratch("doctor-channels");
    let c = crate::store::open(&dir).unwrap();
    let to = crate::alert::Destination::Email(
        crate::alert::EmailAddress::parse("ops@example.com").unwrap(),
    );
    let ask = crate::alert::confirm::Change::Ask { at: 0 };
    crate::alert::confirm::apply(&c, &ask).unwrap().unwrap();
    let id = store::add(&c, None, &to, false, 0).unwrap().id;
    drop(c);
    let d = dir.display().to_string();
    let check = channels(&dir, &d);
    assert_eq!(check.status, Status::Warn);
    assert!(
        check.detail.contains(&format!("{id} (ops@example.com)")),
        "{check:?}"
    );
}
