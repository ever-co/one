//! A-H68-14 (spec 089 decisions 27 and 28): 200 changes generated on 40 documents with comments,
//! each written into the text as it stands. The text outside the changed node stays byte for byte:
//! a value written in its place changes its own line only, a block text its own lines, a new key or
//! item adds whole lines and takes nothing away, a key taken out takes its whole lines (with the
//! comment right above it) and adds nothing. The new text reads to the data wanted.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "a failed unwrap is the test failing"
)]

use ever_one_app_document::{Change, PatchRefused, patch, read};
use serde_json::{Value, json};

/// A small generator, the same on every machine.
struct Dice(u64);

impl Dice {
    fn roll(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.0 = x;
        x
    }

    fn below(&mut self, n: usize) -> usize {
        let n = u64::try_from(n).unwrap();
        usize::try_from(self.roll() % n).unwrap()
    }

    fn pick<'a, T>(&mut self, from: &'a [T]) -> &'a T {
        &from[self.below(from.len())]
    }
}

/// How much of the text a change may touch.
#[derive(Clone, Copy, Debug)]
enum Reach {
    /// The line of the value.
    Line,
    /// The lines of a block text.
    Lines,
    /// Whole lines added, nothing taken.
    Added,
    /// Whole lines taken, nothing added.
    Taken,
}

/// Texts that read in many ways when written bare, and others.
const TEXTS: &[&str] = &[
    "plain text",
    "yes",
    "123",
    "a: b",
    "# x",
    "",
    "null",
    " lead",
    "two\nlines",
    "\u{e9}t\u{e9}",
    "*star",
    "- dash",
    "it's",
    "\"q\"",
    "@at",
    "true",
    "1.5",
    "with, comma",
    "[bracket]",
    "tail:",
];

const BLOCK_TEXTS: &[&str] = &[
    "Hi,\nthere\n",
    "one\ntwo",
    "a\n\nb\n",
    "x\ny\n\n",
    "# not a comment\n  indented\n",
];

/// A document with comments on lines and above keys, flow blocks and lists, a list of blocks, a
/// block text, and a trailing comment: its indentation, line ends and byte order mark vary.
fn document(n: usize, dice: &mut Dice) -> String {
    let unit = *dice.pick(&["  ", "    "]);
    let twice = unit.repeat(2);
    let eol = *dice.pick(&["\n", "\n", "\r\n"]);
    let bom = if dice.below(6) == 0 { "\u{feff}" } else { "" };
    let mut lines = vec![
        format!("{bom}# document {n}, with comments"),
        "version: 2   # the file format".to_owned(),
        "kind: app".to_owned(),
        format!("name: app-{n}  # never renamed"),
        "spec:".to_owned(),
        format!("{unit}kind: app"),
        format!("{unit}appSpecVersion: 2"),
    ];
    if dice.below(2) == 0 {
        lines.push(format!("{unit}# the title"));
    }
    lines.extend([
        format!("{unit}title: 'Title {n}'"),
        format!("{unit}display: {{ name: App {n}, summary: \"Summary of {n}\" }}"),
        format!("{unit}build:"),
        format!("{twice}strategy: auto"),
        format!("{twice}command: npm run build-{n}   # one command"),
        format!("{unit}needs:"),
        format!("{twice}- name: need-0   # the first"),
        format!("{twice}  type: sql"),
        format!("{twice}- name: need-1"),
        format!("{twice}  type: files"),
        format!("{unit}env:"),
        format!("{twice}- name: GREETING"),
        format!("{twice}  value: |"),
        format!("{twice}    Hello,"),
        format!("{twice}    world {n}"),
        format!("{unit}x-list: [1, 2, 3]"),
        format!("{unit}x-after: last   # the end"),
        "# trailing comment".to_owned(),
    ]);
    let mut text = lines.join(eol);
    text.push_str(eol);
    text
}

