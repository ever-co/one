//! Rendering helpers every provider shares (plan §2): `{field}` interpolation over allow-listed
//! fields only, truncation, and the light markup conversions chat providers need.

use std::cell::Cell;
use std::collections::BTreeMap;

use serde_json::Value;

use crate::EventSpec;

/// Subject fields every template may name besides its allow-list: the ids the router itself reads
/// (`project`, `environment`, `resource`), which are not content.
pub const SUBJECT_FIELDS: [&str; 3] = ["project", "environment", "resource"];

/// The `{field}` placeholders of `template`, in order.
#[must_use]
pub fn placeholders(template: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let mut rest = template;
    while let Some(start) = rest.find('{') {
        let after = &rest[start + 1..];
        let Some(end) = after.find('}') else { break };
        let name = &after[..end];
        if !name.is_empty()
            && name
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '.')
        {
            out.push(name);
        }
        rest = &after[end + 1..];
    }
    out
}

/// A JSON scalar as text (`null`, objects and arrays have none).
#[must_use]
pub fn scalar_text(value: &Value) -> Option<String> {
    match value {
        Value::String(s) => Some(s.clone()),
        Value::Number(n) => Some(n.to_string()),
        Value::Bool(b) => Some(b.to_string()),
        _ => None,
    }
}

/// The value at a dotted path (`target.name`).
fn at<'a>(data: &'a Value, path: &str) -> Option<&'a Value> {
    path.split('.').try_fold(data, |v, key| v.get(key))
}

/// The event's allow-listed fields as text: only the fields `spec` lists, and only scalars.
#[must_use]
pub fn allowed_values(spec: &EventSpec, data: &Value) -> BTreeMap<String, String> {
    spec.fields
        .iter()
        .filter_map(|(field, _)| {
            at(data, field)
                .and_then(scalar_text)
                .map(|v| ((*field).to_owned(), v))
        })
        .collect()
}

/// `template` with each `{field}` replaced by its value; a field without one reads as nothing.
#[must_use]
pub fn interpolate(template: &str, values: &BTreeMap<String, String>) -> String {
    fill(template, values, |value, out| {
        if let Some(value) = value {
            out.push_str(value);
        }
    })
}

/// A link's path: `template` filled like [`interpolate`], each value percent-encoded as one path
/// segment, so a `/`, `?`, `#` or space in a value stays inside its segment. `None` when a value is
/// missing, empty, `.` or `..`: encoding cannot stop those from emptying a segment or moving the
/// link up a level (a URL parser reads `%2e%2e` as `..` too), so the notice goes without a link
/// rather than with a wrong one.
#[must_use]
pub fn interpolate_link(template: &str, values: &BTreeMap<String, String>) -> Option<String> {
    let usable = Cell::new(true);
    let path = fill(template, values, |value, out| match value {
        Some(value) if !matches!(value, "" | "." | "..") => encode_segment(value, out),
        _ => usable.set(false),
    });
    usable.get().then_some(path)
}

/// `value` percent-encoded into `out`: only RFC 3986's unreserved characters (`A-Z a-z 0-9 - . _
/// ~`) stay as they are; every other byte of its UTF-8 becomes `%XX`.
fn encode_segment(value: &str, out: &mut String) {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    for byte in value.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_' | b'~') {
            out.push(char::from(byte));
        } else {
            out.push('%');
            out.push(char::from(HEX[usize::from(byte >> 4)]));
            out.push(char::from(HEX[usize::from(byte & 0x0F)]));
        }
    }
}

/// `template` with each `{field}` replaced by `put(its value)`, `None` when it has none.
fn fill(
    template: &str,
    values: &BTreeMap<String, String>,
    put: impl Fn(Option<&str>, &mut String),
) -> String {
    let mut out = String::with_capacity(template.len());
    let mut rest = template;
    while let Some(start) = rest.find('{') {
        out.push_str(&rest[..start]);
        let after = &rest[start + 1..];
        match after.find('}') {
            Some(end) if placeholders(&rest[start..=start + 1 + end]).len() == 1 => {
                put(values.get(&after[..end]).map(String::as_str), &mut out);
                rest = &after[end + 1..];
            }
            _ => {
                out.push('{');
                rest = after;
            }
        }
    }
    out.push_str(rest);
    out.trim().to_owned()
}

