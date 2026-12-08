//! The rebuilds of the status cache: one query reads the fingerprint of
//! every page, and a page is built again when its fingerprint changed
//! or, in the pass each minute, when its view did.

use super::{Index, Rendered, Served, Slot, Window};
use crate::status::{MAX_NOTICES, Page, json, store, view};
use anyhow::{Context as _, Result};
use rusqlite::{Connection, params};
use std::{
    collections::{HashMap, HashSet},
    sync::{Arc, RwLock},
};
use url::Url;

/// What the task knows of each page between passes, with the connection
/// it reads through.
pub struct Book {
    db: Connection,
    pages: HashMap<i64, Kept>,
    /// The pages whose host is the public URL's, each warned of once.
    warned: HashSet<i64>,
}

struct Kept {
    mark: blake3::Hash,
    slug: String,
    host: Option<String>,
    slot: Arc<Slot>,
}

impl Book {
    pub fn new(db: Connection) -> Self {
        Self {
            db,
            pages: HashMap::new(),
            warned: HashSet::new(),
        }
    }

    /// Rebuilds each page whose fingerprint changed, or with `minute`
    /// each page whose view changed, at `now`, and drops the pages that
    /// are gone. Gives the new index when a page came, went or moved,
    /// and the first page's failure after trying every page.
    pub fn pass(&mut self, public: &Url, now: i64, minute: bool) -> (Option<Index>, Result<()>) {
        // One read transaction, so the fingerprint and every view read
        // one state of the store.
        let tx = match self.db.unchecked_transaction() {
            Ok(tx) => tx,
            Err(e) => return (None, Err(e.into())),
        };
        let (marks, all) = match marks(&tx).and_then(|m| Ok((m, store::pages(&tx)?))) {
            Ok(read) => read,
            Err(e) => return (None, Err(e)),
        };
        let before = self.pages.len();
        self.pages.retain(|id, _| marks.contains_key(id));
        let mut moved = self.pages.len() != before;
        let mut failed = None;
        for page in &all {
            let Some(&mark) = marks.get(&page.id) else {
                continue;
            };
            let old = self.pages.get(&page.id);
            if !minute && old.is_some_and(|k| k.mark == mark) {
                continue;
            }
            match build(&tx, public, page, mark, now, old) {
                Ok(Some(kept)) => {
                    moved |= old.is_none_or(|k| k.slug != kept.slug || k.host != kept.host);
                    self.pages.insert(page.id, kept);
                }
                Ok(None) => {}
                Err(e) => {
                    failed.get_or_insert(e.context(format!("page {}", page.slug.as_str())));
                }
            }
        }
        drop(tx);
        let index = moved.then(|| self.index(public));
        (index, failed.map_or(Ok(()), Err))
    }

    /// The pages by slug and by host. A page whose host is the public
    /// URL's is served under `/status/{slug}` only, as that host is the
    /// web UI's, with a warning once.
    fn index(&mut self, public: &Url) -> Index {
        let public_host = public
            .host_str()
            .unwrap_or_default()
            .trim_matches(['[', ']']);
        let mut index = Index::default();
        for (id, k) in &self.pages {
            index.slugs.insert(k.slug.clone(), Arc::clone(&k.slot));
            match &k.host {
                Some(host) if host.eq_ignore_ascii_case(public_host) => {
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

/// Page `page` built again at `now`, or `None` when neither its
/// fingerprint nor its view changed since `old`. Its bodies are rendered
/// again only when its view changed, and its notice ids read again only
/// when its fingerprint did.
fn build(
    c: &Connection,
    public: &Url,
    page: &Page,
    mark: blake3::Hash,
    now: i64,
    old: Option<&Kept>,
) -> Result<Option<Kept>> {
    let view = view::view(c, page.id, now)?.context("the page is gone")?;
    let was = old.map(|k| k.slot.get());
    let same = was.as_ref().is_some_and(|s| *s.view == view);
    let marked = old.is_some_and(|k| k.mark == mark);
    if same && marked {
        return Ok(None);
    }
    let host = page.host.as_ref().map(|h| h.as_str().to_owned());
    let base = json::base(host.as_deref(), page.slug.as_str(), Some(public))
        .map_err(anyhow::Error::msg)?;
    let rendered = match &was {
        Some(s) if same => Arc::clone(&s.rendered),
        _ => Arc::new(Rendered::build(&view, &base)?),
    };
    let notices = match &was {
        Some(s) if marked => s.notices.clone(),
        _ => published(c, page.id)?,
    };
    let served = Arc::new(Served {
        id: page.id,
        version: page.version,
        rendered,
        view: Arc::new(view),
        base: Arc::new(base),
        notices,
    });
    let slot = match old {
        Some(k) => {
            k.slot.set(served);
            Arc::clone(&k.slot)
        }
        None => Arc::new(Slot(RwLock::new(served))),
    };
    Ok(Some(Kept {
        mark,
        slug: page.slug.as_str().to_owned(),
        host,
        slot,
    }))
}

/// Each page's fingerprint: its `version`, which every write to the
/// status tables bumps, and the ids of its components with the states of
/// their monitors. A removal that takes components with it changes the
/// ids without a bump.
fn marks(c: &Connection) -> Result<HashMap<i64, blake3::Hash>> {
    let mut q = c.prepare(
        "SELECT p.id, p.version, sc.id, m.state FROM status_pages p
         LEFT JOIN status_components sc ON sc.page_id=p.id
         LEFT JOIN monitors m ON m.id=sc.monitor_id ORDER BY p.id, sc.id",
    )?;
    let mut rows = q.query([])?;
    let mut hashers: HashMap<i64, blake3::Hasher> = HashMap::new();
    while let Some(r) = rows.next()? {
        let page: i64 = r.get(0)?;
        let version: i64 = r.get(1)?;
        let h = hashers.entry(page).or_insert_with(|| {
            let mut h = blake3::Hasher::new();
            h.update(&version.to_le_bytes());
            h
        });
        if let Some(component) = r.get::<_, Option<i64>>(2)? {
            h.update(&component.to_le_bytes());
            h.update(
                r.get::<_, Option<String>>(3)?
                    .unwrap_or_default()
                    .as_bytes(),
            );
            h.update(&[0]);
        }
    }
    Ok(hashers
        .into_iter()
        .map(|(id, h)| (id, h.finalize()))
        .collect())
}

/// The newest [`MAX_NOTICES`] published notices of page `page`, each with
/// its window while it is maintenance.
fn published(c: &Connection, page: i64) -> Result<HashMap<i64, Window>> {
    let mut q = c.prepare(
        "SELECT id, kind='maintenance', starts_at, ends_at FROM status_notices
         WHERE page_id=?1 AND published_at IS NOT NULL ORDER BY id DESC LIMIT ?2",
    )?;
    let rows = q.query_map(params![page, MAX_NOTICES], |r| {
        let window = r.get::<_, bool>(1)?.then_some((r.get(2)?, r.get(3)?));
        Ok((r.get(0)?, window))
    })?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}
