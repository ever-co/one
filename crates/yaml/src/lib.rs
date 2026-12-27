//! YAML read without recursion, under one set of limits. Every reader that builds a tree from YAML
//! text goes through here, never through `yaml-rust2`'s own loaders, which `clippy.toml` bans:
//! `Parser::load` and `YamlLoader` recurse once per nesting level, so 100 KB of `- - - …` overflows
//! a 2 MiB stack (a tokio worker's) and aborts the whole process, and `YamlLoader` keeps a copy of
//! each anchored node and copies it again at each alias, so a few lines of nested anchors or
//! aliases grow into billions of nodes.
//!
//! [`events`] reads a file one event at a time ([`yaml_rust2::parser::Parser::next_token`], which
//! keeps its own stack) and refuses it at the first event past a limit: [`BYTES_MAX`] of text,
//! one document, [`NESTING_MAX`] levels, [`NODES_MAX`] nodes, [`TEXT_MAX`] of text once its tags
//! are spelled out, and anchors and aliases as [`Aliases`] says: refused, or what the aliases add
//! bounded by what the file writes (plan §4 of spec 083). [`build`] builds a reader's tree from
//! that pass's own events, once the pass has read the whole file within every limit: one parser
//! decides what the file holds, and each alias is built where it stands, so a reader holds what
//! the pass counted and nothing more. [`load`] is `yaml-rust2`'s tree, built so, with every anchor
//! and alias refused.
//!
//! [`events_within`] reads under another set, [`Limits::AppSpec`]: the App document of version 2
//! and newer is read alike by Ever One and Ever Works, so it has the limits of its contract (S1 §1
//! of spec 089) and no other, and its reader counts its aliases itself.
//!
//! The limits are set here, not by the readers that go through here. Two readers read
//! `yaml-rust2`'s events themselves, each under limits of its own, and build nothing an alias
//! copies: the runner agent's check that a `ever.yml` is YAML (`crates/runner-agent`, 1 MiB and
//! 200,000 events), and the flow reader (`crates/contracts/flow`), which refuses every anchor,
//! alias and tag.

#![cfg_attr(
    test,
    allow(
        clippy::unwrap_used,
        clippy::expect_used,
        reason = "assertions in tests are the point; a failed unwrap IS the test failing"
    )
)]

use std::collections::HashMap;
use std::ops::Range;

pub use compose::build_compose;
pub use scalar::{Scalar, typed};
pub use yaml_rust2::Yaml;
use yaml_rust2::parser::Parser;
pub use yaml_rust2::parser::{Event, Tag};
pub use yaml_rust2::scanner::{Marker, TScalarStyle};

/// The most text a file may hold, in bytes (256 KiB).
pub const BYTES_MAX: usize = 256 * 1024;

/// The deepest a file's values may nest (`serde_norway`'s own limit).
pub const NESTING_MAX: usize = 128;

/// The most nodes a file may write: its scalars, sequences, mappings and aliases, each alias as
/// one node.
pub const NODES_MAX: u64 = 50_000;

/// The most text a file may write once its escapes are read and its tags spelled out, in bytes (4
/// MiB): its scalars' text and each node's tag as the parser resolves it. A `%TAG` directive lets a
/// few bytes stand for a long prefix, and the parser gives each tagged node its own copy, which
/// [`build`] keeps until the pass has read the file. A file within [`BYTES_MAX`] writes at most
/// about 1.5 times that much text (an escape such as `\L` is three bytes once read), and a core tag
/// adds about 20 bytes to its node.
pub const TEXT_MAX: u64 = 4 << 20;

/// How many times what the whole file writes its aliases may add, once copied
/// ([`Aliases::Bounded`]).
pub const ALIASES_RATIO: u64 = 10;

/// The nodes a smaller file's aliases may add, once copied: what the build allowed a Compose file
/// in all, copies included, before this crate.
pub const ALIASES_NODES_FLOOR: u64 = 50_000;

/// The bytes of text a smaller file's aliases may add, once copied (1 MiB).
pub const ALIASES_BYTES_FLOOR: u64 = 1 << 20;

/// The most nodes any file's aliases may add, once copied, whatever its size.
pub const ALIASES_NODES_MAX: u64 = 100_000;

/// The most bytes of text any file's aliases may add, once copied, whatever its size (16 MiB).
pub const ALIASES_BYTES_MAX: u64 = 16 << 20;

