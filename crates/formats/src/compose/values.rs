//! A Compose file's YAML as `serde_norway`'s [`Value`], built from the events of the pass that
//! bounds the file ([`ever_one_yaml::build_compose`], aliases bounded): one parser decides what the
//! file holds. `libyaml`, `serde_norway`'s parser, reads YAML 1.1, where U+0085, U+2028 and U+2029
//! also end a line, so a line that is a comment to the pass would be YAML to it.
//!
//! Scalars read as `serde_norway` reads them into a [`Value`] ([`ever_one_yaml::typed`], which
//! the stack's reader shares): a plain scalar with no tag is null, a boolean, an integer, a float
//! or text; a quoted or block one is text; `!!bool`, `!!int`, `!!float` and `!!null` read
//! strictly whatever the style; a local tag (`!reset`) is a [`Value::Tagged`] around the value;
//! any other tag is ignored. A key written twice is refused, and an integer past 64 bits. The
//! Compose reader reads Compose's own tags before a value is built ([`compose`]), so no local tag
//! reaches it there.

use ever_one_yaml::{Aliases, Build, Refused, Scalar, TScalarStyle, Tag};
use serde_norway::value::{Tag as ValueTag, TaggedValue};
use serde_norway::{Mapping, Value};

use crate::ReadError;

/// `text`'s one document as the Compose reader reads it (null for a file with no document):
/// Compose's own tags read as Compose reads them in one file ([`ever_one_yaml::build_compose`]):
/// `!override X` is `X`, `!reset X` leaves its key out, and any other local tag is refused, as is a
/// merge (`<<`) of a tagged value.
///
/// # Errors
/// [`ReadError::Syntax`] for a file the pass refuses, a tag Compose does not read so, or a value
/// `serde_norway` would refuse.
pub(super) fn compose(text: &str) -> Result<Value, ReadError> {
    Ok(ever_one_yaml::build_compose(text, Aliases::Bounded, &mut Values)?.unwrap_or(Value::Null))
}

/// `text`'s one document as `serde_norway` reads it, local tags kept around their values: what
/// the equivalence tests compare.
#[cfg(test)]
fn value(text: &str) -> Result<Value, ReadError> {
    Ok(ever_one_yaml::build(text, Aliases::Bounded, &mut Values)?.unwrap_or(Value::Null))
}

impl From<Refused> for ReadError {
    /// A YAML file refused by the limits every YAML file is read under: the parser's own words,
    /// or the limit's after "the file".
    fn from(refused: Refused) -> Self {
        match refused {
            Refused::Syntax(why) => Self::Syntax(why),
            other => Self::Syntax(format!("the file {other}")),
        }
    }
}

/// Builds [`Value`]s.
struct Values;

impl Build for Values {
    type Node = Value;
    type Error = ReadError;

    fn scalar(
        &mut self,
        text: &str,
        style: TScalarStyle,
        tag: Option<&Tag>,
    ) -> Result<Value, ReadError> {
        let (scalar, local) = ever_one_yaml::typed(text, style, tag)?;
        let value = match scalar {
            Scalar::Null => Value::Null,
            Scalar::Bool(b) => Value::Bool(b),
            Scalar::Unsigned(n) => Value::Number(n.into()),
            Scalar::Negative(n) => Value::Number(n.into()),
            Scalar::Float(f) => Value::Number(f.into()),
            Scalar::Text => Value::String(text.to_owned()),
        };
        Ok(match local {
            Some(tag) => tagged(tag, value),
            None => value,
        })
    }

    fn sequence(&mut self, items: Vec<Value>, tag: Option<&Tag>) -> Result<Value, ReadError> {
        Ok(local(tag, Value::Sequence(items)))
    }

    fn mapping(
        &mut self,
        entries: Vec<(Value, Value)>,
        tag: Option<&Tag>,
    ) -> Result<Value, ReadError> {
        let mut mapping = Mapping::with_capacity(entries.len());
        for (key, value) in entries {
            let named = key_text(&key);
            if mapping.insert(key, value).is_some() {
                return Err(Refused::twice(named.as_deref()).into());
            }
        }
        Ok(local(tag, Value::Mapping(mapping)))
    }
}

/// `value` under its tag when the tag is a local one (`!reset`), as `serde_norway` keeps it.
fn local(tag: Option<&Tag>, value: Value) -> Value {
    match tag.map(|tag| format!("{}{}", tag.handle, tag.suffix)) {
        Some(tag) if tag.starts_with('!') => tagged(tag, value),
        _ => value,
    }
}

fn tagged(tag: String, value: Value) -> Value {
    Value::Tagged(Box::new(TaggedValue {
        tag: ValueTag::new(tag),
        value,
    }))
}

/// A scalar key's text, as a refusal names it.
fn key_text(key: &Value) -> Option<String> {
    match key {
        Value::String(text) => Some(text.clone()),
        Value::Number(n) => Some(n.to_string()),
        Value::Bool(b) => Some(b.to_string()),
        Value::Null => Some("null".to_owned()),
        Value::Sequence(_) | Value::Mapping(_) | Value::Tagged(_) => None,
    }
}

#[cfg(test)]
mod tests {
    use serde_norway::Value;

    use super::value;
    use crate::ReadError;

