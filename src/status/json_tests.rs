use super::*;
use crate::status::{
    ComponentState, Day, Effect, Impact, NoticeState,
    view::{Bar, DAYS, Letter, Parts, Said},
};

/// 2026-12-07T13:00:00Z, day 20,794.
const NOW: i64 = 1_796_648_400_000;
const TODAY: i64 = 20_794;
const MIN: i64 = 60_000;

/// 90 bars to today, `n` but for the last two: up, then a day 11.5
/// minutes down.
fn bars() -> Vec<Bar> {
    let first = TODAY - (DAYS - 1);
    (first..=TODAY)
        .map(|d| {
            let (letter, down_ms) = match TODAY - d {
                1 => (Letter::Up, 0),
                0 => (Letter::Major, 11 * MIN + 30_000),
                _ => (Letter::Nothing, 0),
            };
            Bar {
                day: Day(d),
                letter,
                parts: Parts {
                    length_ms: if letter == Letter::Nothing { 0 } else { MIN },
                    down_ms,
                    ..Parts::default()
                },
            }
        })
        .collect()
}

fn shown(id: i64, name: &str, state: ComponentState, uptime: Option<i64>) -> Shown {
    Shown {
        id,
        name: name.to_owned(),
        group: None,
        description: None,
        state,
        bars: bars(),
        uptime,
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

fn page(host: Option<&str>) -> View {
    let mut api = shown(3, "API", ComponentState::PartialOutage, Some(9_995));
    api.group = Some("Core".to_owned());
    View {
        page: 1,
        slug: "acme".to_owned(),
        title: "Acme \"prod\"".to_owned(),
        host: host.map(str::to_owned),
        feed_tag: "status.acme.com,2026-12-01".to_owned(),
        state: ComponentState::PartialOutage,
        updated: NOW - 30 * MIN,
        first: Day(TODAY - (DAYS - 1)),
        components: vec![api, shown(4, "Web", ComponentState::NoData, None)],
        notices: vec![
            Notice {
                id: 7,
                kind: Kind::Incident,
                title: "API errors".to_owned(),
                impact: Impact::Major,
                state: NoticeState::Identified,
                starts_at: NOW - 60 * MIN,
                ends_at: None,
                components: vec![(3, Effect::PartialOutage)],
                updates: vec![
                    said(9, NoticeState::Identified, "A bad deploy.", NOW - 30 * MIN),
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
                components: vec![(3, Effect::UnderMaintenance), (4, Effect::UnderMaintenance)],
                updates: vec![said(10, NoticeState::Scheduled, "Ten minutes.", NOW - MIN)],
                updates_total: 1,
            },
        ],
        feed: Vec::new(),
    }
}

fn history() -> String {
    format!(
        r#""history":{{"from":"2026-09-09","days":"{}uM","down_min":[{}0,12]}}"#,
        "n".repeat(88),
        "0,".repeat(88)
    )
}

#[test]
fn a_page_with_a_host_links_to_its_root_and_leaves_out_null_fields() {
    let v = page(Some("status.acme.com"));
    let base = base(v.host.as_deref(), &v.slug, None).unwrap();
    assert_eq!(base.url, "https://status.acme.com");
    let h = history();
    assert_eq!(
        render(&v, &base).unwrap(),
        format!(
            concat!(
                r#"{{"page":{{"title":"Acme \"prod\"","url":"https://status.acme.com/","#,
                r#""updated":"2026-12-07T12:30:00Z"}},"#,
                r#""status":{{"indicator":"major","description":"Partial outage"}},"#,
                r#""components":[{{"id":3,"name":"API","group":"Core","status":"partial_outage","#,
                r#""uptime_90d":99.95,{h}}},"#,
                r#"{{"id":4,"name":"Web","status":"no_data",{h}}}],"#,
                r#""incidents":[{{"id":7,"title":"API errors","impact":"major","status":"identified","#,
                r#""started":"2026-12-07T12:00:00Z","url":"https://status.acme.com/incidents/7","#,
                r#""updates_total":14,"components":[3],"updates":["#,
                r#"{{"status":"identified","body":"A bad deploy.","at":"2026-12-07T12:30:00Z"}},"#,
                r#"{{"status":"investigating","body":"Looking.","at":"2026-12-07T12:00:00Z"}}]}}],"#,
                r#""maintenance":[{{"id":8,"title":"Database upgrade","status":"scheduled","#,
                r#""starts":"2026-12-07T14:00:00Z","ends":"2026-12-07T15:00:00Z","#,
                r#""url":"https://status.acme.com/incidents/8","updates_total":1,"components":[3,4],"#,
                r#""updates":[{{"status":"scheduled","body":"Ten minutes.","at":"2026-12-07T12:59:00Z"}}]}}]}}"#
            ),
            h = h
        )
    );
}

#[test]
fn a_page_without_a_host_links_under_the_public_url_without_a_trailing_slash() {
    let public = Url::parse("https://davy.example.com/").unwrap();
    let v = page(None);
    let base = base(None, &v.slug, Some(&public)).unwrap();
    assert_eq!(base.url, "https://davy.example.com/status/acme");
    let json: serde_json::Value = serde_json::from_str(&render(&v, &base).unwrap()).unwrap();
    assert_eq!(json["page"]["url"], "https://davy.example.com/status/acme");
    assert_eq!(
        json["incidents"][0]["url"],
        "https://davy.example.com/status/acme/incidents/7"
    );
    let under = Url::parse("https://example.com/davy/").unwrap();
    assert_eq!(
        super::base(None, "acme", Some(&under)).unwrap().url,
        "https://example.com/davy/status/acme"
    );
}

#[test]
fn a_page_without_a_host_or_a_public_url_has_no_links() {
    assert_eq!(
        base(None, "acme", None),
        Err(
            "status page acme has no host and no public URL is stored, so its links have \
             nowhere to point: run davy setup --public-url URL"
                .to_owned()
        )
    );
}

#[test]
fn uptime_shows_hundredths_rounded_down_by_the_view() {
    let mut v = page(Some("status.acme.com"));
    v.components[0].uptime = Some(9_999);
    v.components[1].uptime = Some(10_000);
    let base = base(v.host.as_deref(), &v.slug, None).unwrap();
    let json: serde_json::Value = serde_json::from_str(&render(&v, &base).unwrap()).unwrap();
    assert_eq!(json["components"][0]["uptime_90d"], 99.99);
    assert_eq!(json["components"][1]["uptime_90d"], 100.0);
}

/// The public URL moved to a host a page already had. The web UI serves
/// that host, so the page links under the public URL, without a slash.
#[test]
fn a_page_whose_host_became_the_public_host_links_under_the_public_url() {
    let public = Url::parse("https://Status.Acme.com/").unwrap();
    let v = page(Some("status.acme.com"));
    let base = base(v.host.as_deref(), &v.slug, Some(&public)).unwrap();
    assert_eq!(
        base,
        Base {
            url: "https://status.acme.com/status/acme".to_owned(),
            root: false
        }
    );
    let json: serde_json::Value = serde_json::from_str(&render(&v, &base).unwrap()).unwrap();
    assert_eq!(json["page"]["url"], "https://status.acme.com/status/acme");
    assert_eq!(
        json["incidents"][0]["url"],
        "https://status.acme.com/status/acme/incidents/7"
    );
    let other = Url::parse("https://davy.example.com/").unwrap();
    assert_eq!(
        super::base(Some("status.acme.com"), "acme", Some(&other)).unwrap(),
        Base {
            url: "https://status.acme.com".to_owned(),
            root: true
        }
    );
}