/// One change, and how much of the text it may touch.
fn generated(dice: &mut Dice, k: usize) -> (Reach, Change) {
    let set = |path: &str, value: Value| Change {
        path: path.to_owned(),
        value: Some(value),
        was: None,
    };
    let text = |dice: &mut Dice| -> Value {
        match dice.below(5) {
            0 => json!(dice.below(1000)),
            1 => json!(dice.below(2) == 0),
            _ => json!(*dice.pick(TEXTS)),
        }
    };
    match dice.below(16) {
        0..=5 => {
            let path = *dice.pick(&[
                "/name",
                "/spec/title",
                "/spec/display/name",
                "/spec/display/summary",
                "/spec/build/command",
                "/spec/build/strategy",
                "/spec/needs/0/name",
                "/spec/needs/1/type",
                "/spec/x-after",
                "/spec/x-list/1",
            ]);
            (Reach::Line, set(path, text(dice)))
        }
        6 | 7 => (
            Reach::Lines,
            set("/spec/env/0/value", json!(*dice.pick(BLOCK_TEXTS))),
        ),
        8 => (
            Reach::Added,
            set(
                &format!("/spec/x-new-{k}"),
                json!({ "a": 1, "b": [1, 2], "c": { "d": "e f" } }),
            ),
        ),
        9 => (Reach::Added, set(&format!("/spec/build/x-{k}"), text(dice))),
        10 => (Reach::Added, set("/spec/needs/0/x-note", text(dice))),
        11 => (
            Reach::Added,
            set(
                "/spec/needs/2",
                json!({ "name": "need-2", "type": "files" }),
            ),
        ),
        12 => (Reach::Added, set("/x-root", text(dice))),
        13 => (Reach::Line, set("/spec/x-list/3", text(dice))),
        _ => {
            let (reach, path) = *dice.pick(&[
                (Reach::Taken, "/spec/title"),
                (Reach::Taken, "/spec/build/command"),
                (Reach::Taken, "/spec/needs/1"),
                (Reach::Taken, "/spec/x-after"),
                (Reach::Line, "/spec/display/summary"),
                (Reach::Line, "/spec/x-list/0"),
            ]);
            let change = Change {
                path: path.to_owned(),
                value: None,
                was: None,
            };
            (reach, change)
        }
    }
}

/// `data` with the change made.
fn changed(mut data: Value, change: &Change) -> Value {
    let (above, last) = change.path.rsplit_once('/').unwrap();
    let parent = data.pointer_mut(above).unwrap();
    match (parent, &change.value) {
        (Value::Object(entries), Some(value)) => {
            entries.insert(last.to_owned(), value.clone());
        }
        (Value::Object(entries), None) => {
            entries.remove(last);
        }
        (Value::Array(items), Some(value)) => {
            let at: usize = last.parse().unwrap();
            if at == items.len() {
                items.push(value.clone());
            } else {
                items[at] = value.clone();
            }
        }
        (Value::Array(items), None) => {
            items.remove(last.parse::<usize>().unwrap());
        }
        _ => panic!("no place for {}", change.path),
    }
    data
}

/// Where each line of `text` starts, and its end.
fn starts(text: &str) -> Vec<usize> {
    let mut all: Vec<usize> = std::iter::once(0)
        .chain(text.match_indices('\n').map(|(at, _)| at + 1))
        .collect();
    all.dedup();
    all
}

/// Whether `longer` is `shorter` with whole lines put in at one line start.
fn lines_put_in(shorter: &str, longer: &str) -> bool {
    let Some(grown) = longer.len().checked_sub(shorter.len()) else {
        return false;
    };
    grown > 0
        && starts(shorter).into_iter().any(|at| {
            longer.get(..at) == shorter.get(..at)
                && longer.get(at + grown..) == shorter.get(at..)
                && longer
                    .get(at..at + grown)
                    .is_some_and(|put| put.ends_with('\n'))
        })
}

/// Whether the change kept to its reach.
fn kept_to(reach: Reach, before: &str, after: &str) -> Result<(), String> {
    let old: Vec<&str> = before.split_inclusive('\n').collect();
    let new: Vec<&str> = after.split_inclusive('\n').collect();
    let same_head = old.iter().zip(&new).take_while(|(a, b)| a == b).count();
    let same_tail = old
        .iter()
        .rev()
        .zip(new.iter().rev())
        .take_while(|(a, b)| a == b)
        .count()
        .min(old.len().min(new.len()) - same_head);
    let touched = &old[same_head..old.len() - same_tail];
    let right = match reach {
        Reach::Line => old.len() == new.len() && touched.len() == 1,
        Reach::Lines => touched
            .iter()
            .all(|line| !line.contains('#') && !line.contains("name:") && !line.contains("x-list")),
        Reach::Added => lines_put_in(before, after),
        Reach::Taken => lines_put_in(after, before),
    };
    if right {
        Ok(())
    } else {
        Err(format!("{reach:?} touched {touched:?}"))
    }
}

