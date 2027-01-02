//! The writer (spec 089 / H68 decisions 27 and 28): a change of one value becomes the smallest change
//! of the text. The node at the path is found by its place and only it is written again, inside lists
//! and for block texts too; a new key goes after the last one of its block with the same indentation;
//! quotes stay as they were. Everything else stays byte for byte, comments and `x-` keys included.
//!
//! The changed text is read again: when it gives anything but the data asked for, nothing is written.
//! A value reached through an alias is refused, because the change would reach other places; a value
//! under an anchor is written, and each alias of it follows, as the text says.

use std::fmt::Write as _;

use ever_one_yaml::TScalarStyle;
use serde_json::{Map, Value};

use crate::OneCode;
use crate::fix::{odd_break, plain_safe, scalar_end, written};
use crate::text::{Spot, Tree, step};

/// One change of a document's data.
#[derive(Clone, Debug, PartialEq)]
pub struct Change {
    /// Where, as a JSON Pointer (`/spec/build/command`, `/spec/needs/0/name`). A path the text does
    /// not write yet is made: a new key, the blocks above it, or an item at the end of a list.
    pub path: String,
    /// What it becomes; `None` takes it out.
    pub value: Option<Value>,
    /// The value the change was made against, when it says (`null` for none): a text where the
    /// value at `path` is no longer that is refused with [`PatchRefused::Moved`].
    pub was: Option<Value>,
}

/// Why a change was not written. The text is left as it was, and the person gets the change to
/// make by hand.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PatchRefused {
    /// The value comes from an alias (`aliased_value`): changing it would change other places too.
    AliasedValue,
    /// The text written would read to other data than the change asks for.
    OtherDataChanged,
    /// The value at the path is no longer the one the change was made against.
    Moved,
    /// The text itself is refused when read, so no place in it can be found.
    Unreadable,
    /// The path cannot be in this document: the whole document, past the end of a list, or through
    /// a value that is neither a block nor a list.
    NoPlace,
    /// The text would be longer than a document may be.
    TooLarge,
}

impl PatchRefused {
    /// The stable word of the refusal.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::AliasedValue => OneCode::AliasedValue.as_str(),
            Self::OtherDataChanged => "other_data_changed",
            Self::Moved => "moved",
            Self::Unreadable => "unreadable",
            Self::NoPlace => "no_place",
            Self::TooLarge => "file_too_large",
        }
    }
}

impl std::fmt::Display for PatchRefused {
    fn fmt(&self, out: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        out.write_str(match self {
            Self::AliasedValue => OneCode::AliasedValue.message(),
            Self::OtherDataChanged => "The changed text would read to other data than the change.",
            Self::Moved => "The value changed in the document since the change was made.",
            Self::Unreadable => "The document cannot be read, so the change has no place in it.",
            Self::NoPlace => "The document has no place for this value.",
            Self::TooLarge => "The changed document would be larger than 256 KiB.",
        })
    }
}

impl std::error::Error for PatchRefused {}

/// Writes `change` into `text` and gives the new text, which reads to the document's data with that
/// one change (and, for a value under an anchor, the same change at each alias of it).
///
/// # Errors
/// [`PatchRefused`]: through an alias, against a value that moved, a path with no place, a text that
/// cannot be read or would grow too large, or a written text that reads to other data.
pub fn patch(text: &str, change: &Change) -> Result<String, PatchRefused> {
    if text.len() > ever_one_yaml::BYTES_MAX {
        return Err(PatchRefused::TooLarge);
    }
    let tree = step(text).map_err(|_| PatchRefused::Unreadable)?;
    let path = change.path.as_str();
    if !path.is_empty() && !path.starts_with('/') {
        return Err(PatchRefused::NoPlace);
    }
    if let Some(was) = &change.was
        && tree.value.pointer(path).unwrap_or(&Value::Null) != was
    {
        return Err(PatchRefused::Moved);
    }
    through_alias(&tree, path, change.value.is_some())?;
    let mut wanted = tree.value.clone();
    set(&mut wanted, path, change.value.clone())?;
    for (alias, anchor) in &tree.repeats {
        if let Some(value) = wanted.pointer(anchor).cloned()
            && let Some(place) = wanted.pointer_mut(alias)
        {
            *place = value;
        }
    }
    if wanted == tree.value {
        return Ok(text.to_owned());
    }
    let mut writer = Writer {
        text,
        tree: &tree,
        eol: if text.contains("\r\n") { "\r\n" } else { "\n" },
        splices: Vec::new(),
        taken_to: None,
    };
    writer.change(path, change.value.as_ref())?;
    let written = writer.written()?;
    if written.len() > ever_one_yaml::BYTES_MAX {
        return Err(PatchRefused::TooLarge);
    }
    match step(&written) {
        Ok(again) if again.value == wanted => Ok(written),
        _ => Err(PatchRefused::OtherDataChanged),
    }
}

