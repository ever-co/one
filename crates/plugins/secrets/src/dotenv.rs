//! The `.env` reader and writer (spec 030 / H09 decisions 24, 25).
//!
//! The grammar is dotenv's: `KEY=value` lines, an optional `export ` prefix, `#` comments (whole
//! lines, or after whitespace in an unquoted value), single quotes (literal, may span lines),
//! double quotes (`\n`, `\r`, `\t`, `\"`, `\\`, `\$` escapes; may span lines), CRLF or LF line
//! ends. Hand-written and linear, like the expression parser. Unlike some dotenv readers,
//! `${VAR}` and `$VAR` stay literal unless the caller asks to expand them (from earlier lines of
//! the same file only: never from the platform's environment).

use std::collections::BTreeMap;

use ever_one_secrets_api::valid_variable_name;

/// One `KEY=value` of a file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Entry {
    pub(crate) name: String,
    pub(crate) value: String,
    /// The 1-based line the entry starts on.
    pub(crate) line: usize,
    /// Whether the value spans lines.
    pub(crate) multiline: bool,
}

/// A line that is not an entry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct LineError {
    pub(crate) line: usize,
    pub(crate) message: String,
}

/// What a file holds: entries in order (a later entry of one name replaces an earlier one) and
/// the lines it could not read.
#[derive(Debug, Default)]
pub(crate) struct Parsed {
    pub(crate) entries: Vec<Entry>,
    pub(crate) errors: Vec<LineError>,
}

/// Stands for a dollar written `\$` inside double quotes until the value has been expanded, so
/// that it is never read as the start of `${VAR}` (a private-use character no `.env` holds).
const ESCAPED_DOLLAR: char = '\u{e000}';

fn expand(value: &str, known: &BTreeMap<String, String>) -> String {
    let bytes = value.as_bytes();
    let mut out = String::with_capacity(value.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'$' {
            let (name, end) = if bytes.get(i + 1) == Some(&b'{') {
                match value[i + 2..].find('}') {
                    Some(len) => (&value[i + 2..i + 2 + len], i + 3 + len),
                    None => ("", i),
                }
            } else {
                let len = value[i + 1..]
                    .bytes()
                    .take_while(|b| b.is_ascii_alphanumeric() || *b == b'_')
                    .count();
                (&value[i + 1..i + 1 + len], i + 1 + len)
            };
            if !name.is_empty()
                && let Some(v) = known.get(name)
            {
                out.push_str(v);
                i = end;
                continue;
            }
        }
        let ch = value[i..].chars().next().unwrap_or_default();
        out.push(ch);
        i += ch.len_utf8().max(1);
    }
    out
}

/// Whether `text` opens a PEM block (spec 081): once trimmed, it starts with a whole
/// `-----BEGIN …-----` line, key data after it or not.
fn opens_block(text: &str) -> bool {
    text.trim()
        .strip_prefix("-----BEGIN ")
        .is_some_and(|rest| rest.contains("-----"))
}

/// Whether `line` closes a PEM block: its last `-----END ` comes after its last `-----BEGIN `, when
/// it has one, so an END line that also opens the next certificate of a chain does not.
fn closes_block(line: &str) -> bool {
    line.rfind("-----END ")
        .is_some_and(|end| line.rfind("-----BEGIN ").is_none_or(|begin| end > begin))
}

/// Whether `text` (a value, or a line of its own) holds a whole key on its one line, its line ends
/// written `\n` as many tools export one: it opens a block and closes it, and ends in `-----`, a
/// last line end written out allowed, as is an inline comment after it.
/// That last line end may be a run of written `\r` and `\n` (`\r\n`, `\n\n`), as some tools write
/// it.
fn whole_on_one_line(text: &str) -> bool {
    let mut value = text
        .find(" #")
        .or_else(|| text.find("\t#"))
        .map_or(text, |at| &text[..at])
        .trim();
    while let Some(rest) = value
        .strip_suffix("\\n")
        .or_else(|| value.strip_suffix("\\r"))
    {
        value = rest;
    }
    value.contains("-----BEGIN ") && closes_block(value) && value.ends_with("-----")
}

