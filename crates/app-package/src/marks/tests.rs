#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    reason = "a failed unwrap is the test failing"
)]

use std::{collections::BTreeMap, fmt::Write as _};

use base64::Engine as _;
use sha2::{Digest, Sha256, Sha384, Sha512};

use super::{
    ISSUES_LIMIT, MARK_IN_HASHED_FILE, MARK_LEFT, MARK_UNDECLARED, MARK_UNSAFE_PLACE,
    MARK_VALUE_UNSAFE, MarkedFile, VALUE_LIMIT, check_marks, encode, fill,
};
use crate::MarkContext::{self, Html, Json, Plain, Script};
use crate::{PACKAGE_TOO_LARGE, PackIssue, PackageMark};

fn mark(name: &str, file: &str, context: MarkContext) -> PackageMark {
    PackageMark {
        name: name.to_owned(),
        file: file.to_owned(),
        context,
    }
}

fn file<'a>(path: &'a str, text: &'a str) -> MarkedFile<'a> {
    MarkedFile {
        path,
        bytes: text.as_bytes(),
    }
}

/// Each issue as its code, its file and its line, sorted.
fn found(issues: &[PackIssue]) -> Vec<(&'static str, String, Option<usize>)> {
    let mut found: Vec<_> = issues
        .iter()
        .map(|issue| (issue.code, issue.path.clone(), issue.line))
        .collect();
    found.sort();
    found
}

fn values(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
    pairs
        .iter()
        .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
        .collect()
}

/// Decision 40: a mark declared for its file, where its context makes its value safe, passes the
/// build; the same name may stand in two files with a context each.
#[test]
fn declared_marks_in_their_places_pass_the_build() {
    let script = "export const api = \"@@EVER:API@@\";\nconst site = `https://@@EVER:HOST@@/x`;\n\
                  const name = 'Shop: @@EVER:NAME@@!';\n";
    let json = "{\"name\": \"@@EVER:NAME@@\", \"site\": \"https://@@EVER:HOST@@\"}\n";
    let html = "<!doctype html>\n<title>@@EVER:NAME@@</title>\n\
                <a href=\"https://@@EVER:HOST@@/\" title='@@EVER:NAME@@'>@@EVER:NAME@@</a>\n\
                <script>window.api = \"@@EVER:API@@\";</script>\n";
    let text = "Sitemap: https://@@EVER:HOST@@/sitemap.xml\n";
    let files = [
        file("worker/index.js", script),
        file("assets/app.json", json),
        file("assets/index.html", html),
        file("assets/robots.txt", text),
    ];
    let marks = [
        mark("API", "worker/index.js", Script),
        mark("HOST", "worker/index.js", Script),
        mark("NAME", "worker/index.js", Script),
        mark("HOST", "assets/app.json", Json),
        mark("NAME", "assets/app.json", Json),
        mark("API", "assets/index.html", Script),
        mark("HOST", "assets/index.html", Html),
        mark("NAME", "assets/index.html", Html),
        mark("HOST", "assets/robots.txt", Plain),
    ];
    assert_eq!(found(&check_marks(&files, &marks)), []);
}

/// Decision 40: a mark not declared for its file, a `@@EVER:` that is no mark, and any mark in a
/// migration (never filled) stop the build, each at its line.
#[test]
fn an_undeclared_mark_fails_the_build_at_its_line() {
    let script = "const a = \"@@EVER:API@@\";\nconst b = \"@@EVER:OTHER@@\";\n\
                  const c = \"@@EVER:lower@@\";\nconst d = \"@@EVER:@@\";\nconst e = \"@@EVER:API\";\n";
    let sql = "-- @@EVER:API@@\nCREATE TABLE a (id int);\n";
    let files = [
        file("worker/index.js", script),
        file("assets/other.js", "const a = \"@@EVER:API@@\";\n"),
        file("migrations/db/0001_init.sql", sql),
    ];
    let marks = [mark("API", "worker/index.js", MarkContext::Script)];
    let at = |path: &str, line: usize| (MARK_UNDECLARED, path.to_owned(), Some(line));
    assert_eq!(
        found(&check_marks(&files, &marks)),
        [
            at("assets/other.js", 1),
            at("migrations/db/0001_init.sql", 1),
            at("worker/index.js", 2),
            at("worker/index.js", 3),
            at("worker/index.js", 4),
            at("worker/index.js", 5),
        ]
    );
}

/// What the build finds in one file `text` at `path` with the mark `X` declared for it in `context`.
fn placed(
    path: &str,
    text: &str,
    context: MarkContext,
) -> Vec<(&'static str, String, Option<usize>)> {
    found(&check_marks(
        &[file(path, text)],
        &[mark("X", path, context)],
    ))
}

