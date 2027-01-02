use crate::{discard, drops, store};
use rusqlite::{Connection, params_from_iter, types::Null};

/// The first step of `EXPLAIN QUERY PLAN` for `sql`: how the rows to
/// delete are found.
fn first_step(c: &Connection, sql: &str) -> String {
    let mut q = c.prepare(&format!("EXPLAIN QUERY PLAN {sql}")).unwrap();
    let unbound = params_from_iter(std::iter::repeat_n(Null, q.parameter_count()));
    q.query_row(unbound, |r| r.get(3)).unwrap()
}

#[test]
fn pruning_the_counts_of_old_days_searches_each_table_by_its_key() {
    let mut c = Connection::open_in_memory().unwrap();
    store::init(&mut c).unwrap();
    let sqls = [
        super::PRUNE.to_owned(),
        drops::counts::PRUNE.to_owned(),
        discard::PRUNE.to_owned(),
        super::savings::searches::PRUNE_DAYS.to_owned(),
        super::stored::prune_sql("log_days"),
        super::stored::prune_sql("trace_days"),
        super::stored::prune_sql("metric_days"),
        super::stored::PRUNE_STORE_DAYS.to_owned(),
    ];
    let steps: Vec<String> = sqls.iter().map(|sql| first_step(&c, sql)).collect();
    assert_eq!(
        steps,
        [
            "SEARCH usage_daily USING PRIMARY KEY (day=? AND project_id=? AND signal=?)",
            "SEARCH drop_daily USING PRIMARY KEY (day=? AND rule_id=? AND live=?)",
            "SEARCH discarded_daily USING PRIMARY KEY (day=? AND project_id=?)",
            "SEARCH search_days USING PRIMARY KEY (day=? AND project_id=?)",
            "SEARCH log_days USING PRIMARY KEY (day=? AND project_id=?)",
            "SEARCH trace_days USING PRIMARY KEY (day=? AND project_id=?)",
            "SEARCH metric_days USING PRIMARY KEY (day=? AND project_id=?)",
            "SEARCH store_days USING PRIMARY KEY (day=?)",
        ]
    );
}
