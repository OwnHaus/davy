//! The Sentry adapters: a `transaction` item, a single `span` item in the
//! shape of the JavaScript SDK's `SpanJSON`, and a v2 span container, as
//! the field mapping of "Traces" in `docs/design.md` reads them.
//!
//! The item is checked to be JSON once, then each span is read from its
//! own slice of it, so a span with a bad field is dropped as
//! `davy_invalid` and its neighbours are kept. Where a field is there
//! twice, the first is read. Fields
//! are read only when a span keeps them, and spans are kept as they are
//! read, so an item costs its spans and not a tree of its JSON.

use super::{
    AttrValue, Attrs, Batch, Draft, MAX_ATTRIBUTES, MAX_CHILDREN, MAX_CONTAINER,
    MAX_CONTAINER_SPANS, MAX_NAME, MAX_TEXT, SAMPLE_RATE, SpanKind, SpanSource, SpanStatus, n64,
    raw::{Fields, Heavy, Raw, bounded, elements, fields, parse as json, pick, text, time, value},
    span_id, trace_id,
};
use crate::envelope::{Item, ItemKind};

/// The content type of a v2 span container.
pub const SPAN_V2: &str = "application/vnd.sentry.items.span.v2+json";

/// What every span of an envelope shares.
#[derive(Debug, Clone, Copy)]
pub struct Context {
    pub project_id: i64,
    /// The rate of the envelope header's `trace`, kept as
    /// `sentry.sample_rate`.
    pub sample_rate: Option<f64>,
}

/// Adds the spans of a `transaction` or `span` item to `out`. Other items
/// add nothing.
pub fn parse(item: &Item<'_>, cx: &Context, out: &mut Batch) {
    match item.kind {
        ItemKind::Transaction => transaction(item.payload, cx, out),
        ItemKind::Span if item.content_type.as_deref().is_some_and(is_container) => {
            container(item.payload, cx, out);
        }
        ItemKind::Span => span(item.payload, cx, out),
        _ => {}
    }
}

/// What a `transaction` or `span` item counts when it is refused unread,
/// as Sentry counts it: `(transactions, spans)`. A transaction is one under
/// each category and its children under `span`, a container each span it
/// holds and at least one. It reads the JSON but builds nothing.
pub fn tally(item: &Item<'_>) -> (u64, u64) {
    let items = |name| {
        json(item.payload)
            .and_then(|raw| pick(raw, [name]))
            .and_then(|[found]| found)
            .map_or(0, |i| n64(elements(i).count()))
    };
    match item.kind {
        ItemKind::Transaction => (1, 1 + items("spans")),
        ItemKind::Span if item.content_type.as_deref().is_some_and(is_container) => {
            (0, items("items").max(1))
        }
        _ => (0, 1),
    }
}

/// Whether an item of this content type is a v2 span container.
pub fn is_container(content_type: &str) -> bool {
    let essence = content_type.split(';').next().unwrap_or_default();
    essence.trim().eq_ignore_ascii_case(SPAN_V2)
}

/// A field that a span keeps only when it has the right type. Read as raw
/// JSON first, so a field of another type is left out and does not cost
/// the span.
type Field<'a> = Option<Raw<'a>>;

/// A span in the `SpanJSON` shape: a single span item, or a child of a
/// transaction.
struct SpanV1<'a> {
    trace_id: Field<'a>,
    span_id: Field<'a>,
    parent_span_id: Field<'a>,
    start_timestamp: Field<'a>,
    timestamp: Field<'a>,
    description: Field<'a>,
    op: Field<'a>,
    status: Field<'a>,
    origin: Field<'a>,
    data: Field<'a>,
    measurements: Field<'a>,
    is_segment: Field<'a>,
    segment_id: Field<'a>,
    exclusive_time: Field<'a>,
    tags: Field<'a>,
}

impl<'a> SpanV1<'a> {
    /// The fields of a span. None when it is not an object.
    fn read(raw: Raw<'a>) -> Option<Self> {
        let [
            trace_id,
            span_id,
            parent_span_id,
            start_timestamp,
            timestamp,
            description,
            op,
            status,
            origin,
            data,
            measurements,
            is_segment,
            segment_id,
            exclusive_time,
            tags,
        ] = pick(
            raw,
            [
                "trace_id",
                "span_id",
                "parent_span_id",
                "start_timestamp",
                "timestamp",
                "description",
                "op",
                "status",
                "origin",
                "data",
                "measurements",
                "is_segment",
                "segment_id",
                "exclusive_time",
                "tags",
            ],
        )?;
        Some(Self {
            trace_id,
            span_id,
            parent_span_id,
            start_timestamp,
            timestamp,
            description,
            op,
            status,
            origin,
            data,
            measurements,
            is_segment,
            segment_id,
            exclusive_time,
            tags,
        })
    }
}

