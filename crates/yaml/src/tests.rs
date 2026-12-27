use std::fmt::Write as _;
use std::io::Write as _;
use std::time::Duration;

use super::{
    Aliases, BYTES_MAX, Build, Event, Limits, NESTING_MAX, NODES_MAX, Refused, TScalarStyle, Tag,
    Yaml, build, build_compose, events, events_within, holds_hidden, load, shown, typed,
};

/// Reads `text` under `aliases`, handing the events on to nothing.
fn read(text: &str, aliases: Aliases) -> Result<(), Refused> {
    events(text, aliases, |_, _| Ok(()))
}

/// `levels` sequences nested one in another, around `x`.
fn nested(levels: usize) -> String {
    format!("{}x{}", "[".repeat(levels), "]".repeat(levels))
}

/// Nine levels of ten aliases each: a billion nodes once copied.
fn laughs() -> String {
    let mut doc = String::from("a0: &a0 [x, x, x, x, x, x, x, x, x, x]\n");
    for i in 1..9 {
        let p = i - 1;
        let _ = writeln!(
            doc,
            "a{i}: &a{i} [{}]",
            vec![format!("*a{p}"); 10].join(", ")
        );
    }
    doc
}

/// A file nested 30,000 levels deep (60 KB) is refused on a 2 MiB stack (a tokio worker's), by
/// the pass and by `load`, without recursing. 128 levels read; 129 do not.
#[test]
fn a_deep_file_is_refused_at_the_first_level_past_the_limit_without_recursing() {
    let on_a_small_stack = |text: String| {
        std::thread::Builder::new()
            .stack_size(2 << 20)
            .spawn(move || (read(&text, Aliases::Bounded), load(&text).map(|_| ())))
            .unwrap()
            .join()
            .unwrap()
    };
    let deep = format!("{}x", "- ".repeat(30_000));
    assert_eq!(
        on_a_small_stack(deep),
        (Err(Refused::TooDeep), Err(Refused::TooDeep))
    );
    assert_eq!(on_a_small_stack(nested(NESTING_MAX)), (Ok(()), Ok(())));
    assert_eq!(
        on_a_small_stack(nested(NESTING_MAX + 1)),
        (Err(Refused::TooDeep), Err(Refused::TooDeep))
    );
    // 256 flow levels or more stop `yaml-rust2`'s scanner before the pass sees level 129: the
    // scanner reads a whole top-level `[…]` ahead. That is the depth limit too, in its words, not
    // "not YAML".
    assert_eq!(
        on_a_small_stack(format!("x: {}", nested(300))),
        (Err(Refused::TooDeep), Err(Refused::TooDeep))
    );
}

/// An alias copies what its anchor holds where the alias stands: `a` nests 100 levels, so an
/// alias of it may stand at most 28 levels deep (inside the top mapping and 27 sequences).
#[test]
fn an_alias_whose_copy_would_nest_past_the_limit_is_refused() {
    let file = |around: usize| {
        format!(
            "a: &a {}\nb: {}*a{}\n",
            nested(100),
            "[".repeat(around),
            "]".repeat(around)
        )
    };
    assert_eq!(read(&file(27), Aliases::Bounded), Ok(()));
    assert_eq!(read(&file(28), Aliases::Bounded), Err(Refused::TooDeep));
}

/// 50,000 nodes read (a sequence and 49,999 scalars); one more does not.
#[test]
fn a_file_past_the_node_limit_is_refused() {
    let items = |n: usize| format!("[{}]", vec!["x"; n].join(", "));
    let within = usize::try_from(NODES_MAX).unwrap() - 1;
    assert_eq!(read(&items(within), Aliases::Refused), Ok(()));
    assert_eq!(
        read(&items(within + 1), Aliases::Refused),
        Err(Refused::TooManyNodes)
    );
    assert_eq!(load(&items(within + 1)), Err(Refused::TooManyNodes));
}

/// The App document of version 2 has the limits of its contract only: more nodes than this crate
/// reads, anchors and aliases (its reader counts them), and with `nesting` off any depth; the size
/// and the one document hold.
#[test]
fn the_app_spec_limits_are_the_contract_s_alone() {
    let within =
        |text: &str, nesting| events_within(text, Limits::AppSpec { nesting }, |_, _| Ok(()));
    let many = format!(
        "[{}]",
        vec!["x"; usize::try_from(NODES_MAX).unwrap() + 1].join(", ")
    );
    assert_eq!(within(&many, true), Ok(()));
    assert_eq!(within(&laughs(), true), Ok(()));
    assert_eq!(
        within(&nested(NESTING_MAX + 1), true),
        Err(Refused::TooDeep)
    );
    // The scanner's own stop at 256 levels of flow keeps its words and its place: the 256th `[`.
    let stopped = within(&format!("x: {}", nested(300)), false);
    assert!(
        matches!(&stopped, Err(Refused::Syntax(said)) if said.starts_with("recursion limit exceeded at byte 258 ")),
        "{stopped:?}"
    );
    let block: String = (0..=NESTING_MAX)
        .map(|level| format!("{}- \n", "  ".repeat(level)))
        .collect::<Vec<_>>()
        .concat();
    assert_eq!(within(&block, false), Ok(()));
    assert_eq!(within("a: 1\n---\nb: 2\n", false), Err(Refused::Documents));
    assert_eq!(
        within(&"a".repeat(BYTES_MAX + 1), false),
        Err(Refused::TooLarge)
    );
    // Ever One's own limits are kept as they were.
    assert_eq!(read(&many, Aliases::Bounded), Err(Refused::TooManyNodes));
}

