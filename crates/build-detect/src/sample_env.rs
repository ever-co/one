//! The sample variables file (`.env.example` and its kin), read for **names only** (spec 083 /
//! H62 decision 6, A-H62-6): the parser follows H09's dotenv grammar (`KEY=value`, `export `,
//! single, double and backtick quotes, a quoted value over several lines, comments, CRLF line
//! ends) and keeps, per variable, its name and three booleans. A value is looked at once, to tell
//! an empty or placeholder value from a default, and dropped inside the parser: no type here holds
//! one. The one number kept is a `PORT` default (a port, never a secret). At most
//! [`NAMES_MAX`] names are kept; the rest are only counted.

use serde::{Deserialize, Serialize};

/// The sample files, in the order the first one present is read.
pub const SAMPLE_FILES: &[&str] = &[
    ".env.example",
    ".env.sample",
    ".env.template",
    ".env.dist",
    "example.env",
];

/// The most of a sample file that is read.
pub const SAMPLE_MAX_BYTES: u64 = 64 * 1024;

/// The most variable names a sample file yields; the others are counted in [`SampleEnv::more`].
pub const NAMES_MAX: usize = 500;

/// A variable the sample file names.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SampleVar {
    /// The name.
    pub name: String,
    /// The sample leaves it empty, gives a placeholder (`changeme`, `<…>`, `your_…`, `xxx`,
    /// `todo`), or a `# required` comment stands above it.
    pub required: bool,
    /// The sample gives a value that is not a placeholder.
    pub has_default: bool,
    /// The name looks like a secret's (`SECRET`, `TOKEN`, `PASSWORD`, `PASS`, `KEY`, `PRIVATE`,
    /// `SALT`, `CREDENTIAL`; never with `PUBLIC`).
    pub secret_like: bool,
}

/// What a sample file names.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SampleEnv {
    /// The variables, in the order the file first names them (at most [`NAMES_MAX`]).
    pub variables: Vec<SampleVar>,
    /// The number a `PORT` line gives, when it is one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub port: Option<u16>,
    /// Names past [`NAMES_MAX`], counted and not kept.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub more: usize,
}

#[allow(
    clippy::trivially_copy_pass_by_ref,
    reason = "serde's `skip_serializing_if` passes a reference"
)]
fn is_zero(n: &usize) -> bool {
    *n == 0
}

/// Whether a variable's name looks like a secret's.
#[must_use]
pub fn secret_like(name: &str) -> bool {
    const WORDS: &[&str] = &[
        "SECRET",
        "TOKEN",
        "PASSWORD",
        "PASS",
        "KEY",
        "PRIVATE",
        "SALT",
        "CREDENTIAL",
    ];
    let upper = name.to_ascii_uppercase();
    !upper.contains("PUBLIC") && WORDS.iter().any(|w| upper.contains(w))
}

/// Whether a value is a placeholder rather than a default.
fn placeholder(value: &str) -> bool {
    let v = value.trim().to_ascii_lowercase();
    v.is_empty()
        || matches!(v.as_str(), "changeme" | "change_me" | "change-me" | "todo")
        || (v.starts_with('<') && v.ends_with('>'))
        || v.starts_with("your_")
        || v.starts_with("your-")
        || (v.len() >= 3 && v.bytes().all(|b| b == b'x'))
}

fn valid_name(name: &str) -> bool {
    let mut bytes = name.bytes();
    bytes
        .next()
        .is_some_and(|b| b.is_ascii_alphabetic() || b == b'_')
        && bytes.all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'-'))
        && name.len() <= 128
}

/// Where the closing `quote` is in `text` (a backslash escapes in double quotes only).
fn closing(text: &str, quote: char) -> Option<usize> {
    let mut escaped = false;
    for (i, c) in text.char_indices() {
        if quote == '"' && c == '\\' && !escaped {
            escaped = true;
            continue;
        }
        if c == quote && !escaped {
            return Some(i);
        }
        escaped = false;
    }
    None
}

/// What one line's value was, once looked at.
struct Seen {
    placeholder: bool,
    port: Option<u16>,
    /// The quote of a value that goes on past this line (`"`, `'` or `` ` ``).
    open: Option<char>,
}

