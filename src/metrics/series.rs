//! A series: one metric of one project with one set of attributes. The
//! attributes each source keeps, the renamed release and environment, the
//! identity rule and the limits all apply here, so every source makes the
//! same key of the same metric. See "Series" under "Metrics" in
//! docs/design.md.

use super::{
    identity,
    limits::{self, Invalid},
};
use crate::logs::store::cold::format::{Reader, put_varint};
use std::{
    borrow::Cow,
    collections::BTreeMap,
    fmt,
    hash::{Hash, Hasher},
};

/// The key of the 128-bit keyed blake3 that series and bounds are found
/// by in memory. Made at random at each start and never stored, so a
/// sender cannot craft two keys that share an entry.
#[derive(Clone)]
pub struct HashKey([u8; 32]);

impl HashKey {
    pub fn new(key: [u8; 32]) -> Self {
        Self(key)
    }

    /// The key, for the series book to save with the ids it hashed.
    pub(crate) fn raw(&self) -> [u8; 32] {
        self.0
    }

    /// The first 128 bits of the keyed blake3 of `bytes`.
    pub(crate) fn hash(&self, bytes: &[u8]) -> u128 {
        let hash = blake3::keyed_hash(&self.0, bytes);
        let mut first = [0; 16];
        first.copy_from_slice(&hash.as_bytes()[..16]);
        u128::from_le_bytes(first)
    }

    /// The first 128 bits of the keyed blake3 of `bytes`, and the next
    /// 64, which the cap's book compares on a hit of the first.
    pub(crate) fn hash_checked(&self, bytes: &[u8]) -> (u128, u64) {
        let hash = blake3::keyed_hash(&self.0, bytes);
        let (first, rest) = hash.as_bytes().split_at(16);
        let mut id = [0; 16];
        id.copy_from_slice(first);
        let mut check = [0; 8];
        check.copy_from_slice(&rest[..8]);
        (u128::from_le_bytes(id), u64::from_le_bytes(check))
    }

    /// The key itself, for `streams.bin`, which saves the stream state's
    /// key with the entries it hashes.
    pub(crate) fn bytes(&self) -> &[u8; 32] {
        &self.0
    }
}

impl fmt::Debug for HashKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("HashKey(..)")
    }
}

/// What a series counts.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Kind {
    Counter,
    Gauge,
    Histogram,
}

impl Kind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Counter => "counter",
            Self::Gauge => "gauge",
            Self::Histogram => "histogram",
        }
    }

    fn code(self) -> u8 {
        match self {
            Self::Counter => 0,
            Self::Gauge => 1,
            Self::Histogram => 2,
        }
    }

    /// The kind of code `code` in the canonical encoding.
    pub fn from_code(code: u8) -> Option<Self> {
        match code {
            0 => Some(Self::Counter),
            1 => Some(Self::Gauge),
            2 => Some(Self::Histogram),
            _ => None,
        }
    }
}

/// An attribute value with its type. A source gives an array or a map as
/// its JSON text, a string.
#[derive(Debug, Clone)]
pub enum AttrValue {
    Str(String),
    Bool(bool),
    Int(i64),
    Double(f64),
}

impl AttrValue {
    fn code(&self) -> u8 {
        match self {
            Self::Str(_) => 0,
            Self::Bool(_) => 1,
            Self::Int(_) => 2,
            Self::Double(_) => 3,
        }
    }

    /// The value as the `attrs` field's term reads it: a string as it
    /// is, a bool as `true` or `false`, a number as its shortest text.
    pub(crate) fn text(&self) -> String {
        match self {
            Self::Str(s) => s.clone(),
            Self::Bool(b) => b.to_string(),
            Self::Int(i) => i.to_string(),
            Self::Double(d) => text(*d),
        }
    }

    fn encode(&self, out: &mut Vec<u8>) {
        out.push(self.code());
        match self {
            Self::Str(s) => put_str(out, s),
            Self::Bool(b) => out.push(u8::from(*b)),
            Self::Int(i) => out.extend_from_slice(&i.to_le_bytes()),
            Self::Double(d) => out.extend_from_slice(&d.to_bits().to_le_bytes()),
        }
    }
}

/// Doubles compare by their bits, which [`Attrs`] makes canonical, so a
/// key equals itself and two keys equal when their encodings do.
impl PartialEq for AttrValue {
    fn eq(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Str(a), Self::Str(b)) => a == b,
            (Self::Bool(a), Self::Bool(b)) => a == b,
            (Self::Int(a), Self::Int(b)) => a == b,
            (Self::Double(a), Self::Double(b)) => a.to_bits() == b.to_bits(),
            _ => false,
        }
    }
}