/// What an anchor (`&name`) and an alias (`*name`) may do in a file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Aliases {
    /// Any anchor or alias is refused: for a format whose writer never writes one.
    Refused,
    /// What the file's aliases would add once copied may not pass [`ALIASES_RATIO`] times what
    /// the whole file writes, counted in nodes and in bytes of text (a scalar's and a tag's), or
    /// the floors for a smaller file, and never the ceilings ([`ALIASES_NODES_MAX`],
    /// [`ALIASES_BYTES_MAX`]). No copy may nest deeper than [`NESTING_MAX`] levels where it
    /// stands. For a format whose writers use anchors, such as Compose.
    Bounded,
}

/// Which limits a pass of [`events_within`] keeps.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Limits {
    /// Every limit of this crate, with anchors and aliases as [`Aliases`] says: those of [`events`].
    EverOne(Aliases),
    /// Those of an App document of version 2 and newer (S1 §1 of spec 089), which Ever One and Ever
    /// Works read alike, and no other: [`BYTES_MAX`] of text, one document and, with `nesting`,
    /// [`NESTING_MAX`] levels. Anchors and aliases are allowed and not counted here: the App
    /// document's reader (`crates/app-document`) counts them, at most 100 aliases that make at most
    /// 10,000 nodes, and builds each copy itself. Without `nesting` a pass reads the whole text
    /// whatever its depth, to find its syntax errors first. `yaml-rust2`'s scanner still stops at
    /// 256 levels of flow collections, before the events of the levels below; that stop is then
    /// [`Refused::Syntax`] with the scanner's words (`recursion limit exceeded`) and place, so the
    /// reader can read the text before it again and find the level past 128 there.
    AppSpec {
        /// Whether [`NESTING_MAX`] holds.
        nesting: bool,
    },
}

/// Why a file is refused. Each message reads after "the file …" (each reader puts its own
/// subject in front), names the rule, and says what to do.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum Refused {
    /// It is not YAML: the parser's own words.
    #[error("is not YAML: {0}")]
    Syntax(String),
    /// It holds more than [`BYTES_MAX`] bytes of text.
    #[error(
        "is larger than {} KiB, the most Ever One reads in a YAML file: make it smaller",
        BYTES_MAX / 1024
    )]
    TooLarge,
    /// It holds more than one document.
    #[error("holds more than one YAML document: keep one document in the file")]
    Documents,
    /// It nests deeper than [`NESTING_MAX`] levels.
    #[error(
        "nests deeper than {NESTING_MAX} levels, the most Ever One reads in a YAML file: nest its \
         values less deeply"
    )]
    TooDeep,
    /// It writes more than [`NODES_MAX`] nodes.
    #[error(
        "holds more than {NODES_MAX} YAML nodes, the most Ever One reads in a YAML file: make it \
         smaller"
    )]
    TooManyNodes,
    /// It writes more than [`TEXT_MAX`] bytes of text, its tags spelled out.
    #[error(
        "holds more than {} MiB of text once its tags are spelled out (`%TAG`), the most Ever One \
         reads in a YAML file: use shorter tags",
        TEXT_MAX >> 20
    )]
    TooMuchText,
    /// It uses an anchor or an alias, under [`Aliases::Refused`].
    #[error(
        "uses a YAML anchor (`&name`) or alias (`*name`), which Ever One does not read in this \
         file: write each value out in full"
    )]
    Anchors,
    /// It uses an alias inside the very node its anchor names, which would repeat without end.
    #[error(
        "uses an alias inside the value its anchor names: an alias may only repeat a value that \
         ends before it"
    )]
    AliasInside,
    /// Its aliases would add too much once copied, under [`Aliases::Bounded`]: what and how much.
    #[error("{0}: repeat fewer or smaller values through aliases")]
    AliasesAdd(String),
    /// A mapping names a key twice: the key in backquotes (at most 64 characters, control
    /// characters escaped), or "a key" for one that is not a scalar ([`Refused::twice`]).
    #[error("names {0} twice in one mapping: keep one of them")]
    Twice(String),
    /// A scalar is not what its core tag says (`!!int x`), read by [`typed`]. The scalar is not
    /// quoted: it may be any value of the file, a secret's included, and a refusal reaches findings
    /// that are kept and shown. What the tag says is.
    #[error("tags a value as {what}, which it is not: remove the tag or change the value")]
    NotItsTag {
        /// What the tag says it is ("an integer").
        what: &'static str,
    },
    /// An integer past 64 bits, read by [`typed`]. Not quoted, as [`Refused::NotItsTag`] is not.
    #[error(
        "holds an integer past 64 bits, larger than Ever One reads: quote it to keep it as text"
    )]
    TooLargeInteger,
    /// A local tag Compose does not define, read by [`build_compose`]: the tag, as a refusal
    /// shows the file's text (at most 64 characters, control characters escaped).
    #[error(
        "uses the tag `{0}`, which Compose does not define: remove it (Compose's own tags are \
         `!override` and `!reset`)"
    )]
    UnknownTag(String),
    /// A merge (`<<`) of a value under one of Compose's tags, read by [`build_compose`].
    #[error("merges (`<<`) a value tagged `{0}`, which Compose does not merge: remove the tag")]
    TaggedMerge(&'static str),
    /// A key under one of Compose's tags, read by [`build_compose`].
    #[error("tags a key with `{0}`, which Compose reads on a value only: remove the tag")]
    TaggedKey(&'static str),
    /// A key reset (`!reset`) in a mapping that merges (`<<`), read by [`build_compose`]: the key
    /// in backquotes, or "a key" ([`Refused::reset_beside_merge`]).
    #[error(
        "resets (`!reset`) {0} in a mapping that merges (`<<`), which may give it back: write the \
         mapping out without the merge"
    )]
    ResetBesideMerge(String),
    /// `!reset` where there is no key to leave out, read by [`build_compose`]: what it stands on.
    #[error("resets (`!reset`) {0}: Compose resets only a key's value, so remove the tag")]
    ResetsNothing(&'static str),
}