/// Where a mark is not safe for its context: the file, its text, the mark's context and the line.
const UNSAFE_PLACES: &[(&str, &str, MarkContext, usize)] = &[
    // Script: in code, a comment, a template's expression or a regular expression.
    (
        "worker/a.js",
        "let a = 1;\nconst x = @@EVER:X@@;\n",
        Script,
        2,
    ),
    ("worker/a.js", "f(@@EVER:X@@);\n", Script, 1),
    (
        "worker/a.js",
        "const x = \"a\" + @@EVER:X@@ + \"b\";\n",
        Script,
        1,
    ),
    (
        "worker/a.js",
        "const x = 'a' ? @@EVER:X@@ : 'b';\n",
        Script,
        1,
    ),
    ("worker/a.js", "// see \"@@EVER:X@@\"\n", Script, 1),
    ("worker/a.js", "/* \"@@EVER:X@@\" */\n", Script, 1),
    ("worker/a.js", "const x = `a ${@@EVER:X@@} b`;\n", Script, 1),
    (
        "worker/a.js",
        "const x = `a ${f(\"b\")} @@EVER:X@@`.length ? @@EVER:X@@ : 0;\n",
        Script,
        1,
    ),
    ("worker/a.js", "const r = /\"@@EVER:X@@\"/;\n", Script, 1),
    (
        "worker/a.js",
        "const s = \"open\n@@EVER:X@@\";\n",
        Script,
        2,
    ),
    // Script: a tagged template's text, which its tag reads cooked (`\u003C` is `<` again).
    (
        "worker/a.js",
        "const p = html`<p>@@EVER:X@@</p>`;\n",
        Script,
        1,
    ),
    (
        "worker/a.js",
        "const q = sql`select '@@EVER:X@@'`;\n",
        Script,
        1,
    ),
    (
        "worker/a.js",
        "const c = css `color: @@EVER:X@@`;\n",
        Script,
        1,
    ),
    (
        "worker/a.js",
        "const r = String.raw`@@EVER:X@@`;\n",
        Script,
        1,
    ),
    ("worker/a.js", "const s = a.b`@@EVER:X@@`;\n", Script, 1),
    ("worker/a.js", "const t = f()`@@EVER:X@@`;\n", Script, 1),
    ("worker/a.js", "const u = a[0]`@@EVER:X@@`;\n", Script, 1),
    (
        "worker/a.js",
        "const v = `a ${html`<b>@@EVER:X@@</b>`}`;\n",
        Script,
        1,
    ),
    (
        "assets/a.html",
        "<script>render(html`<b>@@EVER:X@@</b>`)</script>\n",
        Script,
        1,
    ),
    // Script: a `/` after the `)` of `if (…)` and the like, or after `}`, starts a regular
    // expression; read as a division, the quote in it would open a string around the mark.
    (
        "worker/a.js",
        "if (a) /\"/.test(s) ? f(@@EVER:X@@) : 0; //\"\n",
        Script,
        1,
    ),
    (
        "worker/a.js",
        "while (a) /\"/.test(s) ? f(@@EVER:X@@) : 0; //\"\n",
        Script,
        1,
    ),
    (
        "worker/a.js",
        "function f() {}\n/\"/.test(s) ? g(@@EVER:X@@) : 0; //\"\n",
        Script,
        2,
    ),
    // Script and JSON: after a backslash that escapes, which would take the escape of the value's
    // first character and let its `"` end the string.
    ("worker/a.js", "const x = \"\\@@EVER:X@@\";\n", Script, 1),
    ("worker/a.js", "const x = `\\@@EVER:X@@`;\n", Script, 1),
    ("assets/a.json", "{\"a\": \"b\\\\\\@@EVER:X@@\"}\n", Json, 1),
    (
        "assets/a.html",
        "<script>var a = '\\@@EVER:X@@';</script>\n",
        Script,
        1,
    ),
    // A `<script>` whose type holds HTML or another language, in any case, quoted or not.
    (
        "assets/a.html",
        "<script type=\"text/x-template\"><p title=\"@@EVER:X@@\">a</p></script>\n",
        Script,
        1,
    ),
    (
        "assets/a.html",
        "<script TYPE='TEXT/BABEL'>const x = \"@@EVER:X@@\";</script>\n",
        Script,
        1,
    ),
    (
        "assets/a.html",
        "<script type=text/html>\"@@EVER:X@@\"</script>\n",
        Json,
        1,
    ),
    // Script or JSON outside a script, a JSON file and an HTML file's `<script>`: there `\"` and
    // `\uXXXX` are no escapes.
    ("assets/a.xml", "<a title=\"@@EVER:X@@\"/>\n", Script, 1),
    (
        "assets/a.css",
        "a::after { content: \"@@EVER:X@@\" }\n",
        Json,
        1,
    ),
    ("assets/a.txt", "\"@@EVER:X@@\"\n", Script, 1),
    // JSON: a value or a key that is no string.
    ("assets/a.json", "{\"a\": @@EVER:X@@}\n", Json, 1),
    ("assets/a.json", "{\n  @@EVER:X@@: 1\n}\n", Json, 2),
    // Script or JSON in an HTML file: outside a `<script>`, or in code inside one.
    ("assets/a.html", "<p>@@EVER:X@@</p>\n", Script, 1),
    ("assets/a.html", "<p title=\"@@EVER:X@@\">a</p>\n", Json, 1),
    (
        "assets/a.html",
        "<script>\nlet x = @@EVER:X@@;\n</script>\n",
        Script,
        2,
    ),
    // HTML: a tag or attribute name, an unquoted value, a comment, an event handler or a
    // style, an element whose text is not HTML, or a file that is not HTML.
    ("assets/a.html", "<div class=@@EVER:X@@>a</div>\n", Html, 1),
    ("assets/a.html", "<@@EVER:X@@>a</div>\n", Html, 1),
    ("assets/a.html", "<div @@EVER:X@@=\"1\">a</div>\n", Html, 1),
    (
        "assets/a.html",
        "<div title=\"a\" @@EVER:X@@>a</div>\n",
        Html,
        1,
    ),
    ("assets/a.html", "<!-- @@EVER:X@@ -->\n", Html, 1),
    (
        "assets/a.html",
        "<a onclick=\"go('@@EVER:X@@')\">a</a>\n",
        Html,
        1,
    ),
    (
        "assets/a.html",
        "<p STYLE=\"color: @@EVER:X@@\">a</p>\n",
        Html,
        1,
    ),
    (
        "assets/a.html",
        "<body ONLOAD=\"f('@@EVER:X@@')\">\n",
        Html,
        1,
    ),
    (
        "assets/a.html",
        "<p onmouseover=\"@@EVER:X@@\">a</p>\n",
        Html,
        1,
    ),
    // HTML: a URL attribute whose value the mark starts (or a value before any `:`, `/`, `?` or
    // `#`), where the value would choose the scheme; a value after a script scheme; `srcdoc`.
    ("assets/a.html", "<a href=\"@@EVER:X@@\">a</a>\n", Html, 1),
    (
        "assets/a.html",
        "<a HREF=\"@@EVER:X@@/path\">a</a>\n",
        Html,
        1,
    ),
    ("assets/a.html", "<img src='@@EVER:X@@'>\n", Html, 1),
    (
        "assets/a.html",
        "<form action=\"@@EVER:X@@\"></form>\n",
        Html,
        1,
    ),
    (
        "assets/a.html",
        "<button formaction=\"x@@EVER:X@@\">a</button>\n",
        Html,
        1,
    ),
    (
        "assets/a.html",
        "<video poster=\"@@EVER:X@@.png\"></video>\n",
        Html,
        1,
    ),
    (
        "assets/a.html",
        "<object data=\"@@EVER:X@@\"></object>\n",
        Html,
        1,
    ),
    (
        "assets/a.html",
        "<img srcset=\"a.png 1x, @@EVER:X@@ 2x\">\n",
        Html,
        1,
    ),
    (
        "assets/a.html",
        "<img srcset=\"/a.png 1x, @@EVER:X@@ 2x\">\n",
        Html,
        1,
    ),
    (
        "assets/a.html",
        "<img srcset=\"/@@EVER:X@@ 1x, @@EVER:X@@ 2x\">\n",
        Html,
        1,
    ),
    (
        "assets/a.svg",
        "<svg><use xlink:href=\"@@EVER:X@@\"/></svg>\n",
        Html,
        1,
    ),
    (
        "assets/a.html",
        "<a href=\" JavaScript:@@EVER:X@@\">a</a>\n",
        Html,
        1,
    ),
    (
        "assets/a.html",
        "<a href=\"data:text/html,@@EVER:X@@\">a</a>\n",
        Html,
        1,
    ),
    (
        "assets/a.html",
        "<iframe srcdoc=\"<p>@@EVER:X@@</p>\"></iframe>\n",
        Html,
        1,
    ),
    (
        "assets/a.html",
        "<iframe SRCDOC='https://@@EVER:X@@/'></iframe>\n",
        Html,
        1,
    ),
    (
        "assets/a.html",
        "<script>var a = \"@@EVER:X@@\";</script>\n",
        Html,
        1,
    ),
    (
        "assets/a.html",
        "<STYLE>p::after { content: \"@@EVER:X@@\" }</STYLE>\n",
        Html,
        1,
    ),
    // HTML does not close an element with `/>`, so what follows `<script/>` or `<style/>` is still
    // its text; inside an SVG it does, so it may be markup too, and no context is safe.
    (
        "assets/a.html",
        "<script src=\"/a.js\"/>var a = \"@@EVER:X@@\";</script>\n",
        Html,
        1,
    ),
    (
        "assets/a.html",
        "<svg><script href=\"/a.js\"/></svg><p title=\"@@EVER:X@@\">a</p>\n",
        Script,
        1,
    ),
    ("assets/a.html", "<style/>@@EVER:X@@</style>\n", Html, 1),
    (
        "assets/a.html",
        "<svg><title/><a href=\"@@EVER:X@@\">a</a></svg>\n",
        Html,
        1,
    ),
    ("worker/a.js", "const t = \"<p>@@EVER:X@@</p>\";\n", Html, 1),
    // Plain: never encoded, so never in HTML, script, JSON, CSS or XML, in any case of the name.
    ("assets/a.html", "<p>@@EVER:X@@</p>\n", Plain, 1),
    ("assets/A.HTML", "<p>@@EVER:X@@</p>\n", Plain, 1),
    ("worker/a.js", "const a = \"@@EVER:X@@\";\n", Plain, 1),
    ("worker/a.MJS", "const a = \"@@EVER:X@@\";\n", Plain, 1),
    ("assets/a.json", "{\"a\": \"@@EVER:X@@\"}\n", Plain, 1),
    (
        "assets/a.css",
        "body { background: url(\"https://@@EVER:X@@/a.png\") }\n",
        Plain,
        1,
    ),
    ("assets/a.xml", "<a>@@EVER:X@@</a>\n", Plain, 1),
    ("assets/a.XSLT", "<x>@@EVER:X@@</x>\n", Plain, 1),
    // Plain only in a text file: not in XHTML, server-side includes, Markdown or a feed.
    ("assets/a.xht", "<p>@@EVER:X@@</p>\n", Plain, 1),
    ("assets/a.shtml", "<p>@@EVER:X@@</p>\n", Plain, 1),
    ("assets/a.md", "# @@EVER:X@@\n", Plain, 1),
    ("assets/feed.rss", "<title>@@EVER:X@@</title>\n", Plain, 1),
];

