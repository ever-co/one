//! Marks (spec 089 / H68 decision 40, S6 §2.3, T20): the places of values that differ per
//! installation, `@@EVER:<NAME>@@` in a file of the worker or the static files, each declared in
//! the configuration with its file and the context its value is written for.
//!
//! **At build** ([`check_marks`], which [`crate::pack`] runs): every `@@EVER:` in a file must be a
//! mark declared for its name and that file (`mark_undeclared`; a migration is never filled, so a
//! mark there never is); a file a mark stands in may not carry its own hash, in its name or as an
//! integrity value anywhere in the package (`mark_in_hashed_file`); and a mark must stand where
//! its context makes its value safe (`mark_unsafe_place`):
//! - `script` and `json`: inside the text of a string literal, `"…"`, `'…'` or the text of an
//!   untagged template, never in code, a comment, a regular expression, a template's `${…}` or a
//!   tagged template, nor right after a backslash that escapes; only in a script or a JSON file, or in an HTML file inside a `<script>` of
//!   no type, `module`, a JavaScript or a JSON type;
//! - `html`: only in an HTML file, in text between tags or in a quoted attribute value, never in a
//!   tag or attribute name, an unquoted value, a comment, an event handler (`on…`), `style` or
//!   `srcdoc` attribute, a URL attribute before its scheme, or an element whose text is not HTML
//!   (`<script>`, `<style>` and the like);
//! - `plain`: only in a text file (`.txt`, `.csv`, `.tsv`, or a name without an extension), since
//!   its value is not encoded.
//!
//! The check guards against a mark placed by mistake; it reads the file as an author's build
//! writes it, not as a parser of every trick would.
//!
//! **At installation** ([`fill`], before the upload, in memory): the same checks again (the
//! installer trusts no package), then each mark is replaced by its value encoded for its context
//! ([`encode`]), then no `@@EVER:` may be left (`mark_left`). A value is at most
//! [`VALUE_LIMIT`] bytes, never holds `@@EVER:` and no control character but a tab or a line feed;
//! a `plain` one is printable ASCII (`mark_value_unsafe`). The filled files keep to the packer's
//! limits ([`Limits::PACKER`], `package_too_large`). The package and its digest never change;
//! [`Filled::digest`] is the hash of the filled files that the ledger takes.

use std::collections::BTreeMap;
use std::fmt::Write as _;

use base64::Engine as _;
use base64::engine::general_purpose::{STANDARD_NO_PAD, URL_SAFE_NO_PAD};
use sha2::{Digest, Sha256, Sha384, Sha512};

use crate::{Limits, MarkContext, PackIssue, PackageMark};

/// A mark that is still there after filling, or one without a value (decision 40).
pub const MARK_LEFT: &str = "mark_left";
/// A mark that is not declared for its file, or is not a mark.
pub const MARK_UNDECLARED: &str = "mark_undeclared";
/// A mark in a file whose name or integrity value carries the file's hash.
pub const MARK_IN_HASHED_FILE: &str = "mark_in_hashed_file";
/// A value its context cannot hold.
pub const MARK_VALUE_UNSAFE: &str = "mark_value_unsafe";
/// A mark where its context does not make its value safe.
pub const MARK_UNSAFE_PLACE: &str = "mark_unsafe_place";

/// The most bytes a value takes.
pub const VALUE_LIMIT: usize = 4096;

/// The most issues one check or one installation tells, as many as the document's reader.
const ISSUES_LIMIT: usize = ever_one_app_document::ISSUES_MAX;

/// What opens a mark.
const OPEN: &[u8] = b"@@EVER:";
/// The longest name of a mark: `[A-Z][A-Z0-9_]{0,127}`, as the shared crate declares them.
const NAME_LIMIT: usize = 128;

/// One file of a package at its place: `worker/…`, `assets/…` or `migrations/…`.
#[derive(Clone, Copy, Debug)]
pub struct MarkedFile<'a> {
    /// The part and the path in it, joined with `/`.
    pub path: &'a str,
    /// Its bytes as packed.
    pub bytes: &'a [u8],
}

/// The files of a package with their marks filled for one installation.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Filled {
    /// Each file a mark stood in, filled, by its place; every other file is as packed.
    pub files: BTreeMap<String, Vec<u8>>,
    /// `sha256:` of the lines `<place> sha256:<hex>\n` of every worker and static file after
    /// filling, sorted by place: the hash of the filled bytes that the ledger takes.
    pub digest: String,
}