/// A JSON Pointer's steps, unescaped.
fn steps(path: &str) -> Vec<String> {
    path.split('/')
        .skip(1)
        .map(|step| step.replace("~1", "/").replace("~0", "~"))
        .collect()
}

/// `path` and one step further.
fn below(path: &str, step: &str) -> String {
    format!("{path}/{}", step.replace('~', "~0").replace('/', "~1"))
}

/// Refused when `path` goes through an alias, or is one and a value is written there.
fn through_alias(tree: &Tree, path: &str, writes: bool) -> Result<(), PatchRefused> {
    let all = steps(path);
    let mut above = String::new();
    for (at, step) in all.iter().enumerate() {
        above = below(&above, step);
        let last = at + 1 == all.len();
        if let Some(spot) = tree.spots.get(&above)
            && spot.alias
            && (writes || !last)
        {
            return Err(PatchRefused::AliasedValue);
        }
    }
    Ok(())
}

/// `data` with `value` at `path` (`None`: without it). The blocks the path names that are missing
/// are made; a list takes an item at its end.
fn set(data: &mut Value, path: &str, value: Option<Value>) -> Result<(), PatchRefused> {
    let all = steps(path);
    let Some((last, above)) = all.split_last() else {
        return Err(PatchRefused::NoPlace);
    };
    let mut here = data;
    for step in above {
        here = match here {
            Value::Object(entries) => {
                if value.is_none() && !entries.contains_key(step) {
                    return Ok(());
                }
                entries
                    .entry(step.clone())
                    .or_insert_with(|| Value::Object(Map::new()))
            }
            Value::Array(items) => {
                let at = step.parse::<usize>().map_err(|_| PatchRefused::NoPlace)?;
                items.get_mut(at).ok_or(PatchRefused::NoPlace)?
            }
            _ => return Err(PatchRefused::NoPlace),
        };
    }
    match here {
        Value::Object(entries) => {
            match value {
                Some(value) => entries.insert(last.clone(), value),
                None => entries.remove(last),
            };
        }
        Value::Array(items) => {
            let at = last.parse::<usize>().map_err(|_| PatchRefused::NoPlace)?;
            match value {
                Some(value) if at < items.len() => items[at] = value,
                Some(value) if at == items.len() => items.push(value),
                None if at < items.len() => {
                    items.remove(at);
                }
                None => {}
                Some(_) => return Err(PatchRefused::NoPlace),
            }
        }
        _ => return Err(PatchRefused::NoPlace),
    }
    Ok(())
}

/// The splices one change makes in the text as read.
struct Writer<'t> {
    text: &'t str,
    tree: &'t Tree,
    /// The text's own line break, for new lines.
    eol: &'static str,
    splices: Vec<(usize, usize, String)>,
    /// Where what follows the dash now starts, after an entry on a dash's line was taken out.
    taken_to: Option<usize>,
}