impl Refused {
    /// A mapping names `key` twice (`None`: a key that is not a scalar).
    #[must_use]
    pub fn twice(key: Option<&str>) -> Self {
        Self::Twice(named(key))
    }

    /// A mapping that merges (`<<`) resets `key` (`None`: a key that is not a scalar).
    #[must_use]
    pub fn reset_beside_merge(key: Option<&str>) -> Self {
        Self::ResetBesideMerge(named(key))
    }
}

/// A key as a refusal names it: in backquotes ([`shown`]), or "a key" for one that is not a
/// scalar.
fn named(key: Option<&str>) -> String {
    key.map_or_else(|| "a key".to_owned(), |key| format!("`{}`", shown(key)))
}

/// The most characters of the file's text a refusal shows ([`shown`]).
const SHOWN_MAX: usize = 64;

/// The file's text (a key, a tag, a scalar, a service's name) as a refusal shows it: at most
/// [`SHOWN_MAX`] characters, then `…`, each character [`hidden`] in a line escaped (`\n`, `\u{1b}`,
/// `\u{202e}`, `\u{e0049}`), so that a refusal is one short line in a terminal, a log or an API
/// error whatever the file holds, and shows as written. The inline check and the Compose reader
/// show a service's name through here too.
#[must_use]
pub fn shown(text: &str) -> String {
    let mut out = String::new();
    for (at, c) in text.chars().enumerate() {
        if at == SHOWN_MAX {
            out.push('…');
            break;
        }
        if hidden(c) {
            out.extend(c.escape_default());
        } else {
            out.push(c);
        }
    }
    out
}

/// Whether `text` holds a character that hides in a line ([`hidden`]): a control or format
/// character (bidi controls, zero-width characters, tag characters), a line or paragraph separator,
/// a default-ignorable code point (a variation selector, the combining grapheme joiner, the Hangul
/// fillers, one not yet assigned), or another character that shows nothing (the Braille pattern
/// blank). The deploy flow keeps none of the file's text that holds one, so what stores and shows
/// it never needs to escape it.
#[must_use]
pub fn holds_hidden(text: &str) -> bool {
    text.chars().any(hidden)
}

/// The format characters, general category Cf, of Unicode 16.0.0, as ranges: generated from
/// Python 3.14's `unicodedata` (`unidata_version` 16.0.0), every code point whose category is
/// `Cf`. Among them the bidi controls (U+061C, U+200E, U+200F, U+202A-U+202E, U+2066-U+2069), the
/// zero-width characters (U+200B-U+200D, U+2060-U+2064, U+FEFF) and the tag characters (U+E0001,
/// U+E0020-U+E007F).
const FORMAT: [(char, char); 21] = [
    ('\u{00AD}', '\u{00AD}'),
    ('\u{0600}', '\u{0605}'),
    ('\u{061C}', '\u{061C}'),
    ('\u{06DD}', '\u{06DD}'),
    ('\u{070F}', '\u{070F}'),
    ('\u{0890}', '\u{0891}'),
    ('\u{08E2}', '\u{08E2}'),
    ('\u{180E}', '\u{180E}'),
    ('\u{200B}', '\u{200F}'),
    ('\u{202A}', '\u{202E}'),
    ('\u{2060}', '\u{2064}'),
    ('\u{2066}', '\u{206F}'),
    ('\u{FEFF}', '\u{FEFF}'),
    ('\u{FFF9}', '\u{FFFB}'),
    ('\u{110BD}', '\u{110BD}'),
    ('\u{110CD}', '\u{110CD}'),
    ('\u{13430}', '\u{1343F}'),
    ('\u{1BCA0}', '\u{1BCA3}'),
    ('\u{1D173}', '\u{1D17A}'),
    ('\u{E0001}', '\u{E0001}'),
    ('\u{E0020}', '\u{E007F}'),
];