/// Looks at the value after `=` (the rest of the line): only the booleans and a port number
/// leave this function.
fn look(rest: &str, is_port: bool) -> Seen {
    let rest = rest.trim_start();
    let quote = rest
        .chars()
        .next()
        .filter(|c| matches!(c, '"' | '\'' | '`'));
    let (value, open) = match quote {
        Some(q) => {
            let body = &rest[q.len_utf8()..];
            match closing(body, q) {
                Some(i) => (&body[..i], None),
                // Any quote may go on over lines: the value ends at its closing quote.
                None => (body, Some(q)),
            }
        }
        // An unquoted value ends at a ` #` comment.
        None => (
            rest.find(" #")
                .or_else(|| rest.find("\t#"))
                .map_or(rest, |i| &rest[..i])
                .trim(),
            None,
        ),
    };
    Seen {
        placeholder: open.is_none() && placeholder(value),
        port: if is_port {
            value.trim().parse().ok().filter(|p| *p > 0)
        } else {
            None
        },
        open,
    }
}

/// Reads a sample file's names. Lines that are not `NAME=…` are skipped; a name given twice keeps
/// its first place, and its last line decides its booleans (as a later line wins in dotenv).
#[must_use]
pub fn parse(text: &str) -> SampleEnv {
    let mut out = SampleEnv::default();
    let mut counted_more: Vec<String> = Vec::new();
    let mut required_above = false;
    let mut lines = text.lines();
    while let Some(raw) = lines.next() {
        let line = raw.trim();
        if line.is_empty() {
            required_above = false;
            continue;
        }
        if let Some(comment) = line.strip_prefix('#') {
            if comment.trim().to_ascii_lowercase().starts_with("required") {
                required_above = true;
            }
            continue;
        }
        let line = line.strip_prefix("export ").map_or(line, str::trim_start);
        let Some((name, rest)) = line.split_once('=') else {
            required_above = false;
            continue;
        };
        let name = name.trim();
        let seen = look(rest, name.eq_ignore_ascii_case("PORT"));
        if let Some(quote) = seen.open {
            // The value goes on until a line with its closing quote; those lines are skipped
            // whole, never read as names (a value spread over lines is never a placeholder).
            for more in lines.by_ref() {
                if closing(more, quote).is_some() {
                    break;
                }
            }
        }
        if !valid_name(name) {
            required_above = false;
            continue;
        }
        let required = required_above || seen.placeholder;
        required_above = false;
        if seen.port.is_some() {
            out.port = seen.port;
        }
        let var = SampleVar {
            name: name.to_owned(),
            required,
            has_default: !required,
            secret_like: secret_like(name),
        };
        if let Some(existing) = out.variables.iter_mut().find(|v| v.name == var.name) {
            *existing = var;
        } else if out.variables.len() < NAMES_MAX {
            out.variables.push(var);
        } else if !counted_more.contains(&var.name) {
            counted_more.push(var.name);
        }
    }
    out.more = counted_more.len();
    out
}

#[cfg(test)]
mod tests {
    use std::fmt::Write as _;

    use super::{NAMES_MAX, SampleVar, parse, secret_like};

    fn var(name: &str, required: bool, has_default: bool, secret_like: bool) -> SampleVar {
        SampleVar {
            name: name.into(),
            required,
            has_default,
            secret_like,
        }
    }

    fn names(text: &str) -> Vec<String> {
        parse(text).variables.into_iter().map(|v| v.name).collect()
    }

    #[test]
    fn names_and_their_three_booleans() {
        let sample = "\
# Database
DATABASE_URL=
export API_TOKEN=changeme
SITE_NAME=\"My shop\"   # shown in the title
NEXT_PUBLIC_KEY=pk_live
SESSION_SECRET=<generate one>
OWNER_EMAIL=your_email@example.com
LICENSE=xxxx
# required: the mail sender
MAIL_FROM=noreply@example.com
not a variable line
9BAD=1
WELCOME='hello world'
PORT=4000
";
        let found = parse(sample);
        assert_eq!(
            found.variables,
            [
                var("DATABASE_URL", true, false, false),
                var("API_TOKEN", true, false, true),
                var("SITE_NAME", false, true, false),
                var("NEXT_PUBLIC_KEY", false, true, false),
                var("SESSION_SECRET", true, false, true),
                var("OWNER_EMAIL", true, false, false),
                var("LICENSE", true, false, false),
                var("MAIL_FROM", true, false, false),
                var("WELCOME", false, true, false),
                var("PORT", false, true, false),
            ]
        );
        assert_eq!(found.port, Some(4000));
        assert_eq!(found.more, 0);
        assert!(secret_like("STRIPE_SECRET_KEY") && secret_like("db_password"));
        assert!(!secret_like("PUBLIC_API_KEY") && !secret_like("DATABASE_URL"));
    }

