//! Fixes as changes of the text. A value is written in place of the one it replaces, with the quotes
//! of that place; a new key goes after the last entry of its block, with the same indentation, or at
//! the end of a flow block; a key is renamed where it is written. Every change is read again: it is
//! offered only when the changed text gives the value asked for and nothing else changed. Values
//! written over several lines, and values reached through an alias, get no change.

use crate::AppParam;
use crate::text::{Spot, Tree, quoted_end, step};
use ever_one_yaml::TScalarStyle;
use serde_json::Value;

pub(crate) fn value_of(param: &AppParam) -> Value {
    match param {
        AppParam::Text(text) => Value::String(text.clone()),
        AppParam::Number(number) => Value::from(*number),
        AppParam::Flag(flag) => Value::Bool(*flag),
    }
}

/// Write `value` at `path`: over the scalar there, or as a new key of the block above.
pub(crate) fn write(
    text: &str,
    tree: &Tree,
    path: &str,
    value: &Value,
) -> Option<(usize, usize, String)> {
    let mut wanted = tree.value.clone();
    let (above, key) = path.rsplit_once('/')?;
    let key = key.replace("~1", "/").replace("~0", "~");
    let change = if let Some(spot) = tree.spots.get(path) {
        let style = spot.style?;
        *wanted.pointer_mut(path)? = value.clone();
        let end = scalar_end(text, spot.start, style, spot.flow)?;
        (spot.start, end, written(value, Some(style)))
    } else {
        wanted
            .pointer_mut(above)?
            .as_object_mut()?
            .insert(key.clone(), value.clone());
        let entry = format!(
            "{}: {}",
            written(&Value::String(key), None),
            written(value, None)
        );
        insert(text, tree.spots.get(above)?, &entry)?
    };
    proven(text, change, &wanted)
}

/// Rename the key at `path` to `name`.
pub(crate) fn rename(
    text: &str,
    tree: &Tree,
    path: &str,
    name: &str,
) -> Option<(usize, usize, String)> {
    let (above, _) = path.rsplit_once('/')?;
    let spot = tree.spots.get(path)?;
    let (start, style) = spot.key?;
    let mut wanted = tree.value.clone();
    let block = wanted.pointer_mut(above)?.as_object_mut()?;
    let old = path
        .rsplit_once('/')?
        .1
        .replace("~1", "/")
        .replace("~0", "~");
    if block.contains_key(name) {
        return None;
    }
    let value = block.remove(&old)?;
    block.insert(name.to_owned(), value);
    let end = scalar_end(text, start, style, spot.flow)?;
    proven(
        text,
        (
            start,
            end,
            written(&Value::String(name.to_owned()), Some(style)),
        ),
        &wanted,
    )
}

/// The change, when the changed text gives `wanted` and nothing else.
fn proven(
    text: &str,
    change: (usize, usize, String),
    wanted: &Value,
) -> Option<(usize, usize, String)> {
    let mut changed = text.to_owned();
    changed.replace_range(change.0..change.1, &change.2);
    let tree = step(&changed).ok()?;
    (tree.value == *wanted).then_some(change)
}

/// A new entry for the block at `spot`: before its closing brace, or on a line of its own after its
/// last line that holds more than blanks and comments, indented as its first key.
fn insert(text: &str, spot: &Spot, entry: &str) -> Option<(usize, usize, String)> {
    let end = spot.end?;
    if spot.flow {
        let before = text.get(..end)?.trim_end();
        let lead = if before.ends_with(['{', ',']) {
            " "
        } else {
            ", "
        };
        return Some((before.len(), before.len(), format!("{lead}{entry}")));
    }
    let line_start = text[..spot.start].rfind('\n').map_or(0, |at| at + 1);
    let indent = " ".repeat(text.get(line_start..spot.start)?.chars().count());
    let eol = if text.contains("\r\n") { "\r\n" } else { "\n" };
    let mut at = text[..end].rfind('\n').map_or(0, |at| at + 1);
    if !text[at..end].trim().is_empty() {
        return Some((end, end, format!("{eol}{indent}{entry}")));
    }
    while let Some(before) = text[..at].strip_suffix('\n') {
        let start = before.rfind('\n').map_or(0, |at| at + 1);
        let line = before[start..].trim();
        if !line.is_empty() && !line.starts_with('#') {
            break;
        }
        at = start;
    }
    Some((at, at, format!("{indent}{entry}{eol}")))
}

