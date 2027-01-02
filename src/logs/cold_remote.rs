//! The object store of a log root: its record on the disk, and the client
//! every reader and the uploader of that root share. See "Object storage"
//! in docs/design.md.
//!
//! The server settles the record at start and registers its client. A
//! command that reads the same data directory, `davy logs`, `davy usage`
//! or `davy doctor`, finds the record when it first meets a stub and
//! builds a client from it and the key, read as the server reads it.

use super::layout::{self, Kind};
use crate::cold_store::{Client, Config, Key, Style};
use anyhow::{Context, Result, bail, ensure};
use jiff::civil::Date;
use serde::{Deserialize, Serialize};
use std::{
    io::Read,
    os::unix::fs::OpenOptionsExt,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
};

/// The record of the store, in the cold root.
pub const RECORD: &str = "remote.json";

/// A store and the id of this Davy's objects in it.
pub struct Remote {
    pub client: Client,
    /// What the root's cold files hold, which names their objects.
    pub kind: Kind,
    /// 16 hex digits, made when the record is first written.
    pub store_id: String,
}

impl Remote {
    /// The store of `config` for the cold files of `kind`, signed with
    /// `key`. Span files go under a prefix of their own, `traces` below the
    /// store's, and metric files under `metrics/hours` and
    /// `metrics/minutes`, so their markers, and the uploaders that hold
    /// them, are apart from the log files'. The record keeps the store's
    /// prefix.
    pub fn new(mut config: Config, key: Key, kind: Kind, store_id: String) -> Result<Self> {
        let own = match kind {
            Kind::Logs => None,
            Kind::Spans => Some("traces"),
            Kind::MetricHours => Some("metrics/hours"),
            Kind::MetricMinutes => Some("metrics/minutes"),
        };
        if let Some(own) = own {
            config.prefix = if config.prefix.is_empty() {
                own.to_owned()
            } else {
                format!("{}/{own}", config.prefix)
            };
        }
        Ok(Self {
            client: Client::new(config, key)?,
            kind,
            store_id,
        })
    }

    /// The key of `project`'s file in segment `seq` of `day`. It follows
    /// from the path alone, so a stub cannot point anywhere else.
    pub fn object(&self, day: Date, seq: u32, project: u64) -> String {
        self.client.key(&format!(
            "{}/{day}/{seq}/{project}.{}",
            self.store_id,
            self.kind.ext()
        ))
    }

    /// The key of the marker that says which Davy owns the prefix.
    pub fn marker(&self) -> String {
        self.client.key(MARKER)
    }

    /// A new key for a probe, under `PREFIX/STORE_ID/doctor/`.
    pub fn probe(&self) -> Result<String> {
        let name = &crate::secret::random_hex()?[..16];
        Ok(self.client.key(&format!("{}/doctor/{name}", self.store_id)))
    }
}

/// The marker's name under the prefix.
pub const MARKER: &str = "davy-store.json";

/// What `remote.json` holds: where the store is, no secret.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Record {
    pub bucket: String,
    pub prefix: String,
    pub endpoint: String,
    pub region: String,
    pub style: Style,
    pub store_id: String,
}

impl Record {
    /// The record in the log root `root`, if there is one.
    pub fn read(root: &Path) -> Result<Option<Self>> {
        let path = layout::cold_root(root).join(RECORD);
        let opened = std::fs::File::options()
            .read(true)
            .custom_flags(nix::libc::O_NOFOLLOW | nix::libc::O_NONBLOCK)
            .open(&path);
        let file = match opened {
            Ok(f) => f,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e).with_context(|| format!("reading {}", path.display())),
        };
        let mut text = String::new();
        file.take(4096).read_to_string(&mut text)?;
        let record: Self =
            serde_json::from_str(&text).with_context(|| format!("reading {}", path.display()))?;
        ensure!(
            record.store_id.len() == 16 && record.store_id.bytes().all(|b| b.is_ascii_hexdigit()),
            "{} holds a store id that is not 16 hex digits",
            path.display()
        );
        Ok(Some(record))
    }

    /// The store's address, checked as the flags are.
    pub fn config(&self) -> Result<Config> {
        let store = if self.prefix.is_empty() {
            format!("s3://{}", self.bucket)
        } else {
            format!("s3://{}/{}", self.bucket, self.prefix)
        };
        Config::new(&store, &self.endpoint, &self.region, self.style)
    }

    fn write(&self, root: &Path) -> Result<()> {
        let dir = layout::cold_root(root);
        std::fs::create_dir_all(&dir)?;
        let text = serde_json::to_string_pretty(self)?;
        layout::write_atomic(&dir, RECORD, text.as_bytes())
    }
}