/// The control: marks inside their quoted places.
const SAFE_PLACES: &[(&str, &str, MarkContext)] = &[
    ("worker/a.js", "const x = \"@@EVER:X@@\";\n", Script),
    (
        "worker/a.js",
        "const x = \"a\" + \"@@EVER:X@@\" + \"b\";\n",
        Script,
    ),
    (
        "worker/a.js",
        "const x = `a ${f(\"b\")} @@EVER:X@@`;\n",
        Script,
    ),
    ("worker/a.js", "const x = 'it\\'s @@EVER:X@@';\n", Script),
    // A backslash that is itself escaped.
    ("worker/a.js", "const x = \"\\\\@@EVER:X@@\";\n", Script),
    (
        "worker/a.js",
        "const r = /a\"/; const x = \"@@EVER:X@@\";\n",
        Script,
    ),
    (
        "worker/a.js",
        "const x = a / 2 / 'b'; const y = '@@EVER:X@@';\n",
        Script,
    ),
    (
        "worker/a.js",
        "return /'/.test(a) ? \"@@EVER:X@@\" : \"\";\n",
        Script,
    ),
    (
        "worker/a.js",
        "/* it's */ // isn't\nconst x = \"@@EVER:X@@\";\n",
        Script,
    ),
    ("assets/a.json", "{\"a\": \"@@EVER:X@@\"}\n", Json),
    (
        "assets/a.html",
        "<script type=\"application/json\">{\"a\": \"@@EVER:X@@\"}</script>\n",
        Json,
    ),
    (
        "assets/a.html",
        "<p title=\"don't\">it's @@EVER:X@@</p>\n",
        Html,
    ),
    ("assets/a.html", "<textarea>@@EVER:X@@</textarea>\n", Html),
    ("assets/a.html", "<p data-x='@@EVER:X@@'>a < b</p>\n", Html),
    ("assets/a.txt", "@@EVER:X@@\n", Plain),
    ("assets/robots.txt", "Host: @@EVER:X@@\n", Plain),
    ("assets/CNAME", "@@EVER:X@@\n", Plain),
    ("assets/a.CSV", "a,@@EVER:X@@\n", Plain),
    ("assets/a.tsv", "a\t@@EVER:X@@\n", Plain),
    ("assets/B.HTM", "<p>@@EVER:X@@</p>\n", Html),
    ("assets/a.xht", "<p>@@EVER:X@@</p>\n", Html),
    ("assets/a.shtml", "<p>@@EVER:X@@</p>\n", Html),
    // A `<script>` with no type, `module`, a JavaScript or a JSON type, in any case.
    (
        "assets/a.html",
        "<script type=\"module\">const x = \"@@EVER:X@@\";</script>\n",
        Script,
    ),
    (
        "assets/a.html",
        "<script type=\"\">const x = \"@@EVER:X@@\";</script>\n",
        Script,
    ),
    (
        "assets/a.html",
        "<script type=\" Text/JavaScript \">const x = '@@EVER:X@@';</script>\n",
        Script,
    ),
    (
        "assets/a.html",
        "<script type=\"application/ld+json\">{\"name\": \"@@EVER:X@@\"}</script>\n",
        Json,
    ),
    (
        "assets/a.html",
        "<script type=importmap>{\"imports\": {\"a\": \"/@@EVER:X@@/a.js\"}}</script>\n",
        Json,
    ),
    ("assets/a.webmanifest", "{\"name\": \"@@EVER:X@@\"}\n", Json),
    // In `srcset`, the candidate after the last `,` counts.
    (
        "assets/a.html",
        "<img srcset=\"a.png 1x, https://@@EVER:X@@/b.png 2x\">\n",
        Html,
    ),
    // Untagged templates: after `=`, `(`, `,` and `return`.
    ("worker/a.js", "const x = `@@EVER:X@@`;\n", Script),
    ("worker/a.js", "f(`@@EVER:X@@`, `b`);\n", Script),
    ("worker/a.js", "f(a, `@@EVER:X@@`);\n", Script),
    (
        "worker/a.js",
        "function f() { return `@@EVER:X@@`; }\n",
        Script,
    ),
    // A `/` after the `)` of an expression divides.
    (
        "worker/a.js",
        "const q = (a) / 2 / (b); const x = \"@@EVER:X@@\";\n",
        Script,
    ),
    // URL attributes after a `:`, `/`, `?` or `#`, and attributes that hold no URL.
    (
        "assets/a.html",
        "<a href=\"https://@@EVER:X@@/\">a</a>\n",
        Html,
    ),
    ("assets/a.html", "<a href=\"/@@EVER:X@@\">a</a>\n", Html),
    ("assets/a.html", "<a href=\"./@@EVER:X@@\">a</a>\n", Html),
    ("assets/a.html", "<a href=\"#@@EVER:X@@\">a</a>\n", Html),
    ("assets/a.html", "<a href=\"?q=@@EVER:X@@\">a</a>\n", Html),
    (
        "assets/a.html",
        "<img alt=\"@@EVER:X@@\" src=\"/a.png\">\n",
        Html,
    ),
    ("assets/a.html", "<a data-href=\"@@EVER:X@@\">a</a>\n", Html),
    // XML closes an element with `/>`.
    (
        "assets/a.svg",
        "<svg><style/><text>@@EVER:X@@</text></svg>\n",
        Html,
    ),
    (
        "assets/a.xhtml",
        "<script src=\"/a.js\"/><p>@@EVER:X@@</p>\n",
        Html,
    ),
    // Every mark of one URL after its scheme, and of one candidate of `srcset`.
    (
        "assets/a.html",
        "<a href=\"https://@@EVER:X@@/@@EVER:X@@?a=@@EVER:X@@\">a</a>\n",
        Html,
    ),
    (
        "assets/a.html",
        "<img srcset=\"/@@EVER:X@@/@@EVER:X@@ 1x, /@@EVER:X@@ 2x\">\n",
        Html,
    ),
];

