//! `davy status`: public status pages, written from the host. Like `davy
//! monitor`, it writes the database from its own process beside a running
//! server, each change in one transaction with its ledger row. The hidden
//! `--unstable-status` turns it on until the page is finished.

mod print;
mod publish;

use super::{
    MAX_DESCRIPTION, MAX_NAME, MAX_TITLE, Slug, StatusHost, Text,
    store::{self, ComponentEdit, NewComponent, NewPage, PageEdit, Refused},
};
use crate::{install::Settings, ledger::Who, time};
use anyhow::{Result, anyhow};
use clap::{ArgGroup, Args, Subcommand};
use rusqlite::Connection;
use std::{
    io::{BufRead, Write},
    path::{Path, PathBuf},
};
use url::Url;

/// `davy status`.
#[derive(Args)]
pub struct Status {
    /// Turns on `davy status`, which is not finished.
    #[arg(long, global = true, hide = true)]
    unstable_status: bool,
    #[command(subcommand)]
    command: Sub,
}

#[derive(Subcommand)]
enum Sub {
    /// The pages, each served on a host of its own or under the public URL
    /// at /status/SLUG.
    Page {
        #[command(subcommand)]
        command: PageCommand,
    },
    /// The components of a page, each showing the state of one monitor.
    Component {
        #[command(subcommand)]
        command: ComponentCommand,
    },
    /// Opens an incident. Shows the preview and asks before it publishes.
    Incident(publish::Incident),
    /// Adds an update to a published incident or maintenance. Shows the
    /// preview and asks before it publishes.
    Update(publish::Update),
    /// Plans a maintenance. Shows the preview and asks before it publishes.
    Maintenance(publish::Maintenance),
    /// Lists the drafts with their preview, author and digest.
    Drafts {
        /// Only the drafts of this page's slug.
        page: Option<String>,
        #[arg(long)]
        data: PathBuf,
        #[arg(long)]
        json: bool,
    },
    /// Shows a draft's preview, asks, and publishes what it showed.
    Publish(publish::Publish),
    /// Deletes a draft. Nothing published changes.
    Discard {
        /// The ID that `davy status drafts` prints.
        draft: i64,
        #[arg(long)]
        data: PathBuf,
    },
    /// Prints a page's state and components as the public sees them now.
    /// With --json, what its status.json serves.
    Show {
        /// The page's slug.
        page: String,
        #[arg(long)]
        data: PathBuf,
        #[arg(long)]
        json: bool,
    },
}

#[derive(Subcommand)]
enum PageCommand {
    /// Adds a page.
    Add {
        /// Lowercase letters, digits and -, such as `acme`.
        slug: String,
        /// What the public reads as the page's title.
        #[arg(long)]
        title: String,
        /// A host name the page answers on, such as status.acme.com, never
        /// the host of the public URL. Without it the page is served under
        /// the public URL at /status/SLUG.
        #[arg(long)]
        host: Option<String>,
        #[arg(long)]
        data: PathBuf,
    },
    /// Changes a page's title or host. Only the given flags change.
    Edit(PageEditArgs),
    /// Removes a page with its components, notices and drafts.
    Remove {
        /// The page's slug.
        slug: String,
        #[arg(long)]
        data: PathBuf,
    },
    /// Lists the pages.
    List {
        #[arg(long)]
        data: PathBuf,
        #[arg(long)]
        json: bool,
    },
}

#[derive(Args)]
#[command(group(ArgGroup::new("change").required(true).multiple(true).args(["title", "host", "no_host"])))]
struct PageEditArgs {
    /// The page's slug.
    slug: String,
    /// What the public reads as the page's title.
    #[arg(long)]
    title: Option<String>,
    /// A host name the page answers on, as page add --host.
    #[arg(long, conflicts_with = "no_host")]
    host: Option<String>,
    /// Serve the page under the public URL again.
    #[arg(long)]
    no_host: bool,
    #[arg(long)]
    data: PathBuf,
}

#[derive(Subcommand)]
enum ComponentCommand {
    /// Adds a monitor to a page as a component. Prints its ID.
    Add {
        /// The page's slug.
        page: String,
        /// The ID that `davy monitor list` prints.
        monitor: i64,
        /// What the public reads, such as `API`. Never the monitor's name.
        #[arg(long)]
        name: String,
        /// A heading the component shows under, such as `Core`.
        #[arg(long)]
        group: Option<String>,
        /// A line the public reads below the name.
        #[arg(long)]
        description: Option<String>,
        /// Where it shows on the page, lowest first. Default: last.
        #[arg(long)]
        position: Option<i64>,
        /// Show the monitor's last 90 days. Without it the bars start
        /// today, so the public sees no day from before the page named it.
        #[arg(long)]
        with_history: bool,
        #[arg(long)]
        data: PathBuf,
    },
    /// Changes a component in place. Only the given flags change.
    Edit(ComponentEditArgs),
    /// Removes a component from its page.
    Remove {
        /// The ID that `davy status show` prints.
        id: i64,
        #[arg(long)]
        data: PathBuf,
    },
}