/// What the children of a transaction take from it.
struct Parent {
    trace_id: [u8; 16],
    release: Option<String>,
    environment: Option<String>,
}

/// A single span item: one span in the `SpanJSON` shape.
pub fn span(payload: &[u8], cx: &Context, out: &mut Batch) {
    out.grant(payload.len());
    let span = json(payload).and_then(SpanV1::read);
    match span.and_then(|s| span_v1(&s, cx, None)) {
        Some(draft) => out.push(draft, cx.project_id),
        None => out.invalid += 1,
    }
}

/// A `SpanJSON` as a draft. A child takes its trace id, release and
/// environment from `parent`, and is never a segment.
fn span_v1(raw: &SpanV1<'_>, cx: &Context, parent: Option<&Parent>) -> Option<Draft> {
    let trace_id = match parent {
        Some(p) => p.trace_id,
        None => trace_id(&text(raw.trace_id?)?)?,
    };
    let id = span_id(&text(raw.span_id?)?)?;
    let start = time(raw.start_timestamp?)?;
    let end = time(raw.timestamp?)?;
    let status = raw.status.and_then(text);
    let mut attrs = Attrs::new();
    sample_rate(&mut attrs, cx);
    if let Some(p) = parent {
        put_text(&mut attrs, "sentry.release", p.release.as_deref());
        put_text(&mut attrs, "sentry.environment", p.environment.as_deref());
    }
    put_text(&mut attrs, "sentry.status", status.as_deref());
    put_raw(&mut attrs, "sentry.origin", raw.origin);
    put_raw(&mut attrs, "sentry.segment.id", raw.segment_id);
    put_raw(&mut attrs, "sentry.exclusive_time", raw.exclusive_time);
    put_object(&mut attrs, "", raw.data);
    put_tags(&mut attrs, raw.tags);
    put_measurements(&mut attrs, raw.measurements);
    let op = raw.op.and_then(text);
    let name = raw.description.and_then(text).or_else(|| op.clone());
    let segment = match (parent, raw.is_segment.map(Raw::get)) {
        (Some(_), _) | (None, Some("false")) => false,
        (None, Some("true")) => true,
        (None, _) => parent_id(raw.segment_id) == Some(id),
    };
    Some(Draft {
        trace_id,
        span_id: id,
        parent_span_id: parent_id(raw.parent_span_id),
        start,
        end,
        name: name.map(|n| bounded(&n, MAX_NAME)).unwrap_or_default(),
        op: op.map(|o| bounded(&o, MAX_NAME)),
        service: None,
        kind: kind(&attrs, "otel.kind"),
        status: SpanStatus::from_sentry(status.as_deref()),
        segment,
        source: if parent.is_some() {
            SpanSource::Transaction
        } else {
            SpanSource::SpanV1
        },
        attributes: attrs,
        resource: None,
    })
}

/// The event fields of a transaction Davy reads.
#[expect(clippy::struct_field_names, reason = "the names of the event")]
struct Transaction<'a> {
    transaction: Field<'a>,
    start_timestamp: Field<'a>,
    timestamp: Field<'a>,
    contexts: Field<'a>,
    tags: Field<'a>,
    measurements: Field<'a>,
    transaction_info: Field<'a>,
    release: Field<'a>,
    environment: Field<'a>,
    user: Field<'a>,
    request: Field<'a>,
    sdk: Field<'a>,
    spans: Field<'a>,
}

impl<'a> Transaction<'a> {
    /// The fields of a transaction. None when it is not an object.
    fn read(raw: Raw<'a>) -> Option<Self> {
        let [
            transaction,
            start_timestamp,
            timestamp,
            contexts,
            tags,
            measurements,
            transaction_info,
            release,
            environment,
            user,
            request,
            sdk,
            spans,
        ] = pick(
            raw,
            [
                "transaction",
                "start_timestamp",
                "timestamp",
                "contexts",
                "tags",
                "measurements",
                "transaction_info",
                "release",
                "environment",
                "user",
                "request",
                "sdk",
                "spans",
            ],
        )?;
        Some(Self {
            transaction,
            start_timestamp,
            timestamp,
            contexts,
            tags,
            measurements,
            transaction_info,
            release,
            environment,
            user,
            request,
            sdk,
            spans,
        })
    }
}

