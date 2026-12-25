use crate::event::EventId;
use anyhow::{Result, anyhow, bail};
use serde::Deserialize;
use std::borrow::Cow;
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ItemKind {
    Event,
    Transaction,
    Span,
    Session,
    Sessions,
    ClientReport,
    Attachment,
    Log,
    ReplayEvent,
    ReplayRecording,
    Profile,
    ProfileChunk,
    CheckIn,
    Feedback,
    UserReport,
    TraceMetric,
    Other,
}
impl ItemKind {
    fn parse(s: &str) -> Self {
        match s {
            "event" => Self::Event,
            "transaction" => Self::Transaction,
            "span" => Self::Span,
            "session" => Self::Session,
            "sessions" => Self::Sessions,
            "client_report" => Self::ClientReport,
            "attachment" => Self::Attachment,
            "log" => Self::Log,
            "replay_event" => Self::ReplayEvent,
            "replay_recording" => Self::ReplayRecording,
            "profile" => Self::Profile,
            "profile_chunk" => Self::ProfileChunk,
            "check_in" => Self::CheckIn,
            "feedback" => Self::Feedback,
            "user_report" => Self::UserReport,
            "trace_metric" => Self::TraceMetric,
            _ => Self::Other,
        }
    }
}
#[derive(Debug, PartialEq, Eq)]
pub enum Disposition {
    StoreError,
    StoreLogs,
    /// Kept in SQLite through [`crate::items`].
    SdkItem,
    CheckIn,
    /// Spans, kept by the trace writer.
    StoreSpans,
    /// Metric points, taken only behind `--unstable-metrics`.
    StoreMetrics,
    Drop,
}
pub fn disposition(kind: &ItemKind) -> Disposition {
    match kind {
        ItemKind::Event => Disposition::StoreError,
        ItemKind::Log => Disposition::StoreLogs,
        ItemKind::ClientReport
        | ItemKind::Feedback
        | ItemKind::UserReport
        | ItemKind::Session
        | ItemKind::Sessions => Disposition::SdkItem,
        ItemKind::CheckIn => Disposition::CheckIn,
        ItemKind::Transaction | ItemKind::Span => Disposition::StoreSpans,
        ItemKind::TraceMetric => Disposition::StoreMetrics,
        _ => Disposition::Drop,
    }
}
pub struct EnvelopeHeader {
    pub event_id: Option<EventId>,
    pub dsn: Option<String>,
    /// The rate the trace was sampled at, from `trace.sample_rate`, the
    /// dynamic sampling context. None when it is missing or not a rate.
    pub sample_rate: Option<f64>,
}
pub struct Item<'a> {
    pub kind: ItemKind,
    /// The item header's `content_type`, which tells a v2 span container
    /// from one span.
    pub content_type: Option<Cow<'a, str>>,
    /// The item header's `item_count`, which a container of items such as
    /// `trace_metric` must carry. None when it is missing or not a count.
    pub item_count: Option<u64>,
    pub payload: &'a [u8],
}
pub struct Envelope<'a> {
    pub header: EnvelopeHeader,
    pub items: Vec<Item<'a>>,
}
/// More items than any SDK sends in one envelope. Each item costs a little
/// even when it is dropped, so their number has a bound.
pub const MAX_ITEMS: usize = 1000;

