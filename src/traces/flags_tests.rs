use super::*;
use crate::{retention::DEFAULT_LOG_DAYS, store, test_support::scratch};

fn server(traces: Option<u32>, max_errors: Option<u32>) -> Server {
    Server {
        logs: DEFAULT_LOG_DAYS,
        max_errors: max_errors.map(|n| Days::new(n).unwrap()),
        hot_days: HotDays::default(),
        traces: Flags {
            trace_retention_days: traces,
        },
    }
}

#[test]
fn the_flags_give_what_the_server_recorded_and_override_it() {
    let data = scratch("traces-flags-recorded");
    // No server ever started: the built-in defaults.
    assert_eq!(
        server(None, None)
            .defaults(recorded::of(&data).unwrap())
            .unwrap(),
        Defaults::default()
    );
    let served = Defaults {
        errors: Days::new(30).unwrap(),
        max_errors: Some(Days::new(90).unwrap()),
        traces: Days::new(7).unwrap(),
        ..Defaults::default()
    };
    recorded::record(&store::open(&data).unwrap(), served).unwrap();
    assert_eq!(
        server(None, None)
            .defaults(recorded::of(&data).unwrap())
            .unwrap(),
        served
    );
    assert_eq!(Flags::default().days_of(&data).unwrap().get(), 7);
    let given = server(Some(3), Some(60))
        .defaults(recorded::of(&data).unwrap())
        .unwrap();
    assert_eq!(
        (given.errors, given.max_errors, given.traces),
        (served.errors, Days::new(60).ok(), Days::new(3).unwrap())
    );
    let flag = Flags {
        trace_retention_days: Some(0),
    };
    let e = flag.days_of(&data).unwrap_err().to_string();
    assert!(e.starts_with("--trace-retention-days: "), "{e}");
}
