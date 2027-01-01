//! The TypeScript types of the UI API in `ui/src/api/types.ts`, made from
//! the Rust types, so a change on one side fails the tests until the other
//! side follows.

use super::{
    account::{LoggedIn, Login, Me, NewPassword, Welcome, Welcomed},
    agents::{LedgerPage, TokenChange},
    alerts::{Delivery, Notification, NotificationPage},
    compare::ComparePage,
    connect::{Endpoints, ProjectKey, Setup, Step},
    issues::{IssueView, LogLine, Logs, StatusChange},
    logs::{ColdCut, LogHistogram, LogPage},
    monitors::{Check, Hour, Incident, MonitorDetail, MonitorKind, MonitorPage, MonitorRow},
    oidc::SignInOptions,
    rules::{IssueLinkChange, RuleChanged, RuleList, RuleStateChange, Wanted},
    status::{
        StatusComponent, StatusConflict, StatusNewer, StatusNotice, StatusPage, StatusPages,
        StatusPublish, StatusPublished,
    },
    traces::{SpanPage, TracePage},
    uptime::MaintenancePage,
};
use crate::{
    access::Level,
    alert::{Kind, store::Listed},
    compare::{
        gate::{
            Check as GateCheck, Gate, Metric as GateMetric, Status as GateStatus,
            Verdict as GateVerdict,
        },
        values::{Value as CompareValue, Values as CompareValues},
        view::{
            Cohort, Days, Errors as CohortErrors, PerSource, Seen, Sessions, Spans as CohortSpans,
            TopIssue, Users,
        },
    },
    event_view::{Breadcrumb, Context, Cut, EventView, ExceptionView, FrameView, Pair, Request},
    firsts::First,
    issues::{EventItem, EventPage, IssuePage, IssueRow, Project, Sort, Status, days::IssueDay},
    ledger::{ActorKind, Outcome, Row},
    logs::{LogLevel, LogSource, store::cold::ColdNote},
    monitor::{
        State,
        http::Redirects,
        maintenance_list::{Json as MaintenanceWindow, ListedJson, Span, Unreadable},
        shown::{
            Certificate, Check as UptimeCheck, Domain, Incident as UptimeIncident,
            Shown as UptimeMonitor,
        },
        store::Request as UptimeRequest,
    },
    retention::{Change, Kept, Retention, ServerDefault, Setting},
    status::report::{DraftComponent, Report},
    store::{IssueDetail, ReleaseCount},
    tokens,
    traces::view::{Error as TraceError, SampleRate, Shown, Truncated},
    usage::days::{Counts, OtherDays, ProjectDays, ProjectStored, UsageDays},
};
use ts_rs::{Config, TS};

const PATH: &str = "ui/src/api/types.ts";
const HEADER: &str =
    "// Made from the Rust types by `DAVY_WRITE_TYPES=1 cargo test ui::types`.\n// Do not edit.\n";

fn decl<T: TS>(config: &Config) -> String {
    format!("\nexport {}\n", T::decl(config))
}

/// The trace pages' types.
fn traces(c: &Config) -> [String; 5] {
    [
        decl::<Shown>(c),
        decl::<Truncated>(c),
        decl::<TraceError>(c),
        decl::<TracePage>(c),
        decl::<SpanPage>(c),
    ]
}

/// Every type the browser sends or reads, in the order of the file.
fn file() -> String {
    // Counts and ids fit in a JavaScript number, so they are not bigint.
    let c = Config::new().with_large_int("number");
    let decls = [
        decl::<Me>(&c),
        decl::<Login>(&c),
        decl::<LoggedIn>(&c),
        decl::<Welcome>(&c),
        decl::<Welcomed>(&c),
        decl::<NewPassword>(&c),
        decl::<SignInOptions>(&c),
        decl::<Sort>(&c),
        decl::<Status>(&c),
        decl::<Project>(&c),
        decl::<IssueRow>(&c),
        decl::<IssuePage>(&c),
        decl::<IssueDetail>(&c),
        decl::<ReleaseCount>(&c),
        decl::<IssueDay>(&c),
        decl::<IssueView>(&c),
        decl::<EventItem>(&c),
        decl::<EventPage>(&c),
        decl::<Cut<Pair>>(&c),
        decl::<EventView>(&c),
        decl::<ExceptionView>(&c),
        decl::<FrameView>(&c),
        decl::<Breadcrumb>(&c),
        decl::<Pair>(&c),
        decl::<Request>(&c),
        decl::<Context>(&c),
        decl::<LogSource>(&c),
        decl::<LogLevel>(&c),
        decl::<serde_json::Value>(&c),
        decl::<LogLine>(&c),
        decl::<ColdCut>(&c),
        decl::<Logs>(&c),
        decl::<LogPage>(&c),
        decl::<LogHistogram>(&c),
        decl::<StatusChange>(&c),
    ];
    let after = [
        decl::<Kind>(&c),
        decl::<Listed>(&c),
        decl::<Delivery>(&c),
        decl::<Notification>(&c),
        decl::<NotificationPage>(&c),
        decl::<ProjectKey>(&c),
        decl::<Endpoints>(&c),
        decl::<First>(&c),
        decl::<Step>(&c),
        decl::<Setup>(&c),
        decl::<ServerDefault>(&c),
        decl::<Setting>(&c),
        decl::<Change>(&c),
        decl::<Kept>(&c),
        decl::<Retention>(&c),
        decl::<Counts>(&c),
        decl::<ProjectDays>(&c),
        decl::<ProjectStored>(&c),
        decl::<OtherDays>(&c),
        decl::<UsageDays>(&c),
        decl::<Level>(&c),
        decl::<tokens::Listed>(&c),
        decl::<TokenChange>(&c),
        decl::<ActorKind>(&c),
        decl::<Outcome>(&c),
        decl::<Row>(&c),
        decl::<LedgerPage>(&c),
    ];
    format!(
        "{HEADER}{}{}{}{}{}{}{}",
        decls.concat(),
        uptime(&c).concat(),
        after.concat(),
        traces(&c).concat(),
        status(&c).concat(),
        compare(&c).concat(),
        rules(&c).concat()
    )
}