impl Writer<'_> {
    /// Where the value at `path` stands, for writing. The reader places a block text at its first
    /// line of text; the writer works from its header (`|`, `>-`, …), so its spot starts there.
    fn spot(&self, path: &str) -> Option<Spot> {
        let mut spot = self.tree.spots.get(path).copied()?;
        if matches!(
            spot.style,
            Some(TScalarStyle::Literal | TScalarStyle::Folded)
        ) && let Some(header) = block_header(self.text, spot.start)
        {
            spot.start = header;
        }
        Some(spot)
    }

    fn splice(&mut self, start: usize, end: usize, with: String) {
        self.splices.push((start, end, with));
    }

    /// The text with every splice made; refused when two of them cross.
    fn written(mut self) -> Result<String, PatchRefused> {
        self.splices.sort_by_key(|&(start, end, _)| (start, end));
        let mut out = String::with_capacity(self.text.len());
        let mut at = 0;
        for (start, end, with) in &self.splices {
            let kept = self
                .text
                .get(at..*start)
                .filter(|_| start <= end)
                .ok_or(PatchRefused::OtherDataChanged)?;
            out.push_str(kept);
            out.push_str(with);
            at = *end;
        }
        out.push_str(self.text.get(at..).ok_or(PatchRefused::OtherDataChanged)?);
        Ok(out)
    }

    /// `value` at `path` (`None`: takes it out).
    fn change(&mut self, path: &str, value: Option<&Value>) -> Result<(), PatchRefused> {
        match (self.spot(path), value) {
            (Some(spot), Some(value)) => self.replace(path, spot, value),
            (Some(spot), None) => self.remove(path, spot),
            (None, Some(value)) => self.add(path, value),
            (None, None) => Ok(()),
        }
    }

    /// The node at `path` written over with `value`: a block key by key, a list item by item, a
    /// scalar in its place with its quotes, anything else anew.
    fn replace(&mut self, path: &str, spot: Spot, value: &Value) -> Result<(), PatchRefused> {
        let tree = self.tree;
        let old = tree.value.pointer(path).ok_or(PatchRefused::NoPlace)?;
        if old == value {
            return Ok(());
        }
        if spot.alias {
            return Err(PatchRefused::AliasedValue);
        }
        match (old, value) {
            (Value::Object(before), Value::Object(after))
                if !before.is_empty() && !after.is_empty() =>
            {
                self.blocks(path, before, after)
            }
            (Value::Array(before), Value::Array(after))
                if !before.is_empty() && !after.is_empty() =>
            {
                self.lists(path, before, after)
            }
            (_, Value::Object(_) | Value::Array(_)) => self.anew(path, spot, value),
            _ => self.scalar(path, spot, value),
        }
    }

    /// A block written over key by key: what changed, what went and what came. An item of a list or
    /// a flow block that keeps none of its keys, or a flow one that loses more than one (their commas
    /// would be taken twice), is written anew.
    fn blocks(
        &mut self,
        path: &str,
        before: &Map<String, Value>,
        after: &Map<String, Value>,
    ) -> Result<(), PatchRefused> {
        let gone: Vec<&String> = before
            .keys()
            .filter(|key| !after.contains_key(*key))
            .collect();
        let spot = self.spot(path).ok_or(PatchRefused::NoPlace)?;
        let none_stays = gone.len() == before.len();
        if none_stays && (spot.flow || spot.key.is_none()) || spot.flow && gone.len() > 1 {
            return self.anew(path, spot, &Value::Object(after.clone()));
        }
        for (key, old) in before {
            if let Some(new) = after.get(key).filter(|new| *new != old) {
                self.change(&below(path, key), Some(new))?;
            }
        }
        // In the order of the text: each may start where the one before it went.
        let mut gone = gone
            .into_iter()
            .map(|key| self.spot(&below(path, key)).ok_or(PatchRefused::NoPlace))
            .collect::<Result<Vec<Spot>, _>>()?;
        gone.sort_by_key(|spot| spot.key.map(|(key, _)| key));
        for spot in gone {
            self.cut(spot)?;
        }
        let came: Vec<(&String, &Value)> = after
            .iter()
            .filter(|(key, _)| !before.contains_key(*key))
            .collect();
        if came.is_empty() {
            return Ok(());
        }
        self.entries(path, &came)
    }

    /// A list written over item by item: those that changed, then the ones at its end that went or
    /// came. A flow one that loses more than one is written anew.
    fn lists(&mut self, path: &str, before: &[Value], after: &[Value]) -> Result<(), PatchRefused> {
        let spot = self.spot(path).ok_or(PatchRefused::NoPlace)?;
        if spot.flow && before.len() > after.len() + 1 {
            return self.anew(path, spot, &Value::Array(after.to_vec()));
        }
        for (at, (old, new)) in before.iter().zip(after).enumerate() {
            if old != new {
                self.change(&format!("{path}/{at}"), Some(new))?;
            }
        }
        for at in after.len()..before.len() {
            let place = format!("{path}/{at}");
            let spot = self.spot(&place).ok_or(PatchRefused::NoPlace)?;
            self.cut(spot)?;
        }
        if after.len() > before.len() {
            let came: Vec<&Value> = after[before.len()..].iter().collect();
            self.items(path, &came)?;
        }
        Ok(())
    }

    /// A scalar written over in its place, with the quotes of its place.
    fn scalar(&mut self, path: &str, spot: Spot, value: &Value) -> Result<(), PatchRefused> {
        let Some(style) = spot
            .style
            .filter(|_| empty_after(self.text, spot).is_none())
        else {
            return self.anew(path, spot, value);
        };
        if matches!(style, TScalarStyle::Literal | TScalarStyle::Folded) {
            return self.block_text(path, spot, value);
        }
        match scalar_end(self.text, spot.start, style, spot.flow) {
            Some(end) => {
                self.splice(spot.start, end, quoted(value, Some(style)));
                Ok(())
            }
            None => self.anew(path, spot, value),
        }
    }

    /// A block text written over: as a literal block at the indentation of its lines, when the new
    /// text has more than one line and a literal block reads back to it; otherwise anew, as one
    /// scalar after its key.
    fn block_text(&mut self, path: &str, spot: Spot, value: &Value) -> Result<(), PatchRefused> {
        let text = self.text;
        let lines = match value {
            Value::String(new) => literal_lines(new),
            _ => None,
        };
        let Some((chomp, lines)) = lines else {
            return self.anew(path, spot, value);
        };
        let header = text.get(spot.start..).ok_or(PatchRefused::NoPlace)?;
        let indicator = spot.start + header.find([' ', '\t', '\r', '\n']).unwrap_or(header.len());
        let first = line_after(text, spot.start);
        let end = block_text_end(text, spot.start, block_parent(text, spot));
        if first >= end {
            return self.anew(path, spot, value);
        }
        let indent = " ".repeat(leading(text, first_filled(text, first, end)));
        let body: Vec<String> = lines
            .iter()
            .map(|row| {
                if row.is_empty() {
                    String::new()
                } else {
                    format!("{indent}{row}")
                }
            })
            .collect();
        self.splice(spot.start, indicator, format!("|{chomp}"));
        self.splice(first, end, body.join(self.eol));
        Ok(())
    }

    /// The node at `path` written anew with `value`: a flow node in its place, an entry of a block
    /// from its key, an item of a list from its value. What it held, comments too, goes with it.
    fn anew(&mut self, path: &str, spot: Spot, value: &Value) -> Result<(), PatchRefused> {
        if path.is_empty() {
            return Err(PatchRefused::NoPlace);
        }
        let text = self.text;
        let end = node_end(text, spot).ok_or(PatchRefused::NoPlace)?;
        if spot.flow {
            self.splice(spot.start, end, flow(value));
            return Ok(());
        }
        if let Some((key, style)) = spot.key {
            let key_end = scalar_end(text, key, style, false).ok_or(PatchRefused::NoPlace)?;
            let name = text.get(key..key_end).ok_or(PatchRefused::NoPlace)?;
            let written = format!("{name}:{}", self.after_key(value, column(text, key)));
            self.splice(key, end, written);
        } else {
            let written = self.item(value, column(text, spot.start));
            self.splice(spot.start, end, written);
        }
        Ok(())
    }

    /// The entry or item at `path` taken out; a block or a list left empty is written `{}` or
    /// `[]`.
    fn remove(&mut self, path: &str, spot: Spot) -> Result<(), PatchRefused> {
        let (above, _) = path.rsplit_once('/').ok_or(PatchRefused::NoPlace)?;
        let tree = self.tree;
        let parent = self.spot(above).ok_or(PatchRefused::NoPlace)?;
        let empty = match tree.value.pointer(above) {
            Some(Value::Object(entries)) if entries.len() == 1 => Value::Object(Map::new()),
            Some(Value::Array(items)) if items.len() == 1 => Value::Array(Vec::new()),
            Some(Value::Object(_) | Value::Array(_)) => return self.cut(spot),
            _ => return Err(PatchRefused::NoPlace),
        };
        self.anew(above, parent, &empty)
    }

    /// The splice that takes the entry or item at `spot` out, one of several: in a flow node with
    /// one comma beside it; in a block its whole lines, with the comment lines right above it (a
    /// comment belongs to the key below it). One on the line of a dash leaves its place there to
    /// what follows it, a comment or the next entry.
    fn cut(&mut self, spot: Spot) -> Result<(), PatchRefused> {
        let text = self.text;
        let end = node_end(text, spot).ok_or(PatchRefused::NoPlace)?;
        if spot.flow {
            let first = spot.key.map_or(spot.start, |(key, _)| key);
            return self.cut_flow(first, end);
        }
        let first = match spot.key {
            Some((key, _)) => key,
            None => dash(text, spot.start).ok_or(PatchRefused::NoPlace)?,
        };
        let mut start = line_start(text, first);
        let after_dash = text
            .get(start..first)
            .is_none_or(|lead| !lead.trim().is_empty());
        while !after_dash && start > first_line(text) {
            let above = line_start(text, start - 1);
            let line = text.get(above..start).unwrap_or_default().trim();
            if !line.starts_with('#') {
                break;
            }
            start = above;
        }
        let lines_end = line_after(text, end);
        let moved = self.taken_to.filter(|at| (start..=first).contains(at));
        if !after_dash && moved.is_none() {
            self.splice(start, lines_end, String::new());
            return Ok(());
        }
        let rest = text.get(lines_end..).unwrap_or_default();
        let next = text.len() - rest.trim_start().len();
        self.splice(moved.unwrap_or(first), next, String::new());
        self.taken_to = Some(next);
        Ok(())
    }

    /// A flow entry or item from `first` to `end` taken out with one comma beside it: the one after
    /// it, or for the last one the one before it.
    fn cut_flow(&mut self, first: usize, end: usize) -> Result<(), PatchRefused> {
        let text = self.text;
        let after = text.get(end..).ok_or(PatchRefused::NoPlace)?;
        if let Some(beyond) = after.trim_start().strip_prefix(',') {
            let stop = text.len() - beyond.trim_start().len();
            self.splice(first, stop, String::new());
            return Ok(());
        }
        let before = text.get(..first).ok_or(PatchRefused::NoPlace)?.trim_end();
        let start = before.strip_suffix(',').ok_or(PatchRefused::NoPlace)?.len();
        self.splice(start, end, String::new());
        Ok(())
    }

    /// A value where the text writes none: a new entry of the deepest block on the way, holding
    /// the blocks the rest of the path names, or a new item at the end of a list.
    fn add(&mut self, path: &str, value: &Value) -> Result<(), PatchRefused> {
        let tree = self.tree;
        let mut above = path;
        let mut value = value.clone();
        loop {
            let (up, step) = above.rsplit_once('/').ok_or(PatchRefused::NoPlace)?;
            let name = step.replace("~1", "/").replace("~0", "~");
            if tree.spots.get(up).is_some() {
                return match tree.value.pointer(up) {
                    Some(Value::Object(_)) => self.entries(up, &[(&name, &value)]),
                    Some(Value::Array(items))
                        if name.parse::<usize>().ok() == Some(items.len()) =>
                    {
                        self.items(up, &[&value])
                    }
                    _ => Err(PatchRefused::NoPlace),
                };
            }
            let mut block = Map::new();
            block.insert(name, value);
            value = Value::Object(block);
            above = up;
        }
    }

    /// New entries at the end of the block at `path`: before a flow block's closing brace, or on
    /// lines of their own after the block's last line that holds more than blanks and comments,
    /// indented as its first key.
    fn entries(&mut self, path: &str, came: &[(&String, &Value)]) -> Result<(), PatchRefused> {
        let text = self.text;
        let spot = self.spot(path).ok_or(PatchRefused::NoPlace)?;
        let end = spot.end.ok_or(PatchRefused::NoPlace)?;
        if spot.flow {
            let written: Vec<String> = came
                .iter()
                .map(|(key, value)| format!("{}: {}", key_text(key), flow(value)))
                .collect();
            return self.close_flow(end, '{', &written.join(", "));
        }
        let indent = column(text, spot.start);
        let lines: Vec<String> = came
            .iter()
            .map(|(key, value)| {
                format!(
                    "{}{}:{}",
                    " ".repeat(indent),
                    key_text(key),
                    self.after_key(value, indent)
                )
            })
            .collect();
        self.at_block_end(spot.start, end, &lines);
        Ok(())
    }

    /// New items at the end of the list at `path`: before a flow list's closing bracket, or on lines
    /// of their own after its last item, each with a dash where its first item has one.
    fn items(&mut self, path: &str, came: &[&Value]) -> Result<(), PatchRefused> {
        let text = self.text;
        let spot = self.spot(path).ok_or(PatchRefused::NoPlace)?;
        let end = spot.end.ok_or(PatchRefused::NoPlace)?;
        if spot.flow {
            let written: Vec<String> = came.iter().copied().map(flow).collect();
            return self.close_flow(end, '[', &written.join(", "));
        }
        let indent = column(text, dash(text, spot.start).ok_or(PatchRefused::NoPlace)?);
        let lines: Vec<String> = came
            .iter()
            .map(|value| format!("{}- {}", " ".repeat(indent), self.item(value, indent + 2)))
            .collect();
        self.at_block_end(spot.start, end, &lines);
        Ok(())
    }

    /// `lines`, each indented and without its break, after the last line before `end` that holds
    /// more than blanks and comments, from the line of `start` on.
    fn at_block_end(&mut self, start: usize, end: usize, lines: &[String]) {
        let text = self.text;
        let eol = self.eol;
        let at = line_after(text, content_end(text, start, end));
        let last = at == text.len() && !text.ends_with('\n');
        let written = lines.iter().fold(String::new(), |mut out, row| {
            // Writing to a `String` cannot fail.
            let _ = if last {
                write!(out, "{eol}{row}")
            } else {
                write!(out, "{row}{eol}")
            };
            out
        });
        self.splice(at, at, written);
    }

    /// `body` before the closing bracket at `end` of a flow node that opens with `open`.
    fn close_flow(&mut self, end: usize, open: char, body: &str) -> Result<(), PatchRefused> {
        let before = self
            .text
            .get(..end)
            .ok_or(PatchRefused::NoPlace)?
            .trim_end();
        let written = match (before.ends_with(open), open) {
            (true, '{') => format!(" {body} "),
            (true, _) => body.to_owned(),
            (false, _) if before.ends_with(',') => format!(" {body}"),
            (false, _) => format!(", {body}"),
        };
        self.splice(before.len(), before.len(), written);
        Ok(())
    }

    /// What follows a key's colon in a block for `value`, the key at column `indent`: the value on
    /// the key's line, or the lines of a block or a list two columns further in.
    fn after_key(&self, value: &Value, indent: usize) -> String {
        let eol = self.eol;
        let inner = " ".repeat(indent + 2);
        match value {
            Value::Object(entries) if !entries.is_empty() => {
                entries.iter().fold(String::new(), |mut out, (key, value)| {
                    let _ = write!(
                        out,
                        "{eol}{inner}{}:{}",
                        key_text(key),
                        self.after_key(value, indent + 2)
                    );
                    out
                })
            }
            Value::Array(items) if !items.is_empty() => {
                items.iter().fold(String::new(), |mut out, value| {
                    let _ = write!(out, "{eol}{inner}- {}", self.item(value, indent + 4));
                    out
                })
            }
            _ => format!(" {}", flow(value)),
        }
    }

    /// A list item's value that starts at column `at`: a block's entries one under the other, any
    /// other value as a flow node.
    fn item(&self, value: &Value, at: usize) -> String {
        let eol = self.eol;
        let inner = " ".repeat(at);
        match value {
            Value::Object(entries) if !entries.is_empty() => {
                entries
                    .iter()
                    .enumerate()
                    .fold(String::new(), |mut out, (n, (key, value))| {
                        if n > 0 {
                            let _ = write!(out, "{eol}{inner}");
                        }
                        let _ = write!(out, "{}:{}", key_text(key), self.after_key(value, at));
                        out
                    })
            }
            _ => flow(value),
        }
    }
}

