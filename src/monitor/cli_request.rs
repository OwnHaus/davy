//! The flags of `davy monitor add` and `edit` for what an HTTP check
//! sends, and the files and standard input that `@FILE` and `@-` read.
//! Behind `--unstable-uptime` until "More kinds of uptime checks" in
//! `docs/design.md` is done.

use super::http::{
    Body, Headers, MAX_HEADER_BYTES, MAX_HEADER_VALUE, MAX_REQUEST_BODY, Method, Statuses,
};
use anyhow::{Result, anyhow, ensure};
use base64::Engine as _;
use std::io::Read;

/// Bytes of a headers file, room for the 8 KiB of headers with their
/// separators, line ends and the blank lines that are skipped.
const MAX_HEADER_FILE: usize = 2 * MAX_HEADER_BYTES;

/// The flags add and edit share. A value that starts with `@` always
/// names a file, and `@-` standard input. They stay hidden until step 17
/// of "More kinds of uptime checks" opens them.
#[derive(clap::Args)]
pub(super) struct RequestFlags {
    /// GET, the default, HEAD, POST, PUT, PATCH, DELETE or OPTIONS.
    #[arg(long, hide = true, value_parser = Method::parse)]
    pub method: Option<Method>,
    /// `Name: value`, repeated, or @FILE with one header per line, or @-
    /// for standard input. A leading @ always reads a file. On an edit it
    /// replaces every stored header. An argument shows in ps and in shell
    /// history, so give a secret as @FILE or @-.
    #[arg(long, hide = true, allow_hyphen_values = true)]
    pub header: Vec<String>,
    /// USER:PASSWORD, or @FILE or @-, sent as an Authorization header. On
    /// an edit it replaces every stored header. An argument shows in ps and
    /// in shell history, so prefer @FILE or @-.
    #[arg(
        long,
        hide = true,
        allow_hyphen_values = true,
        conflicts_with = "bearer"
    )]
    pub basic_auth: Option<String>,
    /// A token, or @FILE or @-, sent as `Authorization: Bearer TOKEN`. On
    /// an edit it replaces every stored header. An argument shows in ps and
    /// in shell history, so prefer @FILE or @-.
    #[arg(long, hide = true, allow_hyphen_values = true)]
    pub bearer: Option<String>,
    /// Up to 16 KiB to send, or @FILE or @-. Needs a Content-Type header
    /// and a POST, PUT, PATCH or DELETE. A leading @ always reads a file.
    /// An argument shows in ps and in shell history, so prefer @FILE or @-.
    #[arg(long, hide = true, allow_hyphen_values = true)]
    pub body: Option<String>,
    /// Up only on these statuses, such as `200-299,301`. Default below 400.
    #[arg(long, hide = true, value_parser = Statuses::parse)]
    pub expect_status: Option<Statuses>,
    /// Judge the first answer, without following a redirect.
    #[arg(long, hide = true)]
    pub no_redirects: bool,
}

impl RequestFlags {
    /// The first of these flags given, for the refusal without
    /// `--unstable-uptime`.
    pub fn given(&self) -> Option<&'static str> {
        [
            (self.method.is_some(), "--method"),
            (!self.header.is_empty(), "--header"),
            (self.basic_auth.is_some(), "--basic-auth"),
            (self.bearer.is_some(), "--bearer"),
            (self.body.is_some(), "--body"),
            (self.expect_status.is_some(), "--expect-status"),
            (self.no_redirects, "--no-redirects"),
        ]
        .into_iter()
        .find_map(|(given, flag)| given.then_some(flag))
    }

    /// True when a header flag is given, so the stored list is replaced.
    pub fn sets_headers(&self) -> bool {
        !self.header.is_empty() || self.basic_auth.is_some() || self.bearer.is_some()
    }

    /// Refuses two flags that read `@-`, as standard input holds one value.
    pub fn stdin_once(&self) -> Result<()> {
        let reads = self
            .header
            .iter()
            .chain(&self.basic_auth)
            .chain(&self.bearer)
            .chain(&self.body)
            .filter(|v| *v == "@-")
            .count();
        ensure!(
            reads < 2,
            "only one of --header, --basic-auth, --bearer and --body can read @-"
        );
        Ok(())
    }

    /// The headers given, with the auth flags as an `Authorization`
    /// header, or None when no header flag is given. A header source that
    /// yields no header is refused, as an edit would clear the list with
    /// it. An error names a header and never holds its value. `edit` says
    /// which flag sends no header.
    pub fn headers(&self, stdin: &mut dyn Read, edit: bool) -> Result<Option<Headers>> {
        if !self.sets_headers() {
            return Ok(None);
        }
        let mut lines = Vec::new();
        for value in &self.header {
            if value.starts_with('@') {
                let file = text("--header", value, MAX_HEADER_FILE, 0, stdin)?;
                let before = lines.len();
                lines.extend(file_lines(value, &file)?);
                let none = if edit {
                    "Give --no-headers to send none"
                } else {
                    "Leave --header out to send none"
                };
                ensure!(
                    lines.len() > before,
                    "--header {value} holds no header. {none}"
                );
            } else {
                lines.push(value.clone());
            }
        }
        if let Some(value) = &self.basic_auth {
            let login = secret("--basic-auth", value, stdin)?;
            ensure!(
                !login.chars().any(char::is_control),
                "--basic-auth holds a line break or another control character"
            );
            ensure!(login.contains(':'), "--basic-auth is USER:PASSWORD");
            let encoded = base64::engine::general_purpose::STANDARD.encode(login);
            lines.push(format!("Authorization: Basic {encoded}"));
        }
        if let Some(value) = &self.bearer {
            let token = secret("--bearer", value, stdin)?;
            ensure!(!token.is_empty(), "--bearer needs a token");
            lines.push(format!("Authorization: Bearer {token}"));
        }
        let lines: Vec<&str> = lines.iter().map(String::as_str).collect();
        Headers::parse(&lines).map(Some).map_err(anyhow::Error::msg)
    }

    /// The body given, or None without `--body`.
    pub fn body(&self, stdin: &mut dyn Read) -> Result<Option<Body>> {
        let Some(value) = &self.body else {
            return Ok(None);
        };
        let bytes = bytes("--body", value, MAX_REQUEST_BODY, 0, stdin)?;
        Body::parse(bytes).map(Some).map_err(anyhow::Error::msg)
    }
}