#[derive(Args)]
#[command(group(ArgGroup::new("change").required(true).multiple(true).args([
    "name", "group", "no_group", "description", "no_description", "position",
])))]
struct ComponentEditArgs {
    /// The ID that `davy status show` prints.
    id: i64,
    /// What the public reads, as component add --name.
    #[arg(long)]
    name: Option<String>,
    /// A heading the component shows under.
    #[arg(long, conflicts_with = "no_group")]
    group: Option<String>,
    /// Show the component under no heading.
    #[arg(long)]
    no_group: bool,
    /// A line the public reads below the name.
    #[arg(long, conflicts_with = "no_description")]
    description: Option<String>,
    /// Drop the line below the name.
    #[arg(long)]
    no_description: bool,
    /// Where it shows on the page, lowest first.
    #[arg(long)]
    position: Option<i64>,
    #[arg(long)]
    data: PathBuf,
}

/// Runs `args` with the terminal on stdin, if there is one, to ask on.
pub fn main(out: &mut impl Write, args: Status) -> Result<()> {
    let stdin = std::io::stdin();
    let mut terminal = std::io::IsTerminal::is_terminal(&stdin).then(|| stdin.lock());
    let answer = terminal.as_mut().map(|t| t as &mut dyn BufRead);
    run(out, &mut std::io::stderr(), answer, args, time::now_ms())
}

/// Runs `args` at `now`. A publishing command asks on `answer`, and
/// without one, there being no terminal, refuses unless `--yes`.
pub fn run(
    out: &mut impl Write,
    err: &mut impl Write,
    answer: Option<&mut dyn BufRead>,
    args: Status,
    now: i64,
) -> Result<()> {
    anyhow::ensure!(
        args.unstable_status,
        "davy status is not finished, so it is off in this release"
    );
    match args.command {
        Sub::Page { command } => page(out, command, now),
        Sub::Component { command } => component(out, command, now),
        Sub::Incident(a) => publish::incident(out, err, answer, a, now),
        Sub::Update(a) => publish::update(out, err, answer, &a, now),
        Sub::Maintenance(a) => publish::maintenance(out, err, answer, &a, now),
        Sub::Drafts { page, data, json } => {
            print::drafts(out, &crate::store::open(&data)?, page.as_deref(), json)
        }
        Sub::Publish(a) => publish::publish(out, err, answer, a, now),
        Sub::Discard { draft, data } => publish::discard(out, &data, draft, now),
        Sub::Show { page, data, json } => print::show(out, &data, &page, json, now),
    }
}

/// A refusal as an error.
fn refused<T>(r: Refused<T>) -> Result<T> {
    r.map_err(|why| anyhow!(why))
}

/// Runs `change` by the CLI at `now` with its ledger row, and errs with
/// the refusal when it refuses.
fn write<T>(
    c: &Connection,
    now: i64,
    action: &str,
    what: crate::ledger::What,
    change: impl FnOnce(&Connection) -> Result<Refused<T>>,
) -> Result<T> {
    refused(store::recorded(c, &Who::Cli, now, action, what, change)?)
}

/// Text of a flag, refused with the flag's name.
fn text<const N: usize>(flag: &str, s: &str) -> Result<Text<N>> {
    Text::parse(s).map_err(|why| anyhow!("--{flag}: {why}"))
}

fn slug(s: &str) -> Result<Slug> {
    refused(Slug::parse(s))
}

/// The public URL that `davy setup` stored in `data`. A page's links and
/// feed id start from it, and a page's host is never its host.
fn public_url(data: &Path) -> Result<Url> {
    Settings::load(data)?.public_url()
}

fn public_host(url: &Url) -> &str {
    url.host_str().unwrap_or_default()
}

fn host(s: &str, public: &Url) -> Result<StatusHost> {
    StatusHost::parse(s, public_host(public)).map_err(|why| anyhow!("--host: {why}"))
}

