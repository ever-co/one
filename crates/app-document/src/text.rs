//! The YAML step: the text of a document read into a JSON value, with the place of every value.
//!
//! A document of version 2 and newer is read as S1 §1 says, the rows of
//! `spec/app-spec/vectors/yaml.json` of `ever-co/primitives`: the core schema only, anchors with at
//! most 100 aliases that make at most 10,000 nodes, no tag, no directive but `%YAML 1.2`, no
//! carriage return alone, and of several refusals the first in the order of the text, after those of
//! the whole text. A document of version 1 is read as Ever One reads YAML today
//! ([`ever_one_yaml::load`]): scalars as `yaml-rust2` reads them, every anchor refused. Which of the
//! two a text is, is decided on today's reading (S1 §1).
//!
//! Both are built here from the events of [`ever_one_yaml`], and each value gets its place. A
//! document of version 1 keeps every limit of that crate and today's sentences; a document of
//! version 2 has the limits of S1 alone ([`Limits::AppSpec`]), so that Ever One reads every text
//! that Ever Works reads. Its text is read to the end at any depth, even after the first place
//! that is refused, so that a broken syntax anywhere comes before every place. `yaml-rust2`'s `Marker::index` counts
//! characters, though its documentation says bytes: every place here is a byte offset into the
//! text as given.

use crate::Code;
use ever_app_spec::AppIssueCode;
use ever_one_yaml::{
    Aliases, Event, Limits, Marker, Refused, TScalarStyle, Tag, Yaml, events, events_within, loaded,
};
use serde_json::{Map, Number, Value};
use std::collections::{HashMap, HashSet};

/// The largest whole number a document of version 2 holds, either way (2^53 - 1, S1 §1).
const SAFE: u64 = 9_007_199_254_740_991;
/// The most aliases a text of version 2 may hold.
const ALIASES_MAX: u32 = 100;
/// The most nodes its aliases may make, each alias every node of its value.
const MADE_MAX: u64 = 10_000;
/// What a place on a level above 128 is (S1 §1: the root is level 1).
const DEEP: &str = "a place on a level above 128";

/// Which reading a text got (S1 §1).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Reading {
    /// Version 1: as Ever One reads YAML today.
    Today,
    /// Version 2 and newer: S1 §1.
    Strict,
}

/// Why the text is refused, as a whole or at a place.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Refusal {
    pub(crate) code: Code,
    /// JSON Pointer of the place, `""` for the whole text.
    pub(crate) path: String,
    /// Byte offset of the place in the text.
    pub(crate) at: usize,
    /// What is wrong, in sentences that repeat nothing of the text but a key, as today's
    /// sentences of version 1 do.
    pub(crate) message: String,
}

/// The first sentence of a refusal of version 2, by its code.
fn lead(code: Code) -> &'static str {
    match code {
        Code::One(code) => code.message(),
        Code::App(AppIssueCode::InvalidType) => "A key of a block must be a text.",
        Code::App(AppIssueCode::OutOfRange) => "A value is beyond what a document may hold.",
        // The codes of the text: their shared sentence.
        Code::App(code) => ever_app_spec::app_rules()
            .iter()
            .find(|rule| rule.code == code)
            .map_or("The text cannot be read.", |rule| rule.message.as_str()),
    }
}

/// A refusal of version 2: its code's sentence, then what the text holds.
fn says(code: Code, path: &str, at: usize, why: &str) -> Refusal {
    let message = format!("{} The text holds {why}.", lead(code));
    Refusal {
        code,
        path: path.to_owned(),
        at,
        message,
    }
}

/// A refusal of version 1: today's sentence of `ever_one_yaml`, and for an anchor what version 2
/// allows.
fn today_says(code: Code, path: String, at: usize, refused: &Refused) -> Refusal {
    let hint = match refused {
        Refused::Anchors => {
            " Version 2 of the format reads them: write `appSpecVersion: 2` to use them."
        }
        _ => "",
    };
    let message = format!("The file {refused}.{hint}");
    Refusal {
        code,
        path,
        at,
        message,
    }
}

/// Where a value stands in the text, in bytes.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct Spot {
    /// Its key, and how the key is written, for an entry of a block.
    pub(crate) key: Option<(usize, TScalarStyle)>,
    /// Its own start.
    pub(crate) start: usize,
    /// How a scalar is written (`None`: a block, a list or an alias).
    pub(crate) style: Option<TScalarStyle>,
    /// Where a block or a list ends (its end event).
    pub(crate) end: Option<usize>,
    /// Whether it stands in a flow collection, or is one.
    pub(crate) flow: bool,
    /// Whether it is an alias of an anchor's value (spec 089 / H68 decision 28: the writer refuses
    /// a change through it).
    pub(crate) alias: bool,
}

/// What the step read.
pub(crate) struct Tree {
    pub(crate) value: Value,
    pub(crate) reading: Reading,
    pub(crate) spots: Spots,
    /// Each alias that stands for a value, by its path, with the path of its anchor's value, in the
    /// order of the text (spec 089 / H68 decision 28: a change at an anchor reaches them).
    pub(crate) repeats: Vec<(String, String)>,
}