/// 256 KiB of text read; one byte more is refused before any of it is read.
#[test]
fn a_file_past_the_byte_limit_is_refused_before_it_is_read() {
    assert_eq!(read(&"x".repeat(BYTES_MAX), Aliases::Refused), Ok(()));
    let mut seen = 0;
    let got = events(&"x".repeat(BYTES_MAX + 1), Aliases::Bounded, |_, _| {
        seen += 1;
        Ok(())
    });
    assert_eq!((got, seen), (Err(Refused::TooLarge), 0));
}

/// A second document is refused at its start, before any of its events reach the reader: a second
/// document of aliases never adds to the first one's count.
#[test]
fn a_second_document_is_refused_before_its_events_are_read() {
    let mut starts = 0;
    let got = events(
        &format!("services: {{}}\n---\n{}", laughs()),
        Aliases::Bounded,
        |event, _| {
            if event == Event::DocumentStart {
                starts += 1;
            }
            Ok(())
        },
    );
    assert_eq!((got, starts), (Err(Refused::Documents), 1));
    assert_eq!(load("a: 1\n---\nb: 2\n"), Err(Refused::Documents));
}

#[test]
fn aliases_are_refused_or_bounded() {
    // Refused: an alias, and an anchor alone too: `load` builds nothing for a file that names a
    // node it never repeats.
    let refused = |text: &str| {
        (
            read(text, Aliases::Refused).map_err(|e| format!("the file {e}")),
            load(text).map(|_| ()).map_err(|e| format!("the file {e}")),
        )
    };
    let anchors =
        || {
            Err("the file uses a YAML anchor (`&name`) or alias (`*name`), which Ever One does not \
             read in this file: write each value out in full"
            .to_owned())
        };
    for text in [
        "a: &a x\nb: *a\n",
        "a: &a x\nb: y\n",
        "a: &a [x]\n",
        "a: &a {b: x}\n",
        "a: &a1 [&a2 [&a3 [x]]]\n",
    ] {
        assert_eq!(refused(text), (anchors(), anchors()), "{text}");
    }
    assert_eq!(refused("a: x\nb: [y]\n"), (Ok(()), Ok(())));

    // Bounded: a Compose file's merge keys read.
    let merge = "x-common: &common\n  restart: always\nservices:\n  web:\n    <<: *common\n    image: app\n";
    assert_eq!(read(merge, Aliases::Bounded), Ok(()));

    // A billion nodes: refused at the first alias past the ceiling, long before the end.
    let mut seen = 0;
    let got = events(&laughs(), Aliases::Bounded, |_, _| {
        seen += 1;
        Ok(())
    });
    assert_eq!(
        got.map_err(|e| format!("the file {e}")),
        Err(
            "the file has aliases that would add more than 100000 nodes once copied, the most \
             any file's aliases may add: repeat fewer or smaller values through aliases"
                .to_owned()
        )
    );
    assert!(seen < 1_000, "{seen} events were read");

    // A small file whose aliases add more than the floor: refused against the ratio at its end. The
    // floor is 50,000 nodes: each alias of `a` adds its 101 nodes, so 495 aliases (49,995 nodes)
    // read and 496 (50,096) do not.
    let file = |aliases: usize| {
        format!(
            "a: &a [{}]\nb: [{}]\n",
            vec!["x"; 100].join(", "),
            vec!["*a"; aliases].join(", ")
        )
    };
    assert_eq!(read(&file(90), Aliases::Bounded), Ok(()));
    assert_eq!(read(&file(495), Aliases::Bounded), Ok(()));
    let got = read(&file(496), Aliases::Bounded);
    assert_eq!(
        got.map_err(|e| format!("the file {e}")),
        Err(
            "the file has aliases that would add more than 50000 nodes once copied (10 times \
             what the file writes, or 50000 for a smaller file): repeat fewer or smaller values \
             through aliases"
                .to_owned()
        )
    );
}