/// Where a PEM block that opens on the line at index `at` ends: the 1-based number of its last
/// line (that line when it holds the whole key, else the next line that closes the block, else
/// the text's last line), and whether a line closing it was found.
fn block_end(lines: &[&str], at: usize) -> (usize, bool) {
    if whole_on_one_line(lines[at]) {
        return (at + 1, true);
    }
    lines[at + 1..]
        .iter()
        .position(|l| closes_block(l))
        .map_or((lines.len(), false), |k| (at + 1 + k + 1, true))
}

/// What a skipped PEM block is, in words that quote none of its lines:
/// its lines by number, or that its END line is missing and it runs to the end of the text.
fn block_message(first: usize, (last, ended): (usize, bool), what: &str, fix: &str) -> String {
    if ended {
        format!("{what} (lines {first} to {last}): {fix}")
    } else {
        format!("{what}, its END line missing (from line {first} to the end of the text): {fix}")
    }
}

/// Reads a `.env` text. With `expand`, `${VAR}`/`$VAR` in unquoted and double-quoted values are
/// replaced by earlier entries of the same text.
#[allow(
    clippy::too_many_lines,
    reason = "a small state machine reads best in one place"
)]
pub(crate) fn parse(text: &str, expand_refs: bool) -> Parsed {
    let mut out = Parsed::default();
    let mut known: BTreeMap<String, String> = BTreeMap::new();
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    let lines: Vec<&str> = text
        .split('\n')
        .map(|l| l.strip_suffix('\r').unwrap_or(l))
        .collect();
    let mut i = 0;
    while i < lines.len() {
        let number = i + 1;
        let line = lines[i].trim_start();
        i += 1;
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        // A key pasted on lines of its own: one error at its first line;
        // none of its lines is read as an entry (a base64 line ending in `=` reads as one) or
        // quoted.
        if opens_block(line) {
            let (end, ended) = block_end(&lines, number - 1);
            let message = if ended && end == number {
                // BEGIN and END on this one line, and no `NAME=` before them.
                "a key on a line of its own, not `KEY=value`: give it a variable's name".to_owned()
            } else {
                block_message(
                    number,
                    (end, ended),
                    "a multi-line value outside quotes",
                    "put it in quotes as a variable's value",
                )
            };
            out.errors.push(LineError {
                line: number,
                message,
            });
            i = end;
            continue;
        }
        let line = line.strip_prefix("export ").map_or(line, str::trim_start);
        let Some((key, rest)) = line.split_once('=') else {
            out.errors.push(LineError {
                line: number,
                message: "not `KEY=value`".into(),
            });
            continue;
        };
        let key = key.trim();
        if !valid_variable_name(key) {
            // Never quoted (spec 081): the line may be part of a value, a key's base64 line
            // ending in `=`, and its line number names it.
            out.errors.push(LineError {
                line: number,
                message: "what comes before `=` is not a variable name ([A-Za-z_][A-Za-z0-9_]*)"
                    .into(),
            });
            continue;
        }
        let rest = rest.trim_start();
        // (value, spans lines, quote: 0 none, 1 single, 2 double)
        let (value, multiline, quote_kind) = if let Some(body) = rest.strip_prefix('\'') {
            // Literal until the closing quote, across lines.
            let mut acc = String::new();
            let mut current = body.to_owned();
            let mut spanned = false;
            loop {
                if let Some(end) = current.find('\'') {
                    acc.push_str(&current[..end]);
                    let tail = current[end + 1..].trim();
                    if !(tail.is_empty() || tail.starts_with('#')) {
                        out.errors.push(LineError {
                            line: number,
                            message: "text after the closing quote".into(),
                        });
                    }
                    break;
                }
                acc.push_str(&current);
                if i >= lines.len() {
                    out.errors.push(LineError {
                        line: number,
                        message: "an unclosed `'`".into(),
                    });
                    break;
                }
                acc.push('\n');
                lines[i].clone_into(&mut current);
                i += 1;
                spanned = true;
            }
            (acc, spanned, 1)
        } else if let Some(body) = rest.strip_prefix('"') {
            let mut acc = String::new();
            let mut current = body.to_owned();
            let mut spanned = false;
            let mut closed = false;
            loop {
                let mut chars = current.char_indices().peekable();
                let mut end = None;
                while let Some((at, c)) = chars.next() {
                    match c {
                        '\\' => match chars.next() {
                            Some((_, 'n')) => acc.push('\n'),
                            Some((_, 'r')) => acc.push('\r'),
                            Some((_, 't')) => acc.push('\t'),
                            Some((_, '"')) => acc.push('"'),
                            Some((_, '\\')) | None => acc.push('\\'),
                            Some((_, '$')) => acc.push(ESCAPED_DOLLAR),
                            Some((_, other)) => {
                                acc.push('\\');
                                acc.push(other);
                            }
                        },
                        '"' => {
                            end = Some(at);
                            break;
                        }
                        other => acc.push(other),
                    }
                }
                if let Some(end) = end {
                    let tail = current[end + 1..].trim();
                    if !(tail.is_empty() || tail.starts_with('#')) {
                        out.errors.push(LineError {
                            line: number,
                            message: "text after the closing quote".into(),
                        });
                    }
                    closed = true;
                    break;
                }
                if i >= lines.len() {
                    break;
                }
                acc.push('\n');
                lines[i].clone_into(&mut current);
                i += 1;
                spanned = true;
            }
            if !closed {
                out.errors.push(LineError {
                    line: number,
                    message: "an unclosed `\"`".into(),
                });
            }
            (acc, spanned, 2)
        } else if (opens_block(rest) && !whole_on_one_line(rest))
            || (rest.trim().is_empty() && lines.get(i).is_some_and(|l| opens_block(l)))
        {
            // An unquoted multi-line key (spec 081), its BEGIN line as the value, key data
            // after it or not, or on the line after `NAME=`: one error at
            // its first line, and none of its lines is read as an entry or quoted. A key whole on
            // this one line (its line ends written `\n`) is an ordinary value, read below.
            let ends = block_end(&lines, if opens_block(rest) { number - 1 } else { i });
            out.errors.push(LineError {
                line: number,
                message: block_message(
                    number,
                    ends,
                    "a multi-line value without quotes",
                    "put it in quotes",
                ),
            });
            i = ends.0;
            continue;
        } else {
            // Unquoted: up to an inline comment (` #`), trimmed.
            let mut value = rest;
            if let Some(at) = rest.find(" #").or_else(|| rest.find("\t#")) {
                value = &rest[..at];
            }
            (value.trim_end().to_owned(), false, 0)
        };
        let value = if expand_refs && quote_kind != 1 {
            expand(&value, &known)
        } else {
            value
        };
        // In double quotes, `\$` kept a literal dollar out of the expansion; it is a plain `$`
        // from here on.
        let value = if quote_kind == 2 {
            value.replace(ESCAPED_DOLLAR, "$")
        } else {
            value
        };
        known.insert(key.to_owned(), value.clone());
        out.entries.push(Entry {
            name: key.to_owned(),
            value,
            line: number,
            multiline,
        });
    }
    out
}