/// Where each value stands, in the shape of the value: no path is written down while the text is
/// read, so a large text costs no more than its values.
#[derive(Debug, Default)]
pub(crate) struct Spots {
    spot: Spot,
    within: Within,
}

#[derive(Debug, Default)]
enum Within {
    #[default]
    Nothing,
    List(Vec<Spots>),
    Block(HashMap<String, Spots>),
}

impl Spots {
    /// Where the value at `path` (a JSON Pointer) stands, when the text writes it.
    pub(crate) fn get(&self, path: &str) -> Option<&Spot> {
        let mut here = self;
        if !path.is_empty() {
            for step in path.strip_prefix('/')?.split('/') {
                here = match &here.within {
                    Within::List(items) => items.get(step.parse::<usize>().ok()?)?,
                    Within::Block(entries) => {
                        entries.get(&step.replace("~1", "/").replace("~0", "~"))?
                    }
                    Within::Nothing => return None,
                };
            }
        }
        Some(&here.spot)
    }
}

impl Tree {
    /// The byte offset an issue at `path` points at: the key of an entry, the value of a list item,
    /// or the nearest place above a value that is not written (a missing field).
    pub(crate) fn place(&self, path: &str) -> usize {
        let mut path = path;
        loop {
            if let Some(spot) = self.spots.get(path) {
                return spot.key.map_or(spot.start, |(key, _)| key);
            }
            match path.rsplit_once('/') {
                Some((above, _)) => path = above,
                None => return 0,
            }
        }
    }
}

/// Reads `text` (at most 256 KiB, which the caller checks first). One pass reads it as version 2
/// and finds the version statement on the way; a text of version 1 is then read again as today.
pub(crate) fn step(text: &str) -> Result<Tree, Refusal> {
    let (swapped, swaps) = Swaps::of(text);
    let strict = build(text, &swapped, &swaps, Reading::Strict);
    let unknown = matches!(&strict.ended, Some((Refused::Syntax(said), _)) if said.contains("unknown anchor"));
    let (reading, broken) = if unknown {
        // The pass stopped at an alias of no anchor: read on past it for the statement and the
        // syntax of the rest.
        let survey = survey(&swapped, text);
        (survey.reading, survey.broken)
    } else {
        let broken = strict
            .ended
            .as_ref()
            .filter(|(refused, _)| of_whole(refused));
        (strict.reading, broken.map(|(_, refusal)| refusal.clone()))
    };
    if reading == Reading::Today {
        let today = build(text, text, &Swaps::default(), Reading::Today);
        return match (today.ended, today.refusal) {
            (Some((_, refusal)), _) | (None, Some(refusal)) => Err(refusal),
            (None, None) => Ok(today.tree),
        };
    }
    whole(text)?;
    if let Some(refusal) = broken {
        return Err(refusal);
    }
    Err(match (strict.refusal, strict.ended) {
        (None, None) => return Ok(strict.tree),
        (None, Some((Refused::Syntax(said), refusal))) if stops_deep(&said) => {
            before_stop(text, &swapped, &swaps, &said).unwrap_or(refusal)
        }
        (Some(refusal), _) | (None, Some((_, refusal))) => refusal,
    })
}

/// Whether `yaml-rust2` stopped at its own limit of 256 levels of flow collections. Such a text is
/// YAML: its answer is the level past 128 before the stop, not its syntax.
fn stops_deep(said: &str) -> bool {
    said.starts_with("recursion limit exceeded")
}

/// The first place refused in the text before the scanner's own stop (`said`). The scanner reads a
/// whole flow collection ahead, so the pass got none of its levels: the text before the stop is
/// read again, where they come before its end. A broken syntax in that text still comes first.
fn before_stop(text: &str, swapped: &str, swaps: &Swaps, said: &str) -> Option<Refusal> {
    let cut = Chars::new(text).said_at(said);
    let (text, read) = (text.get(..cut)?, swapped.get(..cut)?);
    let before = build(text, read, swaps, Reading::Strict);
    match before.ended {
        // The text read ends inside its lists, where it was cut: no syntax is broken.
        Some((Refused::Syntax(said), _)) if Chars::new(text).said_at(&said) >= cut => {
            before.refusal
        }
        Some((refused, refusal)) if of_whole(&refused) => Some(refusal),
        ended => before.refusal.or(ended.map(|(_, refusal)| refusal)),
    }
}

/// Whether the events' refusal is one of the whole text (its syntax) rather than of a place.
fn of_whole(refused: &Refused) -> bool {
    match refused {
        Refused::Syntax(said) => !at_place(said) && !stops_deep(said),
        Refused::Documents => true,
        _ => false,
    }
}

/// The checks of the whole text of version 2 that come before its syntax: line ends, directives.
fn whole(text: &str) -> Result<(), Refusal> {
    let bytes = text.as_bytes();
    let lone = (0..bytes.len()).find(|&at| bytes[at] == b'\r' && bytes.get(at + 1) != Some(&b'\n'));
    if let Some(at) = lone {
        return Err(syntax("", at, "a carriage return without a line feed"));
    }
    let mut at = 0;
    for line in text.split_inclusive('\n') {
        let bare = line.trim_start_matches('\u{feff}').trim();
        if bare.starts_with('%') {
            let words: Vec<&str> = bare.split_whitespace().collect();
            let yaml12 = words.len() >= 2 && words[..2] == ["%YAML", "1.2"];
            if !yaml12 || words.get(2).is_some_and(|word| !word.starts_with('#')) {
                return Err(syntax("", at, "a directive other than `%YAML 1.2`"));
            }
        } else if !bare.is_empty() && !bare.starts_with('#') {
            break;
        }
        at += line.len();
    }
    Ok(())
}