/// The default-ignorable code points of Unicode 16.0.0 (`Default_Ignorable_Code_Point`, in
/// `DerivedCoreProperties.txt`), as ranges: the table `ucd-generate` 0.3.1 writes for 16.0.0,
/// checked against the property's derivation (`Other_Default_Ignorable_Code_Point`, Cf and
/// `Variation_Selector`, less `White_Space`, U+FFF9-U+FFFB, U+13430-U+1343F and
/// `Prepended_Concatenation_Mark`) with Python 3.14's `unicodedata` (`unidata_version` 16.0.0): the
/// same 4,174 code points. Unicode asks a renderer to draw nothing for one it does not support.
/// Among them the combining grapheme joiner (U+034F), the Khmer inherent vowels (U+17B4, U+17B5),
/// the Hangul fillers (U+115F, U+1160, U+3164, U+FFA0), every variation selector (U+180B-U+180D,
/// U+180F, U+FE00-U+FE0F, U+E0100-U+E01EF), and code points not yet assigned (U+2065,
/// U+FFF0-U+FFF8, the rest of U+E0000-U+E0FFF).
const DEFAULT_IGNORABLE: [(char, char); 17] = [
    ('\u{00AD}', '\u{00AD}'),
    ('\u{034F}', '\u{034F}'),
    ('\u{061C}', '\u{061C}'),
    ('\u{115F}', '\u{1160}'),
    ('\u{17B4}', '\u{17B5}'),
    ('\u{180B}', '\u{180F}'),
    ('\u{200B}', '\u{200F}'),
    ('\u{202A}', '\u{202E}'),
    ('\u{2060}', '\u{206F}'),
    ('\u{3164}', '\u{3164}'),
    ('\u{FE00}', '\u{FE0F}'),
    ('\u{FEFF}', '\u{FEFF}'),
    ('\u{FFA0}', '\u{FFA0}'),
    ('\u{FFF0}', '\u{FFF8}'),
    ('\u{1BCA0}', '\u{1BCA3}'),
    ('\u{1D173}', '\u{1D17A}'),
    ('\u{E0000}', '\u{E0FFF}'),
];

/// Whether `c` hides in a line: a control character (Cc), a format character (Cf, [`FORMAT`]), the
/// line or paragraph separator (Zl, Zp), a default-ignorable code point ([`DEFAULT_IGNORABLE`]:
/// among them every variation selector and the Hangul fillers), or another character that shows
/// nothing (invisible is the rule, not the category): the Braille pattern blank (U+2800, a symbol).
/// Each changes how the rest of the line shows, or shows nothing, or breaks the line.
fn hidden(c: char) -> bool {
    let within = |table: &[(char, char)]| {
        table
            .iter()
            .any(|&(first, last)| (first..=last).contains(&c))
    };
    c.is_control()
        || matches!(c, '\u{2028}' | '\u{2029}' | '\u{2800}')
        || (c >= '\u{00AD}' && (within(&FORMAT) || within(&DEFAULT_IGNORABLE)))
}

/// Reads `text` one event at a time and hands each event to `on_event`, which may refuse the
/// file. Every limit but one is checked before `on_event` sees the event that passes it, so a
/// reader never sees a second document, a level past [`NESTING_MAX`], a node past [`NODES_MAX`]
/// or past [`TEXT_MAX`] of text, an anchor or alias the file may not use, or an alias past a
/// ceiling. The one left is the ratio under [`Aliases::Bounded`]: what the aliases add, against
/// what the whole file writes, is known only at the file's end, so it is checked once `on_event`
/// has seen every event. A reader that builds a tree as the events come could build up to the
/// ceilings before the ratio refuses the file: such a reader uses [`build`], which builds nothing
/// until this pass has returned.
///
/// # Errors
/// [`Refused`]: the first limit the file passes, or what `on_event` refuses.
pub fn events(
    text: &str,
    aliases: Aliases,
    on_event: impl FnMut(Event, Marker) -> Result<(), Refused>,
) -> Result<(), Refused> {
    events_within(text, Limits::EverOne(aliases), on_event)
}