/// A value as the text writes it at a place written in `style` (`None`: a new place). A text that
/// needs quotes at a plain or new place takes single quotes when it holds a double quote, and
/// double quotes otherwise, or when it holds a character a single-quoted text cannot escape.
fn quoted(value: &Value, style: Option<TScalarStyle>) -> String {
    match (value, style) {
        (Value::String(text), None | Some(TScalarStyle::Plain))
            if text.contains('"')
                && !text.chars().any(|c| c.is_control() || odd_break(c))
                && !plain_safe(text) =>
        {
            format!("'{}'", text.replace('\'', "''"))
        }
        _ => written(value, style),
    }
}

/// A key as a new place writes it.
fn key_text(key: &str) -> String {
    quoted(&Value::String(key.to_owned()), None)
}

/// A value as a flow node: a scalar with the quotes it needs, `{ key: value, … }` or `[value, …]`.
fn flow(value: &Value) -> String {
    match value {
        Value::Object(entries) if entries.is_empty() => "{}".to_owned(),
        Value::Object(entries) => {
            let written: Vec<String> = entries
                .iter()
                .map(|(key, value)| format!("{}: {}", key_text(key), flow(value)))
                .collect();
            format!("{{ {} }}", written.join(", "))
        }
        Value::Array(items) => {
            let written: Vec<String> = items.iter().map(flow).collect();
            format!("[{}]", written.join(", "))
        }
        _ => quoted(value, None),
    }
}

