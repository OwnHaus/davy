//! The rebuilds of the status cache: one query reads the fingerprint of
//! every page, and a page is built again when its fingerprint changed
//! or, in the pass each minute, when its view did.

use super::{Index, Published, Rendered, Served, Slot};
use crate::status::{MAX_NOTICES, Page, StatusHost, json, rollup::Folds, store, view};
use anyhow::{Context as _, Result};
use rusqlite::{Connection, params};
use std::{
    collections::{HashMap, HashSet, hash_map::Entry},
    sync::Arc,
};
use url::Url;

/// How long a page whose rebuilds fail is still served, in milliseconds:
/// the hour of `stale-if-error` the responses give, so a page that stops
/// being rebuilt answers 503 from then on rather than serve a state that
/// may be long gone as current.
pub const STALE_MS: i64 = 3_600_000;

/// What the task knows of each page between passes, with the connection
/// it reads through.
pub struct Book {
    db: Connection,
    pages: HashMap<i64, Kept>,
    /// The folds of today and yesterday, fed at the start of each pass.
    folds: Folds,
    /// The pages whose host is the public URL's, each warned of once.
    warned: HashSet<i64>,
}

struct Kept {
    /// The fingerprint of the last good build, `None` before one or after
    /// a failure, so the next pass builds the page again.
    mark: Option<blake3::Hash>,
    slug: String,
    host: Option<String>,
    slot: Arc<Slot>,
    /// When a pass last found what the slot serves current.
    good_at: i64,
}

impl Kept {
    /// Empties the slot once the page has gone [`STALE_MS`] without a
    /// good pass at `now`.
    fn expire(&mut self, now: i64) {
        if now.saturating_sub(self.good_at) > STALE_MS {
            self.slot.set(None);
            self.mark = None;
        }
    }
}

/// A page's fingerprint, read with its slug and host, so a page whose
/// build fails is still known by both.
struct Mark {
    hash: blake3::Hash,
    slug: String,
    host: Option<String>,
}

impl Book {
    pub fn new(db: Connection) -> Self {
        Self {
            db,
            pages: HashMap::new(),
            folds: Folds::default(),
            warned: HashSet::new(),
        }
    }

    /// Rebuilds each page whose fingerprint changed, or with `minute`
    /// each page whose view changed, at `now`, and drops the pages that
    /// are gone. Gives the new index when a page came, went or moved,
    /// and the first page's failure after trying every page. A page whose
    /// build fails keeps its slug and host in the index, so its host
    /// reaches nothing else, and stops being served after [`STALE_MS`].
    pub fn pass(&mut self, public: &Url, now: i64, minute: bool) -> (Option<Index>, Result<()>) {
        // One read transaction, so the fingerprint and every view read
        // one state of the store.
        let read = self.db.unchecked_transaction().map_err(anyhow::Error::from);
        let folds = &mut self.folds;
        let (tx, marks) = match read.and_then(|tx| {
            folds.feed(&tx, now)?;
            marks(&tx).map(|m| (tx, m))
        }) {
            Ok(read) => read,
            Err(e) => {
                self.pages.values_mut().for_each(|k| k.expire(now));
                return (None, Err(e));
            }
        };
        let (all, mut failed) = match store::pages(&tx) {
            Ok(all) => (all, None),
            Err(e) => (Vec::new(), Some(e)),
        };
        let before = self.pages.len();
        self.pages.retain(|id, _| marks.contains_key(id));
        let mut moved = self.pages.len() != before;
        let mut p = Pass {
            c: &tx,
            folds: &mut self.folds,
            public,
            now,
            minute,
        };
        for (id, mark) in &marks {
            let old = self.pages.remove(id);
            let was = old.as_ref().map(|k| (k.slug.clone(), k.host.clone()));
            let page = all.iter().find(|p| p.id == *id);
            let (kept, e) = turn(&mut p, mark, page, old);
            moved |= was.is_none_or(|(slug, host)| slug != kept.slug || host != kept.host);
            if let Some(e) = e {
                failed.get_or_insert(e.context(format!("page {}", kept.slug)));
            }
            self.pages.insert(*id, kept);
        }
        drop(tx);
        let index = moved.then(|| self.index(public));
        (index, failed.map_or(Ok(()), Err))
    }

