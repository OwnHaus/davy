//! The link from a provider's subject to a user, and the session it opens.

use super::{LINKED, SignIn, SignOut, UNKNOWN, sid_hash, sign_in, sign_out};
use crate::accounts::{Email, SecretHash, store};

const T: i64 = 1_800_000_000_000;
const HOUR: i64 = 60 * 60 * 1000;

fn memory() -> rusqlite::Connection {
    let mut c = rusqlite::Connection::open_in_memory().unwrap();
    crate::store::init(&mut c).unwrap();
    c
}

fn by(subject: &str, email: &str, session: u8) -> SignIn {
    SignIn {
        issuer: "https://login.example.com".to_owned(),
        subject: subject.to_owned(),
        email: Email::parse(email).unwrap(),
        may_create: false,
        session: [session; 32],
        sid: None,
        roles: None,
        at: T,
        ends_at: T + 12 * HOUR,
    }
}

fn email_of(c: &rusqlite::Connection, session: u8, now: i64) -> Option<String> {
    let hash: SecretHash = [session; 32];
    let found = store::session(c, &hash, now).unwrap();
    found.map(|s| s.email.as_str().to_owned())
}

#[test]
fn a_session_from_the_provider_ends_at_its_end_used_or_not() {
    let c = memory();
    store::add(&c, &Email::parse("ana@example.com").unwrap(), &[1; 32], T).unwrap();
    assert_eq!(
        sign_in(&c, &by("s-1", "ana@example.com", 9)).unwrap(),
        Ok(())
    );
    let hash: SecretHash = [9; 32];
    assert!(store::session(&c, &hash, T).unwrap().unwrap().sso);
    let touch = store::Change::Touch {
        session: hash,
        at: T + 11 * HOUR,
    };
    assert_eq!(store::apply(&c, &touch).unwrap(), Ok(()));
    assert!(email_of(&c, 9, T + 12 * HOUR - 1).is_some());
    assert_eq!(email_of(&c, 9, T + 12 * HOUR), None);
    store::sweep(&c, T + 12 * HOUR).unwrap();
    let left: i64 = c
        .query_row("SELECT count(*) FROM sessions", [], |r| r.get(0))
        .unwrap();
    assert_eq!(left, 0);
}

#[test]
fn the_subject_not_the_email_says_who_signs_in() {
    let c = memory();
    store::add(&c, &Email::parse("ana@example.com").unwrap(), &[1; 32], T).unwrap();
    assert_eq!(
        sign_in(&c, &by("s-1", "ana@example.com", 9)).unwrap(),
        Ok(())
    );
    // The provider renamed her: the link still finds her user.
    assert_eq!(
        sign_in(&c, &by("s-1", "ana.b@example.com", 8)).unwrap(),
        Ok(())
    );
    assert_eq!(email_of(&c, 8, T).as_deref(), Some("ana@example.com"));
    // Another account of the provider with her e-mail does not get her user.
    assert_eq!(
        sign_in(&c, &by("s-2", "ana@example.com", 7)).unwrap(),
        Err(LINKED.to_owned())
    );
    assert_eq!(email_of(&c, 7, T), None);
}

#[test]
fn an_unknown_email_gets_a_user_only_when_allowed() {
    let c = memory();
    assert_eq!(
        sign_in(&c, &by("s-1", "ana@example.com", 9)).unwrap(),
        Err(UNKNOWN.to_owned())
    );
    assert_eq!(store::list(&c).unwrap().len(), 0);
    let allowed = SignIn {
        may_create: true,
        ..by("s-1", "ana@example.com", 9)
    };
    assert_eq!(sign_in(&c, &allowed).unwrap(), Ok(()));
    let users = store::list(&c).unwrap();
    assert_eq!((users.len(), users[0].active), (1, true));
}

#[test]
fn a_reset_drops_the_link() {
    let c = memory();
    let ana = Email::parse("ana@example.com").unwrap();
    store::add(&c, &ana, &[1; 32], T).unwrap();
    assert_eq!(
        sign_in(&c, &by("s-1", "ana@example.com", 9)).unwrap(),
        Ok(())
    );
    assert!(store::reset(&c, &ana, &[2; 32], T).unwrap());
    assert_eq!(email_of(&c, 9, T), None);
    assert_eq!(
        sign_in(&c, &by("s-2", "ana@example.com", 8)).unwrap(),
        Ok(())
    );
}

#[test]
fn passwords_off_ends_password_sessions_only() {
    let c = memory();
    store::add(&c, &Email::parse("ana@example.com").unwrap(), &[1; 32], T).unwrap();
    assert_eq!(
        sign_in(&c, &by("s-1", "ana@example.com", 9)).unwrap(),
        Ok(())
    );
    c.execute(
        "INSERT INTO sessions(hash,user_id,created_at,used_at) SELECT ?1,id,?2,?2 FROM users",
        rusqlite::params![[5_u8; 32].as_slice(), T],
    )
    .unwrap();
    assert!(email_of(&c, 5, T).is_some());
    assert_eq!(super::end_password_sessions(&c).unwrap(), 1);
    assert_eq!(email_of(&c, 5, T), None);
    assert!(email_of(&c, 9, T).is_some());
}

#[test]
fn a_session_id_ends_only_sessions_of_its_own_issuer() {
    let c = memory();
    store::add(&c, &Email::parse("ana@example.com").unwrap(), &[1; 32], T).unwrap();
    let with_sid = SignIn {
        sid: Some(sid_hash("https://login.example.com", "sid-1")),
        ..by("s-1", "ana@example.com", 9)
    };
    assert_eq!(sign_in(&c, &with_sid).unwrap(), Ok(()));
    let out = |issuer: &str| SignOut {
        issuer: issuer.to_owned(),
        subject: None,
        sid: Some(sid_hash(issuer, "sid-1")),
        passwords_off: false,
        ended: std::sync::Arc::default(),
    };
    let other = out("https://other.example.com");
    assert_eq!(sign_out(&c, &other).unwrap(), Ok(()));
    assert_eq!(other.ended.load(std::sync::atomic::Ordering::Relaxed), 0);
    assert_eq!(email_of(&c, 9, T).as_deref(), Some("ana@example.com"));
    let own = out("https://login.example.com");
    assert_eq!(sign_out(&c, &own).unwrap(), Ok(()));
    assert_eq!(own.ended.load(std::sync::atomic::Ordering::Relaxed), 1);
    assert_eq!(email_of(&c, 9, T), None);
}