/// One value written for a `.env` file: bare when safe, else double-quoted with escapes.
pub(crate) fn quote(value: &str) -> String {
    let bare = !value.is_empty()
        && value.bytes().all(|b| {
            b.is_ascii_alphanumeric()
                || matches!(
                    b,
                    b'_' | b'-' | b'.' | b'/' | b':' | b'@' | b',' | b'+' | b'='
                )
        });
    if bare {
        return value.to_owned();
    }
    let mut out = String::with_capacity(value.len() + 2);
    out.push('"');
    for c in value.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '$' => out.push_str("\\$"),
            other => out.push(other),
        }
    }
    out.push('"');
    out
}

#[cfg(test)]
mod tests {
    use super::{parse, quote};

    fn pairs(text: &str, expand: bool) -> Vec<(String, String)> {
        let p = parse(text, expand);
        assert!(p.errors.is_empty(), "{:?}", p.errors);
        p.entries.into_iter().map(|e| (e.name, e.value)).collect()
    }

    /// A-H09-11: the fixtures of the spec (quotes, multi-line, `export`, comments, CRLF,
    /// `${VAR}` kept literal).
    #[test]
    fn fixtures_parse_as_specified() {
        let text = "# a comment\r\n\
                    export NODE_ENV=production\r\n\
                    PLAIN = some value   # trailing comment\r\n\
                    HASH=a#b\r\n\
                    SINGLE='literal ${HOME} \\n kept'\r\n\
                    DOUBLE=\"tab\\there \\\"quoted\\\"\"\r\n\
                    MULTI=\"line 1\r\nline 2\"\r\n\
                    PEM='-----BEGIN KEY-----\nabc\n-----END KEY-----'\n\
                    REF=${PLAIN}/x\n\
                    EMPTY=\n\
                    \n";
        assert_eq!(
            pairs(text, false),
            vec![
                ("NODE_ENV".into(), "production".into()),
                ("PLAIN".into(), "some value".into()),
                ("HASH".into(), "a#b".into()),
                ("SINGLE".into(), "literal ${HOME} \\n kept".into()),
                ("DOUBLE".into(), "tab\there \"quoted\"".into()),
                ("MULTI".into(), "line 1\nline 2".into()),
                (
                    "PEM".into(),
                    "-----BEGIN KEY-----\nabc\n-----END KEY-----".into()
                ),
                ("REF".into(), "${PLAIN}/x".into()),
                ("EMPTY".into(), String::new()),
            ]
        );
        let p = parse(text, false);
        assert!(
            p.entries
                .iter()
                .find(|e| e.name == "MULTI")
                .unwrap()
                .multiline
        );
        assert_eq!(p.entries.iter().find(|e| e.name == "PEM").unwrap().line, 9);
    }

