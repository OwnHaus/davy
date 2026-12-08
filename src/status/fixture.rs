//! Views for the renderers' tests: a small page whose bodies are checked
//! byte for byte, the usual page of the size budget, and a page at every
//! limit with the worst characters for escaping.

use super::{
    ComponentState, Day, Effect, Impact, Kind, MAX_BODY, MAX_DESCRIPTION, MAX_NAME, MAX_TITLE,
    NoticeState,
    view::{Bar, DAYS, FeedEntry, Letter, Notice, Parts, Said, Shown, View},
};

/// 2026-12-07T13:00:00Z, day 20,794.
pub const NOW: i64 = 1_796_648_400_000;
pub const TODAY: i64 = 20_794;
pub const MIN: i64 = 60_000;

fn bar(day: i64, letter: Letter, down_ms: i64, maint_ms: i64) -> Bar {
    Bar {
        day: Day(day),
        letter,
        parts: Parts {
            length_ms: if letter == Letter::Nothing {
                0
            } else {
                super::DAY_MS
            },
            down_ms,
            maint_ms,
            ..Parts::default()
        },
    }
}

fn said(id: i64, state: NoticeState, body: &str, at: i64) -> Said {
    Said {
        id,
        state,
        body: body.to_owned(),
        at,
    }
}

fn shown(id: i64, name: &str, state: ComponentState, bars: Vec<Bar>) -> Shown {
    Shown {
        id,
        name: name.to_owned(),
        group: None,
        description: None,
        state,
        bars,
        uptime: None,
    }
}

/// The small page: three components, the last four days of bars only,
/// an open incident, a planned maintenance, a resolved incident, and a
/// feed of three updates.
pub fn small(host: Option<&str>) -> View {
    let d = TODAY;
    let mut api = shown(
        3,
        "API",
        ComponentState::PartialOutage,
        vec![
            bar(d - 3, Letter::Nothing, 0, 0),
            bar(d - 2, Letter::Up, 0, 0),
            bar(d - 1, Letter::Maintenance, 12 * MIN, 30 * MIN),
            bar(d, Letter::Major, 95 * MIN, 0),
        ],
    );
    api.group = Some("Core".to_owned());
    api.description = Some("The public REST API".to_owned());
    api.uptime = Some(9_895);
    let mut web = shown(
        4,
        "Web",
        ComponentState::Operational,
        vec![
            bar(d - 3, Letter::Up, 0, 0),
            bar(d - 2, Letter::Minor, 0, 0),
            bar(d - 1, Letter::Up, 0, 0),
            bar(d, Letter::Up, 0, 0),
        ],
    );
    web.group = Some("Core".to_owned());
    web.uptime = Some(10_000);
    let jobs = shown(
        5,
        "Jobs",
        ComponentState::NoData,
        (d - 3..=d).map(|d| bar(d, Letter::Nothing, 0, 0)).collect(),
    );
    View {
        page: 1,
        slug: "acme".to_owned(),
        title: "Acme".to_owned(),
        host: host.map(str::to_owned),
        feed_tag: "status.acme.com,2026-12-01".to_owned(),
        state: ComponentState::PartialOutage,
        updated: NOW - 30 * MIN,
        first: Day(d - 3),
        components: vec![api, web, jobs],
        notices: small_notices(),
        feed: vec![
            entry(
                7,
                "API errors",
                said(9, NoticeState::Identified, BODY, NOW - 30 * MIN),
            ),
            entry(
                8,
                "Database upgrade",
                said(10, NoticeState::Scheduled, "Ten minutes.", NOW - 31 * MIN),
            ),
            entry(
                7,
                "API errors",
                said(8, NoticeState::Investigating, "Looking.", NOW - 60 * MIN),
            ),
        ],
    }
}

/// A body of two paragraphs, the first of two lines.
pub const BODY: &str = "A bad deploy.\nWe roll it back.\n\n  Next update in 30 minutes.";

fn entry(notice: i64, title: &str, said: Said) -> FeedEntry {
    FeedEntry {
        notice,
        title: title.to_owned(),
        said,
    }
}

