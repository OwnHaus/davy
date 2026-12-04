use super::*;
use crate::quota::cli as quota;

fn traces(data: &std::path::Path, extra: &[&str]) -> String {
    let mut argv = vec!["traces", "shop", "--data", data.to_str().unwrap()];
    argv.extend_from_slice(extra);
    let mut out = Vec::new();
    run(&mut out, &Args::try_parse_from(argv).unwrap()).unwrap();
    String::from_utf8(out).unwrap()
}

fn column(c: &Connection) -> Option<f64> {
    c.query_row("SELECT traces_keep FROM projects WHERE id=1", [], |r| {
        r.get(0)
    })
    .unwrap()
}

#[test]
fn the_cli_sets_the_keep_rate_and_a_quota_clear_leaves_it() {
    let data = crate::test_support::scratch("traces-keep-cli");
    let c = store::open(&data).unwrap();
    store::create_project(&c, "shop").unwrap();
    assert_eq!(traces(&data, &["--json"]), "{\"keep\":null}\n");
    let text = traces(&data, &["--keep", "0.25"]);
    assert!(text.contains("\nkeep: 0.25 of traces, whole\n"), "{text}");
    assert_eq!(column(&c), Some(0.25));
    let argv = [
        "quota",
        "shop",
        "--data",
        data.to_str().unwrap(),
        "--clear",
        "--json",
    ];
    quota::run(&mut Vec::new(), &quota::Args::try_parse_from(argv).unwrap()).unwrap();
    assert_eq!(
        of(&c, 1).unwrap(),
        Keep::of(250_000),
        "a quota clear leaves keep"
    );
    assert!(traces(&data, &["--keep", "0"]).contains("\nkeep: 0, traces are off\n"));
    assert_eq!(column(&c), Some(0.0));
    assert_eq!(
        traces(&data, &["--keep", "1", "--json"]),
        "{\"keep\":null}\n"
    );
    assert_eq!(column(&c), None, "1 is stored as none");
    let bad = ["traces", "shop", "--data", "x", "--keep", "-0.5"];
    assert!(Args::try_parse_from(bad).is_err());
}
