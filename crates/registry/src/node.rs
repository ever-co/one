//! An ordered YAML value and the emitter that writes it the way `0 ui` does.
//!
//! The registry is read by Ever Zero's local dashboard, which writes YAML with the `yaml` npm
//! package's defaults: block style, two-space indent, sequences indented under their key, plain
//! scalars whenever they are safe and double quotes otherwise. Emitting the same bytes is what lets
//! a hosted write and a local write of the same facts diff cleanly (rules R1, R40). Key order is
//! preserved through parse → merge → emit, and unknown keys survive (R8).

use std::fmt::Write as _;

use ever_one_yaml::{Refused, Yaml};

/// One YAML value. Maps keep their key order.
#[derive(Debug, Clone, PartialEq)]
pub enum Node {
    /// `null`.
    Null,
    /// `true` / `false`.
    Bool(bool),
    /// An integer.
    Int(i64),
    /// A float, kept as written.
    Float(String),
    /// A string.
    Str(String),
    /// A sequence.
    Seq(Vec<Node>),
    /// A mapping, in key order.
    Map(Vec<(String, Node)>),
}

/// Why a file cannot be read. The words read after the file's name ("ever.yml is not YAML: …",
/// "ever.yml uses a YAML anchor …"), name the rule, and say what to do.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{0}")]
pub struct ParseError(pub String);

impl Node {
    /// An empty map.
    #[must_use]
    pub const fn map() -> Self {
        Self::Map(Vec::new())
    }

    /// A string node.
    #[must_use]
    pub fn str(s: impl Into<String>) -> Self {
        Self::Str(s.into())
    }

    /// Parses one YAML document (an empty document is an empty map), under the limits every
    /// YAML file is read under ([`ever_one_yaml`]). The registry's writer never writes an anchor
    /// or an alias, so either is refused, never expanded.
    ///
    /// # Errors
    /// [`ParseError`] for malformed YAML, more than one document, an anchor or an alias, a key
    /// written twice, or a file past a limit.
    pub fn parse(text: &str) -> Result<Self, ParseError> {
        match ever_one_yaml::load(text) {
            Ok(None) => Ok(Self::map()),
            Ok(Some(doc)) => Self::from_yaml(doc),
            Err(refused) => Err(ParseError(refused.to_string())),
        }
    }

    fn from_yaml(y: Yaml) -> Result<Self, ParseError> {
        Ok(match y {
            Yaml::Null => Self::Null,
            Yaml::Boolean(b) => Self::Bool(b),
            Yaml::Integer(i) => Self::Int(i),
            Yaml::Real(r) => Self::Float(r),
            Yaml::String(s) => Self::Str(s),
            Yaml::Array(items) => Self::Seq(
                items
                    .into_iter()
                    .map(Self::from_yaml)
                    .collect::<Result<_, _>>()?,
            ),
            Yaml::Hash(h) => Self::Map(
                h.into_iter()
                    .map(|(k, v)| Ok((key_string(&k)?, Self::from_yaml(v)?)))
                    .collect::<Result<_, ParseError>>()?,
            ),
            Yaml::Alias(_) => return Err(ParseError(Refused::Anchors.to_string())),
            Yaml::BadValue => {
                return Err(ParseError(
                    "holds a value that is not what its tag says (`!!bool`, `!!int`, `!!float` or \
                     `!!null`): remove the tag or change the value"
                        .into(),
                ));
            }
        })
    }

    /// The value at `key` of a map.
    #[must_use]
    pub fn get(&self, key: &str) -> Option<&Self> {
        match self {
            Self::Map(entries) => entries.iter().find(|(k, _)| k == key).map(|(_, v)| v),
            _ => None,
        }
    }

    /// The string at `key`.
    #[must_use]
    pub fn get_str(&self, key: &str) -> Option<&str> {
        match self.get(key)? {
            Self::Str(s) => Some(s),
            _ => None,
        }
    }

    /// Sets `key` on a map (replacing in place, or appending at the end). No-op on non-maps.
    pub fn set(&mut self, key: &str, value: Self) {
        if let Self::Map(entries) = self {
            if let Some(slot) = entries.iter_mut().find(|(k, _)| k == key) {
                slot.1 = value;
            } else {
                entries.push((key.to_owned(), value));
            }
        }
    }

    /// Removes `key` from a map.
    pub fn remove(&mut self, key: &str) {
        if let Self::Map(entries) = self {
            entries.retain(|(k, _)| k != key);
        }
    }

    /// The map's keys.
    #[must_use]
    pub fn keys(&self) -> Vec<&str> {
        match self {
            Self::Map(entries) => entries.iter().map(|(k, _)| k.as_str()).collect(),
            _ => Vec::new(),
        }
    }