fn page(out: &mut impl Write, command: PageCommand, now: i64) -> Result<()> {
    match command {
        PageCommand::Add {
            slug: s,
            title,
            host: h,
            data,
        } => {
            let public = public_url(&data)?;
            let p = NewPage {
                slug: slug(&s)?,
                title: text::<MAX_TITLE>("title", &title)?,
                host: h.map(|h| host(&h, &public)).transpose()?,
            };
            let c = crate::store::open(&data)?;
            let what = store::about_page(&p.slug, "added the page");
            let id = write(&c, now, "status_page_add", what, |c| {
                store::add_page(c, now, public_host(&public), &p)
            })?;
            let host = p.host.as_ref().map(StatusHost::as_str);
            let base = super::json::base(host, p.slug.as_str(), Some(&public))
                .map_err(|why| anyhow!(why))?;
            // A host's page is its root; a page under the public URL has no
            // trailing slash.
            let url = if host.is_some() {
                format!("{base}/")
            } else {
                base
            };
            writeln!(
                out,
                "status page {} added, id {id}, at {url}",
                p.slug.as_str()
            )?;
        }
        PageCommand::Edit(a) => edit_page(out, a, now)?,
        PageCommand::Remove { slug: s, data } => {
            let s = slug(&s)?;
            let c = crate::store::open(&data)?;
            let what = store::about_page(&s, "removed the page");
            write(&c, now, "status_page_remove", what, |c| {
                store::remove_page(c, &s)
            })?;
            writeln!(out, "status page {} removed", s.as_str())?;
        }
        PageCommand::List { data, json } => print::pages(out, &crate::store::open(&data)?, json)?,
    }
    Ok(())
}

fn edit_page(out: &mut impl Write, a: PageEditArgs, now: i64) -> Result<()> {
    let s = slug(&a.slug)?;
    let host = match (a.host, a.no_host) {
        (Some(h), _) => Some(Some(host(&h, &public_url(&a.data)?)?)),
        (None, true) => Some(None),
        (None, false) => None,
    };
    let e = PageEdit {
        title: a
            .title
            .map(|t| text::<MAX_TITLE>("title", &t))
            .transpose()?,
        host,
    };
    let c = crate::store::open(&a.data)?;
    let what = store::about_page(&s, "changed the page");
    write(&c, now, "status_page_edit", what, |c| {
        store::edit_page(c, now, &s, &e)
    })?;
    writeln!(out, "status page {} changed", s.as_str())?;
    Ok(())
}

fn component(out: &mut impl Write, command: ComponentCommand, now: i64) -> Result<()> {
    match command {
        ComponentCommand::Add {
            page,
            monitor,
            name,
            group,
            description,
            position,
            with_history,
            data,
        } => {
            let n = NewComponent {
                page: slug(&page)?,
                monitor,
                name: text::<MAX_NAME>("name", &name)?,
                group: group.map(|g| text::<MAX_NAME>("group", &g)).transpose()?,
                description: description
                    .map(|d| text::<MAX_DESCRIPTION>("description", &d))
                    .transpose()?,
                position,
                with_history,
            };
            let c = crate::store::open(&data)?;
            let summary = format!("added monitor {monitor} as {}", store::quoted(&name));
            let what = store::about_page(&n.page, &summary);
            let id = write(&c, now, "status_component_add", what, |c| {
                store::add_component(c, now, &n)
            })?;
            writeln!(out, "component {id} added to status page {page}")?;
        }
        ComponentCommand::Edit(a) => edit_component(out, a, now)?,
        ComponentCommand::Remove { id, data } => {
            let c = crate::store::open(&data)?;
            let what = store::about("component", id, "removed the component");
            write(&c, now, "status_component_remove", what, |c| {
                store::remove_component(c, now, id)
            })?;
            writeln!(out, "component {id} removed")?;
        }
    }
    Ok(())
}

fn edit_component(out: &mut impl Write, a: ComponentEditArgs, now: i64) -> Result<()> {
    // `--no-group` clears the group, `--group G` sets it, neither keeps it.
    let either =
        |given: Option<String>, none: bool| if none { Some(None) } else { given.map(Some) };
    let group = either(a.group, a.no_group);
    let description = either(a.description, a.no_description);
    let e = ComponentEdit {
        name: a.name.map(|n| text::<MAX_NAME>("name", &n)).transpose()?,
        group: group
            .map(|g| g.map(|g| text::<MAX_NAME>("group", &g)).transpose())
            .transpose()?,
        description: description
            .map(|d| {
                d.map(|d| text::<MAX_DESCRIPTION>("description", &d))
                    .transpose()
            })
            .transpose()?,
        position: a.position,
    };
    let c = crate::store::open(&a.data)?;
    let what = store::about("component", a.id, "changed the component");
    write(&c, now, "status_component_edit", what, |c| {
        store::edit_component(c, now, a.id, &e)
    })?;
    writeln!(out, "component {} changed", a.id)?;
    Ok(())
}

#[cfg(test)]
#[path = "cli_tests.rs"]
mod tests;