/// What is wrong with the marks of `files` as `marks` declares them, at build: each at its file
/// and line, the first [`ISSUES_LIMIT`] of them.
#[must_use]
pub fn check_marks(files: &[MarkedFile<'_>], marks: &[PackageMark]) -> Vec<PackIssue> {
    read(files, marks).0
}

/// `files` with every mark `marks` declares replaced by its value of `values`, encoded for its
/// context, after the checks of [`check_marks`].
///
/// # Errors
/// The issues found, at most [`ISSUES_LIMIT`]: the build's, `mark_value_unsafe` for a value,
/// `mark_left` for a mark without a value or one still there after filling, `package_too_large`
/// when the filled files would not keep to [`Limits::PACKER`].
pub fn fill(
    files: &[MarkedFile<'_>],
    marks: &[PackageMark],
    values: &BTreeMap<String, String>,
) -> Result<Filled, Vec<PackIssue>> {
    let (mut issues, marked) = read(files, marks);
    let mut written = Written::new();
    for (file, placed) in &marked {
        for mark in placed {
            let key = (mark.name, context_name(mark.context));
            if written.contains_key(&key) {
                continue;
            }
            if issues.len() >= ISSUES_LIMIT {
                return Err(issues);
            }
            let Some(value) = values.get(mark.name) else {
                issues.push(at_line(
                    MARK_LEFT,
                    file.path,
                    mark.line,
                    format!(
                        "`@@EVER:{}@@` has no value for this installation.",
                        mark.name
                    ),
                ));
                continue;
            };
            match encode(mark.context, value) {
                Ok(text) => {
                    written.insert(key, text);
                }
                Err(why) => issues.push(at_line(
                    MARK_VALUE_UNSAFE,
                    file.path,
                    mark.line,
                    format!(
                        "The value of `{}` cannot stand in this `{}` mark: {why}.",
                        mark.name, key.1
                    ),
                )),
            }
        }
    }
    if !issues.is_empty() {
        return Err(issues);
    }
    let large = too_large(files, &marked, &written);
    if !large.is_empty() {
        return Err(large);
    }
    let mut changed = BTreeMap::new();
    for (file, placed) in &marked {
        let mut out = Vec::with_capacity(file.bytes.len());
        let mut from = 0;
        for mark in placed {
            out.extend_from_slice(&file.bytes[from..mark.at]);
            if let Some(text) = written.get(&(mark.name, context_name(mark.context))) {
                out.extend_from_slice(text.as_bytes());
            }
            from = mark.end;
        }
        out.extend_from_slice(&file.bytes[from..]);
        for left in scan(&out).take(ISSUES_LIMIT - issues.len()) {
            issues.push(at_line(
                MARK_LEFT,
                file.path,
                left.line,
                "After filling, `@@EVER:` stands here: a value and the text beside it made one.",
            ));
        }
        changed.insert(file.path.to_owned(), out);
    }
    if !issues.is_empty() {
        return Err(issues);
    }
    Ok(Filled {
        digest: digest(files, &changed),
        files: changed,
    })
}

/// Each value as it is written, by its mark's name and context.
type Written<'a> = BTreeMap<(&'a str, &'static str), String>;

/// Why the filled files would not keep to the packer's limits, told before one is written: a small
/// file with many marks may fill to gigabytes.
fn too_large(
    files: &[MarkedFile<'_>],
    marked: &Marked<'_, '_>,
    written: &Written<'_>,
) -> Vec<PackIssue> {
    let in_worker = |file: &MarkedFile<'_>| file.path.starts_with("worker/");
    let (mut code, mut all, mut static_files) = (0, 0, 0);
    for file in files {
        let bytes = file.bytes.len() as u64;
        all += bytes;
        code += if in_worker(file) { bytes } else { 0 };
        static_files += usize::from(file.path.starts_with("assets/"));
    }
    for (file, placed) in marked {
        for mark in placed {
            let text = written.get(&(mark.name, context_name(mark.context)));
            let text = text.map_or(0, |text| text.len() as u64);
            let gone = (mark.end - mark.at) as u64;
            all = all + text - gone;
            if in_worker(file) {
                code = code + text - gone;
            }
        }
    }
    crate::over_limits(code, static_files, all, Limits::PACKER)
}

/// `value` written for `context`: as is for `plain`; `&`, `<`, `>`, `"` and `'` as entities, and
/// what is not ASCII as `&#x…;`, for `html`; for `json` and `script`, `\\` and `\"`, and every
/// other character that could end or leave a string as `\uXXXX`: control characters, `'`, a
/// backtick, `$`, `<`, `>`, `&`, `/`, U+2028, U+2029, and everything outside ASCII. The result is
/// ASCII for every context but `plain` and is then a JSON string's text as well.
///
/// # Errors
/// Why the value cannot stand in that context (`mark_value_unsafe`).
pub fn encode(context: MarkContext, value: &str) -> Result<String, String> {
    if value.len() > VALUE_LIMIT {
        return Err(format!(
            "it is {} bytes, and a value takes at most {VALUE_LIMIT}",
            value.len()
        ));
    }
    if value.contains("@@EVER:") {
        return Err("it holds `@@EVER:`, which would read as a mark".to_owned());
    }
    if let Some(found) = value
        .chars()
        .find(|c| c.is_control() && !matches!(c, '\t' | '\n'))
    {
        return Err(format!(
            "it holds the control character {}, and only a tab or a line feed may stand in a value",
            code_point(found)
        ));
    }
    let mut out = String::with_capacity(value.len());
    match context {
        MarkContext::Plain => {
            if let Some(found) = value.chars().find(|c| !matches!(c, ' '..='~')) {
                return Err(format!(
                    "a plain value is printable ASCII, and it holds {}",
                    code_point(found)
                ));
            }
            out.push_str(value);
        }
        MarkContext::Html => {
            for c in value.chars() {
                match c {
                    '&' => out.push_str("&amp;"),
                    '<' => out.push_str("&lt;"),
                    '>' => out.push_str("&gt;"),
                    '"' => out.push_str("&quot;"),
                    '\'' => out.push_str("&#39;"),
                    c if c.is_ascii() => out.push(c),
                    c => {
                        let _ = write!(out, "&#x{:X};", u32::from(c));
                    }
                }
            }
        }
        MarkContext::Json | MarkContext::Script => {
            for c in value.chars() {
                match c {
                    '\\' => out.push_str("\\\\"),
                    '"' => out.push_str("\\\""),
                    c if c == ' '
                        || (c.is_ascii_graphic()
                            && !matches!(c, '\'' | '`' | '$' | '<' | '>' | '&' | '/')) =>
                    {
                        out.push(c);
                    }
                    c => {
                        let mut units = [0_u16; 2];
                        for unit in c.encode_utf16(&mut units) {
                            let _ = write!(out, "\\u{unit:04X}");
                        }
                    }
                }
            }
        }
    }
    Ok(out)
}

fn code_point(c: char) -> String {
    format!("U+{:04X}", u32::from(c))
}

fn context_name(context: MarkContext) -> &'static str {
    match context {
        MarkContext::Html => "html",
        MarkContext::Json => "json",
        MarkContext::Plain => "plain",
        MarkContext::Script => "script",
    }
}

fn at_line(code: &'static str, path: &str, line: usize, message: impl Into<String>) -> PackIssue {
    PackIssue {
        line: Some(line),
        ..PackIssue::new(code, path, message)
    }
}

/// Whether a file of this place is filled: the worker's and the static files.
fn fillable(path: &str) -> bool {
    path.starts_with("worker/") || path.starts_with("assets/")
}

/// The digest of [`Filled`]: every worker and static file, filled where a mark stood.
fn digest(files: &[MarkedFile<'_>], changed: &BTreeMap<String, Vec<u8>>) -> String {
    let mut places: Vec<&MarkedFile<'_>> = files.iter().filter(|f| fillable(f.path)).collect();
    places.sort_by_key(|file| file.path);
    let mut lines = String::new();
    for file in places {
        let bytes = changed.get(file.path).map_or(file.bytes, Vec::as_slice);
        let _ = writeln!(
            lines,
            "{} sha256:{}",
            file.path,
            hex::encode(Sha256::digest(bytes))
        );
    }
    format!("sha256:{}", hex::encode(Sha256::digest(lines.as_bytes())))
}

// ---------------------------------------------------------------------------------------------
// Finding the marks.
// ---------------------------------------------------------------------------------------------

/// One `@@EVER:` in a file: a mark with its name, or one that is no mark.
struct Found<'a> {
    at: usize,
    /// After the closing `@@` of a mark, after `@@EVER:` otherwise.
    end: usize,
    name: Option<&'a str>,
    line: usize,
}

/// A mark declared for its file, where it stands.
struct Placed<'a> {
    name: &'a str,
    context: MarkContext,
    at: usize,
    end: usize,
    line: usize,
}

/// Each `@@EVER:` of `bytes` in order. A mark is `@@EVER:`, a name of `[A-Z][A-Z0-9_]{0,127}`,
/// then `@@`, and the reading goes on after it; any other `@@EVER:` is no mark, and the reading
/// goes on after its `@@EVER:`.
fn scan(bytes: &[u8]) -> impl Iterator<Item = Found<'_>> {
    let (mut from, mut line, mut counted) = (0, 1, 0);
    std::iter::from_fn(move || {
        let at = from + position(&bytes[from..], OPEN)?;
        line += newlines(&bytes[counted..at]);
        counted = at;
        let name_at = at + OPEN.len();
        let after = name_at + name_length(&bytes[name_at..]);
        let is_mark =
            (1..=NAME_LIMIT).contains(&(after - name_at)) && bytes[after..].starts_with(b"@@");
        from = if is_mark { after + 2 } else { name_at };
        Some(Found {
            at,
            end: from,
            name: std::str::from_utf8(&bytes[name_at..after])
                .ok()
                .filter(|_| is_mark),
            line,
        })
    })
}