impl Eq for AttrValue {}

impl Hash for AttrValue {
    fn hash<H: Hasher>(&self, state: &mut H) {
        let mut bytes = Vec::new();
        self.encode(&mut bytes);
        bytes.hash(state);
    }
}

/// The attributes of a series: sorted by key, each key once, within the
/// limits, dropped, renamed and masked as "Series" says.
#[derive(Debug, Clone, Default, PartialEq, Eq, Hash)]
pub struct Attrs(Vec<(String, AttrValue)>);

impl Attrs {
    pub fn as_slice(&self) -> &[(String, AttrValue)] {
        &self.0
    }
}

/// Resource attributes an OTLP point's series keeps. The rest, such as
/// `service.instance.id`, `process.pid` and `k8s.pod.name`, would make
/// every series anew at each restart.
const OTLP_RESOURCE: [&str; 9] = [
    "service.name",
    "service.namespace",
    "service.version",
    "deployment.environment.name",
    "deployment.environment",
    "host.name",
    "k8s.namespace.name",
    "k8s.deployment.name",
    "cloud.region",
];

/// Sentry attributes a series drops, besides every `sentry._internal.*`
/// and `user.*` key: one series per call, per browser version or per
/// person otherwise.
const SENTRY_DROPPED: [&str; 6] = [
    "sentry.sdk.name",
    "sentry.sdk.version",
    "sentry.timestamp.sequence",
    "sentry.replay_id",
    "sentry.is_localhost",
    "browser.version",
];

/// Where an attribute came from. A point's own attributes beat its
/// resource's, whatever their keys.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Level {
    Point,
    Resource,
}

/// The attributes of a Sentry `trace_metric` item's series.
pub fn sentry_attributes(attributes: Vec<(String, AttrValue)>) -> Result<Attrs, Invalid> {
    let kept = attributes.into_iter().filter(|(k, _)| {
        !(SENTRY_DROPPED.contains(&k.as_str())
            || k.starts_with("sentry._internal.")
            || k.starts_with("user."))
    });
    finish(kept.map(|(k, v)| (Level::Point, k, v)))
}

/// The attributes of an OTLP point's series: all of the point's, and of
/// its resource the few in [`OTLP_RESOURCE`]. `host.name` goes when the
/// resource has any `k8s.*` attribute, as in a cluster it names the pod.
/// The resource's `service.version` is the release, as spans read it.
/// Where the point and the resource both give a key, renamed or not, the
/// point's value wins; within one of them the rank of [`renamed`] decides.
pub fn otlp_attributes(
    resource: Vec<(String, AttrValue)>,
    point: Vec<(String, AttrValue)>,
) -> Result<Attrs, Invalid> {
    let cluster = resource.iter().any(|(k, _)| k.starts_with("k8s."));
    let resource = resource
        .into_iter()
        .filter(|(k, _)| otlp_keeps(k, cluster))
        .map(|(k, v)| (Level::Resource, k, v));
    finish(
        point
            .into_iter()
            .map(|(k, v)| (Level::Point, k, v))
            .chain(resource),
    )
}

/// Whether [`otlp_attributes`] keeps the resource attribute `key` of a
/// resource that has a `k8s.*` attribute (`cluster`) or not. A source may
/// pass it only the first of each kept key, and none of the rest, and get
/// the same attributes: so a resource of any size costs a point no more
/// than these few.
pub(crate) fn otlp_keeps(key: &str, cluster: bool) -> bool {
    OTLP_RESOURCE.contains(&key) && !(cluster && key == "host.name")
}

/// The key a release or an environment is kept under, with its rank: of
/// two values for one key from one level the lower rank wins, then the
/// first.
fn renamed(key: &str, level: Level) -> (&str, u8) {
    match (key, level) {
        ("sentry.release", _) => ("release", 0),
        ("service.version", Level::Resource) => ("release", 1),
        ("sentry.environment" | "deployment.environment.name", _) => ("environment", 0),
        ("deployment.environment", _) => ("environment", 1),
        (other, _) => (other, 2),
    }
}