fn syntax(path: &str, at: usize, why: &str) -> Refusal {
    says(Code::App(AppIssueCode::YamlSyntax), path, at, why)
}

/// Bytes that are not UTF-8, refused at the first one that is not (`at`).
pub(crate) fn not_utf8(at: usize) -> Refusal {
    syntax("", at, "a byte that is not UTF-8")
}

/// Escapes `\uXXXX` of half a character, written over with one escape the text never uses, of the
/// same length, so that `yaml-rust2` (which refuses a valid pair too) reads the text with the same
/// places. A value that holds one is read again from the text as given ([`Builder::unswap`]).
#[derive(Default)]
struct Swaps {
    /// Byte offsets of the swapped escapes, in order.
    at: Vec<usize>,
    /// The escape written over each: `\u` and four digits.
    with: String,
}

impl Swaps {
    fn of(text: &str) -> (String, Self) {
        let mut used = HashSet::new();
        let mut at = Vec::new();
        for (offset, _) in text.match_indices("\\u") {
            let code = text
                .get(offset + 2..offset + 6)
                .and_then(|hex| u32::from_str_radix(hex, 16).ok());
            if let Some(code) = code {
                used.insert(code);
                if (0xD800..=0xDFFF).contains(&code) {
                    at.push(offset);
                }
            }
        }
        if at.is_empty() {
            return (text.to_owned(), Self::default());
        }
        let free = (0xE000..=0xFFFD)
            .chain(0x100..=0xD7FF)
            .find(|code| !used.contains(code));
        let with = format!("\\u{:04X}", free.unwrap_or(0xE000));
        let mut swapped = text.to_owned();
        for &offset in &at {
            swapped.replace_range(offset..offset + 6, &with);
        }
        (swapped, Self { at, with })
    }
}

/// What today's reading says the version is, and the first refusal of the whole text's syntax.
struct Survey {
    reading: Reading,
    broken: Option<Refusal>,
}

/// What the events wait for in each open block or list, as far as the version statement goes.
enum Slot {
    List,
    Key,
    Value(Key),
}

/// A key on the way to `spec.appSpecVersion`.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Key {
    Spec,
    Version,
    Other,
}

impl Key {
    fn of(text: &str) -> Self {
        match text {
            "spec" => Self::Spec,
            "appSpecVersion" => Self::Version,
            _ => Self::Other,
        }
    }
}

/// The version statement followed through the events, as today's reading reads it.
#[derive(Default)]
struct Statement {
    slots: Vec<Slot>,
    /// `None`: none yet; [`Yaml::BadValue`]: one that is no scalar.
    found: Option<Yaml>,
}

impl Statement {
    fn follow(&mut self, event: &Event) {
        let at_version = matches!(
            self.slots.as_slice(),
            [Slot::Value(Key::Spec), Slot::Value(Key::Version)]
        );
        if at_version && self.found.is_none() {
            self.found = match event {
                Event::Scalar(value, style, _, tag) => Some(loaded(value, *style, tag.as_ref())),
                Event::Alias(_) | Event::SequenceStart(..) | Event::MappingStart(..) => {
                    Some(Yaml::BadValue)
                }
                _ => None,
            };
        }
        match event {
            Event::Scalar(value, ..) => self.read_one(Key::of(value)),
            Event::Alias(_) => self.read_one(Key::Other),
            Event::SequenceStart(..) => self.slots.push(Slot::List),
            Event::MappingStart(..) => self.slots.push(Slot::Key),
            Event::SequenceEnd | Event::MappingEnd => {
                self.slots.pop();
                self.read_one(Key::Other);
            }
            _ => {}
        }
    }

    /// The node that came next has been read.
    fn read_one(&mut self, key: Key) {
        match self.slots.last_mut() {
            Some(slot @ Slot::Key) => *slot = Slot::Value(key),
            Some(slot @ Slot::Value(_)) => *slot = Slot::Key,
            _ => {}
        }
    }

    /// The reading it asks for: version 1 when there is none, or it is 1.
    fn reading(&self) -> Reading {
        match &self.found {
            None | Some(Yaml::Integer(1)) => Reading::Today,
            Some(Yaml::Real(real)) if real.parse::<f64>() == Ok(1.0) => Reading::Today,
            Some(_) => Reading::Strict,
        }
    }
}

