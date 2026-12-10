//! The DNS message of a check: the query it sends and the reply it reads,
//! as "DNS checks" in `docs/design.md` has them. Pure functions of bytes.
//!
//! A reply holds bytes anyone who runs a zone or sits on the path chose.
//! Every read is checked against the end of the message, a name is read in
//! a loop with a fixed number of steps, at most [`MAX_RECORDS`] records are
//! read, and every name leaves as [`PrintableName`] and every string as
//! [`Printable`].

use super::{
    dns::{Printable, PrintableName, RecordType},
    name::DnsName,
};
use std::{
    fmt,
    net::{Ipv4Addr, Ipv6Addr},
};

/// Bytes of a reply, the most the length before a message over TCP can say.
pub const MAX_REPLY: usize = 65_535;
/// The UDP payload the query offers in its EDNS0 record.
pub const UDP_PAYLOAD: u16 = 1232;
/// Records of the answer section read. The rest are left unread.
pub const MAX_RECORDS: usize = 100;
/// Bytes of a name on the wire: each label with its length byte, and the
/// byte of the root.
const MAX_NAME: usize = 255;
/// Compression pointers followed in one name.
const MAX_JUMPS: usize = 64;

const HEADER: usize = 12;
const QR: u16 = 0x8000;
const OPCODE: u16 = 0x7800;
const TC: u16 = 0x0200;
const RD: u16 = 0x0100;
const RCODE: u8 = 0x0f;
const CLASS_IN: u16 = 1;
const TYPE_OPT: u16 = 41;

const ENDS: &str = "the reply ends inside a record";

/// One question for one record type of one name, under an ID the caller
/// draws at random.
#[derive(Clone, Debug)]
pub struct Query {
    id: u16,
    name: DnsName,
    record: RecordType,
}

/// What a reply that is the answer to a [`Query`] says.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Reply {
    /// The response code of the header, 0 for `NOERROR`, 1 for `FORMERR`
    /// and 3 for `NXDOMAIN`. The upper bits an EDNS0 record may add are not
    /// read.
    pub rcode: u8,
    /// The TC bit. The answer section of a truncated reply is not read, as
    /// the query is asked again over TCP.
    pub truncated: bool,
    /// The records of the six types of the class `IN` among the first
    /// [`MAX_RECORDS`] of the answer section, in their order.
    pub records: Vec<Record>,
    /// Whether the answer section held more than [`MAX_RECORDS`] records.
    pub capped: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Record {
    pub owner: PrintableName,
    pub data: Data,
}

/// The data of a record of one of the six types a check asks for.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Data {
    A(Ipv4Addr),
    Aaaa(Ipv6Addr),
    Cname(PrintableName),
    Ns(PrintableName),
    Mx {
        preference: u16,
        exchange: PrintableName,
    },
    /// The strings of the record joined with nothing between them.
    Txt(Printable),
}

/// Why bytes are not a reply to read.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BadReply {
    /// Not the answer to this query: longer than [`MAX_REPLY`], shorter
    /// than a header and its question, not a response, or another ID,
    /// opcode or question. A question whose name holds a compression
    /// pointer is another question, as a pointer there can only point into
    /// the header. The client drops it and waits on.
    NotOurs,
    /// The answer to this query, with bytes that break the format.
    Malformed(&'static str),
}

impl Query {
    #[must_use]
    pub fn new(id: u16, name: DnsName, record: RecordType) -> Self {
        Self { id, name, record }
    }

    /// The query with the RD bit and an EDNS0 record that offers
    /// [`UDP_PAYLOAD`] bytes, without the length a message over TCP starts
    /// with.
    #[must_use]
    pub fn to_bytes(&self) -> Vec<u8> {
        let name = self.name.as_str();
        let mut out = Vec::with_capacity(HEADER + name.len() + 2 + 4 + 11);
        for field in [self.id, RD, 1, 0, 0, 1] {
            out.extend(field.to_be_bytes());
        }
        for label in name.split('.') {
            out.push(label_len(label));
            out.extend(label.as_bytes());
        }
        out.push(0);
        out.extend(code(self.record).to_be_bytes());
        out.extend(CLASS_IN.to_be_bytes());
        out.push(0);
        for field in [TYPE_OPT, UDP_PAYLOAD, 0, 0, 0] {
            out.extend(field.to_be_bytes());
        }
        out
    }