/// `text` cut to at most `max` characters, ending with `…` when cut.
#[must_use]
pub fn truncate(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        return text.to_owned();
    }
    let mut out: String = text.chars().take(max.saturating_sub(1)).collect();
    out.push('…');
    out
}

/// `text` with HTML's special characters escaped.
#[must_use]
pub fn escape_html(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            _ => out.push(c),
        }
    }
    out
}

/// Plain text as HTML: escaped, line breaks kept.
#[must_use]
pub fn to_html(text: &str) -> String {
    escape_html(text).replace('\n', "<br>")
}

/// Plain text as Slack's mrkdwn: `&`, `<` and `>` escaped, so a value never becomes a mention or a
/// link.
#[must_use]
pub fn to_slack_mrkdwn(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

/// A notice as plain text: its title, summary, fields and links, one per line.
#[must_use]
pub fn to_plain(notice: &crate::Notice) -> String {
    let mut out = notice.title.clone();
    if !notice.summary.is_empty() {
        out.push('\n');
        out.push_str(&notice.summary);
    }
    for field in &notice.fields {
        out.push('\n');
        out.push_str(&field.label);
        out.push_str(": ");
        out.push_str(&field.value);
    }
    for link in &notice.links {
        out.push('\n');
        out.push_str(&link.label);
        out.push_str(": ");
        out.push_str(&link.url);
    }
    out
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use super::{
        escape_html, interpolate, interpolate_link, placeholders, to_slack_mrkdwn, truncate,
    };

    /// A value put into a link is one percent-encoded path segment, so a name with a slash, a query
    /// or a fragment cannot point the link somewhere else. Text templates keep the value as it is
    /// (the control).
    #[test]
    fn a_link_value_is_one_encoded_segment() {
        let values = BTreeMap::from([
            ("kind".to_owned(), "server".to_owned()),
            ("id".to_owned(), "box one/../2?tab=x#y".to_owned()),
            ("name".to_owned(), "caf\u{e9}~_-.".to_owned()),
        ]);
        assert_eq!(
            interpolate_link("/discovery/{kind}/{id}?tab=adopted", &values).as_deref(),
            Some("/discovery/server/box%20one%2F..%2F2%3Ftab%3Dx%23y?tab=adopted")
        );
        assert_eq!(
            interpolate_link("/{name}", &values).as_deref(),
            Some("/caf%C3%A9~_-.")
        );
        // What would empty a segment or climb gives no link.
        for bad in ["", ".", ".."] {
            let values = BTreeMap::from([("id".to_owned(), bad.to_owned())]);
            assert_eq!(
                interpolate_link("/discovery/x/{id}", &values),
                None,
                "{bad:?}"
            );
        }
        assert_eq!(
            interpolate_link("/discovery/x/{id}", &BTreeMap::new()),
            None,
            "a missing value"
        );
        let dots = BTreeMap::from([("id".to_owned(), "...".to_owned())]);
        assert_eq!(
            interpolate_link("/discovery/x/{id}", &dots).as_deref(),
            Some("/discovery/x/..."),
            "three dots are a name"
        );
        assert_eq!(
            interpolate_link("/settings/team", &BTreeMap::new()).as_deref(),
            Some("/settings/team"),
            "a link without placeholders"
        );
        assert_eq!(
            interpolate("{id}", &values),
            "box one/../2?tab=x#y",
            "a title keeps the text"
        );
    }

    #[test]
    fn placeholders_are_read_and_filled() {
        assert_eq!(
            placeholders("Deploy of {resource_name} to {env.name} failed {}"),
            ["resource_name", "env.name"]
        );
        let values = BTreeMap::from([("resource_name".to_owned(), "web".to_owned())]);
        assert_eq!(
            interpolate("Deploy of {resource_name} to {missing} failed", &values),
            "Deploy of web to  failed"
        );
        // A brace that is not a placeholder stays text.
        assert_eq!(
            interpolate("{ not one } {resource_name}", &values),
            "{ not one } web"
        );
    }

    #[test]
    fn text_is_cut_and_escaped() {
        assert_eq!(truncate("abcdef", 4), "abc…");
        assert_eq!(truncate("abc", 4), "abc");
        assert_eq!(
            escape_html("<b>&\"'</b>"),
            "&lt;b&gt;&amp;&quot;&#39;&lt;/b&gt;"
        );
        assert_eq!(
            to_slack_mrkdwn("<!channel> & co"),
            "&lt;!channel&gt; &amp; co"
        );
    }
}