    /// How many check rows the folds have read.
    pub fn check_rows(&self) -> u64 {
        self.folds.rows()
    }

    /// The pages by slug and by host. A page whose host is the public
    /// URL's is served under `/status/{slug}` only, as that host is the
    /// web UI's, with a warning once.
    fn index(&mut self, public: &Url) -> Index {
        let public_host = crate::http::public_host(public).unwrap_or_default();
        let mut index = Index::default();
        for (id, k) in &self.pages {
            index.slugs.insert(k.slug.clone(), Arc::clone(&k.slot));
            match &k.host {
                Some(host) if host.eq_ignore_ascii_case(&public_host) => {
                    if self.warned.insert(*id) {
                        crate::self_report::warn(
                            "status pages",
                            format_args!(
                                "page {} names {host}, the host of the public URL, so it is \
                                 served at /status/{} only: give it another host with davy \
                                 status page edit --host",
                                k.slug, k.slug
                            ),
                        );
                    }
                }
                Some(host) => {
                    index
                        .hosts
                        .insert(host.to_ascii_lowercase(), Arc::clone(&k.slot));
                    self.warned.remove(id);
                }
                None => {
                    self.warned.remove(id);
                }
            }
        }
        index
    }
}

/// What every page of a pass reads through.
struct Pass<'a> {
    c: &'a Connection,
    folds: &'a mut Folds,
    public: &'a Url,
    now: i64,
    minute: bool,
}

/// The page of `mark` after pass `p`, from `old`, what the last pass
/// left, with the failure of its build. `page` is `None` when the pages
/// could not be read.
fn turn(
    p: &mut Pass<'_>,
    mark: &Mark,
    page: Option<&Page>,
    old: Option<Kept>,
) -> (Kept, Option<anyhow::Error>) {
    let now = p.now;
    let mut k = old.unwrap_or_else(|| Kept {
        mark: None,
        slug: String::new(),
        host: None,
        slot: Arc::default(),
        good_at: now,
    });
    k.slug.clone_from(&mark.slug);
    k.host.clone_from(&mark.host);
    let marked = k.mark == Some(mark.hash);
    if marked && !p.minute {
        k.good_at = now;
        return (k, None);
    }
    let built = page
        .context("the page could not be read")
        .and_then(|page| build(p, page, marked, k.slot.get().as_ref()));
    match built {
        Ok(served) => {
            if let Some(served) = served {
                k.slot.set(Some(served));
            }
            k.mark = Some(mark.hash);
            k.good_at = now;
            (k, None)
        }
        Err(e) => {
            k.mark = None;
            k.expire(now);
            (k, Some(e))
        }
    }
}

/// Page `page` built again in pass `p`, or `None` when its view did not
/// change since `was` and it is `marked`, its fingerprint unchanged. Its
/// bodies are rendered again only when its view changed, and its notice
/// ids read again only when its fingerprint did.
fn build(
    p: &mut Pass<'_>,
    page: &Page,
    marked: bool,
    was: Option<&Arc<Served>>,
) -> Result<Option<Arc<Served>>> {
    let view = view::view_with(p.c, page.id, p.now, p.folds)?.context("the page is gone")?;
    let same = was.is_some_and(|s| *s.view == view);
    if same && marked {
        return Ok(None);
    }
    let host = page.host.as_ref().map(StatusHost::as_str);
    let base = json::base(host, page.slug.as_str(), Some(p.public)).map_err(anyhow::Error::msg)?;
    let rendered = match was {
        Some(s) if same => Arc::clone(&s.rendered),
        _ => Arc::new(Rendered::build(&view, &base)?),
    };
    let notices = match was {
        Some(s) if marked => s.notices.clone(),
        _ => published(p.c, page.id)?,
    };
    Ok(Some(Arc::new(Served {
        id: page.id,
        version: page.version,
        shown: shown(&view, &base),
        rendered,
        view: Arc::new(view),
        base: Arc::new(base),
        notices,
    })))
}