/// The store id of `config` in the log root `root`, the record written or
/// brought up to date. Refuses a record of another bucket or prefix: its
/// stubs point there.
pub fn settle(root: &Path, config: &Config) -> Result<String> {
    let old = Record::read(root)?;
    if let Some(old) = &old
        && (old.bucket != config.bucket || old.prefix != config.prefix)
    {
        bail!(
            "the cold files of this data directory are in {}, not {}: start with --cold-store {} or move them",
            old.config()
                .map_or_else(|_| old.bucket.clone(), |c| c.store()),
            config.store(),
            old.config()
                .map_or_else(|_| old.bucket.clone(), |c| c.store()),
        );
    }
    let store_id = match &old {
        Some(old) => old.store_id.clone(),
        None => crate::secret::random_hex()?[..16].to_owned(),
    };
    let record = Record {
        bucket: config.bucket.clone(),
        prefix: config.prefix.clone(),
        endpoint: config.endpoint.as_str().trim_end_matches('/').to_owned(),
        region: config.region.clone(),
        style: config.style,
        store_id: store_id.clone(),
    };
    if old.as_ref() != Some(&record) {
        record.write(root)?;
    }
    Ok(store_id)
}

/// Fails when `root` has a record but the server was started without a
/// store: its stubs would point nowhere.
pub fn refuse_without(root: &Path) -> Result<()> {
    refuse(root, Record::read(root)?.as_ref())
}

/// Fails when `record`, read from `root`, is there, for a server started
/// without a store.
pub fn refuse(root: &Path, record: Option<&Record>) -> Result<()> {
    if let Some(old) = record {
        let store = old
            .config()
            .map_or_else(|_| old.bucket.clone(), |c| c.store());
        bail!(
            "the cold files of this data directory are in {store} (see {}): start with --cold-store {store} and its endpoint and region",
            layout::cold_root(root).join(RECORD).display()
        );
    }
    Ok(())
}

static REMOTES: Mutex<Vec<(PathBuf, Arc<Remote>)>> = Mutex::new(Vec::new());

/// Makes `remote` the store of the log root `root` in this process.
pub fn register(root: &Path, remote: Arc<Remote>) {
    let mut all = REMOTES
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    all.retain(|(r, _)| r != root);
    all.push((root.to_path_buf(), remote));
}

/// The store of the log root `root`: the one registered, or else the one
/// its record names, with the key from the environment or the data
/// directory. `None` when it has no record. Its files are of `kind`.
pub fn of(root: &Path, kind: Kind) -> Result<Option<Arc<Remote>>> {
    let all = REMOTES
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Some((_, r)) = all.iter().find(|(r, _)| r == root) {
        return Ok(Some(r.clone()));
    }
    drop(all);
    let Some(record) = Record::read(root)? else {
        return Ok(None);
    };
    // The minute files of metrics are one directory deeper.
    let data = match kind {
        Kind::MetricMinutes => root.parent().and_then(Path::parent),
        _ => root.parent(),
    };
    let data = data.unwrap_or(root);
    let env = crate::serve::env(data, |k| std::env::var(k).ok());
    let Some(key) = crate::cold_store::key(env)? else {
        bail!(
            "the cold store needs its key: set {} or put it in {}",
            crate::cold_store::KEY_VAR,
            data.join(crate::cold_store::KEY_FILE).display()
        );
    };
    let remote = Arc::new(Remote::new(record.config()?, key, kind, record.store_id)?);
    register(root, remote.clone());
    Ok(Some(remote))
}

/// A store on `fake` under `davy/logs`, with the store id `5eed…`.
#[cfg(test)]
pub(in crate::logs::store) fn fake(fake: &crate::cold_store::fake::Fake) -> Arc<Remote> {
    fake_of(fake, "davy/logs", Kind::Logs)
}

/// A store on `fake` under `prefix` for the files of `kind`, with the
/// store id `5eed…`.
#[cfg(test)]
pub(crate) fn fake_of(
    fake: &crate::cold_store::fake::Fake,
    prefix: &str,
    kind: Kind,
) -> Arc<Remote> {
    let config = fake.config("bucket", prefix);
    let key = crate::cold_store::fake::Fake::key();
    Arc::new(Remote::new(config, key, kind, "5eed5eed5eed5eed".into()).unwrap())
}

#[cfg(test)]
#[path = "cold_remote_tests.rs"]
mod tests;