/// A tag's text counts as text: each alias reads its anchor's tags again where it stands, as it
/// reads the values' own text, and a builder is handed each of them.
#[test]
fn a_tags_text_counts_as_text_an_alias_copies() {
    let tag = "t".repeat(100 << 10);
    // 40,000 aliases of a value under a 100 KiB tag: a 222 KB file, within every other limit,
    // whose copies would hold 4 GB of tags. Refused at the first alias past the 16 MiB ceiling.
    for value in ["x", "[x]", "{k: x}"] {
        let text = format!(
            "a: &a !{tag} {value}\nb: [{}]\n",
            vec!["*a"; 40_000].join(",")
        );
        assert!(text.len() < BYTES_MAX, "{}", text.len());
        let mut seen = 0;
        let got = events(&text, Aliases::Bounded, |_, _| {
            seen += 1;
            Ok(())
        });
        assert_eq!(
            got.map_err(|e| format!("the file {e}")),
            Err(
                "the file has aliases that would add more than 16777216 bytes of text once copied, \
                 the most any file's aliases may add: repeat fewer or smaller values through \
                 aliases"
                    .to_owned()
            ),
            "{value}"
        );
        assert!(seen < 1_000, "{value}: {seen} events were read");
    }
    // Against the ratio: the file writes about 100 KiB of text, its tag, so its aliases may add
    // the 1 MiB floor. Each copy adds 102,402 bytes (`!`, the tag and `x`): 10 copies read, 11 do
    // not.
    let file = |aliases: usize| format!("a: &a !{tag} x\nb: [{}]\n", vec!["*a"; aliases].join(","));
    assert_eq!(read(&file(10), Aliases::Bounded), Ok(()));
    assert_eq!(
        read(&file(11), Aliases::Bounded).map_err(|e| format!("the file {e}")),
        Err(
            "the file has aliases that would add more than 1048576 bytes of text once copied (10 \
             times what the file writes, or 1048576 for a smaller file): repeat fewer or smaller \
             values through aliases"
                .to_owned()
        )
    );
}

#[test]
fn load_reads_one_document_or_none() {
    assert_eq!(load(""), Ok(None));
    let got = load("a: 1\n").unwrap().unwrap();
    assert_eq!(got["a"], Yaml::Integer(1));
    assert!(matches!(load("a: ["), Err(Refused::Syntax(_))));
}

/// A byte-order mark before the document is not part of its first key, as libyaml (which built
/// Compose values before this crate built them) reads it.
#[test]
fn a_byte_order_mark_before_the_document_is_skipped() {
    let got = load("\u{feff}a: 1\n").unwrap().unwrap();
    assert_eq!(got["a"], Yaml::Integer(1));
}

/// A tree as the tests of [`build`] build it.
#[derive(Debug, PartialEq, Eq)]
enum Built {
    Scalar(String),
    Seq(Vec<Built>),
    Map(Vec<(Built, Built)>),
}

fn scalar(text: &str) -> Built {
    Built::Scalar(text.to_owned())
}

/// Why [`Builder`] stopped: what `build` refused, or more nodes built than any file of these
/// tests holds once its aliases are copied (a build that goes on and on).
#[derive(Debug, PartialEq, Eq)]
enum Stopped {
    Refused(Refused),
    PastNodes(usize),
}

impl From<Refused> for Stopped {
    fn from(refused: Refused) -> Self {
        Self::Refused(refused)
    }
}

/// Builds [`Built`] trees, and stops past [`Builder::MOST`] nodes.
#[derive(Default)]
struct Builder {
    nodes: usize,
}

impl Builder {
    const MOST: usize = 1_000;

    fn one(&mut self) -> Result<(), Stopped> {
        self.nodes += 1;
        if self.nodes > Self::MOST {
            return Err(Stopped::PastNodes(self.nodes));
        }
        Ok(())
    }
}

impl Build for Builder {
    type Node = Built;
    type Error = Stopped;

    fn scalar(&mut self, text: &str, _: TScalarStyle, _: Option<&Tag>) -> Result<Built, Stopped> {
        self.one()?;
        Ok(scalar(text))
    }

    fn sequence(&mut self, items: Vec<Built>, _: Option<&Tag>) -> Result<Built, Stopped> {
        self.one()?;
        Ok(Built::Seq(items))
    }

    fn mapping(&mut self, entries: Vec<(Built, Built)>, _: Option<&Tag>) -> Result<Built, Stopped> {
        self.one()?;
        Ok(Built::Map(entries))
    }
}

/// How long a build of a few events may take. It takes microseconds: this bounds a build that
/// would never end, it does not measure one.
const BUILD_BOUND: Duration = Duration::from_secs(2);

/// How often a wait of [`BUILD_BOUND`] looks. It ends after its last look, so a machine that stands
/// still takes one look from it, not all of them.
const LOOKS: u32 = 200;

/// `text` built by [`build`] with [`Builder`], aliases bounded, on a 2 MiB stack (a tokio
/// worker's), within [`BUILD_BOUND`]. A build that does not end in time cannot be stopped, and
/// it holds more memory each moment, so the test process ends there, rather than go on with the
/// other tests beside it. The reason is written to the process's own stderr: the test harness
/// would print captured output only when the test returns, which it never does.
fn built(text: &str) -> Result<Option<Built>, Stopped> {
    let (sender, receiver) = std::sync::mpsc::channel();
    let owned = text.to_owned();
    std::thread::Builder::new()
        .stack_size(2 << 20)
        .spawn(move || {
            let _ = sender.send(build(&owned, Aliases::Bounded, &mut Builder::default()));
        })
        .unwrap();
    let mut answer = Err(std::sync::mpsc::RecvTimeoutError::Timeout);
    for _ in 0..LOOKS {
        answer = receiver.recv_timeout(BUILD_BOUND / LOOKS);
        if !matches!(answer, Err(std::sync::mpsc::RecvTimeoutError::Timeout)) {
            break;
        }
    }
    match answer {
        Ok(got) => got,
        Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => panic!("build({text:?}) panicked"),
        Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
            let _ = writeln!(
                std::io::stderr(),
                "build({text:?}) did not end within {BUILD_BOUND:?}: it would never end"
            );
            std::process::exit(101)
        }
    }
}