/// The statement and the syntax of a text whose pass stopped at an alias of no anchor, which stops
/// `yaml-rust2`: each such alias (at most 101) is written over with a quoted text of as many
/// characters and the text read again, so that a broken syntax further on still comes first.
fn survey(swapped: &str, text: &str) -> Survey {
    let mut read = swapped.to_owned();
    let mut passes = 0;
    let (statement, outcome) = loop {
        let (statement, outcome) = scan(&read);
        passes += 1;
        match &outcome {
            Err(Refused::Syntax(said))
                if said.contains("unknown anchor")
                    && passes <= ALIASES_MAX
                    && unalias(&mut read, said) => {}
            _ => break (statement, outcome),
        }
    };
    let mut chars = Chars::new(text);
    let broken = outcome.err().and_then(|refused| match refused {
        Refused::Syntax(said) if !at_place(&said) && !stops_deep(&said) => {
            Some(syntax("", chars.said_at(&said), &words(&said)))
        }
        Refused::Documents => Some(syntax("", text.len(), "more than one document")),
        _ => None,
    });
    Survey {
        reading: statement.reading(),
        broken,
    }
}

/// One pass that only follows the statement, and how it ended.
fn scan(read: &str) -> (Statement, Result<(), Refused>) {
    let mut statement = Statement::default();
    let outcome = events_within(read, Limits::AppSpec { nesting: false }, |event, _| {
        statement.follow(&event);
        Ok(())
    });
    (statement, outcome)
}

/// Writes the alias that `said` names (`*name`, at a character offset after the byte order mark)
/// over with a double-quoted text of as many characters. `false` when no alias stands there.
fn unalias(read: &mut String, said: &str) -> bool {
    let skip = if read.starts_with('\u{feff}') { 3 } else { 0 };
    let index = said
        .rsplit_once(" at byte ")
        .and_then(|(_, rest)| rest.split(' ').next())
        .and_then(|n| n.parse::<usize>().ok());
    let Some(start) = index
        .and_then(|n| read[skip..].char_indices().nth(n))
        .map(|(at, _)| skip + at)
    else {
        return false;
    };
    let name = read[start..]
        .char_indices()
        .skip(1)
        .find(|&(_, c)| c.is_whitespace() || matches!(c, ',' | '[' | ']' | '{' | '}'))
        .map_or(read.len() - start, |(at, _)| at);
    let count = read[start..start + name].chars().count();
    if !read[start..].starts_with('*') || count < 2 {
        return false;
    }
    let quoted = format!("\"{}\"", "a".repeat(count - 2));
    read.replace_range(start..start + name, &quoted);
    true
}

/// Whether a refusal of `yaml-rust2` names a place rather than the whole text: an alias of no
/// anchor, or an escape that is not a whole character.
fn at_place(said: &str) -> bool {
    said.contains("unknown anchor") || said.contains("invalid Unicode character escape")
}

/// `yaml-rust2`'s words without the place (its words never repeat the text).
fn words(said: &str) -> String {
    let what = said.rsplit_once(" at byte ").map_or(said, |(what, _)| what);
    format!("no YAML here ({what})")
}

/// Character offsets of the text after its byte order mark (where `yaml-rust2` counts from), as
/// byte offsets of the text as given. The offsets asked for mostly grow, so this walks forward.
struct Chars<'t> {
    text: &'t str,
    /// The byte order mark's length.
    skip: usize,
    /// The last place asked for: characters, bytes.
    last: (usize, usize),
}

impl<'t> Chars<'t> {
    fn new(text: &'t str) -> Self {
        let skip = if text.starts_with('\u{feff}') { 3 } else { 0 };
        Self {
            text,
            skip,
            last: (0, skip),
        }
    }

    fn at(&mut self, chars: usize) -> usize {
        if chars < self.last.0 {
            self.last = (0, self.skip);
        }
        let (mut count, mut byte) = self.last;
        for c in self.text[byte..].chars() {
            if count == chars {
                break;
            }
            count += 1;
            byte += c.len_utf8();
        }
        self.last = (count, byte);
        byte
    }

    fn mark(&mut self, mark: Marker) -> usize {
        self.at(mark.index())
    }

    /// The place in a refusal's words ("… at byte N line …", N counted in characters).
    fn said_at(&mut self, said: &str) -> usize {
        let number = said
            .rsplit_once(" at byte ")
            .and_then(|(_, rest)| rest.split(' ').next());
        number
            .and_then(|n| n.parse().ok())
            .map_or(0, |n| self.at(n))
    }
}

/// A block or a list being built.
struct Frame {
    path: String,
    open: Open,
    anchor: usize,
    /// The nodes it makes so far, itself included (S1: a node is a block, a list or a value).
    made: u64,
    spot: Spot,
    within: Within,
}

/// An anchor's value: a scalar itself, a block or a list by its path, read where it stands when an
/// alias asks for it, so that nested anchors keep no copies.
enum Anchored {
    Value(Value),
    At(String),
}

enum Open {
    List(Vec<Value>),
    /// The entries, and a key that waits for its value: its text, where and how it is written.
    Block(Map<String, Value>, Option<(String, usize, TScalarStyle)>),
}

