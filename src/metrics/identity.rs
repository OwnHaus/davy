//! The identity rule: attribute values that look like an identity are
//! replaced before they become part of a series key, whatever the
//! project's scrubbing policy says, as each such value would be a series
//! of its own. See "Values that look like an identity" under "Series" in
//! docs/design.md.

use super::limits::MAX_VALUE;
use regex::{Captures, Regex};
use std::{borrow::Cow, sync::LazyLock};

/// What an email address becomes.
pub const EMAIL: &str = "<email>";
/// What a UUID becomes.
pub const UUID: &str = "<uuid>";
/// What a run of 16 or more hex digits with at least one digit becomes.
pub const HEX: &str = "<hex>";
/// What a run of 6 or more decimal digits becomes.
pub const NUMBER: &str = "<number>";

/// Keys whose values are kept as sent: a release is often a commit hash
/// or a build number, and replacing it would fold every release into one
/// series; a virtual machine's `host.name`, such as `i-0a1b2c3d4e5f67890`
/// or `db-123456.internal`, would fold every machine into one.
pub const EXEMPT: [&str; 4] = ["release", "environment", "service.version", "host.name"];

/// The bytes of a value read for masking: 16 times the limit a value is
/// cut to, so masking costs the same for a value of 4 KiB and of 1 GiB.
pub const WINDOW: usize = 16 * MAX_VALUE;

/// The local part of a repository address, as in `git@host:org/repo`,
/// the one address kept as sent.
const REPOSITORY: &str = "git";

const HEX_RUN: usize = 16;

fn regex(pattern: &str) -> Regex {
    match Regex::new(pattern) {
        Ok(r) => r,
        Err(e) => unreachable!("a fixed pattern compiles: {e}"),
    }
}

/// The local part takes the usual characters and any letter or digit,
/// but `/` and `=`, which in a path or a query end the text before it.
/// The domain is labels of any letter or digit, `exämple.com` as much as
/// `example.com`, or an address literal in brackets, `[127.0.0.1]`.
static EMAIL_PATTERN: LazyLock<Regex> = LazyLock::new(|| {
    regex(concat!(
        r"[a-zA-Z0-9.!#$%&'*+?^_`{|}~\p{L}\p{M}\p{N}-]+@",
        r"(?:[\p{L}\p{M}\p{N}-]+(?:\.[\p{L}\p{M}\p{N}-]+)+|\[[0-9A-Za-z.:]+\])",
    ))
});
static UUID_PATTERN: LazyLock<Regex> = LazyLock::new(|| {
    regex(r"[0-9A-Fa-f]{8}-[0-9A-Fa-f]{4}-[0-9A-Fa-f]{4}-[0-9A-Fa-f]{4}-[0-9A-Fa-f]{12}")
});
static HEX_PATTERN: LazyLock<Regex> = LazyLock::new(|| regex(r"[0-9A-Fa-f]{6,}"));
static DIGITS_PATTERN: LazyLock<Regex> = LazyLock::new(|| regex(r"[0-9]{6,}"));

/// Whether the values of `key` are kept as sent.
pub fn exempt(key: &str) -> bool {
    EXEMPT.contains(&key)
}

/// `text` with every email address, UUID, run of 16 or more hex digits
/// holding a digit, and run of 6 or more decimal digits replaced by its
/// marker. A status code, a port or a route template is shorter and
/// stays, and so does an address whose local part is `git`, as in
/// `git@host:org/repo`. Each pass reads the text once: the patterns, and
/// each address's local part once more for `git`, so masking takes time
/// linear in `text`. A value is bounded by [`window`] before it.
pub fn mask(text: &str) -> Cow<'_, str> {
    let text = emails(text).0;
    let text = replace(text, &UUID_PATTERN, |_| UUID.to_owned());
    replace(text, &HEX_PATTERN, |c| run(&c[0]))
}

/// The part of `text` [`mask`] reads before a value is cut to
/// [`MAX_VALUE`] bytes: all of a text up to [`WINDOW`] bytes, and of a
/// longer one its first [`WINDOW`] bytes on a character boundary, cut
/// back to the last whitespace in them when that lies past
/// [`MAX_VALUE`], as no address, UUID or run holds a space. So no marker
/// is split at the cut unless one token runs across it, and the series
/// key drops such a token before it ends the value in the ellipsis.
pub fn window(text: &str) -> &str {
    if text.len() <= WINDOW {
        return text;
    }
    let head = &text[..text.floor_char_boundary(WINDOW)];
    match head.rfind(char::is_whitespace) {
        Some(space) if space >= MAX_VALUE => &head[..space],
        _ => head,
    }
}

/// `text` with every email address replaced but one whose local part is
/// [`REPOSITORY`], and the bytes read past the pattern's own pass, which
/// are at most the text's.
fn emails(text: &str) -> (Cow<'_, str>, usize) {
    let mut out = String::new();
    let mut done = 0;
    let mut read = 0;
    for m in EMAIL_PATTERN.find_iter(text) {
        let local = m.as_str().split_once('@').map_or("", |(local, _)| local);
        read += local.len() + 1;
        if local == REPOSITORY {
            continue;
        }
        out.push_str(&text[done..m.start()]);
        out.push_str(EMAIL);
        done = m.end();
    }
    if done == 0 {
        return (Cow::Borrowed(text), read);
    }
    out.push_str(&text[done..]);
    (Cow::Owned(out), read)
}

/// A run of at least 6 hex digits: all decimal is a number, 16 or more
/// with a digit a hex id, and otherwise only its long digit runs go.
fn run(run: &str) -> String {
    let digits = run.bytes().filter(u8::is_ascii_digit).count();
    if digits == run.len() {
        NUMBER.to_owned()
    } else if run.len() >= HEX_RUN && digits > 0 {
        HEX.to_owned()
    } else {
        DIGITS_PATTERN.replace_all(run, NUMBER).into_owned()
    }
}

fn replace<'t>(
    text: Cow<'t, str>,
    pattern: &Regex,
    with: impl Fn(&Captures<'_>) -> String,
) -> Cow<'t, str> {
    if !pattern.is_match(&text) {
        return text;
    }
    Cow::Owned(pattern.replace_all(&text, with).into_owned())
}

#[cfg(test)]
#[path = "identity_tests.rs"]
mod tests;