fn small_notices() -> Vec<Notice> {
    vec![
        Notice {
            id: 7,
            kind: Kind::Incident,
            title: "API errors".to_owned(),
            impact: Impact::Major,
            state: NoticeState::Identified,
            starts_at: NOW - 60 * MIN,
            ends_at: None,
            components: vec![(3, Effect::PartialOutage), (4, Effect::DegradedPerformance)],
            updates: vec![
                said(9, NoticeState::Identified, BODY, NOW - 30 * MIN),
                said(8, NoticeState::Investigating, "Looking.", NOW - 60 * MIN),
            ],
            updates_total: 14,
        },
        Notice {
            id: 8,
            kind: Kind::Maintenance,
            title: "Database upgrade".to_owned(),
            impact: Impact::None,
            state: NoticeState::Scheduled,
            starts_at: NOW + 60 * MIN,
            ends_at: Some(NOW + 120 * MIN),
            components: vec![(3, Effect::UnderMaintenance)],
            updates: vec![said(
                10,
                NoticeState::Scheduled,
                "Ten minutes.",
                NOW - 31 * MIN,
            )],
            updates_total: 1,
        },
        Notice {
            id: 5,
            kind: Kind::Incident,
            title: "Slow sign-in".to_owned(),
            impact: Impact::Minor,
            state: NoticeState::Resolved,
            starts_at: NOW - 3 * 1_440 * MIN,
            ends_at: Some(NOW - 2 * 1_440 * MIN - 600 * MIN),
            components: vec![(4, Effect::DegradedPerformance)],
            updates: vec![said(
                6,
                NoticeState::Resolved,
                "Fixed.",
                NOW - 2 * 1_440 * MIN - 600 * MIN,
            )],
            updates_total: 1,
        },
    ]
}

/// 90 bars to today: mostly up, a few of each other letter, and the
/// first ten days before the component's history.
fn usual_bars(seed: i64) -> Vec<Bar> {
    (TODAY - (DAYS - 1)..=TODAY)
        .map(|d| match (d + seed) % 23 {
            _ if d < TODAY - 80 => bar(d, Letter::Nothing, 0, 0),
            0 => bar(d, Letter::Major, 47 * MIN, 0),
            7 => bar(d, Letter::Minor, 3 * MIN, 0),
            15 => bar(d, Letter::Maintenance, 0, 45 * MIN),
            _ => bar(d, Letter::Up, 0, 0),
        })
        .collect()
}

/// About 500 characters of plain update text.
fn prose(n: i64) -> String {
    let s = format!(
        "Update {n}. Requests to the API failed for some customers in the EU region. \
         We traced it to a connection pool that ran out after the deploy at 12:10 and \
         rolled the deploy back. Error rates are back to normal for most requests, \
         and we are watching the queue drain. Payments that failed in that time are \
         retried on their own, so nobody has to send them again. We will post the \
         cause and what we change once we know more. Thank you for bearing with us \
         while we work through it today."
    );
    s.chars().take(500).collect()
}

/// The usual page of "Memory": 20 components in four groups, and three
/// notices with two updates of 500 characters each.
pub fn usual() -> View {
    let components = (0..20)
        .map(|i| {
            let mut s = shown(
                i + 1,
                &format!("Service {}", i + 1),
                ComponentState::Operational,
                usual_bars(i),
            );
            s.group = Some(format!("Region {}", i / 5 + 1));
            s.description = (i % 3 == 0).then(|| "Requests from the public site".to_owned());
            s.uptime = Some(9_990 + i % 10);
            s
        })
        .collect();
    let notices: Vec<Notice> = (0..3)
        .map(|i| Notice {
            id: 100 + i,
            kind: Kind::Incident,
            title: format!("Errors on the API in region {i}"),
            impact: Impact::Minor,
            state: NoticeState::Monitoring,
            starts_at: NOW - (i + 1) * 90 * MIN,
            ends_at: None,
            components: vec![(i + 1, Effect::DegradedPerformance)],
            updates: (0..2)
                .map(|u| {
                    said(
                        200 + 2 * i + u,
                        NoticeState::Monitoring,
                        &prose(u),
                        NOW - u * MIN,
                    )
                })
                .collect(),
            updates_total: 2,
        })
        .collect();
    let feed = notices
        .iter()
        .flat_map(|n| n.updates.iter().map(|u| entry(n.id, &n.title, u.clone())))
        .collect();
    View {
        page: 1,
        slug: "acme".to_owned(),
        title: "Acme".to_owned(),
        host: Some("status.acme.com".to_owned()),
        feed_tag: "status.acme.com,2026-12-01".to_owned(),
        state: ComponentState::DegradedPerformance,
        updated: NOW,
        first: Day(TODAY - (DAYS - 1)),
        components,
        notices,
        feed,
    }
}