struct Builder<'t> {
    text: &'t str,
    swaps: &'t Swaps,
    reading: Reading,
    chars: Chars<'t>,
    open: Vec<Frame>,
    root: Option<Value>,
    /// Each anchor's value and the nodes it makes, and the anchors whose value is still open.
    anchors: HashMap<usize, (Anchored, u64)>,
    unfinished: HashSet<usize>,
    /// Where each anchor's value stands, and each alias with the anchor it repeats.
    anchored_at: HashMap<usize, String>,
    repeats: Vec<(String, String)>,
    aliases: u32,
    made: u64,
    /// Where the root stands.
    spots: Spots,
    /// The first refusal at a place. Then nothing more is built, but the text is read to its end,
    /// because a refusal of the whole text (version 2) or of a limit of `ever_one_yaml` (version 1,
    /// whose reading builds only once the whole file is read) comes before it.
    refusal: Option<Refusal>,
    statement: Statement,
    /// Where the last event stands.
    last: usize,
}

/// What one pass read.
struct Built {
    /// The reading that the version statement asks for, as far as the pass read.
    reading: Reading,
    /// How the events stopped before the end, also as a refusal at the place they stopped.
    ended: Option<(Refused, Refusal)>,
    /// The first refusal at a place.
    refusal: Option<Refusal>,
    /// What was built, whole when nothing was refused.
    tree: Tree,
}

fn build(text: &str, read: &str, swaps: &Swaps, reading: Reading) -> Built {
    let mut builder = Builder {
        text,
        swaps,
        reading,
        chars: Chars::new(text),
        open: Vec::new(),
        root: None,
        anchors: HashMap::new(),
        unfinished: HashSet::new(),
        anchored_at: HashMap::new(),
        repeats: Vec::new(),
        aliases: 0,
        made: 0,
        spots: Spots::default(),
        refusal: None,
        statement: Statement::default(),
        last: 0,
    };
    // Version 2 counts its own levels (`open_one`), so that the text is read to its end.
    let limits = match reading {
        Reading::Today => Limits::EverOne(Aliases::Refused),
        Reading::Strict => Limits::AppSpec { nesting: false },
    };
    let outcome = events_within(read, limits, |event, mark| {
        let at = builder.chars.mark(mark);
        builder.last = at;
        builder.statement.follow(&event);
        if builder.refusal.is_none()
            && let Err(refusal) = builder.event(event, at)
        {
            builder.refusal = Some(refusal);
        }
        Ok(())
    });
    let ended = outcome.err().map(|refused| {
        let refusal = builder.refused(&refused);
        (refused, refusal)
    });
    Built {
        reading: builder.statement.reading(),
        ended,
        refusal: builder.refusal,
        tree: Tree {
            value: builder.root.unwrap_or(Value::Null),
            reading,
            spots: builder.spots,
            repeats: builder.repeats,
        },
    }
}

/// A JSON Pointer step.
fn step_of(key: &str) -> String {
    format!("/{}", key.replace('~', "~0").replace('/', "~1"))
}