/// The length of the name `bytes` starts with: a capital letter, then capital letters, digits
/// and `_`.
fn name_length(bytes: &[u8]) -> usize {
    if !bytes.first().is_some_and(u8::is_ascii_uppercase) {
        return 0;
    }
    1 + bytes[1..]
        .iter()
        .take_while(|b| matches!(b, b'A'..=b'Z' | b'0'..=b'9' | b'_'))
        .count()
}

fn position(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack
        .windows(needle.len())
        .position(|window| window == needle)
}

fn newlines(bytes: &[u8]) -> usize {
    bytes
        .iter()
        .fold(0, |count, byte| count + usize::from(*byte == b'\n'))
}

/// Each file with a declared mark, and its marks.
type Marked<'f, 'a> = Vec<(&'f MarkedFile<'a>, Vec<Placed<'a>>)>;

/// The issues of `files` and, for each file with a declared mark, its marks. The reading stops at
/// [`ISSUES_LIMIT`] issues, and then not every mark is there.
fn read<'f, 'a>(
    files: &'f [MarkedFile<'a>],
    marks: &[PackageMark],
) -> (Vec<PackIssue>, Marked<'f, 'a>) {
    let declared: BTreeMap<(&str, &str), MarkContext> = marks
        .iter()
        .map(|mark| ((mark.name.as_str(), mark.file.as_str()), mark.context))
        .collect();
    let mut issues = Vec::new();
    let mut marked = Vec::new();
    let mut integrity = None;
    for file in files {
        let mut placed = Vec::new();
        for one in scan(file.bytes) {
            let context = one
                .name
                .filter(|_| fillable(file.path))
                .and_then(|name| declared.get(&(name, file.path)).copied());
            if let (Some(name), Some(context)) = (one.name, context) {
                placed.push(Placed {
                    name,
                    context,
                    at: one.at,
                    end: one.end,
                    line: one.line,
                });
            } else {
                issues.push(undeclared(file.path, &one));
                if issues.len() == ISSUES_LIMIT {
                    return (issues, marked);
                }
            }
        }
        if placed.is_empty() {
            continue;
        }
        if let Some(why) = hashed(file, files, &mut integrity) {
            issues.push(PackIssue::new(MARK_IN_HASHED_FILE, file.path, why));
        }
        issues.extend(unsafe_places(file, &placed, ISSUES_LIMIT - issues.len()));
        marked.push((file, placed));
        if issues.len() == ISSUES_LIMIT {
            break;
        }
    }
    (issues, marked)
}

fn undeclared(path: &str, found: &Found<'_>) -> PackIssue {
    let message = match found.name {
        None => {
            "This `@@EVER:` is no mark: a mark is `@@EVER:`, a name of capital letters, digits \
                 and `_` that starts with a letter, then `@@`."
                .to_owned()
        }
        Some(_) if !fillable(path) => {
            "Only the worker and the static files are filled: a migration holds no mark.".to_owned()
        }
        Some(name) => format!(
            "`@@EVER:{name}@@` is not declared for `{path}`: declare it under `marks` with this \
             file and its context, or take it out."
        ),
    };
    at_line(MARK_UNDECLARED, path, found.line, message)
}

