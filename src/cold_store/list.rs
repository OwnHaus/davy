//! The little XML a store sends: one page of ListObjectsV2 and the code
//! of an error. Only the elements Davy needs are read, by name.

/// The most entries one page holds, as Davy asks for with `max-keys`
/// and as S3 gives at most: more in an answer are left out.
pub const PAGE: usize = 1000;

/// One page of a ListObjectsV2 answer.
#[derive(Debug, PartialEq, Eq)]
pub struct Page {
    /// The keys and sizes, at most [`PAGE`].
    pub entries: Vec<(String, u64)>,
    /// The token of the next page, when the store says there is one.
    pub next: Option<String>,
}

/// The keys and sizes in a ListObjectsV2 answer, at most [`PAGE`], and the
/// token of the next page. An entry without a key or a size is left out.
pub fn parse(xml: &str) -> Page {
    let entries = xml
        .split("<Contents>")
        .skip(1)
        .filter_map(|entry| {
            let entry = entry.split("</Contents>").next()?;
            let key = tag(entry, "Key")?;
            let size = tag(entry, "Size")?.parse().ok()?;
            Some((key, size))
        })
        .take(PAGE)
        .collect();
    let truncated = tag(xml, "IsTruncated").is_some_and(|t| t == "true");
    let next = tag(xml, "NextContinuationToken").filter(|t| truncated && !t.is_empty());
    Page { entries, next }
}

/// The text of the first `<name>` element in `xml`, unescaped.
pub fn tag(xml: &str, name: &str) -> Option<String> {
    let open = format!("<{name}>");
    let close = format!("</{name}>");
    let start = xml.find(&open)? + open.len();
    let len = xml[start..].find(&close)?;
    unescape(&xml[start..start + len])
}

/// `text` with the five named entities and numeric references replaced.
/// An unknown or broken entity makes the whole text unreadable.
fn unescape(text: &str) -> Option<String> {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(at) = rest.find('&') {
        out.push_str(&rest[..at]);
        let end = rest[at..].find(';')? + at;
        let entity = &rest[at + 1..end];
        let c = match entity {
            "amp" => '&',
            "lt" => '<',
            "gt" => '>',
            "quot" => '"',
            "apos" => '\'',
            _ => {
                let n = if let Some(hex) = entity.strip_prefix("#x") {
                    u32::from_str_radix(hex, 16).ok()?
                } else {
                    entity.strip_prefix('#')?.parse().ok()?
                };
                char::from_u32(n)?
            }
        };
        out.push(c);
        rest = &rest[end + 1..];
    }
    out.push_str(rest);
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_listing_gives_its_keys_and_sizes() {
        let xml = "<?xml version=\"1.0\"?><ListBucketResult><Name>b</Name>\
            <Contents><Key>p/a&amp;b.dlc</Key><Size>12</Size></Contents>\
            <Contents><Key>p/no-size</Key></Contents>\
            <Contents><Key>p/&#x41;&#66;</Key><LastModified>x</LastModified><Size>3</Size></Contents>\
            </ListBucketResult>";
        let page = parse(xml);
        assert_eq!(
            page.entries,
            [("p/a&b.dlc".to_owned(), 12), ("p/AB".to_owned(), 3)]
        );
        assert_eq!(page.next, None);
    }

    #[test]
    fn a_page_holds_at_most_a_thousand_entries_and_names_the_next() {
        let entry = "<Contents><Key>k</Key><Size>1</Size></Contents>";
        let xml = format!(
            "<ListBucketResult><IsTruncated>true</IsTruncated>{}\
             <NextContinuationToken>t&amp;1</NextContinuationToken></ListBucketResult>",
            entry.repeat(PAGE + 5)
        );
        let page = parse(&xml);
        assert_eq!(page.entries.len(), PAGE);
        assert_eq!(page.next.as_deref(), Some("t&1"));
        // A token is followed only when the page says it is cut.
        let done = xml.replace("<IsTruncated>true", "<IsTruncated>false");
        assert_eq!(parse(&done).next, None);
    }

    #[test]
    fn a_broken_entity_reads_as_nothing() {
        assert_eq!(tag("<Code>a&bogus;</Code>", "Code"), None);
        assert_eq!(tag("<Code>a&amp</Code>", "Code"), None);
        assert_eq!(
            tag("<Code>AccessDenied</Code>", "Code").as_deref(),
            Some("AccessDenied")
        );
        assert_eq!(tag("<Code>open", "Code"), None);
    }
}