/// A text as the lines of a literal block, with its chomping indicator, when a literal block reads
/// back to exactly it: more than one line; the first line holds more than blanks and does not start
/// with one; no line ends in a blank; no control character but the line feed and the tab, and no
/// character some readers take as a line break ([`odd_break`]); and at most one line break at the
/// end (`|` keeps one, `|-` none). Any other text is double-quoted, which reads back to every text:
/// `|+` would take in the blank lines that follow the block.
fn literal_lines(new: &str) -> Option<(&'static str, Vec<&str>)> {
    let (core, chomp) = match new.strip_suffix('\n') {
        Some(core) => (core, ""),
        None => (new, "-"),
    };
    let controls = new
        .chars()
        .any(|c| (c.is_control() && c != '\n' && c != '\t') || odd_break(c));
    if !core.contains('\n') || core.ends_with('\n') || controls {
        return None;
    }
    let lines: Vec<&str> = core.split('\n').collect();
    let first_bare = lines
        .first()
        .is_none_or(|first| first.is_empty() || first.starts_with([' ', '\t']));
    let blank_ends = lines.iter().any(|row| row.ends_with([' ', '\t']));
    if first_bare || blank_ends {
        return None;
    }
    Some((chomp, lines))
}

/// Where the node at `spot` ends: after its last character, before what follows on its line.
fn node_end(text: &str, spot: Spot) -> Option<usize> {
    if let Some(colon) = empty_after(text, spot) {
        return Some(colon);
    }
    match (spot.style, spot.end) {
        (Some(TScalarStyle::Literal | TScalarStyle::Folded), _) => {
            Some(block_text_end(text, spot.start, block_parent(text, spot)))
        }
        (Some(style), _) => scalar_end(text, spot.start, style, spot.flow),
        // A flow collection's end is its closing bracket.
        (None, Some(end)) if spot.flow => text
            .as_bytes()
            .get(end)
            .is_some_and(|byte| matches!(byte, b'}' | b']'))
            .then_some(end + 1),
        (None, Some(end)) => Some(content_end(text, spot.start, end)),
        // An alias, `*name`.
        (None, None) => scalar_end(text, spot.start, TScalarStyle::Plain, spot.flow),
    }
}