    #[test]
    fn expansion_is_opt_in_and_from_the_file_only() {
        let text = "A=one\nB=${A}-$A-${HOME}\nC='${A}'\nD=\"\\${A}\"\n";
        assert_eq!(
            pairs(text, true),
            vec![
                ("A".into(), "one".into()),
                ("B".into(), "one-one-${HOME}".into()),
                ("C".into(), "${A}".into()),
                ("D".into(), "${A}".into()),
            ]
        );
    }

    #[test]
    fn bad_lines_are_reported_by_number() {
        let p = parse("GOOD=1\nnot a line\n1BAD=x\nOPEN=\"never closed\n", false);
        assert_eq!(p.entries.len(), 2, "{:?}", p.entries);
        let lines: Vec<usize> = p.errors.iter().map(|e| e.line).collect();
        assert_eq!(lines, vec![2, 3, 4]);
    }

    /// Spec 081: a line that is not `NAME=value` is named by its line
    /// number, and what is left of its first `=` is never quoted. An unquoted multi-line key is
    /// one error at its first line: none of its lines reaches a message, and none is read as an
    /// entry (its last base64 line, `dGhp…=`, is a valid name before its `=`). Control: a bad name
    /// on its own line is reported by its line number.
    #[test]
    fn a_bad_line_is_named_by_its_number_and_never_quoted() {
        // Invented, not a key.
        let body = [
            "MIIEvQIBADANBgkqhkiG9w0BAQEFAASC",
            "bm90IGEgcmVhbCBrZXkgYXQgYWxs+/x=",
            "dGhpcyBpcyBhIHRlc3Q=",
        ];
        let text = format!(
            "GOOD=1\nKEY=-----BEGIN PRIVATE KEY-----\n{}\n-----END PRIVATE KEY-----\n1BAD=x\n",
            body.join("\n")
        );
        let p = parse(&text, false);
        let messages: Vec<&str> = p.errors.iter().map(|e| e.message.as_str()).collect();
        for line in body {
            let left = line.trim_end_matches('=');
            assert!(
                messages.iter().all(|m| !m.contains(left)),
                "`{left}` is in {messages:?}"
            );
        }
        assert!(messages.iter().all(|m| !m.contains("1BAD")), "{messages:?}");
        let names: Vec<&str> = p.entries.iter().map(|e| e.name.as_str()).collect();
        assert_eq!(names, vec!["GOOD"], "{:?}", p.entries);
        let lines: Vec<usize> = p.errors.iter().map(|e| e.line).collect();
        assert_eq!(lines, vec![2, 7], "{:?}", p.errors);
        assert!(p.errors[0].message.contains("quotes"), "{:?}", p.errors);
        assert!(
            p.errors[1].message.contains("not a variable name"),
            "{:?}",
            p.errors
        );

        // Without its end line, the block runs to the end of the text.
        let p = parse(&format!("KEY=-----BEGIN KEY-----\n{}\n", body[2]), false);
        assert!(p.entries.is_empty(), "{:?}", p.entries);
        let lines: Vec<usize> = p.errors.iter().map(|e| e.line).collect();
        assert_eq!(lines, vec![1], "{:?}", p.errors);
    }

