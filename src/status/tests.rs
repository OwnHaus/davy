use super::*;

const PUBLIC: &str = "davy.acme.com";

#[test]
fn a_slug_takes_lowercase_letters_digits_and_dashes() {
    assert_eq!(Slug::parse("acme").unwrap().as_str(), "acme");
    assert_eq!(Slug::parse("api-2").unwrap().as_str(), "api-2");
    assert_eq!(Slug::parse("0").unwrap().as_str(), "0");
    let forty = "a".repeat(40);
    assert_eq!(Slug::parse(&forty).unwrap().as_str(), forty);
    for refused in [
        "",
        "-acme",
        "Acme",
        "ac me",
        "ac_me",
        "acmé",
        "a/b",
        &"a".repeat(41),
    ] {
        assert!(Slug::parse(refused).is_err(), "{refused:?}");
    }
}

#[test]
fn text_is_trimmed_and_refused_past_its_length_rather_than_cut() {
    assert_eq!(Text::<5>::parse("  hello \n").unwrap().as_str(), "hello");
    // Characters, not bytes: five of them take ten bytes.
    assert_eq!(Text::<5>::parse("ééééé").unwrap().as_str(), "ééééé");
    assert_eq!(
        Text::<5>::parse("hello!").unwrap_err(),
        "the text holds 6 characters, not 1 to 5"
    );
    assert_eq!(
        Text::<5>::parse(" \t\n ").unwrap_err(),
        "the text holds 0 characters, not 1 to 5"
    );
    assert_eq!(
        Text::<MAX_BODY>::parse("one\r\n\r\ntwo").unwrap().as_str(),
        "one\n\ntwo"
    );
    for refused in ["a\rb", "a\tb", "a\u{1b}[2Jb", "a\u{0}b", "a\u{85}b"] {
        assert_eq!(
            Text::<MAX_BODY>::parse(refused).unwrap_err(),
            "the text holds a control character",
            "{refused:?}"
        );
    }
    for (refused, code) in [
        ("a\u{202E}b", "202E"),
        ("a\u{2066}b", "2066"),
        ("a\u{200F}b", "200F"),
        ("a\u{061C}b", "061C"),
        ("a\u{200B}b", "200B"),
        ("a\u{2060}b", "2060"),
        ("a\u{FEFF}b", "FEFF"),
    ] {
        assert_eq!(
            Text::<MAX_BODY>::parse(refused).unwrap_err(),
            format!("the text holds U+{code}, which reorders text or cannot be seen"),
        );
    }
    // Joiners stay, as emoji and scripts need them.
    for kept in [
        "\u{1F468}\u{200D}\u{1F4BB} on call",
        "\u{0915}\u{094D}\u{200C}\u{0937}",
    ] {
        assert_eq!(Text::<MAX_BODY>::parse(kept).unwrap().as_str(), kept);
    }
}

#[test]
fn a_day_counts_utc_days_since_1970() {
    assert_eq!(Day::of(0), Day(0));
    assert_eq!(Day::of(DAY_MS - 1), Day(0));
    assert_eq!(Day::of(-1), Day(-1));
    // 2026-12-07T13:00:00Z
    let at = 1_796_648_400_000;
    assert_eq!(Day::of(at), Day(20_794));
    assert_eq!(Day(20_794).start(), 1_796_601_600_000);
    assert_eq!(Day(20_794).end(), 1_796_688_000_000);
    assert_eq!(Day(20_794).date(), "2026-12-07");
    assert_eq!(
        feed_tag("status.acme.com", at),
        "status.acme.com,2026-12-07"
    );
}

#[test]
fn a_status_host_is_a_lowercased_dns_name() {
    let host = StatusHost::parse(" Status.ACME.com ", PUBLIC).unwrap();
    assert_eq!(host.as_str(), "status.acme.com");
    assert!(StatusHost::parse("acme", PUBLIC).is_ok());
    assert!(StatusHost::parse("xn--bcher-kva.example", PUBLIC).is_ok());
    let longest = [
        "a".repeat(63),
        "b".repeat(63),
        "c".repeat(63),
        "d".repeat(61),
    ]
    .join(".");
    assert_eq!(longest.len(), 253);
    assert!(StatusHost::parse(&longest, PUBLIC).is_ok());
}

