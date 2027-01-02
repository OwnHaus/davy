//! `GET /llms.txt`: a plain-text page for an agent that was pointed at this
//! server. It says what the server is, where `/mcp` is, what a token is
//! for and lists every tool with the level it needs. The list is read from
//! the tool registry and the classification table, so a new tool shows up
//! in it and a page cannot name a tool that does not exist. No credential
//! is needed: the page holds the public URL and tool names, no data.

use super::tool_router;
use crate::access::{self, Level};
use axum::{Router, http::header, routing::get};
use rmcp::model::Tool;

/// The longest a tool's line may run, so the page stays a table of contents
/// and `tools/list` stays the full reference.
const SUMMARY_CHARS: usize = 200;

/// `/llms.txt`, built once for `public_url`, with the metric tools when
/// the server takes metrics.
pub(super) fn routes(public_url: &url::Url, metrics: bool) -> Router {
    let page = text(&tool_router(metrics).list_all(), public_url);
    let handler = move || {
        let page = page.clone();
        async move { ([(header::CONTENT_TYPE, "text/plain; charset=utf-8")], page) }
    };
    Router::new().route("/llms.txt", get(handler))
}

/// The page for `tools`, sorted by name within each level.
fn text(tools: &[Tool], public_url: &url::Url) -> String {
    let base = public_url.as_str().trim_end_matches('/');
    let version = env!("CARGO_PKG_VERSION");
    let docs = format!("https://github.com/OwnHaus/davy/blob/v{version}/docs");
    let mut out = vec![format!(
        "# Davy\n\n\
         > A Davy {version} server at {base}. It stores the errors that Sentry SDKs report, \
         traces, logs and uptime checks, and gives an agent read access to all of it over MCP.\n\n\
         ## Connect\n\n\
         - MCP endpoint, streamable HTTP: {base}/mcp\n\
         - Send `Authorization: Bearer TOKEN`. The admin token or an agent token of the \
         person who runs this server works; an agent token has a level, and `tools/list` \
         shows only the tools its level reaches.\n\
         - Start with `connect_project` for an app that is not connected yet, `sql` on \
         `issues` for open issues, then `issue_context` on one of them.\n\n\
         ## Tools\n"
    )];
    for level in Level::ALL {
        let mut rows: Vec<(&str, String)> = tools
            .iter()
            .filter(|t| access::need(&t.name).is_some_and(|n| n.level == level))
            .map(|t| {
                let what = summary(t.description.as_deref().unwrap_or(""));
                let unlock = match access::need(&t.name) {
                    Some(n) if n.destructive => {
                        " Needs a token a person unlocked for destructive changes."
                    }
                    Some(n) if n.publish => " Needs a token a person unlocked for publishing.",
                    _ => "",
                };
                (&*t.name, what + unlock)
            })
            .collect();
        rows.sort_unstable();
        if rows.is_empty() {
            continue;
        }
        out.push(format!("### Level {}\n", level.as_str()));
        out.extend(
            rows.into_iter()
                .map(|(name, what)| format!("- `{name}`: {what}")),
        );
        out.push(String::new());
    }
    out.push(format!(
        "A call above the token's grant is refused, and the refusal names what it needs.\n\n\
         ## Docs\n\n\
         - [Connect a coding agent]({docs}/connect/agents.md): tokens, levels and what each tool is for.\n\
         - [Install]({docs}/install.md): run Davy on a server.\n\
         - [Design]({docs}/design.md): what each part does and why.\n\
         - [Architecture]({docs}/architecture.md): how the binary is built and who may reach which route.\n"
    ));
    out.join("\n")
}

/// The first sentence of a tool's description, cut at [`SUMMARY_CHARS`].
fn summary(description: &str) -> String {
    let first = description
        .split_once(". ")
        .map_or(description, |(first, _)| first)
        .trim_end_matches('.');
    if first.chars().count() <= SUMMARY_CHARS {
        return format!("{first}.");
    }
    let cut: String = first.chars().take(SUMMARY_CHARS).collect();
    let cut = cut.rsplit_once(' ').map_or(cut.as_str(), |(head, _)| head);
    format!("{cut}...")
}

#[cfg(test)]
#[path = "mcp_llms_tests.rs"]
mod tests;