impl Builder<'_> {
    /// Whether the node that comes next is a key.
    fn at_key(&self) -> bool {
        matches!(
            self.open.last(),
            Some(Frame {
                open: Open::Block(_, None),
                ..
            })
        )
    }

    /// The path of the node that comes next (of its block, for a key). Written only for a
    /// refusal, a block or a list, never for each value.
    fn next(&self) -> String {
        match self.open.last() {
            None => String::new(),
            Some(Frame {
                path,
                open: Open::List(items),
                ..
            }) => format!("{path}/{}", items.len()),
            Some(Frame {
                path,
                open: Open::Block(_, Some((key, ..))),
                ..
            }) => path.clone() + &step_of(key),
            Some(Frame { path, .. }) => path.clone(),
        }
    }

    /// A refusal of the events themselves, at the node that comes next.
    fn refused(&mut self, refused: &Refused) -> Refusal {
        let path = self.next();
        let at = self.last;
        let syntax_code = Code::App(AppIssueCode::YamlSyntax);
        let (code, path, at) = match refused {
            Refused::Syntax(said) if stops_deep(said) => (
                Code::App(AppIssueCode::OutOfRange),
                path,
                self.chars.said_at(said),
            ),
            Refused::Syntax(said) if at_place(said) => {
                (syntax_code, path, self.chars.said_at(said))
            }
            Refused::Syntax(said) => (syntax_code, String::new(), self.chars.said_at(said)),
            Refused::Documents => (syntax_code, String::new(), self.text.len()),
            Refused::TooDeep => (Code::App(AppIssueCode::OutOfRange), path, at),
            Refused::Anchors | Refused::AliasInside => {
                (Code::App(AppIssueCode::YamlAliasLimit), path, at)
            }
            Refused::AliasesAdd(_) => (Code::App(AppIssueCode::YamlAliasLimit), String::new(), 0),
            _ => (Code::App(AppIssueCode::FileTooLarge), String::new(), 0),
        };
        if self.reading == Reading::Today {
            return today_says(code, path, at, refused);
        }
        let why = match refused {
            Refused::Syntax(said) if stops_deep(said) => DEEP.to_owned(),
            Refused::Syntax(said) if at_place(said) => {
                "an alias of no anchor, or an escape that is not a whole character".to_owned()
            }
            Refused::Syntax(said) => words(said),
            Refused::Documents => "more than one document".to_owned(),
            Refused::TooDeep => DEEP.to_owned(),
            other => format!("what Ever One does not read: the file {other}"),
        };
        says(code, &path, at, &why)
    }

    /// The value at `path`, which has ended, in the blocks and lists still open.
    fn value_at(&self, path: &str) -> Option<&Value> {
        let frame = self.open.iter().rev().find(|frame| {
            path.strip_prefix(frame.path.as_str())
                .is_some_and(|rest| rest.starts_with('/'))
        })?;
        let rest = &path[frame.path.len() + 1..];
        let (first, deeper) = rest.find('/').map_or((rest, ""), |at| rest.split_at(at));
        let child = match &frame.open {
            Open::List(items) => items.get(first.parse::<usize>().ok()?),
            Open::Block(entries, _) => entries.get(&first.replace("~1", "/").replace("~0", "~")),
        };
        child?.pointer(deeper)
    }

    fn event(&mut self, event: Event, at: usize) -> Result<(), Refusal> {
        match event {
            Event::Scalar(text, style, anchor, tag) => {
                self.scalar(text, style, anchor, tag.as_ref(), at)
            }
            Event::SequenceStart(anchor, tag) => {
                self.open_one(Open::List(Vec::new()), anchor, tag.is_some(), at)
            }
            Event::MappingStart(anchor, tag) => {
                self.open_one(Open::Block(Map::new(), None), anchor, tag.is_some(), at)
            }
            Event::SequenceEnd | Event::MappingEnd => {
                if let Some(frame) = self.open.pop() {
                    let value = match frame.open {
                        Open::List(items) => Value::Array(items),
                        Open::Block(entries, _) => Value::Object(entries),
                    };
                    if frame.anchor > 0 {
                        self.unfinished.remove(&frame.anchor);
                        let at_path = Anchored::At(frame.path.clone());
                        self.anchors.insert(frame.anchor, (at_path, frame.made));
                    }
                    let spots = Spots {
                        spot: Spot {
                            end: Some(at),
                            ..frame.spot
                        },
                        within: frame.within,
                    };
                    self.place(value, spots, frame.made);
                }
                Ok(())
            }
            Event::Alias(anchor) => self.alias(anchor, at),
            Event::Nothing
            | Event::StreamStart
            | Event::StreamEnd
            | Event::DocumentStart
            | Event::DocumentEnd => Ok(()),
        }
    }

    /// A block or a list starts.
    fn open_one(
        &mut self,
        open: Open,
        anchor: usize,
        tagged: bool,
        at: usize,
    ) -> Result<(), Refusal> {
        let path = self.next();
        if self.at_key() {
            return Err(not_text(&path, at));
        }
        if self.reading == Reading::Strict {
            if self.open.len() >= ever_one_yaml::NESTING_MAX {
                return Err(says(Code::App(AppIssueCode::OutOfRange), &path, at, DEEP));
            }
            if tagged {
                return Err(syntax(&path, at, "a tag"));
            }
        }
        if anchor > 0 {
            self.unfinished.insert(anchor);
            self.anchored_at.insert(anchor, path.clone());
        }
        let mut spot = Spot {
            start: at,
            ..self.key_spot()
        };
        spot.flow |= matches!(self.text.as_bytes().get(at), Some(b'[' | b'{'));
        let within = match open {
            Open::List(_) => Within::List(Vec::new()),
            Open::Block(..) => Within::Block(HashMap::new()),
        };
        self.open.push(Frame {
            path,
            open,
            anchor,
            made: 1,
            spot,
            within,
        });
        Ok(())
    }

    /// The key part of a spot for the node that comes next.
    fn key_spot(&self) -> Spot {
        let flow = self.open.last().is_some_and(|frame| frame.spot.flow);
        match self.open.last() {
            Some(Frame {
                open: Open::Block(_, Some((_, key, style))),
                ..
            }) => Spot {
                key: Some((*key, *style)),
                flow,
                ..Spot::default()
            },
            _ => Spot {
                flow,
                ..Spot::default()
            },
        }
    }

    /// A value has been read, with where it stands: into the open block or list, or as the root.
    fn place(&mut self, value: Value, spots: Spots, made: u64) {
        match self.open.last_mut() {
            None => {
                self.root = Some(value);
                self.spots = spots;
            }
            Some(frame) => {
                frame.made = frame.made.saturating_add(made);
                match (&mut frame.open, &mut frame.within) {
                    (Open::List(items), Within::List(places)) => {
                        items.push(value);
                        places.push(spots);
                    }
                    (Open::Block(entries, key), Within::Block(places)) => {
                        if let Some((key, ..)) = key.take() {
                            places.insert(key.clone(), spots);
                            entries.insert(key, value);
                        }
                    }
                    _ => {}
                }
            }
        }
    }

    /// A key has been read: refused when it is not a text, or is there twice.
    fn key(&mut self, key: Value, at: usize, style: TScalarStyle) -> Result<(), Refusal> {
        let reading = self.reading;
        let Some(frame) = self.open.last_mut() else {
            return Ok(());
        };
        let Value::String(key) = key else {
            return Err(not_text(&frame.path, at));
        };
        if let Open::Block(entries, waiting) = &mut frame.open {
            if entries.contains_key(&key) {
                let path = frame.path.clone() + &step_of(&key);
                let code = Code::App(AppIssueCode::DuplicateKey);
                return Err(match reading {
                    Reading::Strict => says(code, &path, at, "a key twice in one block"),
                    Reading::Today => today_says(code, path, at, &Refused::twice(Some(&key))),
                });
            }
            // `yaml-rust2` marks a block's start at its first `:`; its place is its first key.
            if entries.is_empty() && !frame.spot.flow {
                frame.spot.start = at;
            }
            *waiting = Some((key, at, style));
        }
        Ok(())
    }

    fn scalar(
        &mut self,
        text: String,
        style: TScalarStyle,
        anchor: usize,
        tag: Option<&Tag>,
        at: usize,
    ) -> Result<(), Refusal> {
        let is_key = self.at_key();
        let value = match self.reading {
            Reading::Strict if tag.is_some() => return Err(syntax(&self.next(), at, "a tag")),
            Reading::Strict => self
                .unswap(text, style, at)
                .ok_or_else(|| syntax(&self.next(), at, "an escape that is half a character"))?,
            Reading::Today => today(&loaded(&text, style, tag)),
        };
        let value = match (value, is_key) {
            (Err(_), true) => return Err(not_text(&self.next(), at)),
            (Err(code), false) => {
                let why = match code {
                    AppIssueCode::OutOfRange => {
                        "a number that is not finite, or a whole number beyond ±9,007,199,254,740,991"
                    }
                    _ => "a value that is not what its tag says",
                };
                return Err(says(Code::App(code), &self.next(), at, why));
            }
            (Ok(value), _) => value,
        };
        if anchor > 0 {
            self.anchors
                .insert(anchor, (Anchored::Value(value.clone()), 1));
            if !is_key {
                let at_path = self.next();
                self.anchored_at.insert(anchor, at_path);
            }
        }
        if is_key {
            return self.key(value, at, style);
        }
        let spot = Spot {
            start: at,
            style: Some(style),
            ..self.key_spot()
        };
        self.place(
            value,
            Spots {
                spot,
                within: Within::Nothing,
            },
            1,
        );
        Ok(())
    }

    fn alias(&mut self, anchor: usize, at: usize) -> Result<(), Refusal> {
        let (path, is_key) = (self.next(), self.at_key());
        if self.unfinished.contains(&anchor) {
            return Err(syntax(
                &path,
                at,
                "an alias inside the value its anchor names",
            ));
        }
        let found = self.anchors.get(&anchor).and_then(|(anchored, made)| {
            let value = match anchored {
                Anchored::Value(value) => Some(value),
                Anchored::At(at_path) => self.value_at(at_path),
            };
            value.map(|value| (value.clone(), *made))
        });
        let Some((value, made)) = found else {
            return Err(syntax(&path, at, "an alias of no anchor"));
        };
        self.aliases += 1;
        self.made = self.made.saturating_add(made);
        if self.aliases > ALIASES_MAX || self.made > MADE_MAX {
            let why = "more than 100 aliases, or more than 10,000 nodes made by them";
            return Err(says(
                Code::App(AppIssueCode::YamlAliasLimit),
                &path,
                at,
                why,
            ));
        }
        if is_key {
            return self.key(value, at, TScalarStyle::Plain);
        }
        if let Some(anchored) = self.anchored_at.get(&anchor) {
            self.repeats.push((path, anchored.clone()));
        }
        let spot = Spot {
            start: at,
            alias: true,
            ..self.key_spot()
        };
        self.place(
            value,
            Spots {
                spot,
                within: Within::Nothing,
            },
            made,
        );
        Ok(())
    }

    /// A scalar of version 2. One that holds a swapped escape ([`Swaps`]) is read again from the text
    /// as given: a double-quoted one alone, each pair written as its character; another gets the escapes
    /// back as written.
    /// `None` when it holds half a character.
    fn unswap(
        &self,
        text: String,
        style: TScalarStyle,
        at: usize,
    ) -> Option<Result<Value, AppIssueCode>> {
        let swaps = self.swaps;
        let text = if swaps.at.is_empty() {
            text
        } else if style == TScalarStyle::DoubleQuoted {
            let end = quoted_end(self.text, at).unwrap_or(self.text.len());
            let first = swaps.at.partition_point(|&offset| offset < at);
            if swaps.at.get(first).is_some_and(|&offset| offset < end) {
                reread(&self.text[at..end])?
            } else {
                text
            }
        } else if text.contains(&swaps.with) {
            let mut given = swaps.at.iter().filter(|&&offset| offset >= at);
            let mut out = String::new();
            let mut rest = text.as_str();
            while let Some((before, after)) = rest.split_once(&swaps.with) {
                out.push_str(before);
                out.push_str(given.next().map_or(swaps.with.as_str(), |&offset| {
                    &self.text[offset..offset + 6]
                }));
                rest = after;
            }
            out + rest
        } else {
            text
        };
        Some(if style == TScalarStyle::Plain {
            plain(&text)
        } else {
            Ok(Value::String(text))
        })
    }
}