    /// A block opens wherever its `-----BEGIN …-----` line stands, not only
    /// as the whole unquoted value of `NAME=`. A key pasted as `KEY=` with the BEGIN line on the
    /// next line, with key data on the BEGIN line, or on lines of its own: no line of it is read as
    /// an entry (its last base64 line, a valid name before its `=`, was one, and so reached the
    /// dry-run answer) or quoted. Control: the lines around it read as before.
    #[test]
    fn a_key_block_is_skipped_wherever_its_begin_line_stands() {
        // Invented, not a key.
        let body = [
            "MIIEvQIBADANBgkqhkiG9w0BAQEFAASC",
            "bm90IGEgcmVhbCBrZXkgYXQgYWxs+/x=",
            "dGhpcyBpcyBhIHRlc3Q=",
        ];
        let lines = body.join("\n");
        for (shape, text, errors) in [
            (
                "KEY= then the BEGIN line",
                format!(
                    "GOOD=1\nKEY=\n-----BEGIN PRIVATE KEY-----\n{lines}\n-----END PRIVATE KEY-----\nAFTER=2\n1BAD=x\n"
                ),
                vec![2, 9],
            ),
            (
                "key data on the BEGIN line",
                format!(
                    "GOOD=1\nKEY=-----BEGIN PRIVATE KEY-----{lines}\n-----END PRIVATE KEY-----\nAFTER=2\n1BAD=x\n"
                ),
                vec![2, 7],
            ),
            (
                "the block on lines of its own",
                format!(
                    "GOOD=1\n# the key\n  -----BEGIN RSA PRIVATE KEY-----  \n{lines}\n-----END RSA PRIVATE KEY-----\nAFTER=2\n1BAD=x\n"
                ),
                vec![3, 9],
            ),
            (
                "the END marker after key data",
                format!(
                    "GOOD=1\nKEY=\n-----BEGIN PRIVATE KEY-----\n{lines}-----END PRIVATE KEY-----\nAFTER=2\n1BAD=x\n"
                ),
                vec![2, 8],
            ),
        ] {
            let p = parse(&text, false);
            let names: Vec<&str> = p.entries.iter().map(|e| e.name.as_str()).collect();
            assert_eq!(names, vec!["GOOD", "AFTER"], "{shape}: {:?}", p.entries);
            let shown = format!("{:?}", p.errors);
            for line in body {
                let left = line.trim_end_matches('=');
                assert!(!shown.contains(left), "{shape}: `{left}` is in {shown}");
            }
            assert!(!shown.contains("BEGIN"), "{shape}: {shown}");
            let at: Vec<usize> = p.errors.iter().map(|e| e.line).collect();
            assert_eq!(at, errors, "{shape}: {shown}");
            assert!(p.errors[0].message.contains("quotes"), "{shape}: {shown}");
        }
    }