/// `build` builds each alias where it stands, from the anchor the alias names: an anchor written
/// again names another value from there on, and an alias inside a value built again for another
/// alias builds its own anchor's value. A file with no document builds nothing.
#[test]
fn build_builds_each_alias_where_it_stands() {
    assert_eq!(
        built("[&a 1, *a, &a 2, *a]\n"),
        Ok(Some(Built::Seq(vec![
            scalar("1"),
            scalar("1"),
            scalar("2"),
            scalar("2")
        ])))
    );
    let x = || Built::Seq(vec![scalar("1"), scalar("2"), scalar("2")]);
    assert_eq!(
        built("{a: &x [1, &y 2, *y], b: *x, c: *y}\n"),
        Ok(Some(Built::Map(vec![
            (scalar("a"), x()),
            (scalar("b"), x()),
            (scalar("c"), scalar("2")),
        ])))
    );
    assert_eq!(built(""), Ok(None));
}

/// An alias inside the value its own anchor names is refused before anything is built
/// (`Refused::AliasInside`), never built again and again. Each case runs within a time bound, so a
/// build that would never end fails the test rather than hang it. The cases whose anchors hold
/// scalars come first: there the builder's own count stops such a build at once.
#[test]
fn an_alias_inside_its_own_anchor_is_refused_before_anything_is_built() {
    for text in ["&a [x, {k: *a}]\n", "a: &a {b: [x, *a]}\n", "&a [*a]\n"] {
        assert_eq!(
            built(text),
            Err(Stopped::Refused(Refused::AliasInside)),
            "{text}"
        );
    }
}

/// Compose's own tags, read as Compose reads them in one file, for both Compose readers: `!override
/// X` is `X` and `!reset X` leaves its key out, and the builder sees neither tag; a core tag still
/// reaches it. Any other local tag, a merge (`<<`) of a tagged value (through an alias too), a
/// tagged key and a reset that leaves no key out are refused, each in words that name the rule and
/// what to do.
#[test]
fn build_compose_reads_composes_own_tags() {
    let built = |text: &str| build_compose(text, Aliases::Bounded, &mut Builder::default());
    assert_eq!(
        built("a: !override [x]\nb: !reset y\nc: !reset\nd: !override {e: !reset f, g: h}\n"),
        Ok(Some(Built::Map(vec![
            (scalar("a"), Built::Seq(vec![scalar("x")])),
            (scalar("d"), Built::Map(vec![(scalar("g"), scalar("h"))])),
        ])))
    );
    let said = |text: &str| match built(text) {
        Err(Stopped::Refused(refused)) => format!("the file {refused}"),
        other => format!("{other:?}"),
    };
    assert_eq!(
        [
            said("a: !custom x\n"),
            said("a: !local:tag [x]\n"),
            said("<<: !override {a: x}\n"),
            said("<<: [{a: x}, !override {b: y}]\n"),
            said("x: &x !reset {a: x}\ny:\n  <<: *x\n"),
            said("!reset a: x\n"),
            said("a: [!reset x]\n"),
            said("!reset {a: x}\n"),
        ],
        [
            "the file uses the tag `!custom`, which Compose does not define: remove it (Compose's \
             own tags are `!override` and `!reset`)",
            "the file uses the tag `!local:tag`, which Compose does not define: remove it \
             (Compose's own tags are `!override` and `!reset`)",
            "the file merges (`<<`) a value tagged `!override`, which Compose does not merge: \
             remove the tag",
            "the file merges (`<<`) a value tagged `!override`, which Compose does not merge: \
             remove the tag",
            "the file merges (`<<`) a value tagged `!reset`, which Compose does not merge: remove \
             the tag",
            "the file tags a key with `!reset`, which Compose reads on a value only: remove the tag",
            "the file resets (`!reset`) an item of a list: Compose resets only a key's value, so \
             remove the tag",
            "the file resets (`!reset`) the whole file: Compose resets only a key's value, so \
             remove the tag",
        ]
    );
    // A long tag is named by its first 64 characters, then `…`.
    let long = format!("!{}", "t".repeat(1_000));
    assert_eq!(
        built(&format!("a: {long} x\n")),
        Err(Stopped::Refused(Refused::UnknownTag(format!(
            "{}…",
            long.chars().take(64).collect::<String>()
        ))))
    );
}