// ---------------------------------------------------------------------------------------------
// Hashed files.
// ---------------------------------------------------------------------------------------------

/// Why `file` carries its own hash: in its name, the first 8 characters of its SHA-256 in hex (in
/// either case) or base64url; or as an integrity value of SHA-256, 384 or 512 in a file of
/// `files`.
fn hashed<'a>(
    file: &MarkedFile<'a>,
    files: &[MarkedFile<'a>],
    integrity: &mut Option<BTreeMap<String, &'a str>>,
) -> Option<String> {
    let sha = Sha256::digest(file.bytes);
    let name = file.path.rsplit('/').next().unwrap_or(file.path);
    let hex = hex::encode(sha);
    let url = URL_SAFE_NO_PAD.encode(sha);
    if name.to_ascii_lowercase().contains(&hex[..8]) || name.contains(&url[..8]) {
        return Some(format!(
            "The name `{name}` holds the start of the file's own SHA-256, which filling would \
             make wrong: name the file without its hash, or put the mark in a file that has none."
        ));
    }
    let values = integrity.get_or_insert_with(|| integrity_values(files));
    [
        format!("sha256-{}", STANDARD_NO_PAD.encode(sha)),
        format!(
            "sha384-{}",
            STANDARD_NO_PAD.encode(Sha384::digest(file.bytes))
        ),
        format!(
            "sha512-{}",
            STANDARD_NO_PAD.encode(Sha512::digest(file.bytes))
        ),
    ]
    .into_iter()
    .find_map(|value| {
        let holder = values.get(&value)?;
        Some(format!(
            "`{holder}` holds the integrity value of this file ({}…), which filling would make \
             wrong: leave the integrity value out, or put the mark in a file that has none.",
            &value[..14]
        ))
    })
}

/// Every integrity value in `files` (`sha256-`, `sha384-` or `sha512-` and the base64 of a
/// hash), without its padding and with base64url read as base64, and the first file it stands in.
fn integrity_values<'a>(files: &[MarkedFile<'a>]) -> BTreeMap<String, &'a str> {
    let mut values = BTreeMap::new();
    for file in files {
        let mut from = 0;
        while let Some(offset) = position(&file.bytes[from..], b"sha") {
            let at = from + offset;
            from = at + 3;
            // Each with the characters its hash takes: no more are read, whatever follows.
            let Some((prefix, length)) = [("sha256-", 43), ("sha384-", 64), ("sha512-", 86)]
                .into_iter()
                .find(|(prefix, _)| file.bytes[at..].starts_with(prefix.as_bytes()))
            else {
                continue;
            };
            let value: String = file.bytes[at + prefix.len()..]
                .iter()
                // A JSON text may write `/` as `\\/`.
                .filter(|b| **b != b'\\')
                .take(length)
                .map_while(|b| match b {
                    b'-' => Some('+'),
                    b'_' => Some('/'),
                    b'+' | b'/' => Some(char::from(*b)),
                    b if b.is_ascii_alphanumeric() => Some(char::from(*b)),
                    _ => None,
                })
                .collect();
            if value.len() == length {
                values
                    .entry(format!("{prefix}{value}"))
                    .or_insert(file.path);
            }
        }
    }
    values
}

// ---------------------------------------------------------------------------------------------
// Where a mark stands.
// ---------------------------------------------------------------------------------------------

/// What a file is, by the extension of its name in any case.
#[derive(Clone, Copy, Eq, PartialEq)]
enum Kind {
    Html,
    Script,
    Json,
    /// `.txt`, `.csv`, `.tsv`, or a name without an extension: the files a plain mark takes.
    Text,
    /// CSS, XML, Markdown, a feed and the rest: no mark's context is read there.
    Other,
}

fn kind_of(path: &str) -> Kind {
    let name = path.rsplit('/').next().unwrap_or(path);
    let Some((_, extension)) = name.rsplit_once('.') else {
        return Kind::Text;
    };
    match extension.to_ascii_lowercase().as_str() {
        "html" | "htm" | "xhtml" | "xht" | "shtml" | "svg" => Kind::Html,
        "js" | "mjs" | "cjs" => Kind::Script,
        "json" | "webmanifest" => Kind::Json,
        "txt" | "csv" | "tsv" => Kind::Text,
        _ => Kind::Other,
    }
}

/// Whether an HTML file of this name is XML, where `/>` closes any element.
fn is_xml(path: &str) -> bool {
    path.rsplit_once('.').is_some_and(|(_, extension)| {
        ["svg", "xhtml", "xht"]
            .iter()
            .any(|xml| extension.eq_ignore_ascii_case(xml))
    })
}