    /// Reads `bytes` as the reply to this query. The header and the
    /// question decide whether it is the answer at all, then the answer
    /// section is read up to [`MAX_RECORDS`] records. The authority and
    /// additional sections, and bytes after the records read, are not read.
    ///
    /// A reply with no question is ours only as an error with no answer,
    /// as a server that does not know EDNS0 may answer `FORMERR` with a
    /// bare header. It gives its response code and no records.
    pub fn read_reply(&self, bytes: &[u8]) -> Result<Reply, BadReply> {
        if bytes.len() > MAX_REPLY {
            return Err(BadReply::NotOurs);
        }
        let (flags, answers, pos) = self.header(bytes).ok_or(BadReply::NotOurs)?;
        let rcode = rcode(flags);
        let truncated = flags & TC != 0;
        if truncated {
            return Ok(Reply {
                rcode,
                truncated,
                records: Vec::new(),
                capped: false,
            });
        }
        let read = answers.min(MAX_RECORDS);
        let mut records = Vec::with_capacity(read);
        let mut pos = pos;
        for _ in 0..read {
            let (record, next) = read_record(bytes, pos).map_err(BadReply::Malformed)?;
            records.extend(record);
            pos = next;
        }
        Ok(Reply {
            rcode,
            truncated,
            records,
            capped: answers > MAX_RECORDS,
        })
    }

    /// The flags, the number of answers and the offset after the question,
    /// when `bytes` start as a response to this query with its one
    /// question, or as an error response with no question and no answer,
    /// whose offset is then [`HEADER`].
    fn header(&self, bytes: &[u8]) -> Option<(u16, usize, usize)> {
        let field = |i: usize| Some(u16::from_be_bytes([*bytes.get(i)?, *bytes.get(i + 1)?]));
        let (id, flags, questions) = (field(0)?, field(2)?, field(4)?);
        let answers = usize::from(field(6)?);
        if id != self.id || flags & QR == 0 || flags & OPCODE != 0 {
            return None;
        }
        if questions == 0 && rcode(flags) != 0 && answers == 0 {
            return Some((flags, 0, HEADER));
        }
        if questions != 1 {
            return None;
        }
        let (name, pos) = read_name(bytes, HEADER).ok()?;
        let asked = self.name.as_str().split('.').map(str::as_bytes);
        let same_name = name.len() == asked.clone().count()
            && name
                .iter()
                .zip(asked)
                .all(|(a, b)| a.eq_ignore_ascii_case(b));
        let same_type = field(pos)? == code(self.record) && field(pos + 2)? == CLASS_IN;
        (same_name && same_type).then_some((flags, answers, pos + 4))
    }
}

/// Reads the record at `pos`, and the offset after it. A record of another
/// type or class is skipped by its length and gives no record.
fn read_record(msg: &[u8], pos: usize) -> Result<(Option<Record>, usize), &'static str> {
    let (owner, pos) = read_name(msg, pos)?;
    let Some(&[t0, t1, c0, c1, _, _, _, _, l0, l1]) = msg.get(pos..pos + 10) else {
        return Err(ENDS);
    };
    let (rtype, class) = (u16::from_be_bytes([t0, t1]), u16::from_be_bytes([c0, c1]));
    let start = pos + 10;
    let end = start + usize::from(u16::from_be_bytes([l0, l1]));
    let rdata = msg.get(start..end).ok_or(ENDS)?;
    if class != CLASS_IN {
        return Ok((None, end));
    }
    let data = match rtype {
        1 => Data::A(
            <[u8; 4]>::try_from(rdata)
                .ok()
                .ok_or("an A record of another length than 4 bytes")?
                .into(),
        ),
        28 => Data::Aaaa(
            <[u8; 16]>::try_from(rdata)
                .ok()
                .ok_or("an AAAA record of another length than 16 bytes")?
                .into(),
        ),
        5 => Data::Cname(name_filling(msg, start, end)?),
        2 => Data::Ns(name_filling(msg, start, end)?),
        15 => {
            let [hi, lo, ..] = *rdata else {
                return Err("an MX record shorter than its preference");
            };
            Data::Mx {
                preference: u16::from_be_bytes([hi, lo]),
                exchange: name_filling(msg, start + 2, end)?,
            }
        }
        16 => Data::Txt(txt(rdata)?),
        _ => return Ok((None, end)),
    };
    let owner = PrintableName::new(&owner);
    Ok((Some(Record { owner, data }), end))
}