/// What a file writes is bounded in bytes once its tags are spelled out. `%TAG !e! <prefix>` lets
/// the four bytes `!e!a` stand for the whole prefix, and the parser gives each tagged node its own
/// copy, which `build` keeps until the pass has read the file. A 64 KiB prefix on 100 nodes is 6.5
/// MB of tags from a 66 KB file, with no alias: refused at the node past 4 MiB, by the pass, by
/// `build` and by `load`. A file that tags each of its 25,000 nodes `!!str`
/// (`tag:yaml.org,2002:str` once spelled out) reads.
#[test]
fn a_file_whose_tags_spell_out_past_4_mib_is_refused() {
    let text = format!(
        "%TAG !e! tag:{}:\n---\nx: [{}]\n",
        "a".repeat(64 << 10),
        vec!["!e!a x"; 100].join(", ")
    );
    let words = "the file holds more than 4 MiB of text once its tags are spelled out (`%TAG`), the \
                 most Ever One reads in a YAML file: use shorter tags";
    let mut seen = 0;
    let got = events(&text, Aliases::Bounded, |_, _| {
        seen += 1;
        Ok(())
    });
    assert_eq!(
        got.map_err(|e| format!("the file {e}")),
        Err(words.to_owned())
    );
    assert!(seen < 100, "{seen} events were read");
    assert_eq!(
        load(&text).map(|_| ()).map_err(|e| format!("the file {e}")),
        Err(words.to_owned())
    );
    let said = match built(&text) {
        Err(Stopped::Refused(refused)) => format!("the file {refused}"),
        other => format!("{other:?}"),
    };
    assert_eq!(said, words);
    let core = format!("x: [{}]\n", vec!["!!str x"; 25_000].join(", "));
    assert!(core.len() < BYTES_MAX, "{}", core.len());
    assert_eq!(read(&core, Aliases::Bounded), Ok(()));
}

/// A reset entry is left out of its mapping, so nothing else may give its key back: a merge (`<<`)
/// in the same mapping, which merges after the reset is read, or the same key written again, which
/// the reader's own check no longer sees once the reset entry is gone. A reset key with neither is
/// left out.
#[test]
fn a_reset_key_beside_a_merge_or_its_twin_is_refused() {
    let built = |text: &str| build_compose(text, Aliases::Bounded, &mut Builder::default());
    let said = |text: &str| match built(text) {
        Err(Stopped::Refused(refused)) => format!("the file {refused}"),
        other => format!("{other:?}"),
    };
    assert_eq!(
        [
            said("<<: {a: x}\na: !reset\n"),
            said("a: !reset y\n<<: [{b: x}]\n"),
            said("a: !reset x\na: y\n"),
            said("a: y\na: !reset\n"),
        ],
        [
            "the file resets (`!reset`) `a` in a mapping that merges (`<<`), which may give it \
             back: write the mapping out without the merge",
            "the file resets (`!reset`) `a` in a mapping that merges (`<<`), which may give it \
             back: write the mapping out without the merge",
            "the file names `a` twice in one mapping: keep one of them",
            "the file names `a` twice in one mapping: keep one of them",
        ]
    );
    assert_eq!(
        built("a: !reset x\nb: y\nc: {<<: {d: z}}\n"),
        Ok(Some(Built::Map(vec![
            (scalar("b"), scalar("y")),
            (
                scalar("c"),
                Built::Map(vec![(
                    scalar("<<"),
                    Built::Map(vec![(scalar("d"), scalar("z"))])
                )])
            ),
        ])))
    );
}

/// The text bound is exact, and counts a collection's tag as it counts a scalar's. A prefix of
/// `tag:`, 65,529 `a` and `:` makes `!e!b` 65,535 bytes once spelled out, so 64 items of `!e!b x`
/// write exactly 4 MiB: the file reads, and one byte more is refused. A list of tagged empty lists
/// writes no scalar at all, and is refused past the bound too.
#[test]
fn the_text_bound_is_exact_and_counts_a_collections_tag() {
    let file = |items: &[&str]| {
        format!(
            "%TAG !e! tag:{}:\n---\n[{}]\n",
            "a".repeat(65_529),
            items.join(", ")
        )
    };
    let mut items = vec!["!e!b x"; 64];
    assert_eq!(read(&file(&items), Aliases::Bounded), Ok(()));
    items[63] = "!e!b xy";
    assert_eq!(
        read(&file(&items), Aliases::Bounded),
        Err(Refused::TooMuchText)
    );
    assert_eq!(
        read(&file(&vec!["!e!b []"; 100]), Aliases::Bounded),
        Err(Refused::TooMuchText)
    );
}

/// A refusal shows the file's text with its control characters escaped, and at most 64 characters
/// of it: a tag or a key may hold a `%`-escaped or `\e`-escaped control character, or be long, and
/// the refusal reaches a person's terminal, a log line and the API's error. A scalar is never
/// shown: see [`a_refusal_of_a_scalar_never_quotes_it`].
#[test]
fn a_refusal_shows_the_files_text_escaped_and_cut() {
    let said = |text: &str| match build_compose(text, Aliases::Bounded, &mut Builder::default()) {
        Err(Stopped::Refused(refused)) => format!("the file {refused}"),
        other => format!("{other:?}"),
    };
    assert_eq!(
        said("a: !a%0Ab x\n"),
        "the file uses the tag `!a\\nb`, which Compose does not define: remove it (Compose's own \
         tags are `!override` and `!reset`)"
    );
    assert_eq!(
        said("\"a\\eb\": !reset x\n\"a\\eb\": y\n"),
        "the file names `a\\u{1b}b` twice in one mapping: keep one of them"
    );
}