fn finish(attributes: impl Iterator<Item = (Level, String, AttrValue)>) -> Result<Attrs, Invalid> {
    let mut kept: BTreeMap<String, ((Level, u8), AttrValue)> = BTreeMap::new();
    for (level, key, value) in attributes {
        limits::key(&key)?;
        let (key, rank) = renamed(&key, level);
        let rank = (level, rank);
        if kept.get(key).is_some_and(|(r, _)| *r <= rank) {
            continue;
        }
        kept.insert(key.to_owned(), (rank, value));
    }
    limits::attributes(kept.len())?;
    let attrs = kept
        .into_iter()
        .map(|(k, (_, v))| {
            let v = clean(&k, v);
            (k, v)
        })
        .collect();
    Ok(Attrs(attrs))
}

/// `value` masked by the identity rule unless `key` is exempt, cut to the
/// limit, and a double made canonical. A string is masked over its
/// [`identity::window`] only, so masking costs the same however long it
/// is. An int is masked by its digits, so `-1234567` and `1234567` are
/// both `<number>`. A release or an environment is always a string, so
/// `42` sent as an int and as a string is one series; a double as its
/// [`text`].
fn clean(key: &str, value: AttrValue) -> AttrValue {
    let exempt = identity::exempt(key);
    let value = match value {
        AttrValue::Str(_) => value,
        other if matches!(key, "release" | "environment") => AttrValue::Str(match other {
            AttrValue::Bool(b) => b.to_string(),
            AttrValue::Int(i) => i.to_string(),
            AttrValue::Double(d) => text(d),
            AttrValue::Str(s) => s,
        }),
        other => other,
    };
    match value {
        AttrValue::Str(s) if exempt => AttrValue::Str(limits::cut(s)),
        AttrValue::Str(s) => AttrValue::Str(masked(s)),
        AttrValue::Int(i) if !exempt => match identity::mask(&i.unsigned_abs().to_string()) {
            Cow::Borrowed(_) => AttrValue::Int(i),
            Cow::Owned(masked) => AttrValue::Str(masked),
        },
        AttrValue::Double(d) if d.is_nan() => AttrValue::Double(f64::NAN),
        AttrValue::Double(d) => AttrValue::Double(d + 0.0),
        other => other,
    }
}

/// A string masked over its [`identity::window`] and cut to the limit.
/// A window shorter than the value ends in the ellipsis, and one cut
/// inside a token that would show, as the window masks to the limit or
/// less, loses that token first, so a part of an address split at the
/// cut never shows. A longer one is cut far before its end.
fn masked(s: String) -> String {
    let head = identity::window(&s);
    if head.len() == s.len() {
        return match identity::mask(&s) {
            Cow::Borrowed(_) => limits::cut(s),
            Cow::Owned(m) => limits::cut(m),
        };
    }
    let split = !s[head.len()..].starts_with(char::is_whitespace);
    let mut m = identity::mask(head).into_owned();
    if split && m.len() <= limits::MAX_VALUE {
        m.truncate(m.rfind(char::is_whitespace).unwrap_or(0));
    }
    limits::cut_head(m)
}

/// A double as text: as Rust prints it, the shortest that reads back to
/// it, without an exponent from 1e-7 to under 1e21 (`1.0` is `1`, as the
/// int 1 and the string `"1"` are, while the string `"1.0"` stays apart)
/// and with one past them (`1e21`, `1.5e-8`), so no double fills the
/// limit; -0 is `0`, NaN `NaN` and an infinity `inf` or `-inf`.
fn text(d: f64) -> String {
    let d = d + 0.0;
    let size = d.abs();
    if size == 0.0 || !size.is_finite() || (1e-7..1e21).contains(&size) {
        d.to_string()
    } else {
        format!("{d:e}")
    }
}

/// The one attribute of an overflow series, the convention OpenTelemetry
/// SDKs use for their own cardinality limit.
pub const OVERFLOW: &str = "otel.metric.overflow";

/// The key of a series without its project: name, kind, unit and
/// attributes.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct SeriesKey {
    name: String,
    kind: Kind,
    unit: String,
    attrs: Attrs,
}

impl SeriesKey {
    /// A key, refused when the name, the unit or the whole key is past
    /// its limit.
    pub fn new(name: &str, kind: Kind, unit: &str, attrs: Attrs) -> Result<Self, Invalid> {
        let key = Self {
            name: limits::name(name)?.to_owned(),
            kind,
            unit: limits::unit(unit)?.to_owned(),
            attrs,
        };
        limits::series_key(key.encode().len())?;
        Ok(key)
    }

    pub fn name(&self) -> &str {
        &self.name
    }