/// `mark_unsafe_place` for each mark of `file` that stands where its context does not keep its
/// value in place, the first `most` of them.
fn unsafe_places(file: &MarkedFile<'_>, placed: &[Placed<'_>], most: usize) -> Vec<PackIssue> {
    let kind = kind_of(file.path);
    let spans: Vec<(usize, usize)> = placed.iter().map(|mark| (mark.at, mark.end)).collect();
    let html = (kind == Kind::Html).then(|| html_regions(file.bytes, is_xml(file.path)));
    let mut whole: Option<Vec<Text>> = None;
    let mut scripts: BTreeMap<usize, Vec<Text>> = BTreeMap::new();
    let mut settled = None;
    let mut issues = Vec::new();
    for mark in placed {
        if issues.len() == most {
            break;
        }
        let why = match (mark.context, &html) {
            (MarkContext::Plain, _) => (kind != Kind::Text).then(|| {
                "A `plain` value is written as it is, so a plain mark stands only in a text file \
                 (`.txt`, `.csv`, `.tsv`, or a name without an extension): declare it as `html`, \
                 `script` or `json` in a file of that kind; a value in CSS waits for a `css` \
                 context."
                    .to_owned()
            }),
            (MarkContext::Html, Some(regions)) => {
                html_place(regions, mark, file.bytes, &mut settled)
            }
            (MarkContext::Html, None) => Some(
                "An `html` mark stands only in an HTML file (`.html`, `.htm`, `.xhtml`, `.svg`): \
                 elsewhere its value is not read as HTML."
                    .to_owned(),
            ),
            (MarkContext::Json | MarkContext::Script, Some(regions)) => {
                match region_of(regions, mark) {
                    Some(span) if span.region == Region::Script => {
                        let texts = scripts.entry(span.start).or_insert_with(|| {
                            string_texts(file.bytes, span.start, span.end, &spans)
                        });
                        string_place(texts, mark, file.bytes)
                    }
                    _ => Some(format!(
                        "In an HTML file a `{}` mark stands inside a `<script>` element of no type, \
                         `module`, a JavaScript or a JSON type, within a string: here its value \
                         would be read as HTML or another language.",
                        context_name(mark.context)
                    )),
                }
            }
            (MarkContext::Json | MarkContext::Script, None) => {
                if matches!(kind, Kind::Script | Kind::Json) {
                    let texts = whole.get_or_insert_with(|| {
                        string_texts(file.bytes, 0, file.bytes.len(), &spans)
                    });
                    string_place(texts, mark, file.bytes)
                } else {
                    Some(format!(
                        "A `{}` value is written with the escapes of script and JSON (`\\\"`, \
                         `\\uXXXX`), which only a script (`.js`, `.mjs`, `.cjs`), a JSON file \
                         (`.json`, `.webmanifest`) or an HTML file's `<script>` reads: here they \
                         are no escapes.",
                        context_name(mark.context)
                    ))
                }
            }
        };
        if let Some(why) = why {
            issues.push(at_line(MARK_UNSAFE_PLACE, file.path, mark.line, why));
        }
    }
    issues
}

/// Why a `script` or `json` mark is not in the text of a string or an untagged template, or stands
/// after a backslash that would escape its value's first character.
fn string_place(texts: &[Text], mark: &Placed<'_>, bytes: &[u8]) -> Option<String> {
    let found = texts
        .get(texts.partition_point(|text| text.end < mark.end))
        .filter(|text| text.start <= mark.at);
    let Some(text) = found else {
        return Some(format!(
            "A `{}` mark stands inside the text of a string literal (`\"…\"`, `'…'` or an \
             untagged template's text), never in code, a comment, a regular expression or a \
             template's `${{…}}`: its value is written as string text.",
            context_name(mark.context)
        ));
    };
    if text.tagged {
        return Some(
            "A tagged template's tag reads its text cooked, where `\\u003C` is `<` again, and may \
             take it as trusted markup: put the mark in a string, or in a template without a tag."
                .to_owned(),
        );
    }
    let backslashes = bytes[text.start..mark.at]
        .iter()
        .rev()
        .take_while(|byte| **byte == b'\\')
        .count();
    (backslashes % 2 == 1).then(|| {
        "The `\\` right before the mark would take the escape of the value's first character, and \
         a `\"` in the value would end the string: take the backslash out, or write it as `\\\\`."
            .to_owned()
    })
}

// ---------------------------------------------------------------------------------------------
// Reading script: where its strings are.
// ---------------------------------------------------------------------------------------------

/// The text of a string literal or of a template between its backticks and `${…}`.
struct Text {
    start: usize,
    end: usize,
    /// Of a template with a tag.
    tagged: bool,
}

/// What a `/` after the token before starts: a division after a value, a regular expression
/// otherwise.
#[derive(Clone, Copy, Eq, PartialEq)]
enum After {
    Value,
    Operator,
}

/// An open `{`: a block or an object, or a template's `${`.
enum Brace {
    Block,
    Template { tagged: bool },
}

/// The words after which an expression starts, so a `/` begins a regular expression.
const BEFORE_EXPRESSION: &[&[u8]] = &[
    b"return",
    b"typeof",
    b"instanceof",
    b"in",
    b"of",
    b"new",
    b"delete",
    b"void",
    b"throw",
    b"case",
    b"do",
    b"else",
    b"yield",
    b"await",
];

/// The words whose `(…)` a statement follows, so a `/` after its `)` begins a regular expression.
const BEFORE_CONDITION: &[&[u8]] = &[b"if", b"while", b"for", b"with"];

/// The texts of the strings and templates of `bytes[start..end]` read as script, in order, where each of
/// `marks` (sorted, start and end) that stands in code reads as a value.
fn string_texts(bytes: &[u8], start: usize, end: usize, marks: &[(usize, usize)]) -> Vec<Text> {
    let mut script = Script {
        bytes: &bytes[..end],
        at: start,
        after: After::Operator,
        condition: false,
        braces: Vec::new(),
        parens: Vec::new(),
        texts: Vec::new(),
    };
    script.read(marks);
    script.texts
}

fn is_word(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'$' || byte >= 0x80
}

/// A reader of script that knows strings, templates, comments and regular expressions, and no
/// more of the grammar than it takes to tell a regular expression from a division.
struct Script<'a> {
    bytes: &'a [u8],
    at: usize,
    after: After,
    /// The word just read is `if`, `while`, `for` or `with`.
    condition: bool,
    braces: Vec<Brace>,
    /// For each open `(`: whether it is the condition of `if`, `while`, `for` or `with`.
    parens: Vec<bool>,
    texts: Vec<Text>,
}