/// A refusal of a scalar says what is wrong with it and never quotes it. A scalar may be any value
/// of the file (an `environment` value, a build argument: a secret), and a refusal reaches what is
/// kept and shown: the deploy flow's findings, the stack build's error, the inline check's
/// problems. A core tag that does not fit names the tag's type; an integer past 64 bits says so.
#[test]
fn a_refusal_of_a_scalar_never_quotes_it() {
    let core = |suffix: &str| Tag {
        handle: "tag:yaml.org,2002:".into(),
        suffix: suffix.into(),
    };
    let said = |text: &str, tag: Option<&Tag>| {
        typed(text, TScalarStyle::Plain, tag).map_err(|e| format!("the file {e}"))
    };
    let secret = "payment-key-literal-0x71";
    for (suffix, what) in [
        ("int", "an integer"),
        ("bool", "a boolean"),
        ("float", "a float"),
        ("null", "null"),
    ] {
        assert_eq!(
            said(secret, Some(&core(suffix))),
            Err(format!(
                "the file tags a value as {what}, which it is not: remove the tag or change the \
                 value"
            ))
        );
    }
    for big in ["123456789012345678901234", "-123456789012345678901234"] {
        let got = said(big, None);
        assert_eq!(
            got,
            Err(
                "the file holds an integer past 64 bits, larger than Ever One reads: quote it to \
                 keep it as text"
                    .to_owned()
            )
        );
        assert_eq!(said(big, Some(&core("int"))), got);
    }
}

/// What changes how the rest of a line shows without showing itself, or breaks the line, is escaped
/// too: the bidi controls, the zero-width characters and the line and paragraph separators. A
/// refusal shows 64 characters whole, and 65 as 64 then `…`.
#[test]
fn a_refusal_escapes_what_hides_in_a_line_and_cuts_past_64() {
    let said = |text: &str| match build_compose(text, Aliases::Bounded, &mut Builder::default()) {
        Err(Stopped::Refused(refused)) => format!("the file {refused}"),
        other => format!("{other:?}"),
    };
    let hidden: [u32; 17] = [
        0x202A, 0x202B, 0x202C, 0x202D, 0x202E, 0x2066, 0x2067, 0x2068, 0x2069, 0x200E, 0x200F,
        0x200B, 0x200C, 0x200D, 0xFEFF, 0x2028, 0x2029,
    ];
    let got: Vec<String> = hidden
        .iter()
        .map(|c| {
            said(&format!(
                "\"a\\u{c:04X}b\": !reset x\n\"a\\u{c:04X}b\": y\n"
            ))
        })
        .collect();
    let want: Vec<String> = hidden
        .iter()
        .map(|c| format!("the file names `a\\u{{{c:x}}}b` twice in one mapping: keep one of them"))
        .collect();
    assert_eq!(got, want);

    let tag = |n: usize| said(&format!("a: !{} x\n", "t".repeat(n)));
    let words = |name: &str| {
        format!(
            "the file uses the tag `{name}`, which Compose does not define: remove it (Compose's \
             own tags are `!override` and `!reset`)"
        )
    };
    assert_eq!(tag(63), words(&format!("!{}", "t".repeat(63))));
    assert_eq!(tag(64), words(&format!("!{}…", "t".repeat(63))));
}

/// Each message reads after "the file …", so each reader puts its own subject in front, and names
/// the rule and what to do: a file refused here is valid YAML that Ever One does not read, and its
/// author can fix it. A key written twice is named in those words too, never in Rust's debug form.
#[test]
fn each_message_names_the_rule_and_what_to_do() {
    let said = |text: &str| {
        load(text)
            .map(|_| ())
            .map_err(|e| format!("the file {e}"))
            .unwrap_err()
    };
    let items = |n: u64| format!("[{}]", vec!["x"; usize::try_from(n).unwrap()].join(", "));
    assert_eq!(
        [
            said(&"x".repeat(BYTES_MAX + 1)),
            said("a: 1\n---\nb: 2\n"),
            said(&nested(NESTING_MAX + 1)),
            said(&items(NODES_MAX)),
            said("a: &a x\nb: *a\n"),
            said("a: 1\nb: 2\na: 3\n"),
            said("a:\n  b: 1\n  b: 2\n"),
            said("1: x\n1: y\n"),
        ],
        [
            "the file is larger than 256 KiB, the most Ever One reads in a YAML file: make it \
             smaller",
            "the file holds more than one YAML document: keep one document in the file",
            "the file nests deeper than 128 levels, the most Ever One reads in a YAML file: nest \
             its values less deeply",
            "the file holds more than 50000 YAML nodes, the most Ever One reads in a YAML file: \
             make it smaller",
            "the file uses a YAML anchor (`&name`) or alias (`*name`), which Ever One does not \
             read in this file: write each value out in full",
            "the file names `a` twice in one mapping: keep one of them",
            "the file names `b` twice in one mapping: keep one of them",
            "the file names `1` twice in one mapping: keep one of them",
        ]
    );
    // The parser's own words, after the rule's.
    assert!(said("a: [").starts_with("the file is not YAML: "));
}