/// The refusal of `StatusHost::parse` for `host`.
fn refused(host: &str) -> String {
    StatusHost::parse(host, PUBLIC).unwrap_err()
}

#[test]
fn a_status_host_refuses_an_empty_or_too_long_name() {
    assert_eq!(refused(""), "a host holds 1 to 253 characters");
    assert_eq!(refused("  "), "a host holds 1 to 253 characters");
    let long = [
        "a".repeat(63),
        "b".repeat(63),
        "c".repeat(63),
        "d".repeat(62),
    ]
    .join(".");
    assert_eq!(refused(&long), "a host holds 1 to 253 characters");
}

#[test]
fn a_status_host_refuses_an_ip_address_in_every_form() {
    let address = "a host is a name, not an IP address";
    for ip in [
        "127.0.0.1",
        "10.0.0.5",
        "::1",
        "[::1]",
        "2001:db8::1",
        "[2001:db8::1]",
    ] {
        assert_eq!(refused(ip), address, "{ip}");
    }
    // A browser's URL parser reads these as IPv4 addresses too.
    for ip in ["127.1", "0x7f.1", "2130706433", "1.2.3"] {
        assert_eq!(refused(ip), address, "{ip}");
    }
}

#[test]
fn a_status_host_refuses_localhost_and_every_name_under_it() {
    for host in [
        "localhost",
        "LOCALHOST",
        "status.localhost",
        "a.b.localhost",
    ] {
        assert_eq!(refused(host), "a host is not localhost", "{host}");
    }
}

#[test]
fn a_status_host_refuses_the_public_host() {
    let shadowed = "davy.acme.com is the host of the public URL, which serves the web UI and MCP";
    assert_eq!(refused("davy.acme.com"), shadowed);
    assert_eq!(refused("DAVY.acme.com"), shadowed);
    assert_eq!(
        StatusHost::parse("davy.acme.com", "Davy.Acme.Com").unwrap_err(),
        shadowed
    );
}

#[test]
fn a_status_host_refuses_a_port_and_a_trailing_dot() {
    assert_eq!(refused("status.acme.com:443"), "a host has no port");
    assert_eq!(refused("[::1]:8000"), "a host has no port");
    assert_eq!(refused("status.acme.com."), "a host has no trailing dot");
}

#[test]
fn a_status_host_refuses_what_is_no_dns_name() {
    let label = "each part of a host holds 1 to 63 characters of a-z, 0-9 and -, \
                 and does not start or end with -";
    let long_label = format!("{}.acme.com", "a".repeat(64));
    for host in [
        "status..acme.com",
        "-status.acme.com",
        "status-.acme.com",
        "sta_tus.acme.com",
        "bücher.example",
        long_label.as_str(),
    ] {
        assert_eq!(refused(host), label, "{host}");
    }
    for host in [
        "status acme.com",
        "status/acme.com",
        "status@acme.com",
        "*.acme.com",
    ] {
        assert!(StatusHost::parse(host, PUBLIC).is_err(), "{host}");
    }
}

#[test]
fn every_named_value_reads_back_from_its_stored_name() {
    let names: Vec<&str> = NoticeState::ALL.iter().map(|s| s.as_str()).collect();
    assert_eq!(
        names,
        [
            "investigating",
            "identified",
            "monitoring",
            "resolved",
            "scheduled",
            "in_progress",
            "completed"
        ]
    );
    for s in NoticeState::ALL {
        assert_eq!(NoticeState::parse(s.as_str()), Some(*s));
    }
    for e in Effect::ALL {
        assert_eq!(Effect::parse(e.as_str()), Some(*e));
    }
    for i in Impact::ALL {
        assert_eq!(Impact::parse(i.as_str()), Some(*i));
    }
    for k in Kind::ALL {
        assert_eq!(Kind::parse(k.as_str()), Some(*k));
    }
    let states: Vec<&str> = ComponentState::ALL.iter().map(|s| s.as_str()).collect();
    assert_eq!(
        states,
        [
            "operational",
            "degraded_performance",
            "partial_outage",
            "major_outage",
            "under_maintenance",
            "no_data"
        ]
    );
    assert_eq!(Impact::parse("Major"), None);
    assert_eq!(Effect::parse("operational"), None);
}