/// A `transaction` item: its root from `contexts.trace` and the event, and
/// its children from `spans`, past [`MAX_CHILDREN`] only to count them.
/// When the root is invalid, so is every child, as they hang from it.
pub fn transaction(payload: &[u8], cx: &Context, out: &mut Batch) {
    out.grant(payload.len());
    let Some(tx) = json(payload).and_then(Transaction::read) else {
        out.invalid += 1;
        out.roots.invalid += 1;
        return;
    };
    let children = tx.spans.into_iter().flat_map(elements);
    let Some((root, parent)) = root(&tx, cx) else {
        out.invalid += 1 + n64(children.count());
        out.roots.invalid += 1;
        return;
    };
    out.push(root, cx.project_id);
    for (n, raw) in children.enumerate() {
        if n >= MAX_CHILDREN {
            out.too_large += 1;
            continue;
        }
        let child = SpanV1::read(raw);
        match child.and_then(|c| span_v1(&c, cx, Some(&parent))) {
            Some(draft) => out.push(draft, cx.project_id),
            None => out.invalid += 1,
        }
    }
}

fn root(tx: &Transaction<'_>, cx: &Context) -> Option<(Draft, Parent)> {
    let contexts = fields(tx.contexts);
    let trace = contexts.entries.iter().find(|(k, _)| k == "trace")?.1;
    let [
        trace_id_,
        span_id_,
        parent_span_id,
        op,
        status,
        origin,
        data,
    ] = pick(
        trace,
        [
            "trace_id",
            "span_id",
            "parent_span_id",
            "op",
            "status",
            "origin",
            "data",
        ],
    )?;
    let parent = Parent {
        trace_id: trace_id(&text(trace_id_?)?)?,
        release: tx.release.and_then(text).map(|r| bounded(&r, MAX_TEXT)),
        environment: tx.environment.and_then(text).map(|e| bounded(&e, MAX_TEXT)),
    };
    let span_id = span_id(&text(span_id_?)?)?;
    let start = time(tx.start_timestamp?)?;
    let end = time(tx.timestamp?)?;
    let status = status.and_then(text);
    let mut attrs = Attrs::new();
    sample_rate(&mut attrs, cx);
    put_text(&mut attrs, "sentry.release", parent.release.as_deref());
    put_text(
        &mut attrs,
        "sentry.environment",
        parent.environment.as_deref(),
    );
    put_text(&mut attrs, "sentry.status", status.as_deref());
    put_raw(&mut attrs, "sentry.origin", origin);
    put_members(
        &mut attrs,
        tx.transaction_info,
        &[("sentry.source", "source")],
    );
    put_object(&mut attrs, "", data);
    put_tags(&mut attrs, tx.tags);
    put_measurements(&mut attrs, tx.measurements);
    event_fields(&mut attrs, tx, &contexts);
    let op = op.and_then(text);
    let draft = Draft {
        trace_id: parent.trace_id,
        span_id,
        parent_span_id: parent_id(parent_span_id),
        start,
        end,
        name: tx
            .transaction
            .and_then(text)
            .map(|n| bounded(&n, MAX_NAME))
            .unwrap_or_default(),
        op: op.map(|o| bounded(&o, MAX_NAME)),
        service: None,
        kind: kind(&attrs, "otel.kind"),
        status: SpanStatus::from_sentry(status.as_deref()),
        segment: true,
        source: SpanSource::Transaction,
        attributes: attrs,
        resource: None,
    };
    Some((draft, parent))
}