fn not_text(path: &str, at: usize) -> Refusal {
    says(
        Code::App(AppIssueCode::InvalidType),
        path,
        at,
        "a key that is not a text",
    )
}

/// The end of the double-quoted scalar that starts at `at`, just after its closing quote.
pub(crate) fn quoted_end(text: &str, at: usize) -> Option<usize> {
    let mut chars = text.get(at + 1..)?.char_indices();
    while let Some((offset, c)) = chars.next() {
        match c {
            '\\' => drop(chars.next()),
            '"' => return Some(at + 1 + offset + 1),
            _ => {}
        }
    }
    None
}

/// A double-quoted scalar read alone, each pair of `\u` escapes of half a character written as the
/// character itself first. `None` when it still holds half a character.
fn reread(quoted: &str) -> Option<String> {
    let half = |escape: &str, from: u32| {
        let code = u32::from_str_radix(escape.get(2..6)?, 16).ok()?;
        (escape.starts_with("\\u") && (from..from + 0x400).contains(&code)).then_some(code)
    };
    let mut written = String::new();
    let mut rest = quoted;
    while let Some(offset) = rest.find('\\') {
        written.push_str(&rest[..offset]);
        rest = &rest[offset..];
        let pair = half(rest, 0xD800).zip(rest.get(6..).and_then(|low| half(low, 0xDC00)));
        if let Some((high, low)) = pair {
            let code = 0x10000 + ((high - 0xD800) << 10) + (low - 0xDC00);
            written.extend(char::from_u32(code));
            rest = &rest[12..];
        } else {
            let next = rest[1..].chars().next().map_or(1, |c| 1 + c.len_utf8());
            written.push_str(&rest[..next]);
            rest = &rest[next..];
        }
    }
    written.push_str(rest);
    let mut read = None;
    events(&written, Aliases::Refused, |event, _| {
        if let Event::Scalar(value, ..) = event {
            read = Some(value);
        }
        Ok(())
    })
    .ok()?;
    read
}