/// Each path `clippy.toml` bans still names something that exists. Each ban sets `allow-invalid`,
/// so a path that stopped resolving (a renamed or moved method, a feature turned off) would ban
/// nothing, silently. Each use here expects its lint, and an expectation the lint does not meet
/// fails the lint run. Never run: it only has to be linted.
#[expect(dead_code, reason = "linted, never run")]
fn every_banned_path_still_resolves(bytes: &[u8]) {
    struct Ignore;
    impl yaml_rust2::parser::EventReceiver for Ignore {
        fn on_event(&mut self, _: Event) {}
    }
    let text = "";
    let mut parser = yaml_rust2::parser::Parser::new_from_str(text);
    #[expect(clippy::disallowed_methods, reason = "the canary of its ban")]
    let _ = parser.load(&mut Ignore, false);
    #[expect(clippy::disallowed_methods, reason = "the canary of its ban")]
    #[allow(clippy::disallowed_types, reason = "the type's own canary is below")]
    let _ = yaml_rust2::YamlLoader::load_from_str(text);
    #[expect(clippy::disallowed_methods, reason = "the canary of its ban")]
    #[allow(clippy::disallowed_types, reason = "the type's own canary is below")]
    let _ = yaml_rust2::YamlLoader::load_from_iter(text.chars());
    #[expect(clippy::disallowed_methods, reason = "the canary of its ban")]
    #[allow(clippy::disallowed_types, reason = "the type's own canary is below")]
    let _ = yaml_rust2::YamlLoader::load_from_parser(&mut parser);
    #[expect(clippy::disallowed_methods, reason = "the canary of its ban")]
    #[allow(clippy::disallowed_types, reason = "the type's own canary is below")]
    let _ = yaml_rust2::yaml::YamlDecoder::read(bytes).decode();
    #[expect(clippy::disallowed_types, reason = "the canary of its ban")]
    let _: Option<yaml_rust2::YamlLoader> = None;
    #[expect(clippy::disallowed_types, reason = "the canary of its ban")]
    let _: Option<yaml_rust2::yaml::YamlDecoder<&[u8]>> = None;
}

/// `holds_hidden` finds each character `shown` escapes (a control character, the bidi controls, the
/// zero-width characters, the line and paragraph separators) anywhere in a text, and nothing in a
/// text without one, however long.
#[test]
fn holds_hidden_finds_what_hides_in_a_line() {
    for c in [
        '\u{0}', '\u{7}', '\u{1b}', '\u{7f}', '\u{85}', '\u{200B}', '\u{200D}', '\u{200E}',
        '\u{202A}', '\u{202E}', '\u{2066}', '\u{2069}', '\u{2028}', '\u{2029}', '\u{FEFF}',
    ] {
        assert!(holds_hidden(&format!("{}{c}", "a".repeat(100))), "{c:?}");
        assert!(holds_hidden(&format!("{c}b")), "{c:?}");
    }
    assert!(!holds_hidden(&"example.com/web:1 é ü 日本".repeat(100)));
    assert!(!holds_hidden(""));
}

/// What hides in a line is found by category: every control (Cc) and format (Cf) character, the
/// line and paragraph separators and the variation selectors. One case per range, each at both ends
/// of the range, and each escaped where `shown` shows the file's text. A letter, a combining mark,
/// an emoji and a space next to them are not hidden.
#[test]
fn what_hides_in_a_line_is_found_by_category() {
    let ranges: [(u32, u32); 12] = [
        (0x061C, 0x061C),   // ARABIC LETTER MARK, a bidi control
        (0x2060, 0x2064),   // word joiner, the invisible operators
        (0x180E, 0x180E),   // MONGOLIAN VOWEL SEPARATOR
        (0x206A, 0x206F),   // the deprecated format characters
        (0x00AD, 0x00AD),   // SOFT HYPHEN
        (0xFFF9, 0xFFFB),   // the interlinear annotation characters
        (0xE0001, 0xE0001), // LANGUAGE TAG
        (0xE0020, 0xE007F), // the tag characters
        (0xFE00, 0xFE0F),   // the variation selectors
        (0xE0100, 0xE01EF), // the variation selectors supplement
        (0x2028, 0x2029),   // the line (Zl) and paragraph (Zp) separators
        (0x0600, 0x0605),   // the Arabic number signs, more of Cf
    ];
    for (first, last) in ranges {
        for code in [first, last] {
            let c = char::from_u32(code).unwrap();
            assert!(
                holds_hidden(&format!("example.com/web:1{c}")),
                "U+{code:04X}"
            );
            assert_eq!(
                shown(&format!("a{c}b")),
                format!("a\\u{{{code:x}}}b"),
                "U+{code:04X}"
            );
        }
    }
    for text in [
        "example.com/wéb:1",
        "e\u{301}",
        "\u{1F600}",
        "a b",
        "\u{1100}\u{1161}",
    ] {
        assert!(!holds_hidden(text), "{text:?}");
        assert_eq!(shown(text), text);
    }
}