    /// A node from JSON (object keys in the JSON map's order; `null` stays `Null`, which a merge
    /// patch reads as "remove this key").
    #[must_use]
    pub fn from_json(value: &serde_json::Value) -> Self {
        use serde_json::Value;
        match value {
            Value::Null => Self::Null,
            Value::Bool(b) => Self::Bool(*b),
            Value::Number(n) => n
                .as_i64()
                .map_or_else(|| Self::Float(n.to_string()), Self::Int),
            Value::String(s) => Self::Str(s.clone()),
            Value::Array(items) => Self::Seq(items.iter().map(Self::from_json).collect()),
            Value::Object(map) => Self::Map(
                map.iter()
                    .map(|(k, v)| (k.clone(), Self::from_json(v)))
                    .collect(),
            ),
        }
    }

    /// The node as JSON (floats that JSON cannot hold become strings).
    #[must_use]
    pub fn to_json(&self) -> serde_json::Value {
        use serde_json::Value;
        match self {
            Self::Null => Value::Null,
            Self::Bool(b) => Value::Bool(*b),
            Self::Int(i) => Value::from(*i),
            Self::Float(f) => f
                .parse::<f64>()
                .ok()
                .and_then(serde_json::Number::from_f64)
                .map_or_else(|| Value::String(f.clone()), Value::Number),
            Self::Str(s) => Value::String(s.clone()),
            Self::Seq(items) => Value::Array(items.iter().map(Self::to_json).collect()),
            Self::Map(entries) => Value::Object(
                entries
                    .iter()
                    .map(|(k, v)| (k.clone(), v.to_json()))
                    .collect(),
            ),
        }
    }

    /// Emits the node as a YAML document (ending in a newline).
    #[must_use]
    pub fn to_yaml(&self) -> String {
        let mut out = String::new();
        match self {
            Self::Map(entries) if !entries.is_empty() => emit_map(&mut out, entries, 0),
            Self::Seq(items) if !items.is_empty() => emit_seq(&mut out, items, 0),
            other => {
                out.push_str(&inline(other).unwrap_or_default());
                out.push('\n');
            }
        }
        out
    }
}

fn key_string(k: &Yaml) -> Result<String, ParseError> {
    Ok(match k {
        Yaml::String(s) | Yaml::Real(s) => s.clone(),
        Yaml::Integer(i) => i.to_string(),
        Yaml::Boolean(b) => b.to_string(),
        Yaml::Null => "null".into(),
        _ => {
            return Err(ParseError(
                "uses a list or a mapping as a key: write each key as text".into(),
            ));
        }
    })
}

/// The one-line form of a node, when it has one.
fn inline(node: &Node) -> Option<String> {
    Some(match node {
        Node::Null => "null".into(),
        Node::Bool(b) => b.to_string(),
        Node::Int(i) => i.to_string(),
        Node::Float(f) => f.clone(),
        Node::Str(s) => scalar(s),
        Node::Seq(items) if items.is_empty() => "[]".into(),
        Node::Map(entries) if entries.is_empty() => "{}".into(),
        Node::Seq(_) | Node::Map(_) => return None,
    })
}

fn pad(out: &mut String, indent: usize) {
    for _ in 0..indent {
        out.push(' ');
    }
}

fn emit_map(out: &mut String, entries: &[(String, Node)], indent: usize) {
    for (i, (key, value)) in entries.iter().enumerate() {
        // The first key of a map that is a sequence item continues the `- ` line.
        if i > 0 || !out.ends_with("- ") {
            pad(out, indent);
        }
        out.push_str(&scalar(key));
        out.push(':');
        emit_value(out, value, indent);
    }
}

fn emit_value(out: &mut String, value: &Node, indent: usize) {
    if let Some(one_line) = inline(value) {
        out.push(' ');
        out.push_str(&one_line);
        out.push('\n');
        return;
    }
    out.push('\n');
    match value {
        Node::Map(entries) => emit_map(out, entries, indent + 2),
        Node::Seq(items) => emit_seq(out, items, indent + 2),
        _ => {}
    }
}

fn emit_seq(out: &mut String, items: &[Node], indent: usize) {
    for item in items {
        pad(out, indent);
        out.push_str("- ");
        match item {
            Node::Map(entries) if !entries.is_empty() => emit_map(out, entries, indent + 2),
            Node::Seq(inner) if !inner.is_empty() => {
                out.push('\n');
                emit_seq(out, inner, indent + 2);
            }
            other => {
                out.push_str(&inline(other).unwrap_or_default());
                out.push('\n');
            }
        }
    }
}