/// A plain scalar of version 2: the core schema of YAML 1.2, every number finite and every whole
/// number within ±(2^53 - 1).
pub(crate) fn plain(text: &str) -> Result<Value, AppIssueCode> {
    match text {
        "" | "~" | "null" | "Null" | "NULL" => return Ok(Value::Null),
        "true" | "True" | "TRUE" => return Ok(Value::Bool(true)),
        "false" | "False" | "FALSE" => return Ok(Value::Bool(false)),
        _ => {}
    }
    let unsigned = text.strip_prefix(['-', '+']).unwrap_or(text);
    if matches!(unsigned, ".inf" | ".Inf" | ".INF") || matches!(text, ".nan" | ".NaN" | ".NAN") {
        return Err(AppIssueCode::OutOfRange);
    }
    let digits = |s: &str, radix: u32| !s.is_empty() && s.chars().all(|c| c.is_digit(radix));
    let radix = [("0x", 16), ("0o", 8)]
        .into_iter()
        .find_map(|(prefix, radix)| Some((text.strip_prefix(prefix)?, radix)));
    let whole = match radix {
        Some((rest, radix)) if digits(rest, radix) => Some(i128::from_str_radix(rest, radix).ok()),
        _ if digits(unsigned, 10) => Some(text.parse::<i128>().ok()),
        _ => None,
    };
    if let Some(whole) = whole {
        return match whole.map(i64::try_from) {
            Some(Ok(n)) if n.unsigned_abs() <= SAFE => Ok(Value::from(n)),
            _ => Err(AppIssueCode::OutOfRange),
        };
    }
    let (mantissa, exponent) = unsigned
        .split_once(['e', 'E'])
        .map_or((unsigned, None), |(m, e)| (m, Some(e)));
    let (int, fraction) = mantissa.split_once('.').unwrap_or((mantissa, ""));
    let is_float = (digits(int, 10) || (int.is_empty() && digits(fraction, 10)))
        && (fraction.is_empty() || digits(fraction, 10))
        && exponent.is_none_or(|e| digits(e.strip_prefix(['-', '+']).unwrap_or(e), 10));
    if !is_float {
        return Ok(Value::String(text.to_owned()));
    }
    let number: f64 = text.parse().map_err(|_| AppIssueCode::OutOfRange)?;
    #[expect(clippy::cast_precision_loss, reason = "2^53 - 1 is exact in f64")]
    let safe = SAFE as f64;
    if !number.is_finite() || (number.fract() == 0.0 && number.abs() > safe) {
        Err(AppIssueCode::OutOfRange)
    } else if number.fract() == 0.0 {
        #[expect(
            clippy::cast_possible_truncation,
            reason = "a whole number within ±2^53, checked above"
        )]
        Ok(Value::from(number as i64))
    } else {
        Number::from_f64(number)
            .map(Value::Number)
            .ok_or(AppIssueCode::OutOfRange)
    }
}

/// A scalar of version 1 as JSON, as today's reading gives it (`yaml-rust2`'s values).
fn today(yaml: &Yaml) -> Result<Value, AppIssueCode> {
    Ok(match yaml {
        Yaml::Null => Value::Null,
        Yaml::Boolean(b) => Value::Bool(*b),
        Yaml::Integer(i) => Value::from(*i),
        Yaml::Real(_) => Value::Number(
            yaml.as_f64()
                .and_then(Number::from_f64)
                .ok_or(AppIssueCode::OutOfRange)?,
        ),
        Yaml::String(text) => Value::String(text.clone()),
        _ => return Err(AppIssueCode::InvalidType),
    })
}
