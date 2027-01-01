use super::{Logout, MAX_ENDED, MAX_SEEN, Memory};

fn logout(jti: usize, exp: i64) -> Logout {
    Logout {
        subject: None,
        sid: Some("sid".to_owned()),
        jti: format!("jti-{jti}"),
        iat: 0,
        exp,
    }
}

#[test]
fn a_full_memory_forgets_the_jti_that_ends_the_soonest() {
    let mut memory = Memory::default();
    for jti in 0..MAX_SEEN {
        let exp = if jti == 0 { 100 } else { 200 };
        assert_eq!(memory.take(&logout(jti, exp), 0), Ok(()));
    }
    assert_eq!(memory.seen.len(), 10_000);
    assert_eq!(memory.take(&logout(10_000, 300), 0), Ok(()));
    assert_eq!(memory.seen.len(), 10_000);
    assert_eq!(memory.take(&logout(0, 100), 0), Ok(()), "jti-0 went");
    let again = memory.take(&logout(10_000, 300), 0);
    assert_eq!(again, Err("its jti was taken before".to_owned()));
}

// A token with `exp` 100 passes the checks up to second 160 included,
// that is up to 160,999 ms.
#[test]
fn a_jti_may_come_again_once_its_token_expired() {
    let mut memory = Memory::default();
    assert_eq!(memory.take(&logout(1, 100), 0), Ok(()));
    let early = memory.take(&logout(1, 100), 160_999);
    assert_eq!(early, Err("its jti was taken before".to_owned()));
    assert_eq!(memory.take(&logout(1, 100), 161_000), Ok(()));
}

#[test]
fn a_jti_is_kept_no_longer_than_its_iat_lets_it_pass() {
    let mut memory = Memory::default();
    let far = logout(1, 10_000);
    assert_eq!(memory.take(&far, 0), Ok(()));
    let early = memory.take(&far, 660_999);
    assert_eq!(early, Err("its jti was taken before".to_owned()));
    assert_eq!(memory.take(&far, 661_000), Ok(()));
}

#[test]
fn a_huge_exp_neither_wraps_nor_panics() {
    let mut memory = Memory::default();
    let huge = logout(1, i64::MAX);
    assert_eq!(memory.take(&huge, 0), Ok(()));
    let again = memory.take(&huge, 660_999);
    assert_eq!(again, Err("its jti was taken before".to_owned()));
}

#[test]
fn a_forgotten_jti_may_be_taken_again_and_its_sessions_stay_ended() {
    let mut memory = Memory::default();
    let once = logout(1, 100);
    assert_eq!(memory.take(&once, 0), Ok(()));
    memory.forget(&once);
    assert_eq!(memory.take(&once, 0), Ok(()));
    assert!(memory.ended("subject-1", Some("sid"), 0, 0));
}

#[test]
fn a_logout_by_subject_ends_only_id_tokens_issued_before_it() {
    let mut memory = Memory::default();
    let by_subject = Logout {
        subject: Some("subject-1".to_owned()),
        sid: None,
        jti: "a".to_owned(),
        iat: 100,
        exp: 220,
    };
    assert_eq!(memory.take(&by_subject, 0), Ok(()));
    assert!(memory.ended("subject-1", None, 99, 0));
    assert!(memory.ended("subject-1", None, 100, 0), "the same second");
    assert!(!memory.ended("subject-1", None, 101, 0));
    assert!(!memory.ended("subject-2", None, 99, 0));
    assert!(memory.ended("subject-1", None, 99, 720_999));
    assert!(!memory.ended("subject-1", None, 99, 721_000));
}

#[test]
fn a_logout_by_subject_and_sid_ends_id_tokens_of_that_subject_without_sid() {
    let mut memory = Memory::default();
    let both = Logout {
        subject: Some("subject-1".to_owned()),
        sid: Some("sid-1".to_owned()),
        jti: "a".to_owned(),
        iat: 100,
        exp: 220,
    };
    assert_eq!(memory.take(&both, 0), Ok(()));
    assert!(memory.ended("subject-1", None, 100, 0));
    assert!(!memory.ended("subject-1", None, 101, 0));
    assert!(memory.ended("subject-1", Some("sid-1"), 101, 0));
    assert!(!memory.ended("subject-1", Some("sid-2"), 99, 0));
    assert!(!memory.ended("subject-2", None, 99, 0));
    assert!(!memory.ended("subject-1", None, 99, 721_000));
}

fn ended_by(subject: Option<String>, sid: Option<String>, jti: usize) -> Logout {
    Logout {
        subject,
        sid,
        jti: format!("jti-{jti}"),
        iat: 100,
        exp: 220,
    }
}

#[test]
fn a_full_memory_of_subjects_forgets_the_one_that_ends_the_soonest() {
    let mut memory = Memory::default();
    for n in 0..MAX_ENDED {
        let by = ended_by(Some(format!("subject-{n}")), None, n);
        let now = i64::try_from(n).unwrap();
        assert_eq!(memory.take(&by, now), Ok(()));
    }
    assert_eq!(memory.subjects.len(), 10_000);
    let newer = ended_by(Some("subject-new".to_owned()), None, 10_000);
    assert_eq!(memory.take(&newer, 10_000), Ok(()));
    assert_eq!(memory.subjects.len(), 10_000);
    assert!(!memory.ended("subject-0", None, 99, 10_000), "it went");
    assert!(memory.ended("subject-1", None, 99, 10_000));
    assert!(memory.ended("subject-new", None, 99, 10_000));
}

#[test]
fn a_full_memory_of_sids_forgets_the_one_that_ends_the_soonest() {
    let mut memory = Memory::default();
    for n in 0..MAX_ENDED {
        let by = ended_by(None, Some(format!("sid-{n}")), n);
        let now = i64::try_from(n).unwrap();
        assert_eq!(memory.take(&by, now), Ok(()));
    }
    assert_eq!(memory.sids.len(), 10_000);
    let newer = ended_by(None, Some("sid-new".to_owned()), 10_000);
    assert_eq!(memory.take(&newer, 10_000), Ok(()));
    assert_eq!(memory.sids.len(), 10_000);
    assert!(!memory.ended("s", Some("sid-0"), 0, 10_000), "it went");
    assert!(memory.ended("s", Some("sid-1"), 0, 10_000));
    assert!(memory.ended("s", Some("sid-new"), 0, 10_000));
}

#[test]
fn a_logout_from_a_clock_ahead_ends_id_tokens_as_long_as_they_pass() {
    let mut memory = Memory::default();
    let ahead = Logout {
        subject: Some("subject-1".to_owned()),
        sid: None,
        jti: "ahead".to_owned(),
        iat: 160,
        exp: 280,
    };
    assert_eq!(memory.take(&ahead, 100_000), Ok(()));
    assert!(memory.ended("subject-1", None, 160, 820_999));
    assert!(!memory.ended("subject-1", None, 160, 821_000));
}