/// Where the colon of a block entry that writes no value (`key:`) ends. The reader puts such a
/// value at the next token: on a later line, at the key's column or before it.
fn empty_after(text: &str, spot: Spot) -> Option<usize> {
    let (key, style) = spot.key?;
    let later = line_start(text, spot.start) > line_start(text, key);
    if spot.flow
        || !matches!(spot.style, Some(TScalarStyle::Plain))
        || !later
        || column(text, spot.start) > column(text, key)
    {
        return None;
    }
    let key_end = scalar_end(text, key, style, false)?;
    let colon = text.get(key_end..)?.find(':')?;
    Some(key_end + colon + 1)
}

/// The header (`|`, `>-`, `|2`, …) of the block text whose first line of text the reader placed at
/// `at`: the nearest line above that holds more than blanks, at an indicator that starts the line or
/// follows a blank, after which the line holds nothing but its chomping and indentation indicators,
/// blanks and a comment. The reader may also place a text without lines at its header; then, with no
/// header above, that is it. A line of the text may look like a header too (`> a quote`).
fn block_header(text: &str, at: usize) -> Option<usize> {
    let first = line_start(text, at);
    if text.get(first..at)?.trim().is_empty() {
        let mut start = first;
        while start > first_line(text) {
            start = line_start(text, start - 1);
            let line = text.get(start..line_end(text, start))?;
            if line.trim().is_empty() {
                continue;
            }
            if let Some(found) = indicator_in(line) {
                return Some(start + found);
            }
            break;
        }
    }
    (indicator_in(text.get(at..line_end(text, at))?) == Some(0)).then_some(at)
}