#[test]
fn an_incident_takes_only_incident_states() {
    for state in ["investigating", "identified", "monitoring", "resolved"] {
        let state = NoticeState::parse(state).unwrap();
        assert_eq!(check_state(Kind::Incident, state), Ok(()));
    }
    assert_eq!(
        check_state(Kind::Incident, NoticeState::Scheduled),
        Err("an incident cannot be scheduled".to_owned())
    );
    assert_eq!(
        check_state(Kind::Incident, NoticeState::InProgress),
        Err("an incident cannot be in_progress".to_owned())
    );
    assert_eq!(
        check_state(Kind::Incident, NoticeState::Completed),
        Err("an incident cannot be completed".to_owned())
    );
}

#[test]
fn a_maintenance_takes_only_maintenance_states() {
    for state in ["scheduled", "in_progress", "completed"] {
        let state = NoticeState::parse(state).unwrap();
        assert_eq!(check_state(Kind::Maintenance, state), Ok(()));
    }
    for state in ["investigating", "identified", "monitoring", "resolved"] {
        let state = NoticeState::parse(state).unwrap();
        assert_eq!(
            check_state(Kind::Maintenance, state),
            Err(format!("a maintenance cannot be {}", state.as_str()))
        );
    }
}

#[test]
fn an_incident_declares_any_effect_but_maintenance() {
    use Effect as E;
    let all = [
        (1, E::DegradedPerformance),
        (2, E::PartialOutage),
        (3, E::MajorOutage),
    ];
    assert_eq!(check_components(Kind::Incident, &all), Ok(()));
    assert_eq!(
        check_components(
            Kind::Incident,
            &[(1, E::MajorOutage), (2, E::UnderMaintenance)]
        ),
        Err("an incident cannot have the effect under_maintenance".to_owned())
    );
}

#[test]
fn a_maintenance_declares_only_maintenance() {
    use Effect as E;
    assert_eq!(
        check_components(Kind::Maintenance, &[(1, E::UnderMaintenance)]),
        Ok(())
    );
    for effect in [E::DegradedPerformance, E::PartialOutage, E::MajorOutage] {
        assert_eq!(
            check_components(Kind::Maintenance, &[(1, effect)]),
            Err(format!(
                "a maintenance cannot have the effect {}",
                effect.as_str()
            ))
        );
    }
}

#[test]
fn a_notice_names_one_to_a_hundred_components_each_once() {
    let effect = Effect::MajorOutage;
    assert_eq!(
        check_components(Kind::Incident, &[]),
        Err("a notice names 1 to 100 components, not 0".to_owned())
    );
    let hundred: Vec<(i64, Effect)> = (1..=100).map(|id| (id, effect)).collect();
    assert_eq!(check_components(Kind::Incident, &hundred), Ok(()));
    let more: Vec<(i64, Effect)> = (1..=101).map(|id| (id, effect)).collect();
    assert_eq!(
        check_components(Kind::Incident, &more),
        Err("a notice names 1 to 100 components, not 101".to_owned())
    );
    assert_eq!(
        check_components(
            Kind::Incident,
            &[(4, effect), (5, effect), (4, Effect::PartialOutage)]
        ),
        Err("a notice names each component once".to_owned())
    );
}

#[test]
fn a_maintenance_window_ends_after_it_starts() {
    assert_eq!(check_window(1_000, 2_000), Ok(()));
    let refused = Err("a maintenance window ends after it starts".to_owned());
    assert_eq!(check_window(2_000, 2_000), refused);
    assert_eq!(check_window(2_000, 1_000), refused);
}

#[test]
fn authors_are_stored_as_the_ledger_names_them_and_the_admin_token_never_as_a_person() {
    let cases = [
        (
            Who::Person("ana@acme.com".to_owned()),
            "person",
            "ana@acme.com",
        ),
        (Who::Cli, "cli", "cli"),
        (Who::Admin, "admin", "admin token"),
        (Who::Token("triage-bot".to_owned()), "token", "triage-bot"),
    ];
    for (who, kind, name) in cases {
        let author = Author::from(&who);
        assert_eq!((author.kind(), author.name()), (kind, name));
        assert_eq!(Author::from_row(kind, name), author);
    }
    assert!(Author::Cli.is_person());
    assert!(!Author::Admin.is_person());
    assert!(
        !Author::Token {
            name: "t".to_owned()
        }
        .is_person()
    );
}