/// Words a YAML 1.2 core-schema reader would not read back as a string.
fn is_reserved(s: &str) -> bool {
    matches!(
        s,
        "true"
            | "True"
            | "TRUE"
            | "false"
            | "False"
            | "FALSE"
            | "null"
            | "Null"
            | "NULL"
            | "~"
            | ".inf"
            | ".Inf"
            | ".INF"
            | "-.inf"
            | "-.Inf"
            | "-.INF"
            | "+.inf"
            | ".nan"
            | ".NaN"
            | ".NAN"
    ) || looks_numeric(s)
}

fn looks_numeric(s: &str) -> bool {
    let body = s.strip_prefix(['-', '+']).unwrap_or(s);
    if body.is_empty() {
        return false;
    }
    if let Some(hex) = body.strip_prefix("0x") {
        return !hex.is_empty() && hex.chars().all(|c| c.is_ascii_hexdigit());
    }
    if let Some(oct) = body.strip_prefix("0o") {
        return !oct.is_empty() && oct.chars().all(|c| ('0'..='7').contains(&c));
    }
    let mut digits = 0;
    let mut dots = 0;
    let mut exp = false;
    let mut prev = ' ';
    for c in body.chars() {
        match c {
            '0'..='9' => digits += 1,
            '.' if !exp => dots += 1,
            'e' | 'E' if digits > 0 && !exp => exp = true,
            '-' | '+' if exp && matches!(prev, 'e' | 'E') => {}
            _ => return false,
        }
        prev = c;
    }
    digits > 0 && dots <= 1
}

/// Whether `s` can be written as a plain (unquoted) scalar and read back as the same string.
fn plain_ok(s: &str) -> bool {
    let Some(first) = s.chars().next() else {
        return false;
    };
    if s.starts_with(' ') || s.ends_with(' ') || s.ends_with(':') {
        return false;
    }
    if matches!(
        first,
        '-' | '?'
            | ':'
            | ','
            | '['
            | ']'
            | '{'
            | '}'
            | '#'
            | '&'
            | '*'
            | '!'
            | '|'
            | '>'
            | '\''
            | '"'
            | '%'
            | '@'
            | '`'
    ) {
        // `-x`, `?x`, `:x` are plain in YAML, but only when not followed by a space.
        let second = s.chars().nth(1);
        let indicator_ok = matches!(first, '-' | '?' | ':') && second.is_some_and(|c| c != ' ');
        if !indicator_ok {
            return false;
        }
    }
    if s.contains(": ") || s.contains(" #") || s.chars().any(char::is_control) {
        return false;
    }
    !is_reserved(s)
}