/// [`events`] under the limits that `limits` names.
///
/// # Errors
/// [`Refused`]: the first of those limits the file passes, or what `on_event` refuses.
pub fn events_within(
    text: &str,
    limits: Limits,
    mut on_event: impl FnMut(Event, Marker) -> Result<(), Refused>,
) -> Result<(), Refused> {
    let ever_one = matches!(limits, Limits::EverOne(_));
    let nesting = !matches!(limits, Limits::AppSpec { nesting: false });
    if text.len() > BYTES_MAX {
        return Err(Refused::TooLarge);
    }
    // A byte-order mark before the document is not part of it (libyaml skips it too); the
    // scanner here would read it into the first key.
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    let mut parser = Parser::new_from_str(text);
    let mut documents = 0_usize;
    let mut depth = 0_usize;
    let mut count = Count::default();
    loop {
        let (event, mark) = parser.next_token().map_err(|e| {
            // Inside a flow collection the scanner reads a whole top-level `[…]` or `{…}` ahead
            // of the parser, so 256 levels stop it before the depth below is checked: that is
            // the depth limit too. The App document's reader gets the scanner's own words and
            // place instead, to read the levels before it.
            if e.info() == "recursion limit exceeded" && ever_one {
                Refused::TooDeep
            } else {
                Refused::Syntax(e.to_string())
            }
        })?;
        if limits == Limits::EverOne(Aliases::Refused) && names_or_repeats(&event) {
            return Err(Refused::Anchors);
        }
        match &event {
            Event::DocumentStart => {
                documents += 1;
                if documents > 1 {
                    return Err(Refused::Documents);
                }
            }
            Event::SequenceStart(..) | Event::MappingStart(..) => {
                if nesting && depth >= NESTING_MAX {
                    return Err(Refused::TooDeep);
                }
                depth += 1;
            }
            Event::SequenceEnd | Event::MappingEnd => depth = depth.saturating_sub(1),
            _ => {}
        }
        if ever_one {
            count.event(&event)?;
        }
        let end = event == Event::StreamEnd;
        on_event(event, mark)?;
        if end {
            // Under `Aliases::Refused` the aliases added nothing, so this always holds.
            return if ever_one {
                count.within_ratio()
            } else {
                Ok(())
            };
        }
    }
}

/// Whether `event` names a node (an anchor) or repeats one (an alias).
const fn names_or_repeats(event: &Event) -> bool {
    match event {
        Event::Alias(_) => true,
        Event::Scalar(_, _, anchor, _)
        | Event::SequenceStart(anchor, _)
        | Event::MappingStart(anchor, _) => *anchor > 0,
        _ => false,
    }
}

/// What a reader builds of a file's nodes ([`build`]).
pub trait Build {
    /// A node, as the reader keeps it.
    type Node;
    /// Why the reader refuses a file: what [`build`] refuses itself is a [`Refused`].
    type Error: From<Refused>;

    /// A scalar: its text (escapes read), its style and its tag, if it has one.
    ///
    /// # Errors
    /// What the reader refuses in a scalar.
    fn scalar(
        &mut self,
        text: &str,
        style: TScalarStyle,
        tag: Option<&Tag>,
    ) -> Result<Self::Node, Self::Error>;

    /// A sequence of `items`, with its tag.
    ///
    /// # Errors
    /// What the reader refuses in a sequence.
    fn sequence(
        &mut self,
        items: Vec<Self::Node>,
        tag: Option<&Tag>,
    ) -> Result<Self::Node, Self::Error>;

    /// A mapping of `entries`, in the file's order, with its tag. A reader that refuses a key
    /// written twice says so with [`Refused::twice`].
    ///
    /// # Errors
    /// What the reader refuses in a mapping.
    fn mapping(
        &mut self,
        entries: Vec<(Self::Node, Self::Node)>,
        tag: Option<&Tag>,
    ) -> Result<Self::Node, Self::Error>;
}

/// `text`'s one document, built by `builder` from the events [`events`] read (`None` for a file
/// with no document). Nothing is built until the pass has read the whole file within every
/// limit, ratio included. Then each node is built once where the file writes it, and each alias
/// builds again, where it stands, the nodes its anchor names: no copy of an anchored node is
/// kept, so what `builder` builds is what the pass counted, the nodes the file writes and those
/// its aliases add. Building is a loop, never a recursion.
///
/// # Errors
/// [`Refused`], as [`events`] says, or an alias inside the value its anchor names; then what
/// `builder` refuses.
pub fn build<B: Build>(
    text: &str,
    aliases: Aliases,
    builder: &mut B,
) -> Result<Option<B::Node>, B::Error> {
    let mut nodes = Vec::new();
    events(text, aliases, |event, _| {
        if !matches!(
            event,
            Event::Nothing
                | Event::StreamStart
                | Event::StreamEnd
                | Event::DocumentStart
                | Event::DocumentEnd
        ) {
            nodes.push(event);
        }
        Ok(())
    })?;
    let anchored = anchored(&nodes)?;
    replay(&nodes, &anchored, builder)
}