/// Escaping alone cannot make a value safe where its mark
/// stands outside a quoted place. A script or JSON mark stands only inside the text of a string or
/// an untagged template of a script, a JSON file or an HTML file's `<script>` of a script or JSON
/// type; an HTML one only in text or a quoted attribute of an HTML file (in a URL attribute only
/// after the scheme); a plain one only in a text file; anywhere else the build stops at the mark's
/// line (`mark_unsafe_place`).
#[test]
fn a_mark_where_its_context_is_not_safe_fails_the_build_at_its_line() {
    for (path, text, context, line) in UNSAFE_PLACES {
        let got = placed(path, text, *context);
        assert!(
            got.contains(&(MARK_UNSAFE_PLACE, (*path).to_owned(), Some(*line))),
            "{context:?} in {text:?}: {got:?}"
        );
        assert!(
            got.iter().all(|(code, _, _)| *code == MARK_UNSAFE_PLACE),
            "{context:?} in {text:?}: {got:?}"
        );
    }

    // The control: the same files with each mark inside its quoted place.
    for (path, text, context) in SAFE_PLACES {
        assert_eq!(placed(path, text, *context), [], "{context:?} in {text:?}");
    }
}

/// The hash of `bytes` as hex and as base64url, and its integrity values of `sha256`, `sha384`
/// and `sha512`.
fn hashes(bytes: &[u8]) -> (String, String, [String; 3]) {
    let sha = Sha256::digest(bytes);
    let url = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(sha);
    let standard = base64::engine::general_purpose::STANDARD;
    let integrity = [
        format!("sha256-{}", standard.encode(sha)),
        format!("sha384-{}", standard.encode(Sha384::digest(bytes))),
        format!("sha512-{}", standard.encode(Sha512::digest(bytes))),
    ];
    (hex::encode(sha), url, integrity)
}