/// Where the block text indicator of a header `line` stands, when the line has one.
fn indicator_in(line: &str) -> Option<usize> {
    line.char_indices().find_map(|(at, c)| {
        let after_blank = line[..at].is_empty() || line[..at].ends_with([' ', '\t']);
        if !matches!(c, '|' | '>') || !after_blank {
            return None;
        }
        let rest =
            line[at + 1..].trim_start_matches(|c: char| c == '+' || c == '-' || c.is_ascii_digit());
        let bare = rest.trim_start();
        let ends = bare.is_empty() || (bare.starts_with('#') && bare.len() < rest.len());
        ends.then_some(at)
    })
}

/// The indentation the lines of the block text whose indicator stands at `spot` count from (YAML's
/// `n`): the column of its key in a mapping, which is not where the line starts in a list item
/// (`- name: |2`) or for a header on its own line under its key; the column of its dash in a list;
/// else where its line starts.
fn block_parent(text: &str, spot: Spot) -> usize {
    match spot.key {
        Some((key, _)) => column(text, key),
        None => dash(text, spot.start).map_or_else(
            || leading(text, line_start(text, spot.start)),
            |at| column(text, at),
        ),
    }
}

/// Where a block text whose indicator stands at `start` ends: after its last line that stands
/// further in than `parent` ([`block_parent`]) and is not blank, before that line's break (the
/// indicator's own end when it has no line).
fn block_text_end(text: &str, start: usize, parent: usize) -> usize {
    // An indentation indicator (`|2`) says how far in from `parent` the lines stand: the first may
    // stand further.
    let mut indent = text
        .get(start + 1..line_end(text, start))
        .and_then(|header| {
            header
                .chars()
                .take_while(|c| matches!(c, '+' | '-' | '0'..='9'))
                .find_map(|c| c.to_digit(10))
        })
        .and_then(|digit| usize::try_from(digit).ok())
        .map(|digit| parent + digit);
    let mut end = line_end(text, start);
    let mut at = line_after(text, start);
    while at < text.len() {
        let stop = line_end(text, at);
        if text.get(at..stop).is_none_or(|line| line.trim().is_empty()) {
            at = line_after(text, at);
            continue;
        }
        let lead = leading(text, at);
        let wanted = *indent.get_or_insert(lead);
        if lead <= parent || lead < wanted {
            break;
        }
        end = stop;
        at = line_after(text, at);
    }
    end
}