    /// A key on one line, its line ends written `\n` (as many tools export
    /// one), holds its BEGIN and END line together: after `NAME=` it is an ordinary value, read
    /// as written. On a line of its own it is refused as that, not as a multi-line value; and a
    /// block whose END line is missing says so, and that it runs to the end of the text. No
    /// message quotes a line of a key. Control: the lines around each read as before.
    #[test]
    fn a_one_line_key_is_a_value_and_a_refused_block_says_what_it_is() {
        // Invented, not a key.
        let one_line = "-----BEGIN PRIVATE KEY-----\\nMIIEvQIBADANBgkqhkiG9w0BAQEFAASC\\nbm90IGEgcmVhbCBrZXk=\\n-----END PRIVATE KEY-----";
        let p = parse(&format!("GOOD=1\nKEY={one_line}\nAFTER=2\n"), false);
        assert!(p.errors.is_empty(), "{:?}", p.errors);
        let got: Vec<(&str, &str)> = p
            .entries
            .iter()
            .map(|e| (e.name.as_str(), e.value.as_str()))
            .collect();
        assert_eq!(got, vec![("GOOD", "1"), ("KEY", one_line), ("AFTER", "2")]);

        let p = parse(
            "GOOD=1\n-----BEGIN KEY-----bm90IGEga2V5-----END KEY-----\nAFTER=2\n",
            false,
        );
        let names: Vec<&str> = p.entries.iter().map(|e| e.name.as_str()).collect();
        assert_eq!(names, vec!["GOOD", "AFTER"], "{:?}", p.entries);
        let at: Vec<usize> = p.errors.iter().map(|e| e.line).collect();
        assert_eq!(at, vec![2], "{:?}", p.errors);
        let said = &p.errors[0].message;
        assert!(said.contains("a line of its own"), "{said}");
        assert!(!said.contains("multi-line"), "{said}");
        assert!(
            !said.contains("bm90IGEga2V5") && !said.contains("BEGIN"),
            "{said}"
        );

        let p = parse(
            "GOOD=1\nKEY=-----BEGIN KEY-----\nbm90IGEga2V5\ndGhpcyBpcyBhIHRlc3Q=\n",
            false,
        );
        let names: Vec<&str> = p.entries.iter().map(|e| e.name.as_str()).collect();
        assert_eq!(names, vec!["GOOD"], "{:?}", p.entries);
        let at: Vec<usize> = p.errors.iter().map(|e| e.line).collect();
        assert_eq!(at, vec![2], "{:?}", p.errors);
        let said = &p.errors[0].message;
        assert!(
            said.contains("END line") && said.contains("end of the text"),
            "{said}"
        );
        assert!(said.contains("quotes"), "{said}");
        assert!(
            !said.contains("bm90IGEga2V5") && !said.contains("dGhpcyBpcyBhIHRlc3Q"),
            "{said}"
        );
    }