/// Where a scalar that starts at `start` ends, when it is written on one line.
pub(crate) fn scalar_end(
    text: &str,
    start: usize,
    style: TScalarStyle,
    flow: bool,
) -> Option<usize> {
    let rest = text.get(start..)?;
    let line = &rest[..rest.find(['\n', '\r']).unwrap_or(rest.len())];
    let length = match style {
        TScalarStyle::DoubleQuoted => quoted_end(text, start)? - start,
        TScalarStyle::SingleQuoted => {
            let mut chars = line.char_indices().skip(1).peekable();
            loop {
                match chars.next()? {
                    (_, '\'') if chars.peek().is_some_and(|&(_, c)| c == '\'') => {
                        chars.next();
                    }
                    (at, '\'') => break at + 1,
                    _ => {}
                }
            }
        }
        TScalarStyle::Plain => {
            let stops: &[&str] = if flow {
                &[" #", "\t#", ": ", ",", "]", "}"]
            } else {
                &[" #", "\t#", ": "]
            };
            let cut = stops
                .iter()
                .filter_map(|stop| line.find(stop))
                .min()
                .unwrap_or(line.len());
            let cut = if line[..cut].ends_with(':') && cut == line.len() {
                cut - 1
            } else {
                cut
            };
            line[..cut].trim_end().len()
        }
        _ => return None,
    };
    (length <= line.len() && length > 0).then_some(start + length)
}

/// A value as the text writes it at a place written in `style` (`None`: a new place).
pub(crate) fn written(value: &Value, style: Option<TScalarStyle>) -> String {
    let Value::String(text) = value else {
        return value.to_string();
    };
    // JSON's escapes are the double-quoted text's, and JSON leaves these three as they are.
    let json = || {
        serde_json::to_string(text)
            .unwrap_or_default()
            .replace('\u{85}', "\\u0085")
            .replace('\u{2028}', "\\u2028")
            .replace('\u{2029}', "\\u2029")
    };
    match style {
        Some(TScalarStyle::SingleQuoted)
            if !text.contains(['\n', '\r']) && !text.contains(odd_break) =>
        {
            format!("'{}'", text.replace('\'', "''"))
        }
        Some(TScalarStyle::DoubleQuoted | TScalarStyle::SingleQuoted) => json(),
        _ if plain_safe(text) => text.clone(),
        _ => json(),
    }
}

/// Whether some readers take `c` as a line break where YAML 1.2 does not: the next line (U+0085),
/// the line separator (U+2028) and the paragraph separator (U+2029). A text that holds one is
/// written double-quoted, each of them escaped (spec 089 / H68 decision 27, T48).
pub(crate) const fn odd_break(c: char) -> bool {
    matches!(c, '\u{85}' | '\u{2028}' | '\u{2029}')
}

/// Whether a text may stand without quotes and read as the same text.
pub(crate) fn plain_safe(text: &str) -> bool {
    let indicator = text.starts_with([
        '-', '?', ':', ',', '[', ']', '{', '}', '#', '&', '*', '!', '|', '>', '\'', '"', '%', '@',
        '`', ' ',
    ]);
    !text.is_empty()
        && !indicator
        && text.trim_end() == text
        && !text.contains([',', '[', ']', '{', '}'])
        && !text.contains(": ")
        && !text.contains(" #")
        && !text.ends_with(':')
        && !text.chars().any(|c| c.is_control() || odd_break(c))
        && crate::text::plain(text) == Ok(Value::String(text.to_owned()))
}