#[test]
fn generated_changes_keep_the_text_outside_their_node() {
    let mut dice = Dice(0x5eed_0089_0014_cafe);
    let mut wrong = Vec::new();
    let mut made = 0;
    for n in 0..40 {
        let before = document(n, &mut dice);
        let data = read(&before).value.expect("the document reads");
        for k in 0..5 {
            let (reach, change) = generated(&mut dice, k);
            made += 1;
            let after = match patch(&before, &change) {
                Ok(after) => after,
                Err(refused) => {
                    wrong.push(format!("{n}/{k} {change:?}: refused {refused}"));
                    continue;
                }
            };
            let wanted = changed(data.clone(), &change);
            if read(&after).value.as_ref() != Some(&wanted) {
                wrong.push(format!("{n}/{k} {change:?}: reads to other data:\n{after}"));
                continue;
            }
            if after != before
                && let Err(why) = kept_to(reach, &before, &after)
            {
                wrong.push(format!("{n}/{k} {change:?}: {why}"));
            }
        }
    }
    assert_eq!(made, 200);
    assert!(
        wrong.is_empty(),
        "{} of 200 changes:\n{}",
        wrong.len(),
        wrong.join("\n")
    );
}

/// Decision 28: through an alias the change is refused, and at the alias itself; at the anchor it is
/// written, and the alias follows; a change against a value that moved is refused; a list's place
/// past its end is none. Anchors are read from version 2 on: a text of version 1 that holds one is
/// refused as a whole, so no place in it can be found.
#[test]
fn aliases_anchors_and_moved_values() {
    let head = "spec:\n  appSpecVersion: 2\n";
    let text = &format!("{head}base: &b\n  retries: 3\ncopy: *b\nlist: [1]\n");
    let at = |path: &str, value: Value| Change {
        path: path.to_owned(),
        value: Some(value),
        was: None,
    };
    assert_eq!(
        patch(text, &at("/copy/retries", json!(4))),
        Err(PatchRefused::AliasedValue)
    );
    assert_eq!(
        patch(text, &at("/copy", json!(4))),
        Err(PatchRefused::AliasedValue)
    );
    assert_eq!(
        patch(text, &at("/copy", json!({ "retries": 4 }))),
        Err(PatchRefused::AliasedValue)
    );
    assert_eq!(
        patch(
            "base: &b\n  retries: 3\ncopy: *b\n",
            &at("/copy/retries", json!(4))
        ),
        Err(PatchRefused::Unreadable)
    );
    let written = patch(text, &at("/base/retries", json!(4))).unwrap();
    assert_eq!(
        written,
        format!("{head}base: &b\n  retries: 4\ncopy: *b\nlist: [1]\n")
    );
    // A block with other keys throughout keeps its anchor.
    assert_eq!(
        patch(text, &at("/base", json!({ "tries": 4 }))).unwrap(),
        format!("{head}base: &b\n  tries: 4\ncopy: *b\nlist: [1]\n")
    );
    // Taking the alias out changes no other place.
    let without = Change {
        path: "/copy".to_owned(),
        value: None,
        was: None,
    };
    assert_eq!(
        patch(text, &without).unwrap(),
        format!("{head}base: &b\n  retries: 3\nlist: [1]\n")
    );
    let moved = Change {
        was: Some(json!(2)),
        ..at("/base/retries", json!(5))
    };
    assert_eq!(patch(text, &moved), Err(PatchRefused::Moved));
    let kept = Change {
        was: Some(json!(3)),
        ..at("/base/retries", json!(5))
    };
    assert!(patch(text, &kept).unwrap().contains("retries: 5"));
    assert_eq!(
        patch(text, &at("/list/2", json!(3))),
        Err(PatchRefused::NoPlace)
    );
    assert_eq!(
        patch(text, &at("/base/retries/deeper", json!(1))),
        Err(PatchRefused::NoPlace)
    );
    assert_eq!(
        patch("a: [\n", &at("/a", json!(1))),
        Err(PatchRefused::Unreadable)
    );
    // The last key of a block taken out leaves it written `{}`.
    assert_eq!(
        patch(
            "a:\n  b: 1\nc: 2\n",
            &Change {
                path: "/a/b".to_owned(),
                value: None,
                was: None,
            }
        )
        .unwrap(),
        "a: {}\nc: 2\n"
    );
}