/// A string scalar: plain when safe, double-quoted otherwise.
#[must_use]
pub fn scalar(s: &str) -> String {
    if plain_ok(s) {
        return s.to_owned();
    }
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\t' => out.push_str("\\t"),
            '\r' => out.push_str("\\r"),
            c if c.is_control() => {
                let _ = write!(out, "\\u{:04x}", u32::from(c));
            }
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

#[cfg(test)]
mod tests {
    use super::{Node, scalar};

    /// A registry file nested 50,000 levels deep (100 KB) is refused, on a 2 MiB stack (a tokio
    /// worker's, where a file read from the team's repository is parsed): it is never read by a
    /// loader that recurses once per level and overflows the stack, which aborts the server. A
    /// file nested 100 levels still reads.
    #[test]
    fn a_deeply_nested_file_is_refused_without_recursing() {
        let on_a_small_stack = |text: String| {
            std::thread::Builder::new()
                .stack_size(2 << 20)
                .spawn(move || Node::parse(&text).map(|_| ()))
                .unwrap()
                .join()
                .unwrap()
        };
        let got = on_a_small_stack(format!("{}x", "- ".repeat(50_000)));
        assert!(
            matches!(&got, Err(e) if e.0.contains("deeper than 128")),
            "{got:?}"
        );
        let within = format!("x-deep:\n  {}x\n", "- ".repeat(100));
        assert_eq!(on_a_small_stack(within), Ok(()));
    }

    /// An alias is refused, never expanded: the registry's writer never writes one, and the loader
    /// copies what an anchor holds at each alias, so a few lines of nested aliases would grow into
    /// millions of nodes in the server's memory.
    #[test]
    fn an_alias_is_refused_not_expanded() {
        let laughs = "a: &a [x, x, x, x, x, x, x, x, x, x]\nb: &b [*a, *a, *a, *a, *a, *a, *a, *a, *a, *a]\nc: [*b, *b, *b, *b, *b, *b, *b, *b, *b, *b]\n";
        let got = Node::parse(laughs).map(|node| node.to_yaml().len());
        assert!(matches!(&got, Err(e) if e.0.contains("alias")), "{got:?}");
    }

    /// Each refusal reads after the file's name, names the rule and says what to do: a refused file
    /// is valid YAML that Ever One does not read, not "invalid YAML", and `ever.yml` is written by
    /// hand. An anchor alone is refused as an alias is, and a key written twice is named in plain
    /// words.
    #[test]
    fn each_refusal_reads_after_the_files_name_and_says_what_to_do() {
        let said = |text: &str| {
            Node::parse(text)
                .map(|_| ())
                .map_err(|e| format!("ever.yml {e}"))
        };
        let anchors =
            || {
                Err("ever.yml uses a YAML anchor (`&name`) or alias (`*name`), which Ever One does \
                 not read in this file: write each value out in full"
                .to_owned())
            };
        assert_eq!(
            said("defaults: &d {target: ever}\nstaging: *d\n"),
            anchors()
        );
        assert_eq!(said("defaults: &d {target: ever}\n"), anchors());
        assert_eq!(
            said(&format!("x: {}x{}\n", "[".repeat(129), "]".repeat(129))),
            Err(
                "ever.yml nests deeper than 128 levels, the most Ever One reads in a YAML \
                 file: nest its values less deeply"
                    .to_owned()
            )
        );
        assert_eq!(
            said("name: a\nname: b\n"),
            Err("ever.yml names `name` twice in one mapping: keep one of them".to_owned())
        );
        assert_eq!(
            said("name: a\n---\nname: b\n"),
            Err(
                "ever.yml holds more than one YAML document: keep one document in the file"
                    .to_owned()
            )
        );
        let syntax = said("name: [").unwrap_err();
        assert!(syntax.starts_with("ever.yml is not YAML: "), "{syntax}");
    }

    /// A file over the byte limit that every YAML file is read under (256 KiB) is refused before
    /// it is read. The registry's files are a few kilobytes.
    #[test]
    fn a_file_past_the_byte_limit_is_refused() {
        let big = format!("notes: {}\n", "x".repeat(300 * 1024));
        let got = Node::parse(&big).map(|_| ());
        assert!(
            matches!(&got, Err(e) if e.0.contains("larger than")),
            "{got:?}"
        );
    }

    #[test]
    fn scalars_quote_only_when_needed() {
        assert_eq!(scalar("acme-careers"), "acme-careers");
        assert_eq!(scalar("careers.acme.example"), "careers.acme.example");
        assert_eq!(
            scalar("Imported from the site; warm, candidate-first tone."),
            "Imported from the site; warm, candidate-first tone."
        );
        assert_eq!(scalar("true"), "\"true\"");
        assert_eq!(scalar("1.0"), "\"1.0\"");
        assert_eq!(scalar("007"), "\"007\"");
        assert_eq!(scalar("a: b"), "\"a: b\"");
        assert_eq!(scalar("# x"), "\"# x\"");
        assert_eq!(scalar(""), "\"\"");
        assert_eq!(
            scalar("@ever-zero/kit-default"),
            "\"@ever-zero/kit-default\""
        );
        assert_eq!(scalar("-x"), "-x");
        assert_eq!(scalar("- x"), "\"- x\"");
        assert_eq!(scalar("line\nbreak"), "\"line\\nbreak\"");
    }

    #[test]
    fn every_scalar_reads_back_as_itself() {
        for s in [
            "true",
            "1.0",
            "a: b",
            "",
            "x\"y",
            "back\\slash",
            "-x",
            "~",
            "0x1f",
            "yes",
        ] {
            let doc = Node::Map(vec![("k".into(), Node::str(s))]).to_yaml();
            assert_eq!(Node::parse(&doc).unwrap().get_str("k"), Some(s), "{doc}");
        }
    }

    #[test]
    fn nested_maps_and_sequences_emit_in_block_style() {
        let n = Node::Map(vec![
            (
                "members".into(),
                Node::Seq(vec![Node::Map(vec![
                    ("handle".into(), Node::str("alice")),
                    ("role".into(), Node::str("owner")),
                ])]),
            ),
            ("empty".into(), Node::map()),
            (
                "list".into(),
                Node::Seq(vec![Node::str("a"), Node::str("b")]),
            ),
        ]);
        assert_eq!(
            n.to_yaml(),
            "members:\n  - handle: alice\n    role: owner\nempty: {}\nlist:\n  - a\n  - b\n"
        );
    }
}