impl Script<'_> {
    fn read(&mut self, marks: &[(usize, usize)]) {
        while let Some(&byte) = self.bytes.get(self.at) {
            if let Ok(index) = marks.binary_search_by_key(&self.at, |mark| mark.0) {
                // A mark in code reads as a value.
                self.at = marks[index].1;
                self.value();
                continue;
            }
            match byte {
                b'"' | b'\'' => self.string(byte),
                b'`' => {
                    let tagged = self.after == After::Value;
                    self.at += 1;
                    self.template(tagged);
                }
                b'/' => self.slash(),
                b'{' => {
                    self.braces.push(Brace::Block);
                    self.operator();
                }
                b'}' => {
                    if let Some(Brace::Template { tagged }) = self.braces.pop() {
                        self.at += 1;
                        self.template(tagged);
                    } else {
                        self.operator();
                    }
                }
                b'(' => {
                    self.parens.push(self.condition);
                    self.operator();
                }
                b')' => {
                    let condition = self.parens.pop().unwrap_or(false);
                    self.at += 1;
                    self.value();
                    if condition {
                        self.after = After::Operator;
                    }
                }
                b']' => {
                    self.at += 1;
                    self.value();
                }
                byte if byte.is_ascii_whitespace() => self.at += 1,
                byte if is_word(byte) => self.word(),
                _ => self.operator(),
            }
        }
    }

    /// The token just read ends a value.
    fn value(&mut self) {
        self.after = After::Value;
        self.condition = false;
    }

    /// A one-byte token after which an expression starts.
    fn operator(&mut self) {
        self.at += 1;
        self.after = After::Operator;
        self.condition = false;
    }

    fn text(&mut self, start: usize, end: usize, tagged: bool) {
        self.texts.push(Text {
            start,
            end: end.min(self.bytes.len()),
            tagged,
        });
    }

    /// A string from its opening quote; one without its closing quote ends with its line.
    fn string(&mut self, quote: u8) {
        let start = self.at + 1;
        let mut at = start;
        let (end, next) = loop {
            match self.bytes.get(at) {
                None => break (self.bytes.len(), self.bytes.len()),
                Some(b'\\') => at += 2,
                Some(b'\n' | b'\r') => break (at, at),
                Some(&byte) if byte == quote => break (at, at + 1),
                Some(_) => at += 1,
            }
        };
        self.text(start, end, false);
        self.at = next;
        self.value();
    }

    /// A template's text from after its backtick or a `}`, up to its backtick or a `${`.
    fn template(&mut self, tagged: bool) {
        let start = self.at;
        while let Some(&byte) = self.bytes.get(self.at) {
            match byte {
                b'\\' => self.at += 2,
                b'`' => {
                    self.text(start, self.at, tagged);
                    self.at += 1;
                    self.value();
                    return;
                }
                b'$' if self.bytes.get(self.at + 1) == Some(&b'{') => {
                    self.text(start, self.at, tagged);
                    self.braces.push(Brace::Template { tagged });
                    self.at += 1;
                    self.operator();
                    return;
                }
                _ => self.at += 1,
            }
        }
        self.text(start, self.bytes.len(), tagged);
        self.at = self.bytes.len();
    }

    /// A comment, a regular expression or a division.
    fn slash(&mut self) {
        let len = self.bytes.len();
        match self.bytes.get(self.at + 1) {
            Some(b'/') => {
                self.at = position(&self.bytes[self.at..], b"\n").map_or(len, |end| self.at + end);
            }
            Some(b'*') => {
                self.at = position(&self.bytes[self.at + 2..], b"*/")
                    .map_or(len, |end| self.at + 2 + end + 2);
            }
            _ if self.after == After::Operator => self.regex(),
            _ => self.operator(),
        }
    }

    /// A regular expression from its `/`, its flags included; one without its closing `/` ends
    /// with its line.
    fn regex(&mut self) {
        let mut at = self.at + 1;
        let mut class = false;
        while let Some(&byte) = self.bytes.get(at) {
            match byte {
                b'\\' => at += 1,
                b'\n' | b'\r' => break,
                b'[' => class = true,
                b']' => class = false,
                b'/' if !class => {
                    at += 1;
                    while self.bytes.get(at).is_some_and(|byte| is_word(*byte)) {
                        at += 1;
                    }
                    break;
                }
                _ => {}
            }
            at += 1;
        }
        self.at = at.min(self.bytes.len());
        self.value();
    }

    /// A name, a keyword or a number.
    fn word(&mut self) {
        let start = self.at;
        while self.bytes.get(self.at).is_some_and(|byte| is_word(*byte)) {
            self.at += 1;
        }
        let word = &self.bytes[start..self.at];
        let condition = BEFORE_CONDITION.contains(&word);
        self.after = if condition || BEFORE_EXPRESSION.contains(&word) {
            After::Operator
        } else {
            After::Value
        };
        self.condition = condition;
    }
}

// ---------------------------------------------------------------------------------------------
// Reading HTML: what is not text.
// ---------------------------------------------------------------------------------------------

/// What a part of an HTML file that is not text between tags holds.
#[derive(Clone, Copy, Eq, PartialEq)]
enum Region {
    /// A tag's name, an attribute's name, `<!…>` or `<?…>`.
    Tag,
    Comment,
    Unquoted,
    /// A quoted attribute value that holds text.
    Quoted,
    /// The quoted value of an `on…` or `style` attribute.
    Handler,
    Srcdoc,
    /// The quoted value of a URL attribute.
    Url,
    /// The quoted value of `srcset`: URLs, each with its size, after commas.
    Srcset,
    /// The text of a `<script>` element.
    Script,
    /// The text of `<style>` and the like, of a `<script>` whose type is not script or JSON or
    /// that ends with `/>` in an HTML file, or a CDATA section.
    RawText,
}

struct Span {
    start: usize,
    end: usize,
    region: Region,
}