/// The events each anchor names in `nodes`, by the anchor's number (the parser numbers each
/// anchor it reads, so an anchor written again under the same name is another one).
///
/// # Errors
/// [`Refused::AliasInside`] for an alias inside the value its anchor names: the anchor's events
/// are not all read yet, and building them would never end.
fn anchored(nodes: &[Event]) -> Result<HashMap<usize, Range<usize>>, Refused> {
    let mut anchored = HashMap::new();
    let mut open: Vec<(usize, usize)> = Vec::new();
    for (at, event) in nodes.iter().enumerate() {
        match event {
            Event::Scalar(_, _, anchor, _) if *anchor > 0 => {
                anchored.insert(*anchor, at..at + 1);
            }
            Event::SequenceStart(anchor, _) | Event::MappingStart(anchor, _) => {
                open.push((*anchor, at));
            }
            Event::SequenceEnd | Event::MappingEnd => {
                if let Some((anchor, start)) = open.pop()
                    && anchor > 0
                {
                    anchored.insert(anchor, start..at + 1);
                }
            }
            Event::Alias(anchor) if !anchored.contains_key(anchor) => {
                return Err(Refused::AliasInside);
            }
            _ => {}
        }
    }
    Ok(anchored)
}

/// A sequence or a mapping being built, with its tag.
enum Open<'e, N> {
    Sequence(Vec<N>, Option<&'e Tag>),
    /// Its entries so far, and a key waiting for its value.
    Mapping(Vec<(N, N)>, Option<N>, Option<&'e Tag>),
}

/// Builds `nodes` with `builder`, an alias by reading again the events its anchor names. Every
/// alias names an anchor that ends before it ([`anchored`]), so each read again is of events
/// strictly before the alias that asked for it, and the loop ends.
fn replay<B: Build>(
    nodes: &[Event],
    anchored: &HashMap<usize, Range<usize>>,
    builder: &mut B,
) -> Result<Option<B::Node>, B::Error> {
    let mut open: Vec<Open<'_, B::Node>> = Vec::new();
    // The events being read: the file's, then, above them, those an alias reads again.
    let mut reading: Vec<Range<usize>> = Vec::new();
    reading.push(0..nodes.len());
    let mut root = None;
    while let Some(range) = reading.last_mut() {
        let Some(event) = range.next().and_then(|at| nodes.get(at)) else {
            reading.pop();
            continue;
        };
        let node = match event {
            Event::Scalar(text, style, _, tag) => builder.scalar(text, *style, tag.as_ref())?,
            Event::SequenceStart(_, tag) => {
                open.push(Open::Sequence(Vec::new(), tag.as_ref()));
                continue;
            }
            Event::MappingStart(_, tag) => {
                open.push(Open::Mapping(Vec::new(), None, tag.as_ref()));
                continue;
            }
            Event::SequenceEnd | Event::MappingEnd => match open.pop() {
                Some(Open::Sequence(items, tag)) => builder.sequence(items, tag)?,
                Some(Open::Mapping(entries, _, tag)) => builder.mapping(entries, tag)?,
                None => continue,
            },
            Event::Alias(anchor) => {
                if let Some(range) = anchored.get(anchor) {
                    reading.push(range.clone());
                }
                continue;
            }
            Event::Nothing
            | Event::StreamStart
            | Event::StreamEnd
            | Event::DocumentStart
            | Event::DocumentEnd => continue,
        };
        match open.last_mut() {
            None => root = Some(node),
            Some(Open::Sequence(items, _)) => items.push(node),
            Some(Open::Mapping(entries, key, _)) => match key.take() {
                None => *key = Some(node),
                Some(key) => entries.push((key, node)),
            },
        }
    }
    Ok(root)
}

/// `text`'s one document as `yaml-rust2`'s tree (`None` for a file with no document), built by
/// [`build`] with every anchor and alias refused. Scalars read as `yaml-rust2`'s own loader reads
/// them; a key written twice is refused.
///
/// # Errors
/// [`Refused`], as [`build`] says.
pub fn load(text: &str) -> Result<Option<Yaml>, Refused> {
    build(text, Aliases::Refused, &mut Tree)
}

/// Builds `yaml-rust2`'s tree.
struct Tree;

/// The handle of YAML's core tags (`!!int` and the like).
const CORE: &str = "tag:yaml.org,2002:";

impl Build for Tree {
    type Node = Yaml;
    type Error = Refused;

    fn scalar(
        &mut self,
        text: &str,
        style: TScalarStyle,
        tag: Option<&Tag>,
    ) -> Result<Yaml, Refused> {
        Ok(loaded(text, style, tag))
    }

    fn sequence(&mut self, items: Vec<Yaml>, _: Option<&Tag>) -> Result<Yaml, Refused> {
        Ok(Yaml::Array(items))
    }

    fn mapping(&mut self, entries: Vec<(Yaml, Yaml)>, _: Option<&Tag>) -> Result<Yaml, Refused> {
        let mut hash = yaml_rust2::yaml::Hash::with_capacity(entries.len());
        for (key, value) in entries {
            if hash.contains_key(&key) {
                return Err(Refused::twice(key_text(&key).as_deref()));
            }
            hash.insert(key, value);
        }
        Ok(Yaml::Hash(hash))
    }
}

/// A scalar as [`load`] reads it, which is how `yaml-rust2`'s `YamlLoader` reads one: a quoted or
/// block one is text, a core tag reads strictly (`BadValue` when the text is not what it says), any
/// other tag is text, and a plain one with no tag reads as `yaml-rust2`'s schema says (`Null` and
/// `NULL` are text there). A reader that builds its own tree and must read scalars as [`load`]
/// does uses this.
#[must_use]
pub fn loaded(text: &str, style: TScalarStyle, tag: Option<&Tag>) -> Yaml {
    match tag {
        _ if style != TScalarStyle::Plain => Yaml::String(text.to_owned()),
        None => Yaml::from_str(text),
        Some(tag) if tag.handle == CORE => match tag.suffix.as_str() {
            "bool" => match text {
                "true" | "True" | "TRUE" => Yaml::Boolean(true),
                "false" | "False" | "FALSE" => Yaml::Boolean(false),
                _ => Yaml::BadValue,
            },
            "int" => text.parse::<i64>().map_or(Yaml::BadValue, Yaml::Integer),
            "float" if is_float(text) => Yaml::Real(text.to_owned()),
            "float" => Yaml::BadValue,
            "null" => match text {
                "~" | "null" => Yaml::Null,
                _ => Yaml::BadValue,
            },
            _ => Yaml::String(text.to_owned()),
        },
        Some(_) => Yaml::String(text.to_owned()),
    }
}

/// A scalar key's text.
fn key_text(key: &Yaml) -> Option<String> {
    match key {
        Yaml::String(text) | Yaml::Real(text) => Some(text.clone()),
        Yaml::Integer(i) => Some(i.to_string()),
        Yaml::Boolean(b) => Some(b.to_string()),
        Yaml::Null => Some("null".to_owned()),
        _ => None,
    }
}

/// Whether `text` is a float of YAML's core schema, as `yaml-rust2` reads one.
fn is_float(text: &str) -> bool {
    matches!(
        text,
        ".inf" | ".Inf" | ".INF" | "+.inf" | "+.Inf" | "+.INF" | "-.inf" | "-.Inf" | "-.INF"
    ) || matches!(text, ".nan" | ".NaN" | ".NAN")
        || (text.bytes().any(|b| b.is_ascii_digit()) && text.parse::<f64>().is_ok())
}

/// The bytes of a node's tag as the parser resolves it (`!!str` is `tag:yaml.org,2002:str`, and a
/// `%TAG` handle stands for its whole prefix), which count as its text: each event holds the tag,
/// and each alias reads it again where it stands.
fn tagged(tag: Option<&Tag>) -> u64 {
    tag.map_or(0, |tag| {
        u64::try_from(tag.handle.len().saturating_add(tag.suffix.len())).unwrap_or(u64::MAX)
    })
}

/// A value's size: its nodes, and the bytes of its scalars' text and of its tags.
#[derive(Debug, Clone, Copy, Default)]
struct Size {
    nodes: u64,
    bytes: u64,
}

impl Size {
    /// One node with no text: an alias as written.
    const ONE: Self = Self { nodes: 1, bytes: 0 };

    const fn plus(self, other: Self) -> Self {
        Self {
            nodes: self.nodes.saturating_add(other.nodes),
            bytes: self.bytes.saturating_add(other.bytes),
        }
    }
}

/// A sequence or a mapping still open.
struct Counting {
    /// Its anchor (0: none).
    anchor: usize,
    /// Its size so far.
    size: Size,
    /// The most levels a value in it nests, aliases copied.
    levels: usize,
}

/// The size of each anchor, of what the file writes and of what its aliases add, event by event.
/// Nothing is copied.
#[derive(Default)]
struct Count {
    /// Each anchor's size and the levels it nests, its own aliases copied.
    anchors: HashMap<usize, (Size, usize)>,
    /// The sequences and mappings open, outermost first.
    open: Vec<Counting>,
    /// What the file wrote so far, each alias as one node.
    written: Size,
    /// What the aliases added so far, copied.
    added: Size,
}

impl Count {
    fn event(&mut self, event: &Event) -> Result<(), Refused> {
        match event {
            Event::Scalar(value, _, anchor, tag) => {
                let size = Size {
                    nodes: 1,
                    bytes: u64::try_from(value.len())
                        .unwrap_or(u64::MAX)
                        .saturating_add(tagged(tag.as_ref())),
                };
                self.write(size)?;
                self.node(*anchor, size, 0);
            }
            Event::Alias(anchor) => {
                // An alias of an anchor still open (no size yet) counts as one node: `build`
                // refuses such a file.
                let (size, levels) = self.anchors.get(anchor).copied().unwrap_or((Size::ONE, 0));
                // A copy nests as deep as where it stands plus what it holds: a reader must not
                // get a tree deeper than the file may write.
                if self.open.len().saturating_add(levels) > NESTING_MAX {
                    return Err(Refused::TooDeep);
                }
                self.write(Size::ONE)?;
                self.added = self.added.plus(size);
                self.within_ceilings()?;
                self.node(0, size, levels);
            }
            Event::SequenceStart(anchor, tag) | Event::MappingStart(anchor, tag) => {
                let size = Size {
                    nodes: 1,
                    bytes: tagged(tag.as_ref()),
                };
                self.write(size)?;
                self.open.push(Counting {
                    anchor: *anchor,
                    size,
                    levels: 0,
                });
            }
            Event::SequenceEnd | Event::MappingEnd => {
                if let Some(open) = self.open.pop() {
                    self.node(open.anchor, open.size, open.levels.saturating_add(1));
                }
            }
            Event::Nothing
            | Event::StreamStart
            | Event::StreamEnd
            | Event::DocumentStart
            | Event::DocumentEnd => {}
        }
        Ok(())
    }

    /// The file writes a node of `size`: refused past [`NODES_MAX`] nodes or [`TEXT_MAX`] bytes.
    /// It runs before a reader sees the node's event, so [`build`] never keeps more.
    fn write(&mut self, size: Size) -> Result<(), Refused> {
        self.written = self.written.plus(size);
        if self.written.nodes > NODES_MAX {
            return Err(Refused::TooManyNodes);
        }
        if self.written.bytes > TEXT_MAX {
            return Err(Refused::TooMuchText);
        }
        Ok(())
    }

    /// A node of `size` that nests `levels` levels ends, under `anchor` (0: none).
    fn node(&mut self, anchor: usize, size: Size, levels: usize) {
        if anchor > 0 {
            self.anchors.insert(anchor, (size, levels));
        }
        if let Some(open) = self.open.last_mut() {
            open.size = open.size.plus(size);
            open.levels = open.levels.max(levels);
        }
    }

    /// Whether what the aliases added so far is within the ceilings. It is checked at each alias:
    /// what the aliases add only grows, so the pass stops at the first alias past a ceiling.
    fn within_ceilings(&self) -> Result<(), Refused> {
        let past = if self.added.nodes > ALIASES_NODES_MAX {
            Some((ALIASES_NODES_MAX, "nodes"))
        } else if self.added.bytes > ALIASES_BYTES_MAX {
            Some((ALIASES_BYTES_MAX, "bytes of text"))
        } else {
            None
        };
        match past {
            Some((most, what)) => Err(Refused::AliasesAdd(format!(
                "has aliases that would add more than {most} {what} once copied, the most any \
                 file's aliases may add"
            ))),
            None => Ok(()),
        }
    }

    /// Whether what the aliases added is within the bound of what the whole file writes. It is
    /// checked once, at the file's end, so where the aliases stand in the file does not matter.
    fn within_ratio(&self) -> Result<(), Refused> {
        let nodes = ALIASES_NODES_FLOOR.max(self.written.nodes.saturating_mul(ALIASES_RATIO));
        let bytes = ALIASES_BYTES_FLOOR.max(self.written.bytes.saturating_mul(ALIASES_RATIO));
        let past = if self.added.nodes > nodes {
            Some((nodes, "nodes", ALIASES_NODES_FLOOR))
        } else if self.added.bytes > bytes {
            Some((bytes, "bytes of text", ALIASES_BYTES_FLOOR))
        } else {
            None
        };
        match past {
            Some((bound, what, floor)) => Err(Refused::AliasesAdd(format!(
                "has aliases that would add more than {bound} {what} once copied ({ALIASES_RATIO} \
                 times what the file writes, or {floor} for a smaller file)"
            ))),
            None => Ok(()),
        }
    }
}

mod compose;
mod scalar;

#[cfg(test)]
mod tests;