/// Decision 27: a text with line breaks written at a block text reads back to exactly that text,
/// whatever its last line breaks, its first blank or the blank lines after the block; with LF or
/// CRLF line ends and either indentation. Each is written as a literal block where one reads back
/// to it, and double-quoted otherwise; the lines around the block stay as they were.
#[test]
fn texts_with_line_breaks_read_back_as_written() {
    let values = [
        "Hi,\nthere\n",
        "one\ntwo",
        "a\n\nb\n",
        "x\ny\n\n",
        "# not a comment\n  indented\n",
        " lead\nline\n",
        "trailing \nspace\n",
        "tab\t\nend",
        "\n\nafter breaks\n",
        "one\n",
    ];
    for unit in ["  ", "    "] {
        for eol in ["\n", "\r\n"] {
            for blank in ["", eol] {
                let lines = [
                    "spec:".to_owned(),
                    format!("{unit}appSpecVersion: 2"),
                    format!("{unit}env:"),
                    format!("{unit}{unit}- name: GREETING"),
                    format!("{unit}{unit}  value: |"),
                    format!("{unit}{unit}    Hello,"),
                    format!("{unit}{unit}    world"),
                    format!("{blank}{unit}x-after: last   # the end"),
                ];
                let mut before = lines.join(eol);
                before.push_str(eol);
                for value in values {
                    let change = Change {
                        path: "/spec/env/0/value".to_owned(),
                        value: Some(json!(value)),
                        was: None,
                    };
                    let after_text = patch(&before, &change)
                        .unwrap_or_else(|refused| panic!("{value:?} in {before:?}: {refused}"));
                    let read_back = read(&after_text).value.expect("the text reads");
                    assert_eq!(
                        read_back.pointer("/spec/env/0/value"),
                        Some(&json!(value)),
                        "{value:?} written as {after_text:?}"
                    );
                    let head = before.find("value:").unwrap();
                    assert_eq!(after_text.get(..head), before.get(..head), "{after_text:?}");
                    let tail = before.find("x-after").unwrap();
                    assert!(
                        after_text.ends_with(&before[line_of(&before, tail)..]),
                        "{after_text:?}"
                    );
                }
            }
        }
    }
}

/// Where the line of `at` starts.
fn line_of(text: &str, at: usize) -> usize {
    text[..at].rfind('\n').map_or(0, |found| found + 1)
}

/// Decision 27: the header of a block text is found past what only looks like one (a quoted key
/// that holds ` |` or ` >`, a comment that holds a pipe), and a block with an indentation indicator
/// is read and written over whole. Each change reads back to exactly its text, and the lines before
/// the key and after the block stay as they were.
#[test]
fn block_text_headers_are_found_past_what_looks_like_one() {
    let head = "spec:\n  appSpecVersion: 2\nx-notes:\n";
    let tail = "x-after: last   # the end\n";
    let cases = [
        (
            "  \"a |b\": |\n    Hello,\n    world\n",
            "/x-notes/a |b",
            "Hello,\nworld\n",
        ),
        (
            "  'x > y': >-\n    folded\n    text\n",
            "/x-notes/x > y",
            "folded text",
        ),
        (
            "  value: | # a | b\n    Hello,\n    world\n",
            "/x-notes/value",
            "Hello,\nworld\n",
        ),
        (
            "  value: |2\n      indented first\n    second\n",
            "/x-notes/value",
            "  indented first\nsecond\n",
        ),
    ];
    for (block, path, was) in cases {
        for eol in ["\n", "\r\n"] {
            let before = format!("{head}{block}{tail}").replace('\n', eol);
            let read_before = read(&before).value.expect("the text reads");
            assert_eq!(read_before.pointer(path), Some(&json!(was)), "{before:?}");
            for value in ["new\ntext\n", "one\ntwo", "  lead\nline\n", "x\ny\n\n"] {
                let change = Change {
                    path: path.to_owned(),
                    value: Some(json!(value)),
                    was: None,
                };
                let after = patch(&before, &change)
                    .unwrap_or_else(|refused| panic!("{value:?} in {before:?}: {refused}"));
                let read_back = read(&after).value.expect("the text reads");
                assert_eq!(read_back.pointer(path), Some(&json!(value)), "{after:?}");
                let kept = head.replace('\n', eol);
                assert!(after.starts_with(&kept), "{after:?}");
                assert!(after.ends_with(&tail.replace('\n', eol)), "{after:?}");
                // Written as a literal block, the header keeps its comment.
                if block.contains('#') && matches!(value, "new\ntext\n" | "one\ntwo") {
                    assert!(after.contains("# a | b"), "{after:?}");
                }
            }
        }
    }
}