/// A-H68-21 and S6 §2.3: a mark may not stand in a file whose name or integrity value carries
/// its hash, which filling would make wrong; a file that carries none passes.
#[test]
fn a_mark_in_a_hashed_file_fails_the_build() {
    let text = "export const api = \"@@EVER:API@@\";\n";
    let (hex, url, integrity) = hashes(text.as_bytes());
    let named = format!("assets/app.{}.js", &hex[..8]);
    let upper = format!("assets/app-{}.js", hex[..10].to_ascii_uppercase());
    let url_named = format!("assets/chunk-{}.js", &url[..8]);
    let [sha256, sha384, sha512] = &integrity;
    let link = format!("<link rel=\"modulepreload\" href=\"/main.js\" integrity=\"{sha256}\">\n");
    let page = format!("<script src=\"/main.js\" integrity=\"{sha384}\"></script>\n");
    let manifest = format!("{{\"integrity\": {{\"/main.js\": \"{sha512}\"}}}}\n");
    let cases: [(&str, &str, &str); 6] = [
        (&named, text, ""),
        (&upper, text, ""),
        (&url_named, text, ""),
        ("assets/main.js", text, &link),
        ("assets/main.js", text, &page),
        ("assets/main.js", text, &manifest),
    ];
    for (path, text, page) in cases {
        let files = [file(path, text), file("assets/index.html", page)];
        let marks = [mark("API", path, MarkContext::Script)];
        let got = found(&check_marks(&files, &marks));
        assert!(
            got.iter()
                .any(|(code, at, _)| *code == MARK_IN_HASHED_FILE && at == path),
            "{path}: {got:?}"
        );
    }
    // The control: a name without its hash, and an integrity value of other bytes.
    let [_, other, _] = hashes(b"other").2;
    let page = format!("<script src=\"/main.js\" integrity=\"{other}\"></script>\n");
    for path in ["assets/app.js", "assets/app.0123abcd.js"] {
        let files = [file(path, text), file("assets/index.html", &page)];
        let marks = [mark("API", path, MarkContext::Script)];
        assert_eq!(found(&check_marks(&files, &marks)), [], "{path}");
    }
}

/// S6 §2.3: each value is written for its context; a value its context cannot hold is refused.
#[test]
fn values_are_encoded_for_their_context() {
    let cases: &[(MarkContext, &str, &str)] = &[
        (
            Script,
            "</script><script>alert(1)</script>",
            "\\u003C\\u002Fscript\\u003E\\u003Cscript\\u003Ealert(1)\\u003C\\u002Fscript\\u003E",
        ),
        (
            Script,
            "a\"b'c`d${e}\\",
            "a\\\"b\\u0027c\\u0060d\\u0024{e}\\\\",
        ),
        (
            Json,
            "é😀\n\t\u{2028}\u{2029}",
            "\\u00E9\\uD83D\\uDE00\\u000A\\u0009\\u2028\\u2029",
        ),
        (Json, "a & b", "a \\u0026 b"),
        (
            Html,
            "<b>\"Tom\" & 'Jerry' é",
            "&lt;b&gt;&quot;Tom&quot; &amp; &#39;Jerry&#39; &#xE9;",
        ),
        (Html, "a\tb\nc", "a\tb\nc"),
        (
            Plain,
            "https://shop.example.com/a?b=1&c=2",
            "https://shop.example.com/a?b=1&c=2",
        ),
        (Plain, "", ""),
    ];
    for (context, value, written) in cases {
        assert_eq!(
            encode(*context, value).as_deref(),
            Ok(*written),
            "{context:?} {value:?}"
        );
    }
    let longest = "a".repeat(VALUE_LIMIT);
    for context in [Html, Json, Plain, Script] {
        assert!(encode(context, &longest).is_ok(), "{context:?}");
        for refused in [
            format!("{longest}a"),
            "@@EVER:X@@".to_owned(),
            "a\u{7}b".to_owned(),
            "a\rb".to_owned(),
            "a\u{0}b".to_owned(),
            "a\u{85}b".to_owned(),
        ] {
            assert!(
                encode(context, &refused).is_err(),
                "{context:?} {refused:?}"
            );
        }
    }
    for refused in ["é", "a\tb", "a\nb", "\u{7f}"] {
        assert!(encode(Plain, refused).is_err(), "{refused:?}");
    }
}

/// A-H68-21 at its core: one package's files filled for two installations, each with its own
/// values, without a build. The files a mark stood in change, the rest do not, and the digest of
/// the filled files differs between the two and is the same for the same values.
#[test]
fn one_package_fills_for_two_installations() {
    let script = "export const host = \"@@EVER:HOST@@\";\nexport const name = '@@EVER:NAME@@';\n";
    let html = "<title>@@EVER:NAME@@</title>\n<a href=\"https://@@EVER:HOST@@/\">go</a>\n";
    let files = [
        file("worker/index.js", script),
        file("assets/index.html", html),
        file("assets/style.css", "body {}\n"),
    ];
    let marks = [
        mark("HOST", "assets/index.html", Html),
        mark("HOST", "worker/index.js", Script),
        mark("NAME", "assets/index.html", Html),
        mark("NAME", "worker/index.js", Script),
    ];
    let first = fill(
        &files,
        &marks,
        &values(&[("HOST", "a.example.com"), ("NAME", "Shop A")]),
    )
    .unwrap();
    let second = fill(
        &files,
        &marks,
        &values(&[("HOST", "b.example.com"), ("NAME", "Bob's <Shop>")]),
    )
    .unwrap();
    let text =
        |filled: &super::Filled, path: &str| String::from_utf8(filled.files[path].clone()).unwrap();
    assert_eq!(
        text(&first, "worker/index.js"),
        "export const host = \"a.example.com\";\nexport const name = 'Shop A';\n"
    );
    assert_eq!(
        text(&second, "worker/index.js"),
        "export const host = \"b.example.com\";\nexport const name = 'Bob\\u0027s \\u003CShop\\u003E';\n"
    );
    assert_eq!(
        text(&second, "assets/index.html"),
        "<title>Bob&#39;s &lt;Shop&gt;</title>\n<a href=\"https://b.example.com/\">go</a>\n"
    );
    assert_eq!(
        first.files.keys().collect::<Vec<_>>(),
        ["assets/index.html", "worker/index.js"],
        "only the files a mark stood in"
    );
    assert!(first.digest.starts_with("sha256:") && first.digest.len() == 71);
    assert_ne!(first.digest, second.digest);
    let again = fill(
        &files,
        &marks,
        &values(&[("HOST", "a.example.com"), ("NAME", "Shop A")]),
    )
    .unwrap();
    assert_eq!(again, first);

    // The digest is of every worker and static file after filling, by place.
    let mut lines = String::new();
    for (place, bytes) in [
        (
            "assets/index.html",
            first.files["assets/index.html"].as_slice(),
        ),
        ("assets/style.css", b"body {}\n".as_slice()),
        ("worker/index.js", first.files["worker/index.js"].as_slice()),
    ] {
        writeln!(
            lines,
            "{place} sha256:{}",
            hex::encode(Sha256::digest(bytes))
        )
        .unwrap();
    }
    assert_eq!(
        first.digest,
        format!("sha256:{}", hex::encode(Sha256::digest(lines.as_bytes())))
    );
}

