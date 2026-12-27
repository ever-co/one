//! Just enough XML for Route 53's answers: elements by name (never nested in themselves where
//! they are read here), their text, and escaping for what is sent.

/// The contents of each `<tag>…</tag>` in `xml`, in order.
pub(crate) fn all<'a>(xml: &'a str, tag: &str) -> Vec<&'a str> {
    let open = format!("<{tag}");
    let close = format!("</{tag}>");
    let mut out = Vec::new();
    let mut rest = xml;
    while let Some(at) = rest.find(&open) {
        let after = &rest[at + open.len()..];
        // `<ResourceRecord>` is not `<ResourceRecords>`.
        let Some(next) = after.chars().next() else {
            break;
        };
        if !(next == '>' || next.is_whitespace()) {
            rest = after;
            continue;
        }
        let Some(start) = after.find('>') else {
            break;
        };
        let body = &after[start + 1..];
        let Some(end) = body.find(&close) else {
            break;
        };
        out.push(&body[..end]);
        rest = &body[end + close.len()..];
    }
    out
}

/// The contents of the first `<tag>…</tag>`.
pub(crate) fn first<'a>(xml: &'a str, tag: &str) -> Option<&'a str> {
    all(xml, tag).into_iter().next()
}

/// The text of the first `<tag>…</tag>`, unescaped and trimmed.
pub(crate) fn text(xml: &str, tag: &str) -> Option<String> {
    first(xml, tag).map(|t| unescape(t.trim()))
}

fn unescape(s: &str) -> String {
    s.replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&apos;", "'")
        .replace("&amp;", "&")
}

/// `s` as element text.
pub(crate) fn escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

#[cfg(test)]
mod tests {
    use super::{all, escape, text};

    #[test]
    fn elements_are_read_by_their_exact_name() {
        let xml = "<ResourceRecords><ResourceRecord><Value>a &amp; b</Value></ResourceRecord>\
                   <ResourceRecord><Value>c</Value></ResourceRecord></ResourceRecords>";
        assert_eq!(all(xml, "ResourceRecord").len(), 2);
        assert_eq!(all(xml, "ResourceRecords").len(), 1);
        assert_eq!(text(xml, "Value").as_deref(), Some("a & b"));
        assert_eq!(
            text("<Root xmlns=\"x\"><Name> n </Name></Root>", "Root"),
            Some("<Name> n </Name>".into())
        );
        assert_eq!(text("<NameServers/>", "Name"), None);
        assert_eq!(escape("\"a<b&c\""), "\"a&lt;b&amp;c\"");
    }
}