/// The note `add` and `edit` print for a method with effects, which a
/// check repeats every interval and which follows no redirect.
pub(super) fn note(method: Method) -> Option<String> {
    let name = method.as_str();
    (!method.follows_redirects()).then(|| {
        format!(
            "note: a {name} check sends its request again every interval, so its effect repeats. \
             It follows no redirect, so a redirect is down unless --expect-status names its code"
        )
    })
}

/// The headers of a file, one per line. A UTF-8 byte order mark goes, a
/// line loses a trailing CR, so a file saved with CRLF line ends reads as
/// one with LF, and a line of only white space is skipped. An error names
/// the line by its number and never holds what it holds.
fn file_lines(value: &str, file: &str) -> Result<Vec<String>> {
    let file = file.strip_prefix('\u{feff}').unwrap_or(file);
    let mut lines = Vec::new();
    for (i, line) in file.split('\n').enumerate() {
        let line = line.strip_suffix('\r').unwrap_or(line);
        if line.trim().is_empty() {
            continue;
        }
        Headers::parse(&[line]).map_err(|e| anyhow!("--header {value} line {}: {e}", i + 1))?;
        lines.push(line.to_owned());
    }
    Ok(lines)
}

/// A credential given inline or read from a file, without the line end a
/// file has after it, which may take it 2 bytes past a header value.
fn secret(flag: &str, value: &str, stdin: &mut dyn Read) -> Result<String> {
    let s = text(flag, value, MAX_HEADER_VALUE, 2, stdin)?;
    Ok(s.trim_end_matches(['\r', '\n']).to_owned())
}

fn text(
    flag: &str,
    value: &str,
    limit: usize,
    slack: usize,
    stdin: &mut dyn Read,
) -> Result<String> {
    String::from_utf8(bytes(flag, value, limit, slack, stdin)?)
        .map_err(|_holds_the_bytes| anyhow!("{flag} {value} is not UTF-8 text"))
}

/// The bytes of `value`: those of the file after `@`, standard input for
/// `@-`, or the value itself. A file is read up to `limit` bytes and
/// `slack` more for a line end, and the error of a read names the file,
/// never what it holds. Each limit is a whole number of KiB.
fn bytes(
    flag: &str,
    value: &str,
    limit: usize,
    slack: usize,
    stdin: &mut dyn Read,
) -> Result<Vec<u8>> {
    let Some(path) = value.strip_prefix('@') else {
        return Ok(value.as_bytes().to_vec());
    };
    let most = limit + slack;
    let take = u64::try_from(most).unwrap_or(u64::MAX).saturating_add(1);
    let mut bytes = Vec::new();
    let read = if path == "-" {
        stdin.take(take).read_to_end(&mut bytes)
    } else {
        std::fs::File::open(path).and_then(|f| f.take(take).read_to_end(&mut bytes))
    };
    read.map_err(|e| anyhow!("{flag} cannot read {value}: {e}"))?;
    ensure!(
        bytes.len() <= most,
        "{flag} {value} holds more than {} KiB",
        limit / 1024
    );
    Ok(bytes)
}