/// Decision 40 at installation: the build's checks again (the installer trusts no package), a
/// value its context cannot hold, and a mark without a value, each at the mark's file and line.
#[test]
fn an_installation_refuses_what_it_cannot_fill() {
    let script = "const a = \"@@EVER:A@@\";\nconst b = \"@@EVER:B@@\";\nconst c = @@EVER:C@@;\n";
    let files = [
        file("worker/index.js", script),
        file("assets/robots.txt", "@@EVER:A@@\n@@EVER:D@@\n"),
    ];
    let marks = [
        mark("A", "assets/robots.txt", Plain),
        mark("A", "worker/index.js", Script),
        mark("B", "worker/index.js", Script),
        mark("C", "worker/index.js", Script),
    ];
    let refused = fill(&files, &marks, &values(&[("A", "é"), ("C", "1")])).unwrap_err();
    assert_eq!(
        found(&refused),
        [
            (MARK_LEFT, "worker/index.js".to_owned(), Some(2)),
            (MARK_UNDECLARED, "assets/robots.txt".to_owned(), Some(2)),
            (MARK_UNSAFE_PLACE, "worker/index.js".to_owned(), Some(3)),
            (MARK_VALUE_UNSAFE, "assets/robots.txt".to_owned(), Some(1)),
        ]
    );
}

/// A small generator with a seed, so a failing case comes back the same.
struct Seeded(u64);

impl Seeded {
    fn step(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    fn below(&mut self, n: usize) -> usize {
        usize::try_from(self.step() % u64::try_from(n).unwrap()).unwrap()
    }

    fn pick<'a>(&mut self, items: &[&'a str]) -> &'a str {
        items[self.below(items.len())]
    }

    fn text(&mut self, pieces: &[&str], most: usize) -> String {
        (0..self.below(most + 1))
            .map(|_| self.pick(pieces))
            .collect()
    }
}

/// Pieces of a value that every encoding context but `plain` takes: what ends or leaves a string,
/// a tag or an attribute, line breaks, and characters outside ASCII.
const PIECES: &[&str] = &[
    "a",
    "Z",
    "0",
    " ",
    "\"",
    "'",
    "`",
    "$",
    "{",
    "}",
    "<",
    ">",
    "&",
    "/",
    "\\",
    "\t",
    "\n",
    "é",
    "\u{2028}",
    "\u{2029}",
    "😀",
    ";",
    "=",
    "-",
    "</script>",
    "<!--",
    "]]>",
    "${",
    "@",
    "@@",
    "EVER",
    "&amp;",
    "\\u0022",
];

/// Literal text around a mark that needs no escape in a string or an attribute.
const LITERAL: &[&str] = &["a", "B", "7", " ", ".", ":", "/", "-", "_", "?", "=", "#"];

/// `text` with HTML's entities of [`encode`] read back.
fn html_decoded(text: &str) -> String {
    let mut out = String::new();
    let mut rest = text;
    while let Some(at) = rest.find('&') {
        out.push_str(&rest[..at]);
        let tail = &rest[at..];
        let end = tail.find(';').expect("an entity ends");
        out.push(match &tail[1..end] {
            "amp" => '&',
            "lt" => '<',
            "gt" => '>',
            "quot" => '"',
            "#39" => '\'',
            other => {
                let code = other.strip_prefix("#x").expect("a hexadecimal entity");
                char::from_u32(u32::from_str_radix(code, 16).unwrap()).unwrap()
            }
        });
        rest = &tail[end + 1..];
    }
    out.push_str(rest);
    out
}

/// T20's fuzz, encoding: any value written for `json` or `script` is ASCII, reads back with a
/// JSON reader as itself, and holds nothing that ends a string of any quote, a `<script>` or a
/// line; written for `html` it is ASCII, reads back as itself and holds nothing that ends a text
/// or a quoted attribute.
#[test]
fn every_encoded_value_reads_back_and_stays_in_its_place() {
    let mut seeded = Seeded(0x7420_6d61_726b_7301);
    for _ in 0..4000 {
        let value = seeded.text(PIECES, 16);
        for context in [MarkContext::Json, MarkContext::Script] {
            let written = encode(context, &value).unwrap();
            assert!(written.is_ascii(), "{value:?}: {written:?}");
            let read: String = serde_json::from_str(&format!("\"{written}\"")).unwrap();
            assert_eq!(read, value);
            assert!(
                !written.contains(['\'', '`', '$', '<', '>', '&', '/', '\n', '\r', '\t']),
                "{value:?}: {written:?}"
            );
            // Every quote is escaped: a backslash before it, itself not escaped.
            for (at, _) in written.match_indices('"') {
                let slashes = written[..at]
                    .chars()
                    .rev()
                    .take_while(|c| *c == '\\')
                    .count();
                assert_eq!(slashes % 2, 1, "{value:?}: {written:?}");
            }
        }
        let written = encode(MarkContext::Html, &value).unwrap();
        assert!(written.is_ascii(), "{value:?}: {written:?}");
        assert!(
            !written.contains(['<', '>', '"', '\'']),
            "{value:?}: {written:?}"
        );
        assert_eq!(html_decoded(&written), value);
    }
}

