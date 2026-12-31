//! JSONC syntax for worker settings. Preserve source lines and token boundaries.
//! `serde_json` still parses every JSON token. Only comments and a single
//! trailing comma after a value may be treated as whitespace.
use super::Lines;
use serde_json::Value;

fn comment(s: &[u8]) -> Option<usize> {
    let tail = s.get(2..)?;
    match s[1] {
        b'/' => Some(
            2 + tail
                .iter()
                .position(|b| matches!(b, b'\r' | b'\n'))
                .unwrap_or(tail.len()),
        ),
        b'*' => Some(4 + tail.windows(2).position(|w| w == b"*/")?),
        _ => None,
    }
}

fn string_end(s: &[u8]) -> Option<usize> {
    let mut at = 1;
    while let Some(&b) = s.get(at) {
        match b {
            b'"' => return Some(at + 1),
            b'\\' => at += 2,
            _ => at += 1,
        }
    }
    None
}

// Every member contributes one structural colon. If a reader silently kept
// only the last occurrence of a key, even an escaped one, the counts differ.
fn members(value: &Value) -> usize {
    match value {
        Value::Array(a) => a.iter().map(members).sum(),
        Value::Object(o) => o.len() + o.values().map(members).sum::<usize>(),
        _ => 0,
    }
}

pub(super) fn read(bytes: &[u8], comments: bool) -> Option<(Value, Lines)> {
    std::str::from_utf8(bytes).ok()?;
    let mut clean = bytes.to_vec();
    let mut at = 0;
    let mut line = 1;
    let mut previous = None;
    let mut comma = None;
    let mut quoted = None;
    let mut count = 0;
    let mut lines = Lines::default();
    while at < bytes.len() {
        let c = clean[at];
        if c == b'/' && comments {
            let end = at + comment(&bytes[at..])?;
            for b in &mut clean[at..end] {
                if *b != b'\n' && *b != b'\r' {
                    *b = b' ';
                }
            }
        }
        let c = clean[at];
        if c == b'\n' || (c == b'\r' && clean.get(at + 1) != Some(&b'\n')) {
            line += 1;
        }
        if matches!(c, b' ' | b'\r' | b'\n' | b'\t') {
            at += 1;
            continue;
        }
        if matches!(c, b']' | b'}')
            && let Some(index) = comma
        {
            clean[index] = b' ';
        }
        comma =
            if comments && c == b',' && !matches!(previous, None | Some(b'[' | b'{' | b',' | b':'))
            {
                Some(at)
            } else {
                None
            };
        if c == b':' {
            count += 1;
            let (key, number) = quoted.take()?;
            let key: String = serde_json::from_slice(key).ok()?;
            lines.observe(&key, number);
        }
        if c == b'"' {
            let end = at + string_end(&bytes[at..])?;
            quoted = Some((&bytes[at..end], line));
            at = end;
        } else {
            at += 1;
        }
        previous = Some(c);
    }
    let value: Value = serde_json::from_slice(&clean).ok()?;
    (members(&value) == count).then_some((value, lines))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn ignore_comment_tokens_inside_strings_and_keep_line_numbers() {
        let src = br#"{
           /* "main": "worker/old.js", */
           "ma\u0069n" /* exact entry */ : "./dist/index.js",
           "ignored":"https://test.invalid/\"//*/\\", // "main":
           "entries": [0, true, null, "*/", {}, [], /* final */ ],
           "assets": {
              "directory": "public", // directory
           },
        } // end"#;
        let (value, lines) = read(src, true).unwrap();
        assert_eq!(lines.get("main"), Some(3));
        assert_eq!(lines.get("directory"), Some(7));
        assert_eq!(value["main"], "./dist/index.js");
        assert_eq!(value["entries"].as_array().unwrap().len(), 6);
        assert!(read(src, false).is_none());
    }
    #[test]
    fn reject_ambiguity_unfinished_comments_and_missing_values() {
        for input in [
            r#"{"main":"x","ma\u0069n":"y"}"#,
            r#"{"a":[{"b":0,"b":1}]}"#,
            r#"{"x":1/*...*/2}"#,
            r#"{"x":tr//ok
ue}"#,
            r#"{"x":,}"#,
            r#"{,}"#,
            r#"[ , ]"#,
            r#"[1,,]"#,
            r#"{"a":1}/* unfinished"#,
            r#""a\""#,
        ] {
            assert!(read(input.as_bytes(), true).is_none(), "{input}");
        }
        assert!(read(b"{ /*\xff*/ }", true).is_none());
        assert!(read(br#"{"a":1,}"#, false).is_none());
        let (_, lines) = read(b"{\"main\":\"x\",\r\n\"other\":{\"main\":2}}", true).unwrap();
        assert_eq!(lines.get("main"), None);
    }
}