/// The event-level fields of a transaction, which go on its root only.
/// The contexts other than `trace` become `<context>.<field>`.
fn event_fields(attrs: &mut Attrs, tx: &Transaction<'_>, contexts: &Fields<'_>) {
    let user = [
        ("user.id", "id"),
        ("user.email", "email"),
        ("user.name", "username"),
        ("client.address", "ip_address"),
    ];
    put_members(attrs, tx.user, &user);
    let request = [("url.full", "url"), ("http.request.method", "method")];
    put_members(attrs, tx.request, &request);
    let sdk = [
        ("sentry.sdk.name", "name"),
        ("sentry.sdk.version", "version"),
    ];
    put_members(attrs, tx.sdk, &sdk);
    for (name, context) in &contexts.entries {
        if name != "trace" {
            put_object(attrs, &format!("{name}."), Some(*context));
        }
    }
    attrs.drop_unread(contexts.extra);
}

/// A span of a v2 container.
struct SpanV2<'a> {
    trace_id: Field<'a>,
    span_id: Field<'a>,
    parent_span_id: Field<'a>,
    start_timestamp: Field<'a>,
    end_timestamp: Field<'a>,
    name: Field<'a>,
    status: Field<'a>,
    is_segment: Field<'a>,
    attributes: Field<'a>,
}

impl<'a> SpanV2<'a> {
    /// The fields of a span. None when it is not an object.
    fn read(raw: Raw<'a>) -> Option<Self> {
        let [
            trace_id,
            span_id,
            parent_span_id,
            start_timestamp,
            end_timestamp,
            name,
            status,
            is_segment,
            attributes,
        ] = pick(
            raw,
            [
                "trace_id",
                "span_id",
                "parent_span_id",
                "start_timestamp",
                "end_timestamp",
                "name",
                "status",
                "is_segment",
                "attributes",
            ],
        )?;
        Some(Self {
            trace_id,
            span_id,
            parent_span_id,
            start_timestamp,
            end_timestamp,
            name,
            status,
            is_segment,
            attributes,
        })
    }
}

/// A v2 span container: `{"version":2,"items":[...]}`, read as v2 when it
/// has no version. A container over [`MAX_CONTAINER`] bytes is dropped as
/// `davy_too_large`. One of more than [`MAX_CONTAINER_SPANS`] spans, of
/// another version, whose `items` is missing or not an array, or that is
/// not JSON is dropped whole as `davy_invalid`, one for each span it holds
/// and at least one. Its spans are counted before any is read, so a container
/// that is dropped never costs its spans.
pub fn container(payload: &[u8], cx: &Context, out: &mut Batch) {
    if payload.len() > MAX_CONTAINER {
        out.too_large += 1;
        return;
    }
    out.grant(payload.len());
    let Some([version, items]) = json(payload).and_then(|c| pick(c, ["version", "items"])) else {
        out.invalid += 1;
        return;
    };
    let count = items.map_or(0, |i| elements(i).count());
    let array = items.is_some_and(|i| i.get().starts_with('['));
    let v2 = version.is_none_or(|v| v.get() == "2");
    if !array || !v2 || count > MAX_CONTAINER_SPANS {
        out.invalid += n64(count.max(1));
        return;
    }
    for raw in items.into_iter().flat_map(elements) {
        match SpanV2::read(raw).and_then(|s| span_v2(&s, cx)) {
            Some(draft) => out.push(draft, cx.project_id),
            None => out.invalid += 1,
        }
    }
}

/// A v2 span as a draft. Its op and kind are its `sentry.op` and
/// `otel.kind` attributes, which it also keeps.
fn span_v2(raw: &SpanV2<'_>, cx: &Context) -> Option<Draft> {
    let trace_id = trace_id(&text(raw.trace_id?)?)?;
    let span_id = span_id(&text(raw.span_id?)?)?;
    let start = time(raw.start_timestamp?)?;
    let end = time(raw.end_timestamp?)?;
    let status = raw.status.and_then(text);
    let mut attrs = Attrs::new();
    sample_rate(&mut attrs, cx);
    put_text(&mut attrs, "sentry.status", status.as_deref());
    put_typed(&mut attrs, raw.attributes);
    let op = match attrs.get("sentry.op") {
        Some(AttrValue::Str(op)) => Some(op.clone()),
        _ => None,
    };
    Some(Draft {
        trace_id,
        span_id,
        parent_span_id: parent_id(raw.parent_span_id),
        start,
        end,
        name: raw
            .name
            .and_then(text)
            .map(|n| bounded(&n, MAX_NAME))
            .unwrap_or_default(),
        op,
        service: None,
        kind: kind(&attrs, "otel.kind"),
        status: SpanStatus::from_sentry(status.as_deref()),
        segment: raw.is_segment.map(Raw::get) == Some("true"),
        source: SpanSource::SpanV2,
        attributes: attrs,
        resource: None,
    })
}