/// The end of the last line before `end` that holds more than blanks and a comment (its break not
/// included), from the line of `start` on.
fn content_end(text: &str, start: usize, end: usize) -> usize {
    let mut last = start;
    let mut at = line_start(text, start);
    while at < end {
        let stop = line_end(text, at).min(end);
        let line = text.get(at..stop).unwrap_or_default();
        let bare = line.trim();
        if !bare.is_empty() && !bare.starts_with('#') {
            last = at + line.trim_end().len();
        }
        at = line_after(text, at);
    }
    last.max(start)
}

/// The first line from `first` on, before `end`, that is not blank.
fn first_filled(text: &str, first: usize, end: usize) -> usize {
    let mut at = first;
    while at < end {
        if text
            .get(at..line_end(text, at))
            .is_some_and(|line| !line.trim().is_empty())
        {
            return at;
        }
        at = line_after(text, at);
    }
    first
}

/// The dash of the list item whose value starts at `at`, or the dash at `at` itself.
fn dash(text: &str, at: usize) -> Option<usize> {
    let rest = text.get(at..)?;
    if rest
        .strip_prefix('-')
        .is_some_and(|after| after.starts_with([' ', '\t', '\r', '\n']))
    {
        return Some(at);
    }
    let start = line_start(text, at);
    let before = text.get(start..at)?.trim_end().strip_suffix('-')?;
    Some(start + before.len())
}

/// Where the line of `at` starts, after a byte order mark on the first line.
fn line_start(text: &str, at: usize) -> usize {
    let start = text
        .get(..at)
        .and_then(|before| before.rfind('\n'))
        .map_or(0, |at| at + 1);
    let mark = first_line(text);
    if start < mark && at >= mark {
        mark
    } else {
        start
    }
}

/// Where the text's first line starts: after its byte order mark, when it has one.
fn first_line(text: &str) -> usize {
    if text.starts_with('\u{feff}') {
        '\u{feff}'.len_utf8()
    } else {
        0
    }
}

/// Where the line of `at` ends, before its break.
fn line_end(text: &str, at: usize) -> usize {
    text.get(at..)
        .and_then(|rest| rest.find(['\r', '\n']))
        .map_or(text.len(), |found| at + found)
}

/// Where the line after the line of `at` starts (the end of the text after the last line).
fn line_after(text: &str, at: usize) -> usize {
    text.get(at..)
        .and_then(|rest| rest.find('\n'))
        .map_or(text.len(), |found| at + found + 1)
}

/// The spaces at `at`.
fn leading(text: &str, at: usize) -> usize {
    text.get(at..)
        .map_or(0, |rest| rest.len() - rest.trim_start_matches(' ').len())
}

/// The column of `at` on its line, in characters from 0.
fn column(text: &str, at: usize) -> usize {
    text.get(line_start(text, at)..at)
        .map_or(0, |before| before.chars().count())
}