/// The parts of `bytes` read as HTML (as XML when `xml`) that are no text between tags, in order. A
/// `<` starts a tag when a letter, `/` or `@` follows it, and is text otherwise.
fn html_regions(bytes: &[u8], xml: bool) -> Vec<Span> {
    let mut spans = Vec::new();
    let mut from = 0;
    while let Some(offset) = bytes[from..].iter().position(|byte| *byte == b'<') {
        let start = from + offset;
        let rest = &bytes[start..];
        // A comment, a CDATA section, `<!…>` or `<?…>`: its length, when it ends, and what it is.
        let other = if rest.starts_with(b"<!--") {
            Some((
                position(&rest[4..], b"-->").map(|end| end + 7),
                Region::Comment,
            ))
        } else if rest.starts_with(b"<![CDATA[") {
            Some((position(rest, b"]]>").map(|end| end + 3), Region::RawText))
        } else if rest.starts_with(b"<!") || rest.starts_with(b"<?") {
            Some((position(rest, b">").map(|end| end + 1), Region::Tag))
        } else {
            None
        };
        from = match other {
            Some((length, region)) => {
                let end = length.map_or(bytes.len(), |length| start + length);
                spans.push(Span { start, end, region });
                end
            }
            None if matches!(rest.get(1), Some(b'/' | b'@' | b'a'..=b'z' | b'A'..=b'Z')) => {
                tag(bytes, start, xml, &mut spans)
            }
            None => start + 1,
        };
    }
    spans
}

fn ends_name(byte: u8) -> bool {
    byte.is_ascii_whitespace() || byte == b'/' || byte == b'>'
}

/// A tag from its `<`, and the text of the element it opens where that is not HTML: where the
/// reading goes on.
fn tag(bytes: &[u8], start: usize, xml: bool, spans: &mut Vec<Span>) -> usize {
    let closing = bytes.get(start + 1) == Some(&b'/');
    let name_at = start + 1 + usize::from(closing);
    let mut at = name_at;
    while bytes.get(at).is_some_and(|byte| !ends_name(*byte)) {
        at += 1;
    }
    let name = bytes[name_at..at].to_ascii_lowercase();
    spans.push(Span {
        start,
        end: at,
        region: Region::Tag,
    });
    let mut self_closing = false;
    let mut script_type = None;
    loop {
        while let Some(&byte) = bytes.get(at) {
            if !byte.is_ascii_whitespace() && byte != b'/' {
                break;
            }
            self_closing = byte == b'/';
            at += 1;
        }
        match bytes.get(at) {
            None => return bytes.len(),
            Some(b'>') => break,
            Some(_) => {
                let first = spans.len();
                at = attribute(bytes, at, spans);
                // An attribute with a value pushed its name and its value.
                let read = &spans[first..];
                if read.len() == 2
                    && bytes[read[0].start..read[0].end].eq_ignore_ascii_case(b"type")
                {
                    script_type = Some(&bytes[read[1].start..read[1].end]);
                }
                self_closing = false;
            }
        }
    }
    at += 1;
    if closing || (self_closing && xml) {
        return at;
    }
    let opened = Opened {
        name: &name,
        script_type,
        self_closing,
    };
    raw_text(bytes, at, &opened, spans)
}

/// A tag that opens an element.
struct Opened<'a> {
    /// The element's name in small letters.
    name: &'a [u8],
    /// The value of its `type`.
    script_type: Option<&'a [u8]>,
    /// It ends with `/>` in an HTML file, where that closes an element of an SVG and no other: what
    /// follows may be the element's text or markup.
    self_closing: bool,
}

/// An attribute from its name, and its value: where the reading goes on.
fn attribute(bytes: &[u8], start: usize, spans: &mut Vec<Span>) -> usize {
    // A name has at least one byte, even a `=` or a quote.
    let mut at = start + 1;
    while bytes
        .get(at)
        .is_some_and(|byte| !ends_name(*byte) && *byte != b'=')
    {
        at += 1;
    }
    spans.push(Span {
        start,
        end: at,
        region: Region::Tag,
    });
    let name = bytes[start..at].to_ascii_lowercase();
    let mut next = at;
    while bytes.get(next).is_some_and(u8::is_ascii_whitespace) {
        next += 1;
    }
    if bytes.get(next) != Some(&b'=') {
        return at;
    }
    next += 1;
    while bytes.get(next).is_some_and(u8::is_ascii_whitespace) {
        next += 1;
    }
    if let Some(&quote @ (b'"' | b'\'')) = bytes.get(next) {
        let value = next + 1;
        let end = bytes[value..]
            .iter()
            .position(|byte| *byte == quote)
            .map_or(bytes.len(), |end| value + end);
        spans.push(Span {
            start: value,
            end,
            region: attribute_region(&name),
        });
        (end + 1).min(bytes.len())
    } else {
        let end = bytes[next..]
            .iter()
            .position(|byte| byte.is_ascii_whitespace() || *byte == b'>')
            .map_or(bytes.len(), |end| next + end);
        spans.push(Span {
            start: next,
            end,
            region: Region::Unquoted,
        });
        end
    }
}

/// What the quoted value of the attribute `name` (in small letters) holds.
fn attribute_region(name: &[u8]) -> Region {
    match name {
        b"style" => Region::Handler,
        b"srcdoc" => Region::Srcdoc,
        b"href" | b"src" | b"action" | b"formaction" | b"xlink:href" | b"poster" | b"data"
        | b"cite" | b"background" | b"ping" | b"manifest" | b"codebase" => Region::Url,
        b"srcset" => Region::Srcset,
        _ if name.starts_with(b"on") => Region::Handler,
        _ => Region::Quoted,
    }
}