/// The attributes of a v2 span, each `{"value":..,"type":..,"unit":..}`.
/// Each keeps its value and drops its type, as the value says it; a `unit`
/// becomes `<key>.unit`. An attribute that is not an object is taken as
/// its own value.
fn put_typed(attrs: &mut Attrs, raw: Field<'_>) {
    let fields = fields(raw);
    for (key, field) in &fields.entries {
        match pick(*field, ["value", "unit"]) {
            Some([value, unit]) => {
                put_raw(attrs, key, value);
                put_raw(attrs, &format!("{key}.unit"), unit);
            }
            None => put_raw(attrs, key, Some(*field)),
        }
    }
    attrs.drop_unread(fields.extra);
}

/// `measurements`, each `{"value":..,"unit":..}`, as
/// `measurements.<name>`, each its value.
fn put_measurements(attrs: &mut Attrs, raw: Field<'_>) {
    let fields = fields(raw);
    for (name, field) in &fields.entries {
        if let Some([value]) = pick(*field, ["value"]) {
            put_raw(attrs, &format!("measurements.{name}"), value);
        }
    }
    attrs.drop_unread(fields.extra);
}

/// Every field of an object as `<prefix><key>`.
fn put_object(attrs: &mut Attrs, prefix: &str, raw: Field<'_>) {
    let fields = fields(raw);
    for (key, field) in &fields.entries {
        put_raw(attrs, &format!("{prefix}{key}"), Some(*field));
    }
    attrs.drop_unread(fields.extra);
}

/// `tags` as `tags.<k>`, from an object or from an array of `[key, value]`
/// pairs, as the Sentry protocol allows both. A pair without a string key,
/// and pairs past [`MAX_ATTRIBUTES`], are dropped and counted.
fn put_tags(attrs: &mut Attrs, raw: Field<'_>) {
    let Some(pairs) = raw.filter(|r| r.get().starts_with('[')) else {
        put_object(attrs, "tags.", raw);
        return;
    };
    for (n, pair) in elements(pairs).enumerate() {
        let mut parts = elements(pair);
        match (parts.next().and_then(text), parts.next()) {
            (Some(key), Some(value)) if n < MAX_ATTRIBUTES => {
                put_raw(attrs, &format!("tags.{key}"), Some(value));
            }
            _ => attrs.drop_unread(1),
        }
    }
}

/// The fields `members` names of an object, each as its attribute key.
fn put_members(attrs: &mut Attrs, raw: Field<'_>, members: &[(&str, &str)]) {
    let fields = fields(raw);
    for (key, member) in members {
        if let Some((_, field)) = fields.entries.iter().find(|(k, _)| k == member) {
            put_raw(attrs, key, Some(*field));
        }
    }
}

/// Puts the value of `key`, read only when the span may keep it: never
/// for a key it has, which keeps its first value, and an array only as
/// heavy as the attributes have left.
fn put_raw(attrs: &mut Attrs, key: &str, raw: Field<'_>) {
    if attrs.get(key).is_some() {
        return;
    }
    match raw.map(|raw| value(raw, attrs.left(key))) {
        Some(Ok(Some(v))) => attrs.put(key, v),
        Some(Err(Heavy)) => attrs.put_heavy(key),
        None | Some(Ok(None)) => {}
    }
}

fn put_text(attrs: &mut Attrs, key: &str, s: Option<&str>) {
    if let Some(s) = s {
        attrs.put(key, AttrValue::Str(bounded(s, MAX_TEXT)));
    }
}

fn sample_rate(attrs: &mut Attrs, cx: &Context) {
    if let Some(rate) = cx.sample_rate {
        attrs.put(SAMPLE_RATE, AttrValue::Float(rate));
    }
}

/// A parent span id. A bad one is no parent, so the span is kept as a root
/// of its trace rather than dropped.
fn parent_id(raw: Field<'_>) -> Option<[u8; 8]> {
    span_id(&text(raw?)?)
}

/// The kind an attribute such as `otel.kind` names.
fn kind(attrs: &Attrs, key: &str) -> SpanKind {
    match attrs.get(key) {
        Some(AttrValue::Str(name)) => SpanKind::from_name(name),
        _ => SpanKind::Unspecified,
    }
}