/// `files` filled with `values`; `None` when a value and the text beside it make a `@@EVER:`,
/// which `joined` (each place as it is filled) says and the installation must refuse.
fn filled_or_left(
    files: &[MarkedFile<'_>],
    marks: &[PackageMark],
    values: &BTreeMap<String, String>,
    joined: &[String],
) -> Option<super::Filled> {
    let filled = fill(files, marks, values);
    if joined.iter().any(|text| text.contains("@@EVER:")) {
        let refused = found(&filled.unwrap_err());
        assert!(
            !refused.is_empty() && refused.iter().all(|(code, _, _)| *code == MARK_LEFT),
            "{joined:?}: {refused:?}"
        );
        return None;
    }
    Some(filled.unwrap_or_else(|issues| panic!("{joined:?}: {issues:?}")))
}

/// T20's fuzz, placement: a mark the build accepts inside a string or an attribute keeps any value
/// inside it once filled (the filled literal reads back as its text around the value), and a mark
/// in code is always refused. Where a value and the text beside it make a `@@EVER:`, the
/// installation is refused (`mark_left`).
#[test]
fn a_filled_value_never_leaves_its_place() {
    let mut seeded = Seeded(0x7420_706c_6163_6502);
    for _ in 0..1500 {
        let (pre, post) = (seeded.text(LITERAL, 6), seeded.text(LITERAL, 6));
        let (one, two) = (seeded.text(PIECES, 12), seeded.text(PIECES, 12));
        let quote = seeded.pick(&["\"", "'", "`"]);
        let head = format!("let a = 1 / 2;\nconst x = {quote}{pre}");
        let tail = format!("{post}{quote};\n");
        let script = format!("{head}@@EVER:X@@{tail}");
        let marks = [mark("X", "worker/a.js", MarkContext::Script)];
        let files = [file("worker/a.js", &script)];
        assert_eq!(found(&check_marks(&files, &marks)), [], "{script:?}");
        let joined = [format!("{pre}{}{post}", encode(Script, &one).unwrap())];
        let value = values(&[("X", one.as_str())]);
        if let Some(filled) = filled_or_left(&files, &marks, &value, &joined) {
            let text = String::from_utf8(filled.files["worker/a.js"].clone()).unwrap();
            let inside = text
                .strip_prefix(&head)
                .and_then(|t| t.strip_suffix(&tail))
                .unwrap_or_else(|| panic!("{text:?}"));
            // The literal's quote stands in the value only escaped, so the literal ends where it
            // did.
            for (at, _) in inside.match_indices(quote) {
                let slashes = inside[..at]
                    .chars()
                    .rev()
                    .take_while(|c| *c == '\\')
                    .count();
                assert_eq!(slashes % 2, 1, "{inside:?}");
            }
            let read: String = serde_json::from_str(&format!("\"{inside}\"")).unwrap();
            assert_eq!(read, one, "{script:?}");
        }

        let open = seeded.pick(&[
            "", "1 + ", "f(", "[", "x ? ", "a, ", "-", "!", "html`", "a.b`", "f()`", "a[0] `",
        ]);
        let bare = format!("const y = \"a\";\nconst x = {open}@@EVER:X@@;\n");
        let got = found(&check_marks(&[file("worker/a.js", &bare)], &marks));
        assert_eq!(
            got,
            [(MARK_UNSAFE_PLACE, "worker/a.js".to_owned(), Some(2))],
            "{bare:?}"
        );

        let attribute_quote = seeded.pick(&["\"", "'"]);
        let page = format!(
            "<p title={attribute_quote}{pre}@@EVER:X@@{post}{attribute_quote}>{pre}@@EVER:Y@@{post}</p>\n"
        );
        let marks = [
            mark("X", "assets/a.html", MarkContext::Html),
            mark("Y", "assets/a.html", MarkContext::Html),
        ];
        let files = [file("assets/a.html", &page)];
        assert_eq!(found(&check_marks(&files, &marks)), [], "{page:?}");
        let joined =
            [&one, &two].map(|value| format!("{pre}{}{post}", encode(Html, value).unwrap()));
        let both = values(&[("X", one.as_str()), ("Y", two.as_str())]);
        let Some(filled) = filled_or_left(&files, &marks, &both, &joined) else {
            continue;
        };
        let text = String::from_utf8(filled.files["assets/a.html"].clone()).unwrap();
        let rest = text
            .strip_prefix(&format!("<p title={attribute_quote}"))
            .unwrap();
        let (attribute, rest) = rest.split_once(attribute_quote).unwrap();
        assert_eq!(html_decoded(attribute), format!("{pre}{one}{post}"));
        let body = rest
            .strip_prefix('>')
            .and_then(|r| r.strip_suffix("</p>\n"))
            .unwrap_or_else(|| panic!("{text:?}"));
        assert!(!body.contains('<'), "{body:?}");
        assert_eq!(html_decoded(body), format!("{pre}{two}{post}"));
    }
}

/// Where a mark starts in `bytes` and whether it is `@@EVER:A@@`, read the slow way: at each
/// `@@EVER:` a name of `[A-Z][A-Z0-9_]*` closed by `@@` is a mark, read on after it; anything else
/// is a `@@EVER:` that is no mark, read on after its `@@EVER:`.
fn naive(bytes: &[u8]) -> Vec<(usize, bool)> {
    let mut out = Vec::new();
    let mut at = 0;
    while at + 7 <= bytes.len() {
        if !bytes[at..].starts_with(b"@@EVER:") {
            at += 1;
            continue;
        }
        let name_at = at + 7;
        let mut end = name_at;
        while end < bytes.len()
            && (bytes[end].is_ascii_uppercase()
                || (end > name_at && (bytes[end].is_ascii_digit() || bytes[end] == b'_')))
        {
            end += 1;
        }
        let closed = end > name_at && end - name_at <= 128 && bytes[end..].starts_with(b"@@");
        if closed {
            out.push((at, bytes[name_at..end] == *b"A"));
            at = end + 2;
        } else {
            out.push((at, false));
            at = name_at;
        }
    }
    out
}

/// T20's fuzz, scan: any bytes, with marks, broken marks and noise mixed in, never make the check
/// or the fill panic; the check finds exactly the `@@EVER:`s that are not the declared mark, each
/// at its line; and once filled, no `@@EVER:` is left.
#[test]
fn any_bytes_are_scanned_like_the_slow_reading() {
    const NOISE: &[&[u8]] = &[
        b"@@EVER:A@@",
        b"@@EVER:",
        b"@@EVER:B@@",
        b"@@EVER:a@@",
        b"@@EVER:A",
        b"@@",
        b"@",
        b"EVER:",
        b"A@@",
        b"\n",
        b"\xff\xfe",
        b"\x00",
        b"x",
        b"\xc3\xa9",
        b"@@EVER:A_1@@",
    ];
    let mut seeded = Seeded(0x7420_7363_616e_0003);
    for _ in 0..3000 {
        let mut bytes = Vec::new();
        for _ in 0..seeded.below(24) {
            if seeded.below(3) == 0 {
                bytes.push(u8::try_from(seeded.below(256)).unwrap());
            } else {
                bytes.extend_from_slice(NOISE[seeded.below(NOISE.len())]);
            }
        }
        let files = [MarkedFile {
            path: "assets/data.txt",
            bytes: &bytes,
        }];
        let marks = [mark("A", "assets/data.txt", MarkContext::Plain)];
        let mut expected: Vec<_> = naive(&bytes)
            .into_iter()
            .filter(|(_, declared)| !declared)
            .map(|(at, _)| {
                let line = bytes[..at].split(|b| *b == b'\n').count();
                (MARK_UNDECLARED, "assets/data.txt".to_owned(), Some(line))
            })
            .collect();
        expected.sort();
        assert_eq!(found(&check_marks(&files, &marks)), expected, "{bytes:?}");
        match fill(&files, &marks, &values(&[("A", "v")])) {
            Ok(filled) => {
                let after = filled
                    .files
                    .get("assets/data.txt")
                    .map_or(bytes.as_slice(), Vec::as_slice);
                assert!(naive(after).is_empty(), "{after:?}");
                assert!(expected.is_empty());
            }
            Err(issues) => assert_eq!(found(&issues), expected, "{bytes:?}"),
        }
    }
}

/// The configuration takes a name of 128 characters, so the scan does too.
#[test]
fn the_longest_name_a_configuration_takes_is_a_mark() {
    let longest = format!("A{}", "B".repeat(127));
    let text = format!("@@EVER:{longest}@@\n");
    let marks = [mark(&longest, "assets/a.txt", Plain)];
    let files = [file("assets/a.txt", &text)];
    assert_eq!(found(&check_marks(&files, &marks)), []);
    let filled = fill(&files, &marks, &values(&[(&longest, "v")])).unwrap();
    assert_eq!(filled.files["assets/a.txt"], b"v\n");

    let longer = format!("@@EVER:{longest}B@@\n");
    assert_eq!(
        found(&check_marks(&[file("assets/a.txt", &longer)], &marks)),
        [(MARK_UNDECLARED, "assets/a.txt".to_owned(), Some(1))]
    );
}

/// What one file may make of the check is bounded: at most [`ISSUES_LIMIT`] issues are told,
/// whether the marks, their places or their values are wrong.
#[test]
fn a_file_full_of_wrong_marks_tells_the_first_ones() {
    let many = ISSUES_LIMIT * 3;
    let undeclared = "@@EVER:B@@\n".repeat(many);
    let in_code = "f(@@EVER:A@@);\n".repeat(many);
    let files = [
        file("assets/a.txt", &undeclared),
        file("worker/a.js", &in_code),
    ];
    let marks = [
        mark("A", "worker/a.js", Script),
        mark("A", "assets/b.txt", Plain),
    ];
    for files in [&files[..1], &files[1..], &files[..]] {
        let issues = check_marks(files, &marks);
        assert_eq!(issues.len(), ISSUES_LIMIT);
        assert_eq!(issues[0].line, Some(1));
        assert_eq!(issues[ISSUES_LIMIT - 1].line, Some(ISSUES_LIMIT));
    }
    let plain = "@@EVER:A@@\n".repeat(many);
    let files = [file("assets/b.txt", &plain)];
    for values in [values(&[]), values(&[("A", "é")])] {
        assert_eq!(
            fill(&files, &marks, &values).unwrap_err().len(),
            ISSUES_LIMIT
        );
    }
    // Each value makes a mark with the text beside it.
    let beside = "@@EVER:A@@:\n".repeat(many);
    let files = [file("assets/b.txt", &beside)];
    let left = fill(&files, &marks, &values(&[("A", "@@EVER")])).unwrap_err();
    assert_eq!(left.len(), ISSUES_LIMIT);
    assert!(left.iter().all(|issue| issue.code == MARK_LEFT));
}

/// A small file with many marks and a long value would fill to gigabytes: the packer's limits
/// (decision 38) hold for the filled files too, before one is written.
#[test]
fn filling_keeps_to_the_limits_of_a_package() {
    let value = "'".repeat(VALUE_LIMIT);
    let written = encode(Script, &value).unwrap().len();
    let most = usize::try_from(crate::Limits::PACKER.code_bytes).unwrap() / written;
    let line = "f(\"@@EVER:A@@\");\n";
    let marks = [mark("A", "worker/a.js", Script)];
    let value = values(&[("A", &value)]);

    let script = line.repeat(most + 1);
    let refused = fill(&[file("worker/a.js", &script)], &marks, &value).unwrap_err();
    assert_eq!(
        found(&refused),
        [(PACKAGE_TOO_LARGE, "worker".to_owned(), None)]
    );

    let script = line.repeat(8);
    let filled = fill(&[file("worker/a.js", &script)], &marks, &value).unwrap();
    assert_eq!(
        filled.files["worker/a.js"].len(),
        8 * (line.len() - "@@EVER:A@@".len() + written)
    );
}

/// The reading takes time in step with a file's size: a long run of `sha256-`, very many strings,
/// and a URL with very many marks are each read once (read again for every mark or hash, each of
/// these would take minutes).
#[test]
fn a_long_file_is_read_once() {
    const MANY: usize = 40_000;
    let hashes = "sha256-".repeat(MANY);
    let strings = "f(\"@@EVER:X@@\", 'b');\n".repeat(MANY);
    let marks_in_url = "@@EVER:X@@".repeat(MANY);
    let url = format!("<a href=\"{}/{marks_in_url}\">a</a>\n", " ".repeat(MANY));
    let srcset = format!("<img srcset=\"/{marks_in_url} 1x, /{marks_in_url} 2x\">\n");
    let files = [
        file("assets/hashes.txt", &hashes),
        file("worker/a.js", &strings),
        file("assets/a.html", &url),
        file("assets/b.html", &srcset),
    ];
    let marks = [
        mark("X", "assets/a.html", Html),
        mark("X", "assets/b.html", Html),
        mark("X", "worker/a.js", Script),
    ];
    assert_eq!(found(&check_marks(&files, &marks)), []);
}