/// The types of the Rules pages and an issue's tickets, with alert rules
/// on, after the Compare page's.
fn rules(c: &Config) -> [String; 20] {
    use crate::{
        alert::ticket::{Link, Tracker},
        rules::{
            Outcome as FiringOutcome, Params, Severity, State as RuleState,
            condition::Kind as RuleKind,
            view::{
                Delivered, Delivery as RuleDelivery, FiringView, IssueRef, Read, RuleDetail,
                RuleView, Target,
            },
        },
    };
    [
        decl::<RuleKind>(c),
        decl::<RuleState>(c),
        decl::<Severity>(c),
        decl::<Params>(c),
        decl::<Target>(c),
        decl::<RuleView>(c),
        decl::<RuleList>(c),
        decl::<FiringOutcome>(c),
        decl::<IssueRef>(c),
        decl::<Read>(c),
        decl::<Delivered>(c),
        decl::<RuleDelivery>(c),
        decl::<FiringView>(c),
        decl::<RuleDetail>(c),
        decl::<Wanted>(c),
        decl::<RuleStateChange>(c),
        decl::<RuleChanged>(c),
        decl::<Link>(c),
        decl::<Tracker>(c),
        decl::<IssueLinkChange>(c),
    ]
}

/// The types of the Uptime page, after the Logs page's.
fn uptime(c: &Config) -> [String; 20] {
    [
        decl::<Redirects>(c),
        decl::<UptimeRequest>(c),
        decl::<UptimeCheck>(c),
        decl::<UptimeIncident>(c),
        decl::<Certificate>(c),
        decl::<Domain>(c),
        decl::<UptimeMonitor>(c),
        decl::<MonitorKind>(c),
        decl::<State>(c),
        decl::<Hour>(c),
        decl::<MonitorRow>(c),
        decl::<MonitorPage>(c),
        decl::<Incident>(c),
        decl::<Check>(c),
        decl::<MonitorDetail>(c),
        decl::<Span>(c),
        decl::<MaintenanceWindow<'static>>(c),
        decl::<Unreadable>(c),
        decl::<ListedJson>(c),
        decl::<MaintenancePage>(c),
    ]
}

/// The types of the Status page, last in the file.
fn status(c: &Config) -> [String; 10] {
    [
        decl::<StatusPages<'static>>(c),
        decl::<StatusPage<'static>>(c),
        decl::<StatusComponent<'static>>(c),
        decl::<StatusNotice<'static>>(c),
        decl::<Report<'static>>(c),
        decl::<DraftComponent<'static>>(c),
        decl::<StatusPublish>(c),
        decl::<StatusPublished>(c),
        decl::<StatusConflict<'static>>(c),
        decl::<StatusNewer<'static>>(c),
    ]
}

/// The types of the Compare page, after the Status page's.
fn compare(c: &Config) -> [String; 19] {
    [
        decl::<CompareValue>(c),
        decl::<CompareValues>(c),
        decl::<ColdNote>(c),
        decl::<SampleRate>(c),
        decl::<Days>(c),
        decl::<PerSource>(c),
        decl::<Gate>(c),
        decl::<GateCheck>(c),
        decl::<GateMetric>(c),
        decl::<GateStatus>(c),
        decl::<GateVerdict>(c),
        decl::<Seen>(c),
        decl::<TopIssue>(c),
        decl::<CohortErrors>(c),
        decl::<Sessions>(c),
        decl::<Users>(c),
        decl::<CohortSpans>(c),
        decl::<Cohort>(c),
        decl::<ComparePage>(c),
    ]
}

#[test]
fn the_ui_types_match_the_rust_types() {
    let made = file();
    if std::env::var_os("DAVY_WRITE_TYPES").is_some() {
        std::fs::create_dir_all("ui/src/api").unwrap();
        std::fs::write(PATH, &made).unwrap();
    }
    let kept = std::fs::read_to_string(PATH).unwrap_or_default();
    assert!(
        kept == made,
        "{PATH} is not the types of the Rust code, run DAVY_WRITE_TYPES=1 cargo test ui::types"
    );
}