/// `n` characters, each `"`, which HTML escapes to six bytes, or a
/// four-byte character from a wide range, so the bytes hardly compress.
pub fn worst(n: usize, seed: u32) -> String {
    let mut x = seed.wrapping_mul(2_654_435_761).wrapping_add(1);
    (0..n)
        .map(|_| {
            x = x.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            if x >> 31 == 0 {
                '"'
            } else {
                char::from_u32(0x1_0000 + (x >> 8) % 0xD_0000).unwrap_or('"')
            }
        })
        .collect()
}

/// A page at every limit: a title of 120 characters, 100 components with
/// names and groups of 60 and descriptions of 200, each in a group of its
/// own, 90 bars each with the longest text, 10 notices that name all 100
/// components with their newest 10 updates of 2,000 characters, and 20
/// feed entries of 2,000.
pub fn bounds() -> View {
    let long = Parts {
        length_ms: super::DAY_MS,
        down_ms: super::DAY_MS - MIN,
        maint_ms: super::DAY_MS - MIN,
        ..Parts::default()
    };
    let components: Vec<Shown> = (0..100u32)
        .map(|i| Shown {
            id: i64::from(i) + 1,
            name: worst(MAX_NAME, i),
            group: Some(worst(MAX_NAME, 1_000 + i)),
            description: Some(worst(MAX_DESCRIPTION, 2_000 + i)),
            state: ComponentState::MajorOutage,
            bars: (TODAY - (DAYS - 1)..=TODAY)
                .map(|d| Bar {
                    day: Day(d),
                    letter: Letter::Major,
                    parts: long,
                })
                .collect(),
            uptime: Some(1),
        })
        .collect();
    let notices: Vec<Notice> = (0..10u32)
        .map(|i| Notice {
            id: i64::from(i) + 1,
            kind: Kind::Incident,
            title: worst(MAX_TITLE, 3_000 + i),
            impact: Impact::Critical,
            state: NoticeState::Investigating,
            starts_at: NOW - MIN,
            ends_at: None,
            components: components
                .iter()
                .map(|c| (c.id, Effect::MajorOutage))
                .collect(),
            updates: (0..10u32)
                .map(|u| {
                    let id = i64::from(i * 10 + u) + 1;
                    said(
                        id,
                        NoticeState::Investigating,
                        &worst(MAX_BODY, 4_000 + i * 10 + u),
                        NOW,
                    )
                })
                .collect(),
            updates_total: 50,
        })
        .collect();
    let feed = (0..20u32)
        .map(|i| {
            let s = said(
                i64::from(i) + 1,
                NoticeState::Investigating,
                &worst(MAX_BODY, 5_000 + i),
                NOW,
            );
            entry(1, &worst(MAX_TITLE, 6_000 + i), s)
        })
        .collect();
    View {
        page: 1,
        slug: "a".repeat(40),
        title: worst(MAX_TITLE, 7),
        host: Some(format!("{}.example.com", "a".repeat(60))),
        feed_tag: format!("{}.example.com,2026-12-01", "a".repeat(60)),
        state: ComponentState::MajorOutage,
        updated: NOW,
        first: Day(TODAY - (DAYS - 1)),
        components,
        notices,
        feed,
    }
}