/// The name at `start` of a record's data, which must end at `end`.
fn name_filling(msg: &[u8], start: usize, end: usize) -> Result<PrintableName, &'static str> {
    if start >= end {
        return Err("a record with no room for its name");
    }
    let (labels, after) = read_name(msg, start)?;
    if after != end {
        return Err("a name that does not fill its record");
    }
    Ok(PrintableName::new(&labels))
}

/// The strings of a TXT record's data joined, each a length byte and that
/// many bytes, which must fill the data. RFC 1035 gives a TXT record one
/// or more strings, so empty data is refused; an empty string is not.
fn txt(mut rdata: &[u8]) -> Result<Printable, &'static str> {
    if rdata.is_empty() {
        return Err("a TXT record with no string");
    }
    let mut joined = Vec::with_capacity(rdata.len());
    while let Some((&len, rest)) = rdata.split_first() {
        let (string, rest) = rest
            .split_at_checked(usize::from(len))
            .ok_or("a TXT string longer than its record")?;
        joined.extend(string);
        rdata = rest;
    }
    Ok(Printable::escape(&joined))
}

/// The labels of the name at `start`, without the root, and the offset
/// after its bytes at `start`.
///
/// A compression pointer must point before the start of the run of labels
/// it ends: the name's own start for the first pointer, and the target of
/// the pointer before it for every later one. So each jump goes further
/// back, and no pointer can lead back to one already followed. A pointer
/// into the 12 bytes of the header is refused, as no name starts there, so
/// a pointer in the question's name, which starts right after the header,
/// is always refused. A name is refused past [`MAX_NAME`] bytes or
/// [`MAX_JUMPS`] jumps, so the loop ends within 127 labels and 64 jumps
/// whatever the bytes say.
fn read_name(msg: &[u8], start: usize) -> Result<(Vec<&[u8]>, usize), &'static str> {
    let mut labels = Vec::new();
    let mut bytes = 1;
    let mut pos = start;
    let mut run = start;
    let mut after = None;
    let mut jumps = 0;
    loop {
        let len = *msg.get(pos).ok_or(ENDS)?;
        match len {
            0 => return Ok((labels, after.unwrap_or(pos + 1))),
            1..=0x3f => {
                let len = usize::from(len);
                let label = msg.get(pos + 1..pos + 1 + len).ok_or(ENDS)?;
                bytes += 1 + len;
                if bytes > MAX_NAME {
                    return Err("a name longer than 255 bytes");
                }
                labels.push(label);
                pos += 1 + len;
            }
            0xc0..=0xff => {
                let low = *msg.get(pos + 1).ok_or(ENDS)?;
                let target = usize::from(u16::from_be_bytes([len & 0x3f, low]));
                if target < HEADER {
                    return Err("a compression pointer into the header");
                }
                if target >= run {
                    return Err("a compression pointer that does not point back");
                }
                jumps += 1;
                if jumps > MAX_JUMPS {
                    return Err("a name with more than 64 compression pointers");
                }
                after.get_or_insert(pos + 2);
                run = target;
                pos = target;
            }
            _ => return Err("a label of another type than a length or a pointer"),
        }
    }
}

fn rcode(flags: u16) -> u8 {
    let [_, low] = flags.to_be_bytes();
    low & RCODE
}

#[expect(
    clippy::cast_possible_truncation,
    reason = "a DnsName holds labels of at most 63 bytes"
)]
fn label_len(label: &str) -> u8 {
    label.len() as u8
}

fn code(record: RecordType) -> u16 {
    match record {
        RecordType::A => 1,
        RecordType::Ns => 2,
        RecordType::Cname => 5,
        RecordType::Mx => 15,
        RecordType::Txt => 16,
        RecordType::Aaaa => 28,
    }
}

impl fmt::Display for Data {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::A(ip) => ip.fmt(f),
            Self::Aaaa(ip) => ip.fmt(f),
            Self::Cname(name) | Self::Ns(name) => name.fmt(f),
            Self::Txt(text) => text.fmt(f),
            Self::Mx {
                preference,
                exchange,
            } => write!(f, "{preference} {exchange}"),
        }
    }
}
