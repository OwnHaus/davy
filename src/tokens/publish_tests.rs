//! The publish unlock of status pages: apart from the destructive one, kept
//! only on a full token, and read again by the writer before a publish.

use super::{Change, NO_LONGER_PUBLISHING, apply, create, find, hash, one, publish_refusal};
use crate::{
    access::{Actor, Caller, Level, Publisher},
    tokens::Name,
};

const T: i64 = 1_800_000_000_000;

fn memory() -> rusqlite::Connection {
    let mut c = rusqlite::Connection::open_in_memory().unwrap();
    crate::store::init(&mut c).unwrap();
    c
}

fn add(c: &rusqlite::Connection, name: &str, level: Level) -> String {
    let parsed = Name::parse(name).unwrap();
    create(c, &parsed, level, T).unwrap().unwrap().1
}

fn publish(name: &str, at: i64) -> Change {
    Change::UnlockPublish {
        name: name.into(),
        by: "ann@example.com".into(),
        at,
    }
}

fn caller(c: &rusqlite::Connection, secret: &str) -> Caller {
    let found = find(c, &hash(secret), T).unwrap().unwrap();
    Caller {
        actor: Actor::Token {
            id: found.id,
            name: found.name,
        },
        grant: found.grant,
    }
}

/// `(destructive, publish)` of token `name`.
fn unlocks(c: &rusqlite::Connection, name: &str) -> (bool, bool) {
    let t = one(c, name).unwrap().unwrap();
    (t.destructive, t.publish)
}

#[test]
fn only_a_full_token_is_unlocked_for_publishing_and_lowering_it_locks_it() {
    let c = memory();
    let secret = add(&c, "ops", Level::Triage);
    assert_eq!(
        apply(&c, &publish("ops", T + 5)).unwrap(),
        Err("token \"ops\" has level triage: only a token of level full can be unlocked for publishing".to_owned())
    );
    let full = Change::Level {
        name: "ops".into(),
        level: Level::Full,
        asker: Level::Full,
    };
    apply(&c, &full).unwrap().unwrap();
    assert!(caller(&c, &secret).publisher().is_none());
    apply(&c, &publish("ops", T + 5)).unwrap().unwrap();
    let t = one(&c, "ops").unwrap().unwrap();
    assert_eq!(
        (
            t.publish,
            t.publish_unlocked_by.as_deref(),
            t.publish_unlocked_at.as_deref()
        ),
        (
            true,
            Some("ann@example.com"),
            Some("2027-01-15T08:00:00.005Z")
        )
    );
    // A second unlock keeps the first one's time and person.
    apply(&c, &publish("ops", T + 9)).unwrap().unwrap();
    let again = one(&c, "ops").unwrap().unwrap();
    assert_eq!(again.publish_unlocked_at, t.publish_unlocked_at);
    let caller = caller(&c, &secret);
    assert!(caller.unlocked().is_none());
    let proof = caller.publisher().unwrap();
    assert_eq!(publish_refusal(&c, proof).unwrap(), None);
    let triage = Change::Level {
        name: "ops".into(),
        level: Level::Triage,
        asker: Level::Full,
    };
    apply(&c, &triage).unwrap().unwrap();
    assert_eq!(unlocks(&c, "ops"), (false, false));
    assert_eq!(
        publish_refusal(&c, proof).unwrap().as_deref(),
        Some(NO_LONGER_PUBLISHING)
    );
    // The table refuses a publish unlock below full whoever writes it.
    let raw = c.execute(
        "UPDATE agent_tokens SET publish_unlocked_at=1 WHERE name='ops'",
        [],
    );
    assert!(raw.is_err());
}

#[test]
fn lock_publish_clears_it_alone_lock_clears_both_and_revoke_ends_it() {
    let c = memory();
    let secret = add(&c, "ops", Level::Full);
    let destructive = Change::Unlock {
        name: "ops".into(),
        by: "ann@example.com".into(),
        at: T + 1,
    };
    apply(&c, &destructive).unwrap().unwrap();
    assert_eq!(unlocks(&c, "ops"), (true, false));
    apply(&c, &publish("ops", T + 2)).unwrap().unwrap();
    assert_eq!(unlocks(&c, "ops"), (true, true));
    let proof = caller(&c, &secret).publisher().unwrap();
    let lock_publish = Change::LockPublish { name: "ops".into() };
    apply(&c, &lock_publish).unwrap().unwrap();
    assert_eq!(unlocks(&c, "ops"), (true, false));
    assert_eq!(
        publish_refusal(&c, proof).unwrap().as_deref(),
        Some(NO_LONGER_PUBLISHING)
    );
    apply(&c, &publish("ops", T + 3)).unwrap().unwrap();
    apply(&c, &Change::Lock { name: "ops".into() })
        .unwrap()
        .unwrap();
    assert_eq!(unlocks(&c, "ops"), (false, false));
    apply(&c, &publish("ops", T + 4)).unwrap().unwrap();
    assert_eq!(publish_refusal(&c, proof).unwrap(), None);
    let revoke = Change::Revoke {
        name: "ops".into(),
        at: T + 5,
    };
    apply(&c, &revoke).unwrap().unwrap();
    assert_eq!(unlocks(&c, "ops"), (false, false));
    assert_eq!(
        publish_refusal(&c, proof).unwrap().as_deref(),
        Some(NO_LONGER_PUBLISHING)
    );
    assert_eq!(
        apply(&c, &publish("ops", T + 6)).unwrap(),
        Err("no token named \"ops\", or it was revoked".to_owned())
    );
    assert_eq!(
        apply(&c, &lock_publish).unwrap(),
        Err("no token named \"ops\", or it was revoked".to_owned())
    );
}

#[test]
fn a_proof_of_another_token_is_no_proof() {
    let c = memory();
    add(&c, "ops", Level::Full);
    let other = add(&c, "ci", Level::Full);
    apply(&c, &publish("ops", T + 1)).unwrap().unwrap();
    let ci = caller(&c, &other);
    assert_eq!(ci.publisher(), None::<Publisher>);
}