    /// What `serde_norway` reads, for a comparison: the reader itself never calls it.
    fn theirs(text: &str) -> Result<Value, String> {
        serde_norway::from_str(text).map_err(|e| e.to_string())
    }

    fn ours(text: &str) -> Result<Value, String> {
        value(text).map_err(|e| e.to_string())
    }

    /// Both readers read `text` to the same value, and in the same order: the text each value
    /// writes back compares it, since `Mapping`'s equality ignores the keys' order and the Compose
    /// reader takes the services' order from it.
    fn same(text: &str, case: &str) {
        let (ours, theirs) = (ours(text), theirs(text));
        assert_eq!(ours, theirs, "{case}");
        let written = |value: &Result<Value, String>| {
            value
                .as_ref()
                .ok()
                .map(|value| serde_norway::to_string(value).unwrap())
        };
        assert_eq!(written(&ours), written(&theirs), "{case}: the keys' order");
    }

    /// Each scalar reads as `serde_norway` reads it: null, booleans, integers in each base,
    /// floats, text that looks like a number, quotes, and tags; and a few collections.
    #[test]
    fn scalars_read_as_serde_norway_reads_them() {
        for scalar in SCALARS {
            same(&format!("k: {scalar}\n"), scalar);
        }
    }

    /// The values [`scalars_read_as_serde_norway_reads_them`] reads, each after `k: `.
    const SCALARS: &[&str] = &[
        "",
        "~",
        "null",
        "Null",
        "NULL",
        "nULL",
        "true",
        "True",
        "TRUE",
        "false",
        "yes",
        "no",
        "on",
        "off",
        "y",
        "0",
        "-0",
        "+0",
        "1",
        "+1",
        "-1",
        "007",
        "-007",
        "+007",
        "0x1F",
        "0x1f",
        "+0x1F",
        "-0x1F",
        "0x+1",
        "0x-1",
        "0xZZ",
        "0o17",
        "-0o17",
        "0o9",
        "0b101",
        "-0b101",
        "0b2",
        "1_000",
        "1,000",
        "18446744073709551615",
        "-9223372036854775808",
        "9223372036854775808",
        "1.5",
        "-1.5",
        "+1.5",
        ".5",
        "5.",
        "1e3",
        "1E3",
        "-1e-3",
        "1e400",
        ".inf",
        ".Inf",
        "+.inf",
        "-.inf",
        "-.INF",
        ".nan",
        ".NaN",
        "nan",
        "inf",
        "infinity",
        "++1",
        "+-1",
        "3.0.1",
        "1:2",
        "8080:80",
        "127.0.0.1:80:80",
        "'1'",
        "\"true\"",
        "'~'",
        "\"\"",
        "''",
        "!!str 1",
        "!!str true",
        "!!int 5",
        "!!int '5'",
        "!!int 0x10",
        "!!float 1",
        "!!float '1.5'",
        "!!bool true",
        "!!bool 'FALSE'",
        "!!null ~",
        "!!null null",
        "!!binary aGk=",
        "!local text",
        "!local 1",
        "!local '1'",
        "!reset []",
        "!override {a: 1}",
        "!reset null",
        "[a, 1, true, ~]",
        "{a: 1, 2: b, true: c, ~: d}",
        "{z: 1, a: 2, m: 3}",
        "|\n  block\n  text\n",
        ">\n  folded\n  text\n",
        // An anchor written again, and an alias inside a value built again for another alias.
        "[&a 1, *a, &a 2, *a]",
        "{a: &x [1, &y 2, *y], b: *x, c: *y}",
    ];

    /// What `serde_norway` refuses is refused too, in Ever One's words.
    #[test]
    fn what_serde_norway_refuses_is_refused() {
        for scalar in [
            "18446744073709551616",
            "-9223372036854775809",
            "!!int x",
            "!!bool yes",
            "!!float x",
            "!!null x",
        ] {
            let text = format!("k: {scalar}\n");
            assert!(theirs(&text).is_err(), "{scalar:?}");
            assert!(ours(&text).is_err(), "{scalar:?}: {:?}", ours(&text));
        }
        assert!(theirs("a: 1\na: 2\n").is_err());
        assert_eq!(
            value("a: 1\na: 2\n"),
            Err(ReadError::Syntax(
                "the file names `a` twice in one mapping: keep one of them".to_owned()
            ))
        );
        assert_eq!(
            value("k: 18446744073709551616\n"),
            Err(ReadError::Syntax(
                "the file holds an integer past 64 bits, larger than Ever One reads: quote it to \
                 keep it as text"
                    .to_owned()
            ))
        );
    }

    /// Every Compose file of the corpus reads to the value `serde_norway` reads, in the same
    /// order, aliases and merge keys as written.
    #[test]
    fn every_compose_file_of_the_corpus_reads_as_serde_norway_reads_it() {
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("fixtures");
        let mut read = 0;
        for dir in ["compose", "compose-stack"] {
            for file in std::fs::read_dir(root.join(dir)).unwrap() {
                let path = file.unwrap().path();
                if !path.extension().is_some_and(|e| e == "yml" || e == "yaml") {
                    continue;
                }
                let text = std::fs::read_to_string(&path).unwrap();
                same(&text, &path.display().to_string());
                read += 1;
            }
        }
        assert!(read > 10, "{read} files");
    }
}