    /// A line holds a whole key only when its last `-----END ` follows its
    /// last `-----BEGIN ` and the value ends in `-----` (its last line end written `\n` allowed).
    /// An END marker on the opening line with another BEGIN after it (a chain of certificates),
    /// on a line of its own or after `NAME=`, does not end the block there, nor does an END line
    /// inside the block that opens the next one: no line of the block is read as an entry (its
    /// last base64 line, a valid name before its `=`, was one) or quoted. A block without its END
    /// line says so once, without a doubled "without". Control: a one-line key whose last line
    /// end is written `\n` is a value, kept as written; the lines around each block read as before.
    #[test]
    fn a_block_ends_only_where_its_last_end_follows_its_last_begin() {
        // Invented, not keys.
        let body = ["bm90IGEga2V5IGF0IGFsbA", "dGhpcyBpcyBhIHRlc3Q="];
        let lines = body.join("\n");
        let chain =
            "-----BEGIN CERTIFICATE-----MIIB-----END CERTIFICATE----------BEGIN CERTIFICATE-----";
        for (shape, text, errors) in [
            (
                "after NAME=, an END then another BEGIN on the opening line",
                format!(
                    "GOOD=1\nKEY={chain}\n{lines}\n-----END CERTIFICATE-----\nAFTER=2\n1BAD=x\n"
                ),
                vec![2, 7],
            ),
            (
                "on a line of its own, an END then another BEGIN",
                format!("GOOD=1\n{chain}\n{lines}\n-----END CERTIFICATE-----\nAFTER=2\n1BAD=x\n"),
                vec![2, 7],
            ),
            (
                "an END line inside the block that opens the next one",
                format!(
                    "GOOD=1\nKEY=\n-----BEGIN CERTIFICATE-----\nMIIB\n-----END CERTIFICATE----------BEGIN CERTIFICATE-----\n{lines}\n-----END CERTIFICATE-----\nAFTER=2\n1BAD=x\n"
                ),
                vec![2, 10],
            ),
        ] {
            let p = parse(&text, false);
            let names: Vec<&str> = p.entries.iter().map(|e| e.name.as_str()).collect();
            assert_eq!(names, vec!["GOOD", "AFTER"], "{shape}: {:?}", p.entries);
            let shown = format!("{:?}", p.errors);
            for line in body {
                let left = line.trim_end_matches('=');
                assert!(!shown.contains(left), "{shape}: `{left}` is in {shown}");
            }
            assert!(
                !shown.contains("BEGIN") && !shown.contains("MIIB"),
                "{shape}: {shown}"
            );
            let at: Vec<usize> = p.errors.iter().map(|e| e.line).collect();
            assert_eq!(at, errors, "{shape}: {shown}");
        }

        let p = parse("GOOD=1\nKEY=-----BEGIN KEY-----\nbm90IGEga2V5\n", false);
        let said = &p.errors[0].message;
        assert_eq!(said.matches("without").count(), 1, "{said}");
        assert!(
            said.contains("END line") && said.contains("end of the text"),
            "{said}"
        );

        // The control.
        let one_line = "-----BEGIN KEY-----\\nbm90IGEga2V5\\n-----END KEY-----\\n";
        let p = parse(&format!("GOOD=1\nKEY={one_line}\nAFTER=2\n"), false);
        assert!(p.errors.is_empty(), "{:?}", p.errors);
        let got: Vec<(&str, &str)> = p
            .entries
            .iter()
            .map(|e| (e.name.as_str(), e.value.as_str()))
            .collect();
        assert_eq!(got, vec![("GOOD", "1"), ("KEY", one_line), ("AFTER", "2")]);
    }

    /// A one-line key whose last line end is written out as more than one
    /// escape (`\r\n`, or `\n\n`, as some tools export a file) is still a value, kept as written,
    /// not a block that is refused. Control: a one-line key with text after its END marker still
    /// opens a block, and is refused.
    #[test]
    fn a_one_line_key_may_end_in_a_run_of_written_line_ends() {
        // Invented, not keys.
        for one_line in [
            "-----BEGIN KEY-----\\nbm90IGEga2V5\\n-----END KEY-----\\r\\n",
            "-----BEGIN KEY-----\\r\\nbm90IGEga2V5\\r\\n-----END KEY-----\\r\\n",
            "-----BEGIN KEY-----\\nbm90IGEga2V5\\n-----END KEY-----\\n\\n",
        ] {
            let p = parse(&format!("GOOD=1\nKEY={one_line}\nAFTER=2\n"), false);
            assert!(p.errors.is_empty(), "{one_line}: {:?}", p.errors);
            let got: Vec<(&str, &str)> = p
                .entries
                .iter()
                .map(|e| (e.name.as_str(), e.value.as_str()))
                .collect();
            assert_eq!(
                got,
                vec![("GOOD", "1"), ("KEY", one_line), ("AFTER", "2")],
                "{one_line}"
            );
        }

        // The control.
        let p = parse(
            "GOOD=1\nKEY=-----BEGIN KEY-----\\nbm90IGEga2V5\\n-----END KEY-----\\nZZ\n",
            false,
        );
        let names: Vec<&str> = p.entries.iter().map(|e| e.name.as_str()).collect();
        assert_eq!(names, vec!["GOOD"], "{:?}", p.entries);
        let at: Vec<usize> = p.errors.iter().map(|e| e.line).collect();
        assert_eq!(at, vec![2], "{:?}", p.errors);
    }

    #[test]
    fn quoted_values_read_back() {
        for value in [
            "plain",
            "with space",
            "a\"b",
            "multi\nline",
            "$HOME",
            "back\\slash",
            "back\\$lash and ${BRACES}",
            "",
        ] {
            let text = format!("X={}\n", quote(value));
            assert_eq!(
                pairs(&text, false),
                vec![("X".into(), value.to_owned())],
                "{text}"
            );
        }
    }
}