/// The header fields Davy reads. Others are skipped without being built, so
/// a long header costs no more memory than a short one.
#[derive(Deserialize)]
struct RawHeader {
    event_id: Option<String>,
    dsn: Option<String>,
}
#[derive(Deserialize)]
struct RawItem<'a> {
    #[serde(rename = "type", borrow)]
    kind: Option<Cow<'a, str>>,
    length: Option<u64>,
    #[serde(borrow, default, deserialize_with = "text_or_none")]
    content_type: Option<Cow<'a, str>>,
    #[serde(default, deserialize_with = "count_or_none")]
    item_count: Option<u64>,
}
/// A whole number, or None for any other value, so a count an SDK wrote
/// oddly refuses only the item that needs it.
fn count_or_none<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Option<u64>, D::Error> {
    use serde::de::{IgnoredAny, MapAccess, SeqAccess, Visitor};
    struct Count;
    impl<'de> Visitor<'de> for Count {
        type Value = Option<u64>;
        fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
            f.write_str("any value")
        }
        fn visit_u64<E>(self, v: u64) -> Result<Self::Value, E> {
            Ok(Some(v))
        }
        fn visit_i64<E>(self, _: i64) -> Result<Self::Value, E> {
            Ok(None)
        }
        fn visit_f64<E>(self, _: f64) -> Result<Self::Value, E> {
            Ok(None)
        }
        fn visit_bool<E>(self, _: bool) -> Result<Self::Value, E> {
            Ok(None)
        }
        fn visit_str<E>(self, _: &str) -> Result<Self::Value, E> {
            Ok(None)
        }
        fn visit_unit<E>(self) -> Result<Self::Value, E> {
            Ok(None)
        }
        fn visit_seq<A: SeqAccess<'de>>(self, mut a: A) -> Result<Self::Value, A::Error> {
            while a.next_element::<IgnoredAny>()?.is_some() {}
            Ok(None)
        }
        fn visit_map<A: MapAccess<'de>>(self, mut a: A) -> Result<Self::Value, A::Error> {
            while a.next_entry::<IgnoredAny, IgnoredAny>()?.is_some() {}
            Ok(None)
        }
    }
    d.deserialize_any(Count)
}
/// A string, or None for any other value, which is skipped without being
/// built. A header field Davy only uses to pick a reader never costs the
/// item.
fn text_or_none<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Option<Cow<'de, str>>, D::Error> {
    use serde::de::{IgnoredAny, MapAccess, SeqAccess, Visitor};
    struct Text;
    impl<'de> Visitor<'de> for Text {
        type Value = Option<Cow<'de, str>>;
        fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
            f.write_str("any value")
        }
        fn visit_borrowed_str<E>(self, v: &'de str) -> Result<Self::Value, E> {
            Ok(Some(Cow::Borrowed(v)))
        }
        fn visit_str<E>(self, v: &str) -> Result<Self::Value, E> {
            Ok(Some(Cow::Owned(v.to_owned())))
        }
        fn visit_bool<E>(self, _: bool) -> Result<Self::Value, E> {
            Ok(None)
        }
        fn visit_i64<E>(self, _: i64) -> Result<Self::Value, E> {
            Ok(None)
        }
        fn visit_u64<E>(self, _: u64) -> Result<Self::Value, E> {
            Ok(None)
        }
        fn visit_f64<E>(self, _: f64) -> Result<Self::Value, E> {
            Ok(None)
        }
        fn visit_unit<E>(self) -> Result<Self::Value, E> {
            Ok(None)
        }
        fn visit_seq<A: SeqAccess<'de>>(self, mut a: A) -> Result<Self::Value, A::Error> {
            while a.next_element::<IgnoredAny>()?.is_some() {}
            Ok(None)
        }
        fn visit_map<A: MapAccess<'de>>(self, mut a: A) -> Result<Self::Value, A::Error> {
            while a.next_entry::<IgnoredAny, IgnoredAny>()?.is_some() {}
            Ok(None)
        }
    }
    d.deserialize_any(Text)
}
/// The header's `trace.sample_rate`, from the dynamic sampling context.
/// SDKs send the rate as a string, so a number in a string is read too.
/// Anything else is no rate, nor is 0, which leaves no event to send, so
/// a header an SDK filled oddly never costs the envelope.
fn sample_rate(header: &[u8]) -> Option<f64> {
    use crate::traces::raw::{parse, pick, text};
    let [trace] = pick(parse(header)?, ["trace"])?;
    let [rate] = pick(trace?, ["sample_rate"])?;
    let rate = rate?;
    let rate: f64 = match text(rate) {
        Some(text) => text.trim().parse().ok()?,
        None => rate.get().parse().ok()?,
    };
    (rate > 0.0 && rate <= 1.0).then_some(rate)
}
fn line_end(input: &[u8]) -> usize {
    input
        .iter()
        .position(|b| *b == b'\n')
        .unwrap_or(input.len())
}
/// The JSON object on the first line of `input`, which then starts after it.
fn line<'a, T: Deserialize<'a>>(input: &mut &'a [u8], what: &str) -> Result<T> {
    let (text, rest) = input.split_at(line_end(input));
    if text.trim_ascii_start().first() != Some(&b'{') {
        bail!("invalid {what}");
    }
    let v = serde_json::from_slice(text)?;
    *input = rest.get(1..).unwrap_or_default();
    Ok(v)
}
impl EnvelopeHeader {
    /// Parses the first line of an envelope. Bytes after the first newline are ignored.
    pub fn parse(bytes: &[u8]) -> Result<Self> {
        Self::take(&mut &bytes[..])
    }

    fn take(input: &mut &[u8]) -> Result<Self> {
        let text = &input[..line_end(input)];
        let h: RawHeader = line(input, "envelope header")?;
        Ok(Self {
            event_id: h.event_id.as_deref().map(EventId::parse).transpose()?,
            dsn: h.dsn,
            sample_rate: sample_rate(text),
        })
    }
}
impl<'a> Envelope<'a> {
    pub fn parse(bytes: &'a [u8]) -> Result<Self> {
        let mut input = bytes;
        let header = EnvelopeHeader::take(&mut input)?;
        let mut items = Vec::new();
        loop {
            while let Some((b'\n' | b'\r', rest)) = input.split_first() {
                input = rest;
            }
            if input.is_empty() {
                break;
            }
            if items.len() == MAX_ITEMS {
                bail!("more than {MAX_ITEMS} items");
            }
            let h: RawItem = line(&mut input, "item header")?;
            let kind = ItemKind::parse(&h.kind.ok_or_else(|| anyhow!("missing item type"))?);
            let n = match h.length {
                Some(n) => usize::try_from(n)?,
                None => line_end(input),
            };
            let Some((payload, rest)) = input.split_at_checked(n) else {
                bail!("truncated item");
            };
            items.push(Item {
                kind,
                content_type: h.content_type,
                item_count: h.item_count,
                payload,
            });
            input = rest.strip_prefix(b"\n").unwrap_or(rest);
        }
        Ok(Self { header, items })
    }
}