/// Writes each of `values` at `path` of `before`, with LF and with CRLF line ends: each reads back
/// to exactly its value, `kept` reads back as it was, the text up to `head` and from `tail` stays as
/// it was, and no character that some readers take as a line break stands in the text unescaped.
fn writes_read_back(before: &str, path: &str, values: &[&str], kept: (&str, &Value)) {
    for eol in ["\n", "\r\n"] {
        let before = before.replace('\n', eol);
        let read_before = read(&before).value.expect("the text reads");
        assert_eq!(read_before.pointer(kept.0), Some(kept.1), "{before:?}");
        let head = line_of(&before, before.find("x-notes:").unwrap());
        let tail = before.find("x-after:").map(|at| line_of(&before, at));
        for value in values {
            let change = Change {
                path: path.to_owned(),
                value: Some(json!(value)),
                was: None,
            };
            let after = patch(&before, &change)
                .unwrap_or_else(|refused| panic!("{value:?} in {before:?}: {refused}"));
            let read_back = read(&after).value.expect("the text reads");
            assert_eq!(read_back.pointer(path), Some(&json!(value)), "{after:?}");
            assert_eq!(read_back.pointer(kept.0), Some(kept.1), "{after:?}");
            assert_eq!(after.get(..head), before.get(..head), "{after:?}");
            if let Some(tail) = tail {
                assert!(after.ends_with(&before[tail..]), "{after:?}");
            }
            assert!(
                !after.contains(['\u{85}', '\u{2028}', '\u{2029}']),
                "{after:?}"
            );
        }
    }
}

/// T48, case 1 (decision 27): the indentation indicator of a block text counts from the column of
/// its key, not from where its line starts: a key in a list item (`- name: |2`), and a header on its
/// own line under its key (`key:` then `|2`, or `|`). The block ends before the next key, which
/// stays as it was.
#[test]
fn an_indentation_indicator_counts_from_the_key() {
    let head = "spec:\n  appSpecVersion: 2\n";
    let tail = "x-after: last   # the end\n";
    let values = [
        "new\ntext\n",
        "one\ntwo",
        "  lead\nline\n",
        "x\ny\n\n",
        "plain",
    ];
    let cases = [
        (
            "x-notes:\n  - name: |2\n         lead\n        second\n    other: kept\n",
            "/x-notes/0/name",
            "   lead\n  second\n",
            "/x-notes/0/other",
        ),
        (
            "x-notes:\n  - name: |2\n      first\n      second\n    other: kept\n",
            "/x-notes/0/name",
            "first\nsecond\n",
            "/x-notes/0/other",
        ),
        (
            "x-notes:\n  value:\n    |2\n       lead\n      second\n  other: kept\n",
            "/x-notes/value",
            "   lead\n  second\n",
            "/x-notes/other",
        ),
        (
            "x-notes:\n  value:\n    |\n    first\n    second\n  other: kept\n",
            "/x-notes/value",
            "first\nsecond\n",
            "/x-notes/other",
        ),
        (
            "x-notes:\n  value:\n    >-\n    folded\n    text\n  other: kept\n",
            "/x-notes/value",
            "folded text",
            "/x-notes/other",
        ),
    ];
    for (block, path, was, other) in cases {
        let before = format!("{head}{block}{tail}");
        let read_before = read(&before).value.expect("the text reads");
        assert_eq!(read_before.pointer(path), Some(&json!(was)), "{before:?}");
        writes_read_back(&before, path, &values, (other, &json!("kept")));
    }
}