    #[test]
    fn values_over_several_lines_are_skipped_whole() {
        let found = parse(
            "PRIVATE_KEY=\"-----BEGIN KEY-----\nNOT_A_NAME=inside\n-----END KEY-----\"\nAFTER=1\nTODO_ITEM=todo\n",
        );
        let names: Vec<&str> = found.variables.iter().map(|v| v.name.as_str()).collect();
        assert_eq!(names, ["PRIVATE_KEY", "AFTER", "TODO_ITEM"]);
        assert!(found.variables[0].has_default && found.variables[0].secret_like);
        assert!(found.variables[2].required, "`todo` is a placeholder");
        assert_eq!(found.port, None);
    }

    /// A single-quoted or backtick value over several lines is skipped to its closing quote;
    /// otherwise its second line would leave the parser as a name. The line after it is read as a
    /// name again (the control).
    #[test]
    fn single_quoted_and_backtick_values_span_lines_too() {
        for quote in ['\'', '`'] {
            let text = format!(
                "CERT={quote}-----BEGIN CERTIFICATE-----\nMIIBszCCAVmgAwIBAgIUQ=\nNOT_A_NAME=inside\n-----END CERTIFICATE-----{quote}\nAFTER=1\n"
            );
            assert_eq!(names(&text), ["CERT", "AFTER"], "{quote}");
        }
        // CRLF line ends read the same.
        assert_eq!(
            names("A=1\r\nB='x\r\nNOT_A_NAME=y\r\n'\r\nC=\r\n"),
            ["A", "B", "C"]
        );
    }

    /// A-H62-6 at the parser: a value is dropped inside the parser — the sentinel the file's values
    /// hold is in neither the output nor its `Debug`, while the variable's name is (the control),
    /// and the input did hold the sentinel.
    #[test]
    fn no_value_leaves_the_parser() {
        const SENTINEL: &str = "EVER-SENTINEL-4f1d7c";
        let sample = format!(
            "API_TOKEN={SENTINEL}\nexport GREETING=\"hello {SENTINEL}\"\nNOTE='{SENTINEL}'\n\
             MULTI=\"first\n{SENTINEL}\nlast\"\nSINGLE='first\n{SENTINEL}=x\nlast'\nINLINE={SENTINEL} # comment\n"
        );
        assert!(sample.contains(SENTINEL), "the control: the input holds it");
        let found = parse(&sample);
        let shown = format!("{found:?}");
        let wire = serde_json::to_string(&found).unwrap();
        for out in [&shown, &wire] {
            assert!(!out.contains(SENTINEL), "{out}");
            assert!(!out.contains("hello"), "{out}");
            assert!(out.contains("API_TOKEN") && out.contains("SINGLE"), "{out}");
        }
        assert_eq!(found.variables.len(), 6);
    }

    #[test]
    fn a_name_twice_keeps_its_place_and_takes_its_last_line() {
        let found = parse("A=\nB=1\nA=set\n");
        assert_eq!(
            found.variables,
            [var("A", false, true, false), var("B", false, true, false)]
        );
        assert_eq!(parse("PORT=abc\n").port, None);
    }

    /// At most 500 names are kept, the rest counted (a name repeated past the cap is counted once);
    /// 500 exactly keep every one (the control).
    #[test]
    fn the_names_are_capped_and_the_rest_counted() {
        let many = (0..600).fold(String::new(), |mut acc, i| {
            let _ = writeln!(acc, "V{i}=1");
            acc
        });
        let found = parse(&format!("{many}V599=2\n"));
        assert_eq!(found.variables.len(), NAMES_MAX);
        assert_eq!(found.more, 100);
        let exact = (0..NAMES_MAX).fold(String::new(), |mut acc, i| {
            let _ = writeln!(acc, "V{i}=1");
            acc
        });
        let found = parse(&exact);
        assert_eq!((found.variables.len(), found.more), (NAMES_MAX, 0));
    }
}
