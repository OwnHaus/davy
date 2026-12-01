//! `count_logs` with `by`: the values with the most logs, and the
//! inputs it refuses.

use super::*;

#[tokio::test]
async fn count_logs_by_a_field_lists_the_values_with_the_most_logs() {
    use crate::logs::{LogRecord, LogSource, store::LogWriter};
    const MIN: i64 = 60_000_000_000;
    let s = server();
    let now = time::now_ns();
    let base = now - now % (60 * MIN) - 120 * MIN;
    let log = |at: i64, level: LogLevel, service: Option<&str>, attributes: Value| LogRecord {
        project_id: 1,
        timestamp: at,
        observed_at: now,
        source: LogSource::Logtail,
        level,
        level_unknown: false,
        message: "request completed".into(),
        service: service.map(Into::into),
        trace_id: None,
        span_id: None,
        attributes: attributes.as_object().unwrap().clone(),
    };
    let status = |code: u16| json!({"res": {"statusCode": code}});
    let writer = LogWriter::start(logs::dir(&s.data), 30, logs::store::no_overrides()).unwrap();
    let batch = vec![
        log(base + 10 * MIN, LogLevel::Error, Some("api"), status(500)),
        log(base + 70 * MIN, LogLevel::Error, Some("api"), status(500)),
        log(
            base + 70 * MIN,
            LogLevel::Error,
            Some("worker"),
            status(200),
        ),
        log(base + 71 * MIN, LogLevel::Info, None, json!({})),
    ];
    assert!(writer.queue.push(batch).is_ok());
    drop(writer.queue);
    writer.thread.join().unwrap();
    let at = |m: i64| time::rfc3339(base + m * MIN);
    let call = |extra: Value| {
        let mut args = json!({"since": at(0), "until": time::rfc3339(base + 120 * MIN - 1)});
        let more = extra.as_object().unwrap().clone();
        args.as_object_mut().unwrap().extend(more);
        tool(&s.app, "count_logs", args)
    };
    let (text, is_error) = call(json!({"by": "service"})).await;
    assert!(!is_error, "{text}");
    assert_eq!(
        serde_json::from_str::<Value>(&text).unwrap(),
        json!({
            "total": 4, "step": "1m",
            "buckets": [[at(10), 1], [at(70), 2], [at(71), 1]],
            "by": "service",
            "groups": [{"value": "api", "count": 2}, {"value": "worker", "count": 1}],
            "other": 0, "missing": 1, "distinct": 2,
        })
    );
    let (text, _) = call(json!({"by": "project", "top": 1})).await;
    let v: Value = serde_json::from_str(&text).unwrap();
    assert_eq!(v["groups"], json!([{"value": "api", "count": 4}]));
    let (text, _) = call(json!({"by": "level", "top": 1})).await;
    let v: Value = serde_json::from_str(&text).unwrap();
    assert_eq!(
        (&v["groups"], &v["other"], &v["distinct"]),
        (
            &json!([{"value": "error", "count": 3}]),
            &json!(1),
            &json!(2)
        )
    );
    let (text, _) = call(json!({
        "by": "attributes.res.statusCode", "level": "error", "per_bucket": true,
    }))
    .await;
    let v: Value = serde_json::from_str(&text).unwrap();
    assert_eq!(
        v["groups"],
        json!([
            {"value": "500", "count": 2, "buckets": [[at(10), 1], [at(70), 1]]},
            {"value": "200", "count": 1, "buckets": [[at(70), 1]]},
        ])
    );
}

#[tokio::test]
async fn count_logs_refuses_top_without_by_and_a_field_it_cannot_group() {
    let s = server();
    for (args, says) in [
        (
            json!({"top": 3}),
            "top and per_bucket group the logs, so they need by",
        ),
        (json!({"per_bucket": true}), "need by"),
        (json!({"by": "message"}), "cannot group by \"message\""),
        (json!({"by": "level", "top": 0}), "top is 1 to 100, not 0"),
    ] {
        let (text, is_error) = tool(&s.app, "count_logs", args).await;
        assert!(is_error && text.contains(says), "{text}");
    }
}