/// T48, case 2 (decision 27): an empty block text, right before the next key, at the end of its
/// mapping or at the end of the text, is found where the reader places it, and a write there reads
/// back with the next key as it was.
#[test]
fn an_empty_block_text_is_written_over() {
    let head = "spec:\n  appSpecVersion: 2\n";
    let tail = "x-after: last   # the end\n";
    let values = ["new\ntext\n", "one\ntwo", "plain", ""];
    for header in ["|", "|-", ">", "|+"] {
        let next = format!("x-notes:\n  value: {header}\n  next: kept\n");
        let blank = format!("x-notes:\n  value: {header}\n\n  next: kept\n");
        let last = format!("x-notes:\n  next: kept\n  value: {header}\n");
        for block in [next, blank, last.clone()] {
            let before = format!("{head}{block}{tail}");
            writes_read_back(
                &before,
                "/x-notes/value",
                &values,
                ("/x-notes/next", &json!("kept")),
            );
        }
        // The last line of the text, with its line break and without.
        let end = format!("{head}{last}");
        writes_read_back(
            &end,
            "/x-notes/value",
            &values,
            ("/x-notes/next", &json!("kept")),
        );
        let bare = end.trim_end_matches('\n').to_owned();
        writes_read_back(
            &bare,
            "/x-notes/value",
            &values,
            ("/x-notes/next", &json!("kept")),
        );
    }
}

/// T48, case 3 (decision 27): a text with the next line (U+0085), the line separator (U+2028) or the
/// paragraph separator (U+2029), which some readers take as line breaks, is written double-quoted
/// with each of them escaped, at a block text and at a plain, single- or double-quoted place, and
/// reads back to exactly that text.
#[test]
fn line_and_paragraph_separators_are_escaped() {
    let before = "spec:\n  appSpecVersion: 2\nx-notes:\n  plain: x\n  single: 'y'\n  double: \"z\"\n  block: |\n    a\n    b\n  next: kept\nx-after: last   # the end\n";
    let values = [
        "line\u{2028}sep",
        "para\u{2029}sep\n",
        "next\u{85}line",
        "quote \" and\u{2028}sep",
        "multi\nline\u{2028}\nend\n",
        "multi\npara\u{2029}",
    ];
    for path in [
        "/x-notes/plain",
        "/x-notes/single",
        "/x-notes/double",
        "/x-notes/block",
    ] {
        writes_read_back(before, path, &values, ("/x-notes/next", &json!("kept")));
    }
}

/// `before` changed at `path` to `value` (`None`: taken out), which must read to the data wanted.
fn written(before: &str, path: &str, value: Option<Value>) -> String {
    let change = Change {
        path: path.to_owned(),
        value,
        was: None,
    };
    let after = patch(before, &change).unwrap_or_else(|why| panic!("{path} in {before}: {why}"));
    let data = read(before).value.expect("the document reads");
    assert_eq!(
        read(&after).value,
        Some(changed(data, &change)),
        "{path} in {before}:\n{after}"
    );
    after
}