/// A hash of what a notice page of `view` at `base` shows of its page:
/// the title, the URL, and the ids and names of the components.
fn shown(view: &view::View, base: &json::Base) -> u64 {
    let mut h = blake3::Hasher::new();
    for part in [&view.title, &base.url] {
        h.update(part.as_bytes());
        h.update(&[0]);
    }
    h.update(&[u8::from(base.root)]);
    for c in &view.components {
        h.update(&c.id.to_le_bytes());
        h.update(c.name.as_bytes());
        h.update(&[0]);
    }
    let bytes = h.finalize();
    let mut first = [0; 8];
    first.copy_from_slice(&bytes.as_bytes()[..8]);
    u64::from_le_bytes(first)
}

/// Each page's fingerprint, with its slug and host: its `version`, which
/// every write to the status tables bumps, its `changed_at`, which a
/// project or monitor marked for removal moves without a bump, and the
/// ids of its components with the states of their monitors. A removal
/// that takes components with it changes the ids without a bump.
fn marks(c: &Connection) -> Result<HashMap<i64, Mark>> {
    let mut q = c.prepare(
        "SELECT p.id, p.version, p.changed_at, p.slug, p.host, sc.id, m.state
         FROM status_pages p
         LEFT JOIN status_components sc ON sc.page_id=p.id
         LEFT JOIN monitors m ON m.id=sc.monitor_id ORDER BY p.id, sc.id",
    )?;
    let mut rows = q.query([])?;
    let mut pages: HashMap<i64, (blake3::Hasher, String, Option<String>)> = HashMap::new();
    while let Some(r) = rows.next()? {
        let page: i64 = r.get(0)?;
        let (h, _, _) = match pages.entry(page) {
            Entry::Occupied(e) => e.into_mut(),
            Entry::Vacant(e) => {
                let mut h = blake3::Hasher::new();
                h.update(&r.get::<_, i64>(1)?.to_le_bytes());
                h.update(&r.get::<_, i64>(2)?.to_le_bytes());
                e.insert((h, r.get(3)?, r.get(4)?))
            }
        };
        if let Some(component) = r.get::<_, Option<i64>>(5)? {
            h.update(&component.to_le_bytes());
            h.update(
                r.get::<_, Option<String>>(6)?
                    .unwrap_or_default()
                    .as_bytes(),
            );
            h.update(&[0]);
        }
    }
    Ok(pages
        .into_iter()
        .map(|(id, (h, slug, host))| {
            let hash = h.finalize();
            (id, Mark { hash, slug, host })
        })
        .collect())
}

/// The newest [`MAX_NOTICES`] published notices of page `page`, each with
/// its window while it is maintenance and when its newest update was
/// published. A publish moves that time up for its notice alone, and a
/// draft moves nothing, so a draft keeps every notice page kept.
fn published(c: &Connection, page: i64) -> Result<HashMap<i64, Published>> {
    let mut q = c.prepare(
        "SELECT id, kind='maintenance', starts_at, ends_at,
         (SELECT max(u.published_at) FROM status_updates u WHERE u.notice_id=n.id)
         FROM status_notices n
         WHERE page_id=?1 AND published_at IS NOT NULL ORDER BY id DESC LIMIT ?2",
    )?;
    let rows = q.query_map(params![page, MAX_NOTICES], |r| {
        let window = r.get::<_, bool>(1)?.then_some((r.get(2)?, r.get(3)?));
        Ok((
            r.get(0)?,
            (window, r.get::<_, Option<i64>>(4)?.unwrap_or(0)),
        ))
    })?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}
