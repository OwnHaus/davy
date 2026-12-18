use super::super::access::tests::{ADMIN, READ_TOOLS, STATUS_TOOLS, TRIAGE_TOOLS, server, sorted};
use super::*;
use crate::access::Level;

/// Every `` - `name`: `` line of the page.
fn listed(page: &str) -> Vec<String> {
    page.lines()
        .filter_map(|l| l.strip_prefix("- `")?.split_once("`:"))
        .map(|(name, _)| name.to_owned())
        .collect()
}

#[tokio::test]
async fn the_page_is_public_plain_text_that_names_the_endpoint() {
    let s = server(Some(ADMIN));
    let (status, kind, page) = s.get("/llms.txt").await;
    assert_eq!(status, 200);
    assert_eq!(kind.as_deref(), Some("text/plain; charset=utf-8"));
    assert!(page.starts_with("# Davy\n"), "{page}");
    assert!(
        page.contains("- MCP endpoint, streamable HTTP: https://davy.example/mcp\n"),
        "{page}"
    );
    assert!(!page.contains(ADMIN), "{page}");
}

#[tokio::test]
async fn the_page_lists_every_tool_the_server_has_and_no_other() {
    let s = server(Some(ADMIN));
    let (_, _, page) = s.get("/llms.txt").await;
    let mut named = listed(&page);
    named.sort();
    let mut all = sorted(&[
        &READ_TOOLS,
        &TRIAGE_TOOLS,
        &["set_retention", "drop_rule_live"],
        &STATUS_TOOLS,
    ]);
    all.sort();
    assert_eq!(named, all);
    assert!(page.contains("- `drop_rule_live`: "), "{page}");
    assert!(page.contains("unlocked for destructive changes."), "{page}");
}

#[tokio::test]
async fn a_tool_is_listed_under_the_level_it_needs() {
    let s = server(Some(ADMIN));
    let (_, _, page) = s.get("/llms.txt").await;
    let under = |level: Level, tool: &str| {
        let head = format!("### Level {}\n", level.as_str());
        let from = page.find(&head).unwrap();
        let block = page[from..].split("\n\n").nth(1).unwrap();
        block.contains(&format!("- `{tool}`: "))
    };
    assert!(under(Level::Read, "search_logs"));
    assert!(under(Level::Triage, "mark_fixed"));
    assert!(under(Level::Full, "set_retention"));
    assert!(!under(Level::Read, "mark_fixed"));
}

#[test]
fn a_summary_is_the_first_sentence_cut_at_a_word() {
    assert_eq!(
        summary("Read a thing. Then more. And more."),
        "Read a thing."
    );
    assert_eq!(summary("No period at all"), "No period at all.");
    let long = format!("{} end", "word ".repeat(80));
    let cut = summary(&long);
    assert!(cut.ends_with("word..."), "{cut}");
    assert!(cut.chars().count() <= SUMMARY_CHARS + 3);
}