/// Decision 27: a key on the line of its item's dash, or an item on the line of another's, is taken
/// out alone: what comes after it takes its place, with its comments and its quotes.
#[test]
fn what_follows_the_first_key_of_an_item_takes_its_place() {
    let needs = |item: &str| format!("spec:\n  needs:\n{item}    - type: files # kept\n");
    let item = needs("    - name: db   # goes\n      type: 'sql'   # the engine\n      size: 1\n");
    assert_eq!(
        written(&item, "/spec/needs/0/name", None),
        needs("    - type: 'sql'   # the engine\n      size: 1\n")
    );
    // A comment belongs to the key below it, and stays with it.
    let commented = needs("    - name: db\n\n      # the engine\n      type: \"sql\"\n");
    assert_eq!(
        written(&commented, "/spec/needs/0/name", None),
        needs("    - # the engine\n      type: \"sql\"\n")
    );
    let windows = item.replace('\n', "\r\n");
    assert_eq!(
        written(&windows, "/spec/needs/0/name", None),
        needs("    - type: 'sql'   # the engine\n      size: 1\n").replace('\n', "\r\n")
    );
    // A whole block goes, and a list whose first item is a list.
    let block = needs("    - limits:\n        cpu: 1 # one\n      type: sql # kept\n");
    assert_eq!(
        written(&block, "/spec/needs/0/limits", None),
        needs("    - type: sql # kept\n")
    );
    assert_eq!(
        written("x:\n  - - 'a'\n    - 'b' # kept\n  - c\n", "/x/0/0", None),
        "x:\n  - - 'b' # kept\n  - c\n"
    );

    // An item written over keeps what stays of it, whatever goes, changes or comes beside it.
    let three = needs("    - name: db\n      # two\n      type: sql\n      size: 1 # kept\n");
    for (value, left) in [
        (json!({ "size": 1 }), "    - size: 1 # kept\n"),
        (
            json!({ "type": "files", "size": 1 }),
            "    - # two\n      type: files\n      size: 1 # kept\n",
        ),
        (
            json!({ "size": 1, "x-a": 2 }),
            "    - size: 1 # kept\n      x-a: 2\n",
        ),
        (json!({ "x-a": 2 }), "    - x-a: 2\n"),
    ] {
        assert_eq!(
            written(&three, "/spec/needs/0", Some(value)),
            needs(left),
            "{left}"
        );
    }
}

/// Decision 27: a flow node that loses more than one of its entries or items, or all it had, is
/// written anew in its place.
#[test]
fn a_flow_node_may_lose_more_than_one_entry() {
    let text = "a: [1, 2, 3, 4] # list\nb: { name: A, summary: 'B', x: 1 } # block\n";
    for (path, value, after) in [
        ("/a", json!([1]), text.replace("[1, 2, 3, 4]", "[1]")),
        ("/a", json!([2, 1]), text.replace("[1, 2, 3, 4]", "[2, 1]")),
        (
            "/a",
            json!([1, 2, 3]),
            text.replace("[1, 2, 3, 4]", "[1, 2, 3]"),
        ),
        (
            "/b",
            json!({ "summary": "B" }),
            text.replace("{ name: A, summary: 'B', x: 1 }", "{ summary: B }"),
        ),
        (
            "/b",
            json!({ "y": 2 }),
            text.replace("{ name: A, summary: 'B', x: 1 }", "{ y: 2 }"),
        ),
        (
            "/b",
            json!({ "name": "A", "summary": "B", "y": 2 }),
            text.replace("'B', x: 1 }", "'B', y: 2 }"),
        ),
    ] {
        assert_eq!(written(text, path, Some(value)), after, "{path}");
    }
    assert_eq!(
        written(
            "b:\n  c: 1\nd: 2\n",
            "/b",
            Some(json!({ "e": 3, "f": [4] }))
        ),
        "b:\n  e: 3\n  f:\n    - 4\nd: 2\n"
    );
}

/// A block text whose own first line looks like the header of one (a quote or a table of Markdown)
/// keeps its header, and only its lines change.
#[test]
fn a_block_text_may_start_with_an_indicator_of_its_own() {
    for first in ["> quoted", ">", "| a | b |", "|", "|-", "> # title"] {
        for lead in ["spec:\n  text: |\n    ", "spec:\n  text: | # kept\n\n    "] {
            let text = format!("{lead}{first}\n    more\n  after: 1\n");
            let data = read(&text).value.expect("the document reads");
            let lines = format!("{first}\nmore\n");
            assert!(
                data.pointer("/spec/text")
                    .and_then(Value::as_str)
                    .is_some_and(|read| read.ends_with(&lines)),
                "{text}"
            );
            let after = written(&text, "/spec/text", Some(json!("> other\nlines\n")));
            let head = lead.trim_end().trim_end_matches('\n');
            assert_eq!(
                after,
                format!("{head}\n    > other\n    lines\n  after: 1\n"),
                "{text}"
            );
        }
    }
}