    pub fn kind(&self) -> Kind {
        self.kind
    }

    pub fn unit(&self) -> &str {
        &self.unit
    }

    pub fn attrs(&self) -> &Attrs {
        &self.attrs
    }

    /// The canonical encoding: the kind as a byte, the name and the unit,
    /// the count of attributes, then each key and its value with a type
    /// byte (0 string, 1 bool, 2 int, 3 double). Lengths and counts are
    /// LEB128 varints, an int and a double's bits 8 bytes little endian.
    pub fn encode(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(64);
        out.push(self.kind.code());
        put_str(&mut out, &self.name);
        put_str(&mut out, &self.unit);
        put_varint(&mut out, self.attrs.0.len() as u64);
        for (key, value) in &self.attrs.0 {
            put_str(&mut out, key);
            value.encode(&mut out);
        }
        out
    }

    /// The metric of the series: its kind, name and unit, as the
    /// canonical encoding begins. The cap counts names by it, and keeps
    /// one overflow series of each.
    pub fn metric(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(3 + self.name.len() + self.unit.len());
        out.push(self.kind.code());
        put_str(&mut out, &self.name);
        put_str(&mut out, &self.unit);
        out
    }

    /// The overflow series of this key's name, kind and unit: the series
    /// a new series past the cap folds into, with one attribute,
    /// [`OVERFLOW`] `true`.
    #[must_use]
    pub fn overflow(&self) -> Self {
        Self {
            name: self.name.clone(),
            kind: self.kind,
            unit: self.unit.clone(),
            attrs: Attrs(vec![(OVERFLOW.to_owned(), AttrValue::Bool(true))]),
        }
    }

    /// Whether this is an overflow series.
    pub fn is_overflow(&self) -> bool {
        matches!(self.attrs.0.as_slice(), [(k, AttrValue::Bool(true))] if k == OVERFLOW)
    }

    /// The series' id in memory: the keyed hash of the project, 8 bytes
    /// little endian, and the canonical encoding. The project is put
    /// before the encoding for the hash only, outside the 4 KiB limit.
    pub fn id(&self, project_id: i64, key: &HashKey) -> u128 {
        let mut bytes = project_id.to_le_bytes().to_vec();
        bytes.extend_from_slice(&self.encode());
        key.hash(&bytes)
    }

    /// [`SeriesKey::id`] and 64 more bits of the same hash, for the cap's
    /// book.
    pub fn ident(&self, project_id: i64, key: &HashKey) -> (u128, u64) {
        ident(project_id, &self.encode(), key)
    }
}

/// The id and the check of the series of `project_id` whose canonical
/// encoding is `encoded`, as a series document stores it.
pub fn ident(project_id: i64, encoded: &[u8], key: &HashKey) -> (u128, u64) {
    let mut bytes = project_id.to_le_bytes().to_vec();
    bytes.extend_from_slice(encoded);
    key.hash_checked(&bytes)
}

/// The metric of the series whose canonical encoding is `encoded`, as
/// [`SeriesKey::metric`] gives it, and whether it is an overflow series.
/// None for bytes that do not read.
pub fn metric_of(encoded: &[u8]) -> Option<(&[u8], bool)> {
    let mut r = Reader::new(encoded);
    r.u8().ok()?;
    let len = usize::try_from(r.varint().ok()?).ok()?;
    std::str::from_utf8(r.take(len).ok()?).ok()?;
    let unit = usize::try_from(r.varint().ok()?).ok()?;
    r.take(unit).ok()?;
    let (metric, rest) = encoded.split_at(encoded.len() - r.left());
    let mut overflow = Vec::new();
    put_varint(&mut overflow, 1);
    put_str(&mut overflow, OVERFLOW);
    AttrValue::Bool(true).encode(&mut overflow);
    Some((metric, rest == overflow.as_slice()))
}

/// The name in `metric`, as [`SeriesKey::metric`] gives it. None for
/// bytes that do not read.
pub fn metric_name(metric: &[u8]) -> Option<&str> {
    let mut r = Reader::new(metric);
    r.u8().ok()?;
    let len = usize::try_from(r.varint().ok()?).ok()?;
    std::str::from_utf8(r.take(len).ok()?).ok()
}

fn put_str(out: &mut Vec<u8>, s: &str) {
    put_varint(out, s.len() as u64);
    out.extend_from_slice(s.as_bytes());
}

#[cfg(test)]
#[path = "series_tests.rs"]
mod tests;