/// Invisible is the rule, not the category. The Hangul fillers (letters, Lo) and the Braille
/// pattern blank (a symbol, So) show nothing, so each hides in a line as a format character does:
/// found alone, between letters and at the end of an image reference, and escaped where `shown`
/// shows the file's text. The Hangul syllable and the Braille pattern next to them show, so are not
/// hidden.
#[test]
fn a_character_that_shows_nothing_hides_in_a_line_whatever_its_category() {
    for (code, name) in [
        (0x115F, "HANGUL CHOSEONG FILLER"),
        (0x1160, "HANGUL JUNGSEONG FILLER"),
        (0x3164, "HANGUL FILLER"),
        (0xFFA0, "HALFWIDTH HANGUL FILLER"),
        (0x2800, "BRAILLE PATTERN BLANK"),
    ] {
        let c = char::from_u32(code).unwrap();
        for text in [
            c.to_string(),
            format!("a{c}b"),
            format!("example.com/web:1{c}"),
        ] {
            assert!(holds_hidden(&text), "{name}: {text:?}");
        }
        assert_eq!(
            shown(&format!("a{c}b")),
            format!("a\\u{{{code:x}}}b"),
            "{name}"
        );
    }
    for text in ["\u{D55C}", "\u{2801}", "\u{28FF}", "\u{3131}"] {
        assert!(!holds_hidden(text), "{text:?}");
        assert_eq!(shown(text), text);
    }
}

/// Unicode 16.0.0's `Default_Ignorable_Code_Point`, as `DerivedCoreProperties.txt` lists it: the
/// test's own copy, so that a change to the crate's table is a test that fails.
const DEFAULT_IGNORABLE_16: [(u32, u32); 17] = [
    (0x00AD, 0x00AD),
    (0x034F, 0x034F),
    (0x061C, 0x061C),
    (0x115F, 0x1160),
    (0x17B4, 0x17B5),
    (0x180B, 0x180F),
    (0x200B, 0x200F),
    (0x202A, 0x202E),
    (0x2060, 0x206F),
    (0x3164, 0x3164),
    (0xFE00, 0xFE0F),
    (0xFEFF, 0xFEFF),
    (0xFFA0, 0xFFA0),
    (0xFFF0, 0xFFF8),
    (0x1BCA0, 0x1BCA3),
    (0x1D173, 0x1D17A),
    (0xE0000, 0xE0FFF),
];

/// Every default-ignorable code point of Unicode 16.0.0 hides in a line, all 4,174 of them: one
/// case per range a check by category alone passes (the combining grapheme joiner, the Khmer
/// inherent vowels, the Mongolian free variation selectors, and the unassigned U+2065,
/// U+FFF0-U+FFF8 and U+E0000-U+E0FFF but for the tags), each at both ends of the range and escaped
/// where `shown` shows the file's text, then every code point of the table. A value made only of
/// combining grapheme joiners is not kept. The characters next to them that show (a combining
/// acute, U+0350, a Khmer vowel sign, a Mongolian punctuation mark and digit, the first code point
/// past the table) are not hidden.
#[test]
fn every_default_ignorable_code_point_hides_in_a_line() {
    let ranges: [(u32, u32); 10] = [
        (0x034F, 0x034F),   // COMBINING GRAPHEME JOINER
        (0x17B4, 0x17B5),   // the Khmer inherent vowels
        (0x180B, 0x180D),   // MONGOLIAN FREE VARIATION SELECTOR ONE to THREE
        (0x180F, 0x180F),   // MONGOLIAN FREE VARIATION SELECTOR FOUR
        (0x2065, 0x2065),   // not assigned
        (0xFFF0, 0xFFF8),   // not assigned
        (0xE0000, 0xE0000), // not assigned
        (0xE0002, 0xE001F), // not assigned
        (0xE0080, 0xE00FF), // not assigned
        (0xE01F0, 0xE0FFF), // not assigned
    ];
    for (first, last) in ranges {
        for code in [first, last] {
            let c = char::from_u32(code).unwrap();
            assert!(
                holds_hidden(&format!("example.com/web:1{c}")),
                "U+{code:04X}"
            );
            assert_eq!(
                shown(&format!("a{c}b")),
                format!("a\\u{{{code:x}}}b"),
                "U+{code:04X}"
            );
        }
    }
    let mut every = 0;
    for (first, last) in DEFAULT_IGNORABLE_16 {
        for code in first..=last {
            let c = char::from_u32(code).unwrap();
            assert!(holds_hidden(&c.to_string()), "U+{code:04X}");
            every += 1;
        }
    }
    assert_eq!(every, 4174);
    assert!(holds_hidden(&"\u{34F}".repeat(512)));
    for text in [
        "e\u{301}",
        "\u{350}",
        "\u{17B6}",
        "\u{180A}",
        "\u{1810}",
        "\u{E1000}",
    ] {
        assert!(!holds_hidden(text), "{text:?}");
        assert_eq!(shown(text), text);
    }
}