/// The text of the element `opened` from `start`, when it is not HTML: where the reading goes on.
fn raw_text(bytes: &[u8], start: usize, opened: &Opened<'_>, spans: &mut Vec<Span>) -> usize {
    let region = match opened.name {
        b"script" if !opened.self_closing && runs_script(opened.script_type) => Region::Script,
        b"script" | b"style" | b"xmp" | b"iframe" | b"noembed" | b"noframes" => Region::RawText,
        b"plaintext" => {
            spans.push(Span {
                start,
                end: bytes.len(),
                region: Region::RawText,
            });
            return bytes.len();
        }
        // Text whose tags are not read, and whose entities are.
        b"textarea" | b"title" if !opened.self_closing => {
            return closing_tag(bytes, start, opened.name);
        }
        _ => return start,
    };
    let end = closing_tag(bytes, start, opened.name);
    spans.push(Span { start, end, region });
    end
}

/// Whether a `<script>` of this `type` holds script or JSON: no type or an empty one, `module`, a
/// JavaScript type or a JSON type, in any case. Any other type holds HTML or another language.
fn runs_script(script_type: Option<&[u8]>) -> bool {
    let script_type = script_type
        .unwrap_or_default()
        .trim_ascii()
        .to_ascii_lowercase();
    matches!(
        script_type.as_slice(),
        b"" | b"module"
            | b"text/javascript"
            | b"application/javascript"
            | b"text/ecmascript"
            | b"application/ecmascript"
            | b"application/json"
            | b"application/ld+json"
            | b"importmap"
            | b"speculationrules"
    )
}

/// Where the closing tag of `name` starts, in any case, from `start`.
fn closing_tag(bytes: &[u8], start: usize, name: &[u8]) -> usize {
    let mut from = start;
    while let Some(offset) = position(&bytes[from..], b"</") {
        let at = from + offset;
        if bytes
            .get(at + 2..at + 2 + name.len())
            .is_some_and(|found| found.eq_ignore_ascii_case(name))
        {
            return at;
        }
        from = at + 2;
    }
    bytes.len()
}

/// The part of `regions` a mark stands in; none when it stands in text between tags.
fn region_of<'r>(regions: &'r [Span], mark: &Placed<'_>) -> Option<&'r Span> {
    let index = regions.partition_point(|span| span.end <= mark.at);
    regions.get(index).filter(|span| span.start <= mark.at)
}

/// The last `html` mark found in its place in a URL: where the URL's attribute value starts, and
/// where the mark does. What stands before it in the value is not read again for the marks after
/// it, so a value with very many marks is read once.
type Settled = Option<(usize, usize)>;

/// Why an `html` mark of an HTML file is not in text or a quoted attribute that keeps it.
fn html_place(
    regions: &[Span],
    mark: &Placed<'_>,
    bytes: &[u8],
    settled: &mut Settled,
) -> Option<String> {
    let span = region_of(regions, mark)?;
    if mark.end > span.end {
        return Some(
            "A mark that runs past a tag or a quoted value becomes markup: put it in text, or \
             inside a quoted attribute value."
                .to_owned(),
        );
    }
    let why = match span.region {
        Region::Quoted => return None,
        Region::Url | Region::Srcset => {
            let before = settled.filter(|(value, _)| *value == span.start);
            let from = before.map_or(span.start, |(_, at)| at);
            // In `srcset`, only the candidate after the last `,` counts.
            let comma = (span.region == Region::Srcset)
                .then(|| bytes[from..mark.at].iter().rposition(|byte| *byte == b','))
                .flatten();
            let why = match comma {
                Some(comma) => url_place(&bytes[from + comma + 1..mark.at]),
                // The same URL as the mark before, which stands after its scheme.
                None if before.is_some() => None,
                None => url_place(&bytes[from..mark.at]),
            };
            if why.is_none() {
                *settled = Some((span.start, mark.at));
            }
            return why;
        }
        Region::Tag => {
            "In a tag or an attribute name a value becomes markup: put the mark in text, or in a \
             quoted attribute value."
        }
        Region::Unquoted => {
            "An unquoted attribute value ends at a space or `>` in the value: put the value in \
             quotes."
        }
        Region::Comment => "In a comment the value is not read as text: move the mark.",
        Region::Handler => {
            "An `on…` or `style` attribute holds script or CSS, which reads an HTML-encoded value \
             as code again: move the mark, or read the value from `/.ever/app.json`."
        }
        Region::Srcdoc => {
            "`srcdoc` holds a whole HTML document, so its entities come back as tags: move the \
             mark."
        }
        Region::Script => {
            "Inside `<script>` the text is script: declare the mark with the `script` context, \
             inside a string."
        }
        Region::RawText => {
            "The text of `<style>`, `<xmp>`, `<iframe>`, `<noembed>`, `<noframes>`, \
             `<plaintext>`, a `<script>` or a CDATA section is not HTML text: an `html` value is \
             not safe there."
        }
    };
    Some(why.to_owned())
}

/// Why a mark in a URL attribute, after `before` in its value, could choose the URL's scheme.
fn url_place(before: &[u8]) -> Option<String> {
    let scheme: Vec<u8> = before
        .iter()
        .filter(|byte| !byte.is_ascii_whitespace() && !byte.is_ascii_control())
        .map(u8::to_ascii_lowercase)
        .collect();
    if [&b"javascript:"[..], b"vbscript:", b"data:"]
        .iter()
        .any(|script| scheme.starts_with(script))
    {
        return Some(
            "After a `javascript:`, `vbscript:` or `data:` scheme the value is the script or the \
             document: move the mark."
                .to_owned(),
        );
    }
    if before
        .iter()
        .any(|byte| matches!(byte, b':' | b'/' | b'?' | b'#'))
    {
        return None;
    }
    Some(
        "In a URL attribute a value before any `:`, `/`, `?` or `#` would choose the scheme, and \
         HTML encoding leaves `javascript:` as it is: start the value with the URL's scheme or \
         path, as in `https://@@EVER:HOST@@/`."
            .to_owned(),
    )
}

#[cfg(test)]
mod tests;
