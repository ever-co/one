//! What never leaves a host.
//!
//! A scan reads places where people keep credentials: container environments, command lines,
//! proxy files. The rule of this crate is that an inventory carries **names, never values**: a
//! probe passes what it read through these functions before it builds an item, so a value cannot
//! reach the wire by accident.
//!
//! - an environment entry becomes its name and whether the name looks like a secret
//!   ([`variable`]);
//! - a command line keeps its shape and loses the values of credential-like options and the
//!   user-info part of URLs ([`arguments`]);
//! - a URL loses its user-info part ([`url`]).

use serde_json::{Value, json};

/// The marker a removed value leaves behind.
pub const REMOVED: &str = "***";

const SECRET_WORDS: &[&str] = &[
    "PASS",
    "SECRET",
    "TOKEN",
    "KEY",
    "CREDENTIAL",
    "PRIVATE",
    "AUTH",
    "DSN",
    "SIGNATURE",
    "SALT",
    "COOKIE",
    "SESSION",
    "CERT",
];

/// Whether a variable or option called `name` probably holds a secret.
#[must_use]
pub fn secret_like(name: &str) -> bool {
    let upper = name.to_ascii_uppercase();
    SECRET_WORDS.iter().any(|word| upper.contains(word))
        // Connection strings carry a password more often than not.
        || upper.ends_with("_URL")
        || upper.ends_with("_URI")
        || upper == "URL"
        // The usual short form of "password" in a variable's name (`MYSQL_PWD`); a bare `PWD`
        // is the working directory.
        || upper.ends_with("_PWD")
}

/// One environment entry (`NAME=value`) as the inventory carries it: `{ "name": …, "secret": … }`.
/// The value is dropped here and nowhere else. `None` for an entry without a name.
#[must_use]
pub fn variable(entry: &str) -> Option<Value> {
    let name = entry.split('=').next().unwrap_or("").trim();
    if name.is_empty() || name.len() > 200 || name.chars().any(char::is_control) {
        return None;
    }
    Some(json!({ "name": name, "secret": secret_like(name) }))
}

/// Environment entries as the inventory carries them, sorted by name, at most `limit`.
#[must_use]
pub fn variables<'a>(entries: impl IntoIterator<Item = &'a str>, limit: usize) -> Vec<Value> {
    let mut out: Vec<(String, Value)> = entries
        .into_iter()
        .filter_map(|entry| {
            let value = variable(entry)?;
            Some((value["name"].as_str().unwrap_or_default().to_owned(), value))
        })
        .collect();
    out.sort_by(|a, b| a.0.cmp(&b.0));
    out.dedup_by(|a, b| a.0 == b.0);
    out.into_iter()
        .take(limit)
        .map(|(_, value)| value)
        .collect()
}

/// `text` without the user-info part of any URL in it: `postgres://app:pw@db/x` becomes
/// `postgres://***@db/x`.
#[must_use]
pub fn url(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(at) = rest.find("://") {
        let (head, tail) = rest.split_at(at + 3);
        out.push_str(head);
        // The authority ends at the first of these; user-info is what precedes its last `@`.
        let end = tail
            .find(|c: char| {
                c == '/' || c == '?' || c == '#' || c.is_whitespace() || c == '"' || c == '\''
            })
            .unwrap_or(tail.len());
        let (authority, after) = tail.split_at(end);
        match authority.rfind('@') {
            Some(split) => {
                out.push_str(REMOVED);
                out.push_str(&authority[split..]);
            }
            None => out.push_str(authority),
        }
        rest = after;
    }
    out.push_str(rest);
    out
}

/// One-letter options that take a credential, by the programs that have them. A letter is hidden
/// only after one of its programs was named, because the same letter is harmless elsewhere
/// (`mkdir -p`, `ssh -p 22`, `ls -a`).
struct Short {
    programs: &'static [&'static str],
    options: &'static [&'static str],
    /// The program takes the option once and then names another command (`sshpass -p x ssh …`).
    once: bool,
}

// A reader keeps the entries in play as the bits of a `u16`.
const _: () = assert!(SHORT.len() <= 16);

const SHORT: &[Short] = &[
    Short {
        programs: &[
            "mysql",
            "mysqldump",
            "mysqladmin",
            "mysqlcheck",
            "mysqlimport",
            "mysqlshow",
            "mysqlpump",
            "mysqlbinlog",
            "mysqlsh",
            "mydumper",
            "myloader",
            "xtrabackup",
            "mariadb",
            "mariadb-dump",
            "mariadb-admin",
            "mariadb-check",
            "mariadb-import",
            "mariadb-show",
            "mariadb-binlog",
            "mariadb-backup",
            "mariabackup",
            "mongo",
            "mongosh",
            "mongodump",
            "mongorestore",
            "mongoexport",
            "mongoimport",
            "mongostat",
            "mongotop",
            "rabbitmqadmin",
            "7z",
            "7za",
            "7zr",
        ],
        options: &["-p"],
        once: false,
    },
    Short {
        programs: &["sshpass"],
        options: &["-p"],
        once: true,
    },
    Short {
        programs: &["redis-cli", "valkey-cli", "keydb-cli", "http", "https"],
        options: &["-a"],
        once: false,
    },
    Short {
        programs: &[
            "ldapsearch",
            "ldapadd",
            "ldapmodify",
            "ldapdelete",
            "ldapwhoami",
            "ldappasswd",
            "ldapcompare",
        ],
        options: &["-w"],
        once: false,
    },
    Short {
        programs: &["curl"],
        options: &["-b"],
        once: false,
    },
    Short {
        programs: &[
            "zip",
            "unzip",
            "sqlcmd",
            "bcp",
            "mosquitto_pub",
            "mosquitto_sub",
            "mosquitto_rr",
        ],
        options: &["-P"],
        once: false,
    },
    Short {
        programs: &[
            "snmpwalk",
            "snmpget",
            "snmpgetnext",
            "snmpset",
            "snmpbulkwalk",
            "snmptable",
        ],
        options: &["-c", "-A", "-X"],
        once: false,
    },
    // `user,password` and `user%password`: the whole value goes.
    Short {
        programs: &["lftp"],
        options: &["-u"],
        once: false,
    },
    Short {
        programs: &["smbclient", "rpcclient", "smbget"],
        options: &["-U"],
        once: false,
    },
];

/// Options whose value may be `user:password`; the part after the colon goes.
const USER_OPTIONS: &[&str] = &["-u", "-U", "--user", "--proxy-user"];

/// Options whose value is a header line (`Name: value`).
const HEADER_OPTIONS: &[&str] = &["-H", "--header"];

/// Options whose value is a name (a container, a host, a user, a database), never a command: a
/// program's name there does not start that program.
const NAMING_OPTIONS: &[&str] = &[
    "--name",
    "--hostname",
    "--host",
    "-h",
    "--network",
    "--net",
    "--link",
    "--user",
    "-u",
    "--database",
    "-D",
    "--service",
];

/// Headers that carry a credential wherever they stand. After a header option any header whose
/// name looks like a secret counts as well.
const CREDENTIAL_HEADERS: &[&str] = &[
    "authorization",
    "proxy-authorization",
    "cookie",
    "set-cookie",
];

/// Words that sit between a credential header and its token.
const SCHEMES: &[&str] = &["bearer", "basic", "token", "digest", "negotiate"];

/// What may follow a value inside a body without being part of it: the quote or bracket that
/// closes around it, the `;` that ends its command.
const CLOSERS: [char; 7] = ['"', '\'', ESCAPED, ')', '}', ']', ';'];

/// What may follow a value in a shell line without being part of it: the quote that closes
/// around the script, the `;` that ends the command. A bracket there could be the secret's own
/// last character, so it goes with the value.
const ENDERS: [char; 4] = ['"', '\'', ESCAPED, ';'];

/// What the next word is, when the word before it said so.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Next {
    /// Nothing special.
    Plain,
    /// The value of a credential option: hidden whole.
    Value,
    /// The value of a user option: hidden after its colon.
    UserPair,
    /// A header line.
    Header,
    /// The value of an unquoted credential header, perhaps led by a scheme word; its marker is
    /// already written.
    Scheme,
    /// The token after a scheme word; its marker is already written.
    Token,
    /// The value of a field whose secret-looking name ended the word before (`"password": "x"`,
    /// as JSON is usually written).
    Field,
    /// The word before ended in a quoted, secret-looking name: a colon makes what follows its
    /// value (`"password" : "x"`).
    Colon,
}

/// Stands in for `\"` while a command line is read: a quote written inside a double-quoted
/// shell string (`curl -d "{\"name\":\"value\"}"`, `sh -c "app --flag \"a b\""`). One character,
/// so the reader takes it as a third kind of quote beside `"` and `'`.
const ESCAPED: char = '\u{1}';

/// Whether a character is a quote: `"`, `'`, or the stand-in for `\"`.
fn is_quote(c: char) -> bool {
    matches!(c, '"' | '\'' | ESCAPED)
}

/// The two ways a shell writes an apostrophe inside a single-quoted string (close the string, an
/// apostrophe, open it again), each with the character that stands in for it while a command
/// line is read. A stand-in is a plain character, no quote: the string around it goes on.
const APOSTROPHES: [(&str, char); 2] = [("'\"'\"'", '\u{2}'), ("'\\''", '\u{3}')];

/// `text` with every `\"` as [`ESCAPED`] and every apostrophe of [`APOSTROPHES`] as its
/// stand-in. `\\` stays, so the quote after an escaped backslash is a plain one.
fn shield(text: &str) -> String {
    let stands_in =
        |c: char| c == ESCAPED || APOSTROPHES.iter().any(|(_, stand_in)| *stand_in == c);
    if !text.contains(['\\', '\'']) && !text.contains(stands_in) {
        return text.to_owned();
    }
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(c) = rest.chars().next() {
        if let Some((written, stand_in)) = APOSTROPHES
            .iter()
            .find(|(written, _)| rest.starts_with(written))
        {
            out.push(*stand_in);
            rest = &rest[written.len()..];
            continue;
        }
        rest = &rest[c.len_utf8()..];
        match c {
            // A character that already is a stand-in would come back out as what it stands for.
            _ if stands_in(c) => out.push('?'),
            '\\' if rest.starts_with('"') => {
                out.push(ESCAPED);
                rest = &rest[1..];
            }
            // `\\`, and a backslash before anything else: both characters stay as they are.
            '\\' => {
                out.push('\\');
                if let Some(next) = rest.chars().next().filter(|next| !stands_in(*next)) {
                    out.push(next);
                    rest = &rest[next.len_utf8()..];
                }
            }
            _ => out.push(c),
        }
    }
    out
}

/// The text [`shield`] took, with what the stand-ins stand for back in place.
fn unshield(text: &str) -> String {
    let mut out = text.replace(ESCAPED, "\\\"");
    for (written, stand_in) in APOSTROPHES {
        out = out.replace(stand_in, written);
    }
    out
}

/// The quote a word opens with, if it opens with one.
fn quoted(word: &str) -> Option<char> {
    word.chars().next().filter(|c| is_quote(*c))
}

/// The quote `text` opens and does not close, read as a shell reads quotes (a quote inside the
/// other kind is a plain character).
fn unterminated(text: &str) -> Option<char> {
    let mut open = None;
    for c in text.chars() {
        match open {
            None if is_quote(c) => open = Some(c),
            Some(q) if c == q => open = None,
            _ => {}
        }
    }
    open
}

/// What a hidden value left open, for a later word to close.
#[derive(Clone, Copy)]
enum Open {
    /// A quote.
    Quote {
        quote: char,
        /// The value is a piece inside a word (a query, a body, a field), where a `,` or a
        /// closing bracket ends it. An option's value goes on after them.
        piece: bool,
    },
    /// The brackets of a field's value that is an object or a list.
    Nest(Nest),
}

/// A field's value that is an object or a list (`"password": {"value": "x"}`,
/// `"tokens": ["a", "b"]`): it goes whole, up to the bracket that closes it, because a secret
/// inside it may stand under a name that says nothing.
#[derive(Clone, Copy, Default)]
struct Nest {
    /// How many brackets are open.
    depth: u32,
    /// The quote the value's strings are written with: the first one it meets.
    quote: Option<char>,
    /// The reading stands inside a string, where a bracket is a plain character.
    string: bool,
}

impl Nest {
    /// Reads on through `text`. Answers where the value ends, when it ends in `text`: the byte
    /// after the bracket that closes it, or the quote that closes the shell string around it.
    fn read(&mut self, text: &str) -> Option<usize> {
        for (at, c) in text.char_indices() {
            if is_quote(c) {
                match self.quote {
                    None => {
                        self.quote = Some(c);
                        self.string = true;
                    }
                    Some(quote) if c == quote => self.string = !self.string,
                    // Strings written `\"` stand in a double-quoted shell string: a plain `"`
                    // ends it, and the value with it.
                    Some(ESCAPED) if c == '"' => return Some(at),
                    // Another kind of quote is a plain character inside a string. Outside one
                    // it closes the shell string around the value when that string ends there
                    // (the word ends, or a command separator follows); otherwise the shell is
                    // joining strings (`'{"a": '"$VAR"'}'`) and the value goes on.
                    Some(_) if self.string => {}
                    Some(_) => {
                        let rest = &text[at + c.len_utf8()..];
                        if rest.is_empty() || rest.starts_with([';', '|', '&', ')']) {
                            return Some(at);
                        }
                    }
                }
                continue;
            }
            if self.string {
                continue;
            }
            match c {
                '{' | '[' => self.depth += 1,
                '}' | ']' => {
                    self.depth = self.depth.saturating_sub(1);
                    if self.depth == 0 {
                        return Some(at + 1);
                    }
                }
                _ => {}
            }
        }
        None
    }
}

/// The quote a value that ran to the end of `word` leaves open: one that opens in the word and
/// closes neither there nor in its trailing `enders`. A lone quote at the very end closes one
/// that an earlier word opened, and opens nothing.
fn left_open(word: &str, enders: &[char]) -> Option<char> {
    unterminated(word).and_then(|_| unterminated(word.trim_end_matches(enders)))
}

/// Where the quote `q` next stands in `text`. A backslash escapes a double quote, in a shell
/// line and in a JSON string alike.
fn find_quote(text: &str, q: char) -> Option<usize> {
    let mut escaped = false;
    for (at, c) in text.char_indices() {
        if escaped {
            escaped = false;
        } else if c == '\\' && q == '"' {
            escaped = true;
        } else if c == q {
            return Some(at);
        }
    }
    None
}

/// Whether what stands after the quote that closed a hidden value ends the value. For an
/// option's value that is nothing, a quote or `;`, or what ends a shell command (`;`, `&`, `|`,
/// `)`, a redirection). For a `piece` inside a word a `,` and a closing bracket end it too.
/// Anything else continues the value (`'it'"'"'s'`, `"abc"def`, `'ab',cd`) and goes with it.
fn ends_value(rest: &str, piece: bool) -> bool {
    if piece {
        rest.chars().all(|c| CLOSERS.contains(&c))
            || rest.starts_with([',', '&', ';', '|', ')', '}', ']'])
    } else {
        rest.chars().all(|c| ENDERS.contains(&c))
            || rest.starts_with([';', '&', '|', ')', '<', '>'])
    }
}

/// What to write after the quote that closed a hidden value, and the quote left open: the rest
/// through [`scrub`] when it [`ends_value`], nothing when it continues the value.
fn after_quote(rest: &str, piece: bool) -> (String, Option<Open>) {
    if ends_value(rest, piece) {
        scrub(rest, true)
    } else {
        let open = unterminated(rest).map(|quote| Open::Quote { quote, piece });
        (String::new(), open)
    }
}

/// Writes `prefix` and the marker for the value that follows it, and answers the quote the value
/// leaves open: every word up to the one that closes it is part of the value and goes with it.
///
/// In a `shell` line a quote ends the value where it closes, and the quote or `;` after an
/// unquoted value stays. In a process's own argument a quote is a plain character and the whole
/// word is the value.
fn hide(prefix: &str, value: &str, shell: bool, out: &mut Vec<String>) -> Option<Open> {
    if !shell {
        out.push(format!("{prefix}{REMOVED}"));
        return None;
    }
    if let Some(quote) = quoted(value) {
        let Some(close) = find_quote(&value[1..], quote) else {
            out.push(format!("{prefix}{quote}{REMOVED}"));
            return Some(Open::Quote {
                quote,
                piece: false,
            });
        };
        let (rest, open) = after_quote(&value[close + 2..], false);
        out.push(format!("{prefix}{quote}{REMOVED}{quote}{rest}"));
        return open;
    }
    let open = left_open(value, &ENDERS);
    let enders = match open {
        Some(_) => "",
        None => &value[value.trim_end_matches(ENDERS).len()..],
    };
    out.push(format!("{prefix}{REMOVED}{enders}"));
    open.map(|quote| Open::Quote {
        quote,
        piece: false,
    })
}

/// Writes `prefix` and a user option's value: `user:password` without its password, a URL
/// through [`scrub`], anything else as it is. A pair of numbers (a user id and a group id) is no
/// credential and stays. Anything else after a colon goes, a path too: a password may start
/// with `/`. Answers the quote a hidden value leaves open, as [`hide`] does.
fn user_pair(prefix: &str, value: &str, shell: bool, out: &mut Vec<String>) -> Option<Open> {
    if value.contains("://") {
        let (clean, open) = scrub(value, shell);
        out.push(format!("{prefix}{clean}"));
        return open;
    }
    let Some((user, secret)) = value.split_once(':') else {
        // A quoted user that goes on in the next word may carry its password there.
        if shell && unterminated(value).is_some() {
            return hide(prefix, value, shell, out);
        }
        out.push(format!("{prefix}{value}"));
        return None;
    };
    let number = |text: &str| {
        let digits = text.trim_matches(is_quote);
        !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit())
    };
    if number(user) && number(secret) {
        out.push(format!("{prefix}{value}"));
        return None;
    }
    let open = hide(&format!("{prefix}{user}:"), secret, shell, out);
    if !shell {
        return None;
    }
    open.or_else(|| {
        left_open(value, &ENDERS).map(|quote| Open::Quote {
            quote,
            piece: false,
        })
    })
}

/// What follows a header whose value was hidden.
enum After {
    /// The value ended in the same word.
    Done,
    /// The value runs to the word that closes this quote.
    Open(Open),
    /// The value is the next word or two (`Name: Bearer token`, unquoted).
    Words,
}

/// Hides the value of a header word (`Name:value`, `"Name:`, `Name:"value`) when the header
/// carries a credential. `None`, and nothing written, for any other word.
fn header(
    prefix: &str,
    word: &str,
    any: bool,
    shell: bool,
    out: &mut Vec<String>,
) -> Option<After> {
    let lead = quoted(word);
    let body = lead.map_or(word, |_| &word[1..]);
    let (name, rest) = body.split_once(':')?;
    let named = !name.is_empty()
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_');
    let credential = CREDENTIAL_HEADERS.contains(&name.to_ascii_lowercase().as_str())
        || (any && secret_like(name));
    if !named || !credential {
        return None;
    }
    let label = &word[..word.len() - rest.len()];
    let opened = |quote| Open::Quote {
        quote,
        piece: false,
    };
    if rest.is_empty() {
        out.push(format!("{prefix}{label}{REMOVED}"));
        let open = lead.filter(|_| shell).map(opened);
        return Some(open.map_or(After::Words, After::Open));
    }
    let mut open = hide(&format!("{prefix}{label}"), rest, shell, out);
    if shell && open.is_none() {
        open = left_open(word, &ENDERS).map(opened);
    }
    Some(open.map_or(After::Done, After::Open))
}

/// Whether a character belongs to the name of a variable, an option or a field.
fn name_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.')
}

/// The name that ends right before byte `at` of `text`.
fn name_before(text: &str, at: usize) -> &str {
    let head = &text[..at];
    let start = head
        .char_indices()
        .rev()
        .find(|(_, c)| !name_char(*c))
        .map_or(0, |(i, c)| i + c.len_utf8());
    &head[start..]
}

/// The quoted name that ends right before the colon at byte `at` (`"name":`).
fn field_before(text: &str, at: usize) -> Option<&str> {
    let head = &text[..at];
    let quote = head.chars().next_back().filter(|c| is_quote(*c))?;
    let name = name_before(head, at - 1);
    let before = &head[..at - 1 - name.len()];
    (!name.is_empty() && before.ends_with(quote)).then_some(name)
}

/// Whether `word` ends in the label of a field whose name looks like a secret (`"password":`):
/// the field's value is the next word.
fn ends_in_field(word: &str) -> bool {
    word.ends_with(':') && field_before(word, word.len() - 1).is_some_and(secret_like)
}

/// Whether `word` ends in a quoted name that looks like a secret (`"password"`): a colon in the
/// next word makes it a field.
fn ends_in_name(word: &str) -> bool {
    let Some(quote) = word.chars().next_back().filter(|c| is_quote(*c)) else {
        return false;
    };
    let name = name_before(word, word.len() - 1);
    secret_like(name) && word[..word.len() - 1 - name.len()].ends_with(quote)
}

/// A field's label with a name that looks like a secret, to read a word as that field's value.
const FIELD: &str = "\"secret\":";

/// Whether `text` starts another `name=value` or `"name":value` piece.
fn starts_piece(text: &str) -> bool {
    let text = text.trim_start_matches(is_quote);
    match text.find(|c| !name_char(c)) {
        Some(end) if end > 0 => {
            let rest = &text[end..];
            rest.starts_with('=')
                || rest
                    .strip_prefix(is_quote)
                    .is_some_and(|rest| rest.starts_with(':'))
        }
        _ => false,
    }
}

/// Where the value of a piece inside a word ends: at the separator before the next piece
/// (`a=1&token=x&b=2`, `user=a,password=x,uid=5`), else at the end of `value`.
fn piece_end(value: &str) -> usize {
    value
        .char_indices()
        .find(|&(i, c)| matches!(c, '&' | ',' | ';') && starts_piece(&value[i + 1..]))
        .map_or(value.len(), |(i, _)| i)
}

/// A word without the user-info of its URLs and without the value of any `name=value` or
/// `"name":value` piece whose name looks like a secret: an option (`--password=x`), a variable
/// (`TOKEN=x`), a query string, a form body, a list of mount options, a JSON object. The value of
/// a name that starts the word goes to the word's end; a later piece ends where the next piece
/// starts. Answers the quote a hidden value leaves open.
///
/// The quotes of a `name=value` piece are read only in a `shell` line; in a process's own
/// argument they are plain characters. The quotes of a `"name":value` field are its own syntax
/// and are read either way.
fn scrub(word: &str, shell: bool) -> (String, Option<Open>) {
    let word = url(word);
    let mut out = String::with_capacity(word.len());
    let mut copied = 0;
    let mut search = 0;
    while let Some(found) = word[search..].find(['=', ':']) {
        let at = search + found;
        search = at + 1;
        let field = word.as_bytes()[at] == b':';
        let name = if field {
            field_before(&word, at)
        } else {
            Some(name_before(&word, at))
        };
        let Some(name) = name.filter(|name| {
            let bare = name.trim_start_matches('-');
            !bare.is_empty() && secret_like(bare)
        }) else {
            continue;
        };
        let value = &word[at + 1..];
        if field && value.is_empty() {
            // The field's value is the next word: the reader takes it there ([`Next::Field`]).
            continue;
        }
        // The name starts the word: the word is an option or a variable and its value, not a
        // piece among others.
        let leads = !field && word[..at - name.len()].chars().all(is_quote);
        let piece = !leads;
        out.push_str(&word[copied..=at]);
        if let Some(quote) = quoted(value).filter(|_| shell || field) {
            out.push(quote);
            out.push_str(REMOVED);
            let Some(close) = find_quote(&value[1..], quote) else {
                return (out, Some(Open::Quote { quote, piece }));
            };
            out.push(quote);
            let rest = &value[close + 2..];
            if !ends_value(rest, piece) {
                // The value goes on after its quote closed: the rest of the word is part of it.
                let open = unterminated(rest).map(|quote| Open::Quote { quote, piece });
                return (out, open);
            }
            copied = at + close + 3;
            search = copied;
            continue;
        }
        if field && value.starts_with(['{', '[']) {
            // An object or a list: hidden whole, to the bracket that closes it.
            out.push_str(REMOVED);
            let mut nest = Nest::default();
            let Some(end) = nest.read(value) else {
                return (out, Some(Open::Nest(nest)));
            };
            copied = at + 1 + end;
            search = copied;
            continue;
        }
        let end = if leads { value.len() } else { piece_end(value) };
        out.push_str(REMOVED);
        if end < value.len() {
            copied = at + 1 + end;
            search = copied;
            continue;
        }
        // A quote before the name wraps a script or a body, not this value: the value ends with
        // its word unless it opens a quote of its own.
        let enders: &[char] = if field { &CLOSERS } else { &ENDERS };
        let open = if shell {
            left_open(value, enders)
        } else {
            None
        };
        if open.is_none() && (shell || field) {
            out.push_str(&value[value.trim_end_matches(enders).len()..]);
        }
        return (out, open.map(|quote| Open::Quote { quote, piece }));
    }
    out.push_str(&word[copied..]);
    (out, None)
}

/// The base name of the program a word names, without the quotes and brackets of a script.
fn program_name(word: &str) -> &str {
    let name = word.trim_start_matches(['"', '\'', ESCAPED, '(', '`', '$']);
    let name = name.rsplit(['/', '\\']).next().unwrap_or(name);
    name.trim_end_matches(['"', '\'', ESCAPED, ')', '`', ';'])
}

/// Whether a word ends one command of a shell line and starts the next.
fn separates(word: &str) -> bool {
    matches!(word, "|" | "||" | "&&" | ";" | "&")
}

/// What reading a command line has seen so far.
struct Reader {
    /// The words written.
    out: Vec<String>,
    /// The quote a hidden value still has to close.
    open: Option<Open>,
    /// What the word before said the next one is.
    next: Next,
    /// The entries of [`SHORT`] whose programs this command has named, as bits. They add up: a
    /// second program's name may be an argument of the first, which keeps its options.
    shorts: u16,
    /// The words are those of a shell line (a cron line, a script): quotes mean something. In a
    /// process's own arguments they are plain characters.
    shell: bool,
    /// The word before was an option whose value is a name.
    naming: bool,
    /// A header's value was hidden: an argument that is that header ends there.
    to_end: bool,
}

impl Reader {
    fn new(words: usize, shell: bool) -> Self {
        Self {
            out: Vec::with_capacity(words),
            open: None,
            next: Next::Plain,
            shorts: 0,
            shell,
            naming: false,
            to_end: false,
        }
    }

    /// Takes a word that belongs to a hidden value that is still open (a quote, or the brackets
    /// of a field's value). `false` when no such value is open.
    fn inside_hidden(&mut self, arg: &str) -> bool {
        match self.open {
            None => return false,
            Some(Open::Quote { quote, piece }) => {
                if let Some(at) = find_quote(arg, quote) {
                    let (rest, open) = after_quote(&arg[at + 1..], piece);
                    if let Some(last) = self.out.last_mut() {
                        last.push(quote);
                        last.push_str(&rest);
                    }
                    self.open = open;
                }
            }
            Some(Open::Nest(mut nest)) => match nest.read(arg) {
                Some(end) => {
                    let (rest, open) = scrub(&arg[end..], self.shell);
                    if let Some(last) = self.out.last_mut() {
                        last.push_str(&rest);
                    }
                    self.open = open;
                }
                None => self.open = Some(Open::Nest(nest)),
            },
        }
        true
    }

    /// Takes the value the word before announced. `false` when it announced none.
    fn announced(&mut self, expected: Next, arg: &str) -> bool {
        match expected {
            Next::Value => self.open = hide("", arg, self.shell, &mut self.out),
            Next::UserPair => self.open = user_pair("", arg, self.shell, &mut self.out),
            Next::Scheme => {
                let word = arg.trim_matches(is_quote).to_ascii_lowercase();
                if SCHEMES.contains(&word.as_str()) {
                    self.next = Next::Token;
                }
            }
            Next::Token => {}
            Next::Field => self.field_value(FIELD, arg),
            // `:` alone, or `:"value"`: the name before it was a field's.
            Next::Colon if arg == ":" => self.announce(Next::Field, arg),
            Next::Colon if arg.starts_with(':') => {
                self.field_value(&FIELD[..FIELD.len() - 1], arg);
            }
            Next::Colon | Next::Header | Next::Plain => return false,
        }
        true
    }

    /// Reads `arg` as what follows `label`, the label of a field whose name looks like a secret
    /// and stood in the word before: the value goes as that field's would inside one word.
    fn field_value(&mut self, label: &str, arg: &str) {
        let (clean, open) = scrub(&format!("{label}{arg}"), self.shell);
        self.out.push(clean[label.len()..].to_owned());
        self.open = open;
    }

    /// Takes a header word whose value must go. `false`, and nothing written, for any other word.
    fn credential_header(&mut self, prefix: &str, word: &str, any: bool) -> bool {
        match header(prefix, word, any, self.shell, &mut self.out) {
            Some(After::Done) => {}
            Some(After::Open(open)) => self.open = Some(open),
            Some(After::Words) => self.next = Next::Scheme,
            None => return false,
        }
        self.to_end = true;
        true
    }

    /// Takes `--option=value` when the option is a user or a header option. A secret-looking
    /// name is [`scrub`]'s.
    fn assignment(&mut self, name: &str, value: &str) -> bool {
        let prefix = format!("{name}=");
        if USER_OPTIONS.contains(&name) {
            self.open = user_pair(&prefix, value, self.shell, &mut self.out);
            true
        } else if HEADER_OPTIONS.contains(&name) {
            self.credential_header(&prefix, value, true)
        } else {
            false
        }
    }

    /// Takes an option (a word that starts with `-` and has no `=`) that carries a credential or
    /// announces one.
    fn option(&mut self, arg: &str) -> bool {
        // A program's one-letter option: `-p secret`, or `-psecret` with the value attached.
        let letter = SHORT
            .iter()
            .enumerate()
            .filter(|(at, _)| self.shorts & (1 << at) != 0 && !arg.starts_with("--"))
            .find_map(|(at, short)| {
                let option = short
                    .options
                    .iter()
                    .find(|option| arg.starts_with(**option))?;
                Some((at, short.once, *option))
            });
        if let Some((at, once, option)) = letter {
            if arg.len() == option.len() {
                self.announce(Next::Value, arg);
            } else {
                self.open = hide(option, &arg[option.len()..], self.shell, &mut self.out);
            }
            if once {
                self.shorts &= !(1 << at);
            }
            return true;
        }
        if USER_OPTIONS.contains(&arg) {
            self.announce(Next::UserPair, arg);
            return true;
        }
        if HEADER_OPTIONS.contains(&arg) {
            self.announce(Next::Header, arg);
            return true;
        }
        // `-uuser:password` and `-H"Name: value"`, the value attached.
        if !arg.starts_with("--") && arg.len() > 2 && arg.is_char_boundary(2) {
            let (option, value) = arg.split_at(2);
            if USER_OPTIONS.contains(&option) && value.contains(':') {
                self.open = user_pair(option, value, self.shell, &mut self.out);
                return true;
            }
            if HEADER_OPTIONS.contains(&option) && self.credential_header(option, value, true) {
                return true;
            }
        }
        // `--password`, and `-password` with one dash; a single letter names no secret, and
        // `--no-…` is a switch.
        let bare = arg.trim_start_matches('-');
        if bare.len() > 1 && !arg.starts_with("--no-") && secret_like(bare) {
            self.announce(Next::Value, arg);
            return true;
        }
        false
    }

    /// Writes `arg` as it is and notes what it says the next word is.
    fn announce(&mut self, next: Next, arg: &str) {
        self.next = next;
        self.out.push(arg.to_owned());
    }

    /// Notes the program a word names. The value of a naming option names none, and neither
    /// does an address.
    fn program(&mut self, arg: &str) {
        if (self.naming && quoted(arg).is_none()) || arg.contains("://") {
            return;
        }
        let name = program_name(arg);
        if let Some(at) = SHORT
            .iter()
            .position(|short| short.programs.contains(&name))
        {
            self.shorts |= 1 << at;
        }
    }

    /// Reads one word of a line.
    fn word(&mut self, arg: &str) {
        if self.inside_hidden(arg) {
            if arg.ends_with(';') {
                self.shorts = 0;
            }
            return;
        }
        if separates(arg) {
            // Another command starts: the programs named so far are forgotten.
            self.shorts = 0;
            self.naming = false;
            self.announce(Next::Plain, arg);
            return;
        }
        let expected = std::mem::replace(&mut self.next, Next::Plain);
        let option = arg.starts_with('-') && arg.len() > 1;
        let taken = if option {
            // An option where a value was expected: the option before it had none to hide.
            match arg.split_once('=') {
                Some((name, value)) => self.assignment(name, value),
                None => self.option(arg),
            }
        } else if self.announced(expected, arg)
            // A header comes before the `name=value` rule: a token often ends in `=`.
            || self.credential_header("", arg, expected == Next::Header)
        {
            true
        } else {
            self.program(arg);
            if arg.trim_matches(is_quote).eq_ignore_ascii_case("bearer") {
                self.announce(Next::Value, arg);
                true
            } else {
                false
            }
        };
        if !taken {
            let (clean, open) = scrub(arg, self.shell);
            self.out.push(clean);
            self.open = open;
        }
        if arg.ends_with(';') {
            self.shorts = 0;
        }
        self.naming = option && NAMING_OPTIONS.contains(&arg);
        // A field's name at the end of a word: its value is in the words that follow.
        if self.open.is_none() && self.next == Next::Plain {
            if ends_in_field(arg) {
                self.next = Next::Field;
            } else if ends_in_name(arg) {
                self.next = Next::Colon;
            }
        }
    }

    /// Reads one argument of a process. An argument of one word is a word of the command. An
    /// argument of several words is the whole value of the option before it, or a line of its
    /// own (a script handed to a shell, a header, a query): nothing it opens, announces or names
    /// reaches the next argument, and the programs named before it keep their options after it.
    fn argument(&mut self, arg: &str) {
        if !arg.contains(char::is_whitespace) {
            self.word(arg);
            // A quote inside an argument is a plain character: it hides no later argument.
            self.open = None;
            return;
        }
        let expected = std::mem::replace(&mut self.next, Next::Plain);
        let shorts = self.shorts;
        match expected {
            Next::Value | Next::Field => self.out.push(REMOVED.to_owned()),
            Next::UserPair => {
                let first = arg.split_whitespace().next().unwrap_or_default();
                user_pair("", first, false, &mut self.out);
            }
            // The marker of a header's value is already written.
            Next::Scheme | Next::Token => {}
            Next::Header | Next::Colon | Next::Plain => {
                self.next = expected;
                self.shell = true;
                for (at, word) in arg.split_whitespace().enumerate() {
                    self.to_end = false;
                    self.word(word);
                    // The argument is a header: its value runs to the argument's end. A header
                    // further into a script ends where its quote closes.
                    if at == 0 && self.to_end {
                        break;
                    }
                }
                self.shell = false;
            }
        }
        self.open = None;
        self.next = Next::Plain;
        self.naming = false;
        self.shorts = shorts;
    }
}

/// The arguments of a process with the values of credentials removed and URLs passed through
/// [`url`]. Hidden are:
///
/// - `--password=x`, `--password x` and `-password x`: an option whose name looks like a secret;
/// - `NAME=value` words and `name=value` or `"name":value` pieces inside a word (a query string,
///   a form body, mount options, a JSON object) whose name looks like a secret;
/// - `-psecret` and `-p secret`: the one-letter options of `SHORT`, after one of their programs
///   was named;
/// - the password of `-u user:password` and the like (`USER_OPTIONS`);
/// - the value of a header that carries a credential (`-H "Authorization: Bearer x"`), and the
///   token after a `Bearer` word.
///
/// Pass each argument whole: an argument of several words is read as a line of its own (see
/// [`command_line`]), or goes whole when the option before it takes a credential. The answer can
/// hold more or fewer words than `args`; an argument of one word answers one word.
#[must_use]
pub fn arguments(args: &[String]) -> Vec<String> {
    let mut reader = Reader::new(args.len(), false);
    for arg in args {
        reader.argument(&shield(arg));
    }
    reader.out.iter().map(|word| unshield(word)).collect()
}

/// A whole command line given as one text (a cron line, a script), split on whitespace and
/// redacted like [`arguments`]. Quoting is read only to find where a hidden value ends: a quoted
/// secret of several words loses every word up to the closing quote, and all that follows when
/// the quote never closes, which errs on the side of hiding.
#[must_use]
pub fn command_line(text: &str) -> String {
    let mut reader = Reader::new(16, true);
    for word in shield(text).split_whitespace() {
        reader.word(word);
    }
    unshield(&reader.out.join(" "))
}

#[cfg(test)]
mod tests {
    use super::{arguments, command_line, secret_like, url, variable, variables};

    #[test]
    fn a_variable_keeps_its_name_and_never_its_value() {
        let value = variable("DATABASE_PASSWORD=hunter2").unwrap();
        assert_eq!(value["name"], "DATABASE_PASSWORD");
        assert_eq!(value["secret"], true);
        assert!(!value.to_string().contains("hunter2"));
        assert_eq!(variable("PORT=8080").unwrap()["secret"], false);
        assert!(variable("=x").is_none());
        // A known-good control for the absence above: the name itself is there.
        assert!(value.to_string().contains("DATABASE_PASSWORD"));
    }

    #[test]
    fn variables_are_sorted_deduplicated_and_bounded() {
        let listed = variables(["B=2", "A=1", "A=3", "C=4"], 2);
        let names: Vec<_> = listed.iter().map(|v| v["name"].as_str().unwrap()).collect();
        assert_eq!(names, vec!["A", "B"]);
    }

    #[test]
    fn secret_like_names() {
        for name in [
            "API_KEY",
            "db_password",
            "Stripe-Secret",
            "DATABASE_URL",
            "REDIS_URI",
            "AUTH_TOKEN",
        ] {
            assert!(secret_like(name), "{name}");
        }
        for name in ["PORT", "NODE_ENV", "HOSTNAME", "TZ", "LOG_LEVEL"] {
            assert!(!secret_like(name), "{name}");
        }
    }

    #[test]
    fn urls_lose_their_user_info_only() {
        assert_eq!(
            url("postgres://app:pw@db:5432/x?sslmode=require"),
            "postgres://***@db:5432/x?sslmode=require"
        );
        assert_eq!(
            url("http://127.0.0.1:3000/health"),
            "http://127.0.0.1:3000/health"
        );
        assert_eq!(
            url("a redis://:pw@cache/0 and https://u@h/p"),
            "a redis://***@cache/0 and https://***@h/p"
        );
        assert_eq!(url("no url here"), "no url here");
        // An `@` in the path is not user-info.
        assert_eq!(url("https://host/users/@me"), "https://host/users/@me");
    }

    #[test]
    fn command_lines_lose_credential_values_and_keep_their_shape() {
        let args: Vec<String> = [
            "server",
            "--port",
            "8080",
            "--password",
            "hunter2",
            "--api-key=abc",
            "TOKEN=xyz",
            "--db",
            "mysql://root:pw@db/app",
            "--token",
            "--verbose",
        ]
        .iter()
        .map(ToString::to_string)
        .collect();
        let safe = arguments(&args).join(" ");
        assert_eq!(
            safe,
            "server --port 8080 --password *** --api-key=*** TOKEN=*** --db mysql://***@db/app --token --verbose"
        );
        for secret in ["hunter2", "abc", "xyz", "root:pw"] {
            assert!(!safe.contains(secret), "{secret} is gone");
        }
        assert_eq!(
            command_line("redis-server --requirepass s3cret --port 6379"),
            "redis-server --requirepass *** --port 6379"
        );
    }

    /// Every line holds the sentinel `S3cret` where a credential sits; none may keep it.
    #[test]
    fn short_options_headers_and_user_pairs_lose_their_values() {
        for (line, safe) in [
            // A short option, value attached or apart, after a program that takes one.
            (
                "mysqldump -uroot -pS3cret shop",
                "mysqldump -uroot -p*** shop",
            ),
            (
                "/usr/bin/mysql -u root -p S3cret shop",
                "/usr/bin/mysql -u root -p *** shop",
            ),
            (
                "cd /srv && sshpass -p S3cret ssh -p 22 backup@host",
                "cd /srv && sshpass -p *** ssh -p 22 backup@host",
            ),
            ("redis-cli -a S3cret ping", "redis-cli -a *** ping"),
            (
                "ldapsearch -x -D cn=admin -w S3cret -b dc=acme",
                "ldapsearch -x -D cn=admin -w *** -b dc=acme",
            ),
            // The script of a shell, and the far side of a pipe.
            (
                "sh -c \"mysqldump -pS3cret shop | gzip > /backup/shop.gz\"",
                "sh -c \"mysqldump -p*** shop | gzip > /backup/shop.gz\"",
            ),
            // `user:password` after a user option.
            (
                "curl -u admin:S3cret https://host/x",
                "curl -u admin:*** https://host/x",
            ),
            (
                "curl -uadmin:S3cret https://host/x",
                "curl -uadmin:*** https://host/x",
            ),
            (
                "wget --user=admin:S3cret https://host/x",
                "wget --user=admin:*** https://host/x",
            ),
            // A header that carries a credential, quoted in a shell line.
            (
                "curl -H \"Authorization: Bearer S3cret\" https://host/x",
                "curl -H \"Authorization:***\" https://host/x",
            ),
            (
                "curl --header 'X-Api-Key: S3cret' -s https://host/x",
                "curl --header 'X-Api-Key:***' -s https://host/x",
            ),
            (
                "curl -H Authorization:S3cret https://host/x",
                "curl -H Authorization:*** https://host/x",
            ),
            (
                "http GET host/x Cookie:sid=S3cret",
                "http GET host/x Cookie:***",
            ),
            // A bearer token named without its header.
            ("probe --as Bearer S3cret", "probe --as Bearer ***"),
            // An option with one dash and a whole word.
            (
                "java -jar app.jar -password S3cret -port 8080",
                "java -jar app.jar -password *** -port 8080",
            ),
            (
                "openssl enc -aes-256-cbc -pass pass:S3cret -in a",
                "openssl enc -aes-256-cbc -pass *** -in a",
            ),
            // A quoted value of several words goes whole.
            (
                "app --password \"S3cret with S3cret words\" --port 80",
                "app --password \"***\" --port 80",
            ),
            (
                "app --token='S3cret and S3cret' run",
                "app --token='***' run",
            ),
        ] {
            let out = command_line(line);
            assert!(!out.contains("S3cret"), "{line} -> {out}");
            assert_eq!(out, safe, "{line}");
        }
    }

    /// The controls of the test above: the same letters keep their values where no credential
    /// sits, so a line is not hidden wholesale.
    #[test]
    fn harmless_short_options_keep_their_values() {
        for line in [
            "mkdir -p /var/backups/shop",
            "ssh -p 2222 backup@host uptime",
            "ls -a /srv/www",
            "tar -pxzf /backup/site.tgz -C /srv",
            "docker run -p 8080:80 -w /app image",
            "sudo -u www-data php artisan schedule:run",
            "curl -H Accept:application/json -s http://127.0.0.1:3000/health",
            "curl -H \"Accept: text/plain\" http://127.0.0.1:3000/health",
            "nginx -g daemon off;",
            "proxy --upstream keycloak:8080 --listen 0.0.0.0:443",
        ] {
            assert_eq!(command_line(line), line);
        }
    }

    /// A process's arguments arrive unsplit: a header with spaces is one argument.
    #[test]
    fn whole_arguments_lose_their_credentials_too() {
        let args: Vec<String> = [
            "curl",
            "-H",
            "Authorization: Bearer S3cret",
            "-u",
            "admin:S3cret",
            "--proxy-user",
            "ops:S3cret",
            "https://host/x",
        ]
        .iter()
        .map(ToString::to_string)
        .collect();
        let safe = arguments(&args).join(" ");
        assert_eq!(
            safe,
            "curl -H Authorization:*** -u admin:*** --proxy-user ops:*** https://host/x"
        );
        assert!(!safe.contains("S3cret"));
        // An argument of one word answers one word.
        assert_eq!(arguments(&["/usr/sbin/mysqld".to_owned()]).len(), 1);
    }

    /// Credentials inside a word: a URL's user-info beside a secret-looking query, the pieces of
    /// a query string, a form body, mount options and a JSON object.
    #[test]
    fn pieces_inside_a_word_lose_their_values() {
        for (line, safe) in [
            (
                "curl -X POST https://admin:S3cret@ci.internal/job/deploy/build?token=S3cret",
                "curl -X POST https://***@ci.internal/job/deploy/build?token=***",
            ),
            (
                "curl https://ci.internal/build?delay=0&token=S3cret&cause=cron",
                "curl https://ci.internal/build?delay=0&token=***&cause=cron",
            ),
            (
                "curl -d \"grant_type=client_credentials&client_secret=S3cret\" https://h/token",
                "curl -d \"grant_type=client_credentials&client_secret=***\" https://h/token",
            ),
            (
                "mount -t cifs //nas/share /mnt -o username=backup,password=S3cret,uid=33",
                "mount -t cifs //nas/share /mnt -o username=backup,password=***,uid=33",
            ),
            (
                "curl -d '{\"username\":\"admin\",\"password\":\"S3cret\"}' https://h/login",
                "curl -d '{\"username\":\"admin\",\"password\":\"***\"}' https://h/login",
            ),
            (
                "curl -d '{\"pin\":S3cret,\"user\":\"ops\"}' https://h/login",
                "curl -d '{\"pin\":S3cret,\"user\":\"ops\"}' https://h/login",
            ),
            // JSON as it is usually written, with a space after the colon: the field's value is
            // the next word, or the words up to its closing quote.
            (
                "curl -d '{\"username\": \"admin\", \"password\": \"S3cret\"}' https://h/login",
                "curl -d '{\"username\": \"admin\", \"password\": \"***\"}' https://h/login",
            ),
            (
                "curl -d '{\"password\": \"S3cret and S3cret\", \"user\": \"ops\"}' https://h/login",
                "curl -d '{\"password\": \"***\", \"user\": \"ops\"}' https://h/login",
            ),
            (
                "curl -d '{\"password\" : \"S3cret\", \"user\": \"ops\"}' https://h/login",
                "curl -d '{\"password\" : \"***\", \"user\": \"ops\"}' https://h/login",
            ),
            (
                "curl -d '{\"password\" :\"S3cret\"}' https://h/login",
                "curl -d '{\"password\" :\"***\"}' https://h/login",
            ),
            (
                "curl -d '{\"api_key\": S3cret}' https://h/login",
                "curl -d '{\"api_key\": ***}' https://h/login",
            ),
            // A field's value that is an object or a list goes whole, to the bracket that closes
            // it: the secret inside may stand under a name that says nothing.
            (
                "curl -d '{\"password\": {\"value\": \"S3cret\"}, \"user\": \"ops\"}' https://h/login",
                "curl -d '{\"password\": ***, \"user\": \"ops\"}' https://h/login",
            ),
            (
                "curl -d '{\"tokens\": [\"S3cret\", \"S3cret\"], \"user\": \"ops\"}' https://h/login",
                "curl -d '{\"tokens\": ***, \"user\": \"ops\"}' https://h/login",
            ),
            (
                "curl -d '{\"credentials\":[{\"type\":\"password\",\"value\":\"S3cret\"}],\"user\":\"ops\"}' https://h/login",
                "curl -d '{\"credentials\":***,\"user\":\"ops\"}' https://h/login",
            ),
            (
                "curl -d '{\"credentials\": [{\"type\": \"password\", \"value\": \"S3cret\"}]}' https://h/login",
                "curl -d '{\"credentials\": ***}' https://h/login",
            ),
            // A bracket inside a string closes nothing.
            (
                "curl -d '{\"secret\": {\"a\": \"S3cret}\", \"b\": \"S3cret\"}, \"user\": \"ops\"}' https://h/login",
                "curl -d '{\"secret\": ***, \"user\": \"ops\"}' https://h/login",
            ),
            (
                "curl -d '{\"password\" : {\"value\": \"S3cret\"}}' https://h/login",
                "curl -d '{\"password\" : ***}' https://h/login",
            ),
            (
                "MYSQL_PWD=S3cret mysqldump shop",
                "MYSQL_PWD=*** mysqldump shop",
            ),
            // The value of a name that starts the word goes whole, separators and all.
            ("app --password=S3cret&x=S3cret,y", "app --password=***"),
            ("SECRET_KEY=S3cret,S3cret app", "SECRET_KEY=*** app"),
        ] {
            let out = command_line(line);
            // `pin` is not a secret-looking name: the control of the JSON rule.
            if !line.contains("\"pin\"") {
                assert!(!out.contains("S3cret"), "{line} -> {out}");
            }
            assert_eq!(out, safe, "{line}");
        }
    }

    /// Quotes that open late, close early or sit inside other quotes.
    #[test]
    fn quotes_end_a_hidden_value_where_they_close() {
        for (line, safe) in [
            (
                "curl -H Authorization:\"Bearer S3cret\" https://host/x",
                "curl -H Authorization:\"***\" https://host/x",
            ),
            (
                "curl -u admin:\"S3cret with S3cret\" https://host/x",
                "curl -u admin:\"***\" https://host/x",
            ),
            (
                "curl -u \"admin:S3cret\" https://host/x",
                "curl -u \"admin:***\" https://host/x",
            ),
            (
                "mysql --password=\"S3cret\"; echo done",
                "mysql --password=\"***\"; echo done",
            ),
            (
                "su -c \"mysql -uroot -p'S3cret'\" postgres; echo next",
                "su -c \"mysql -uroot -p'***'\" postgres; echo next",
            ),
            (
                "sh -c \"mysql -uroot -p S3cret\" && echo next",
                "sh -c \"mysql -uroot -p ***\" && echo next",
            ),
            (
                "sh -c \"PGPASSWORD=S3cret pg_dump shop\"",
                "sh -c \"PGPASSWORD=*** pg_dump shop\"",
            ),
            // A quote that never closes takes the rest of the line with it.
            ("app --password \"S3cret and S3cret", "app --password \"***"),
        ] {
            let out = command_line(line);
            assert!(!out.contains("S3cret"), "{line} -> {out}");
            assert_eq!(out, safe, "{line}");
        }
    }

    /// More programs with a one-letter credential option, and separators other than a colon.
    #[test]
    fn more_programs_lose_their_one_letter_credentials() {
        for (line, safe) in [
            (
                "7z a -pS3cret /backup/a.7z /srv",
                "7z a -p*** /backup/a.7z /srv",
            ),
            (
                "zip -P S3cret a.zip notes.txt",
                "zip -P *** a.zip notes.txt",
            ),
            (
                "xtrabackup --backup -uroot -pS3cret --target-dir=/b",
                "xtrabackup --backup -uroot -p*** --target-dir=/b",
            ),
            (
                "mosquitto_pub -h broker -u ops -P S3cret -t a -m b",
                "mosquitto_pub -h broker -u ops -P *** -t a -m b",
            ),
            ("snmpwalk -v2c -c S3cret host", "snmpwalk -v2c -c *** host"),
            ("http -a admin:S3cret GET host/x", "http -a *** GET host/x"),
            (
                "lftp -u backup,S3cret -e \"mirror /a /b\" ftp.host",
                "lftp -u *** -e \"mirror /a /b\" ftp.host",
            ),
            (
                "smbclient //nas/share -U backup%S3cret -c ls",
                "smbclient //nas/share -U *** -c ls",
            ),
            // A table called like another program does not end the first program's options.
            (
                "mysqldump shop date zip -pS3cret",
                "mysqldump shop date zip -p***",
            ),
        ] {
            let out = command_line(line);
            assert!(!out.contains("S3cret"), "{line} -> {out}");
            assert_eq!(out, safe, "{line}");
        }
    }

    /// The controls of the tests above: what is no credential stays.
    #[test]
    fn what_is_no_credential_stays() {
        for line in [
            // A user id and a group id.
            "docker exec -u 33:33 app php cron.php",
            "podman run --user 1000:1000 image",
            // `-u` as a plain switch: what follows has no colon.
            "rsync -au /srv/www backup:/data/www",
            "cp -u /a/x.conf /b/x.conf",
            // `--no-…` is a switch: the word after it is no value.
            "app --no-auth-warning ping",
            // The program is forgotten at a separator.
            "mysqldump shop | ssh -p 2222 backup@host dd of=/b/shop.sql",
            "mysqldump shop > /b/shop.sql; ssh -p 2222 backup@host uptime",
            // A program's name as the value of a naming option starts no program.
            "docker run --name mysql -p 3306:3306 image:8",
            "psql -h mysql -p 5432 shop",
            // `-P` is the port of a database client; its password option is the small letter.
            "mysql -h db -P 3306 shop",
            // Pieces and fields with names that are no secret.
            "curl -d '{\"username\": \"admin\", \"role\" : \"ops\"}' https://h/login",
            "curl -d '{\"owner\": {\"name\": \"ops\"}, \"tags\": [\"a\", \"b\"]}' https://h/login",
            "curl https://host/search?q=cron&page=2",
            "mount -o rw,uid=33,gid=33 /dev/sdb1 /mnt",
        ] {
            assert_eq!(command_line(line), line);
        }
    }

    /// An argument of several words, as a process list or a container gives it: the whole value
    /// of the option before it, or a line of its own.
    #[test]
    fn an_argument_of_several_words_is_a_value_or_a_line() {
        fn safe(args: &[&str]) -> String {
            let args: Vec<String> = args.iter().map(ToString::to_string).collect();
            arguments(&args).join(" ")
        }
        for (args, expected) in [
            (
                &["curl", "-H", "Cookie: a=1; sid=S3cret", "https://h/x"][..],
                "curl -H Cookie:*** https://h/x",
            ),
            (
                &[
                    "curl",
                    "-H",
                    "X-Api-Key: S3cret and S3cret",
                    "-s",
                    "https://h/x",
                ][..],
                "curl -H X-Api-Key:*** -s https://h/x",
            ),
            (
                &["app", "--password", "two S3cret words", "--port", "80"][..],
                "app --password *** --port 80",
            ),
            (
                &["curl", "-u", "admin:S3cret with S3cret", "https://h/x"][..],
                "curl -u admin:*** https://h/x",
            ),
            (
                &["sh", "-c", "mysqldump -pS3cret shop | gzip > /b/shop.gz"][..],
                "sh -c mysqldump -p*** shop | gzip > /b/shop.gz",
            ),
            // Nothing a script opens or announces reaches the next argument.
            (
                &["sh", "-c", "mysql --password", "positional", "-p", "22"][..],
                "sh -c mysql --password positional -p 22",
            ),
            (
                &["app", "--motd", "say \"hi", "--port", "80"][..],
                "app --motd say \"hi --port 80",
            ),
            // A quote or a bracket in an argument of one word is a plain character: the whole
            // word is the value.
            (
                &["app", "--password", "\"S3cret", "--port", "80"][..],
                "app --password *** --port 80",
            ),
            (&["mysql", "-p'ab'S3cret"][..], "mysql -p***"),
            (
                &["curl", "-d", "{\"password\": \"S3cret\"}", "https://h/x"][..],
                "curl -d {\"password\": \"***\"} https://h/x",
            ),
            (
                &["curl", "-u", "admin:/S3cret and S3cret", "https://h/x"][..],
                "curl -u admin:*** https://h/x",
            ),
            (&["mysql", "-pS3cret]", "shop"][..], "mysql -p*** shop"),
            // An argument of several words that is a plain value (a statement, a message, a
            // header that carries no credential) does not make the program forgotten.
            (
                &["mysql", "-e", "SHOW DATABASES", "-pS3cret"][..],
                "mysql -e SHOW DATABASES -p***",
            ),
            (
                &[
                    "mongosh",
                    "--eval",
                    "rs.initiate({_id: 'rs0'})",
                    "-u",
                    "root",
                    "-p",
                    "S3cret",
                ][..],
                "mongosh --eval rs.initiate({_id: 'rs0'}) -u root -p ***",
            ),
            (
                &[
                    "curl",
                    "-H",
                    "Accept: application/json",
                    "-b",
                    "sid=S3cret",
                    "https://h/x",
                ][..],
                "curl -H Accept: application/json -b *** https://h/x",
            ),
            // A credential header inside a script ends where its quote closes: the rest of the
            // script stays.
            (
                &[
                    "sh",
                    "-c",
                    "curl -fsS -H 'Authorization: Bearer S3cret' https://h/hook && exec node server.js --port 80",
                ][..],
                "sh -c curl -fsS -H 'Authorization:***' https://h/hook && exec node server.js --port 80",
            ),
        ] {
            let out = safe(args);
            assert!(!out.contains("S3cret"), "{args:?} -> {out}");
            assert_eq!(out, expected, "{args:?}");
        }
    }

    /// Quotes written `\"`, as they stand inside a double-quoted shell string (the usual way in
    /// a cron line, so that variables expand): a body's fields, a header, an option's value.
    #[test]
    fn quotes_escaped_inside_a_shell_string_are_quotes() {
        for (line, safe) in [
            (
                r#"curl -d "{\"username\":\"admin\",\"password\":\"S3cret\"}" https://h/login"#,
                r#"curl -d "{\"username\":\"admin\",\"password\":\"***\"}" https://h/login"#,
            ),
            (
                r#"curl -d "{\"password\": \"S3cret and S3cret\", \"user\": \"ops\"}" https://h/login"#,
                r#"curl -d "{\"password\": \"***\", \"user\": \"ops\"}" https://h/login"#,
            ),
            (
                r#"curl -d "{\"password\" : \"S3cret\"}" https://h/login"#,
                r#"curl -d "{\"password\" : \"***\"}" https://h/login"#,
            ),
            (
                r#"curl -d "{\"password\": {\"value\": \"S3cret\"}, \"user\": \"ops\"}" https://h/login"#,
                r#"curl -d "{\"password\": ***, \"user\": \"ops\"}" https://h/login"#,
            ),
            (
                r#"curl -d "{\"api_key\":\"$KEY\",\"token\":\"S3cret\"}" https://h/login"#,
                r#"curl -d "{\"api_key\":\"***\",\"token\":\"***\"}" https://h/login"#,
            ),
            // An object that never closes ends with the shell string around it.
            (
                r#"curl -d "{\"password\": {\"value\": \"S3cret\"" https://h/login"#,
                r#"curl -d "{\"password\": ***" https://h/login"#,
            ),
            (
                r#"sh -c "curl -H \"X-Api-Key: S3cret\" https://h/x && echo done""#,
                r#"sh -c "curl -H \"X-Api-Key:***\" https://h/x && echo done""#,
            ),
            (
                r#"sh -c "mysql --password \"S3cret and S3cret\" shop""#,
                r#"sh -c "mysql --password \"***\" shop""#,
            ),
            (
                r#"sh -c "mysql -p\"S3cret\" shop""#,
                r#"sh -c "mysql -p\"***\" shop""#,
            ),
        ] {
            let out = command_line(line);
            assert!(!out.contains("S3cret"), "{line} -> {out}");
            assert_eq!(out, safe, "{line}");
        }
        // The controls: what holds no credential comes out as it went in, backslashes and all.
        for line in [
            r#"sh -c "echo \"hello world\" > /tmp/x""#,
            r#"curl -d "{\"username\":\"admin\",\"role\":\"ops\"}" https://h/login"#,
            r#"grep "a\\b" /var/log/app.log"#,
            r#"find /srv -name "*.log" -exec sh -c "gzip \"$1\"" _ {} \;"#,
        ] {
            assert_eq!(command_line(line), line);
        }
        // As a process's argument (the shell has taken its own quotes off).
        let args: Vec<String> = ["curl", "-d", r#"{\"password\": \"S3cret\"}"#, "https://h/x"]
            .iter()
            .map(ToString::to_string)
            .collect();
        assert_eq!(
            arguments(&args).join(" "),
            r#"curl -d {\"password\": \"***\"} https://h/x"#
        );
    }

    /// An apostrophe inside a single-quoted string, written the shell's way (the string closes,
    /// an apostrophe, the string opens again): the value around it goes on. So does a value
    /// into which the shell joins another string.
    #[test]
    fn a_string_the_shell_closes_and_reopens_is_one_value() {
        for (line, safe) in [
            (
                r#"curl -d '{"password": "it'"'"'s S3cret"}' https://h/login"#,
                r#"curl -d '{"password": "***"}' https://h/login"#,
            ),
            (
                r#"curl -d '{"password": "it'\''s S3cret", "user": "ops"}' https://h/login"#,
                r#"curl -d '{"password": "***", "user": "ops"}' https://h/login"#,
            ),
            (
                r#"curl -d '{"password": {"v": "it'"'"'s S3cret"}}' https://h/login"#,
                r#"curl -d '{"password": ***}' https://h/login"#,
            ),
            (
                r#"curl -d '{"token": {"v": '"$T"', "w": "S3cret"}}' https://h/login"#,
                r#"curl -d '{"token": ***}' https://h/login"#,
            ),
            // An object that never closes still ends where the shell string around it ends.
            (
                r#"curl -d '{"password": {"value": "S3cret"' https://h/login"#,
                r#"curl -d '{"password": ***' https://h/login"#,
            ),
            (
                r#"sh -c 'curl -d "{\"password\": {\"v\": \"S3cret\"" https://h/x'; echo done"#,
                r#"sh -c 'curl -d "{\"password\": ***" https://h/x'; echo done"#,
            ),
        ] {
            let out = command_line(line);
            assert!(!out.contains("S3cret"), "{line} -> {out}");
            assert_eq!(out, safe, "{line}");
        }
        // The controls: such apostrophes come out as they went in.
        for line in [
            r#"echo 'it'"'"'s fine' > /tmp/x"#,
            r"echo 'it'\''s fine' > /tmp/x",
            r#"curl -d '{"note": "it'"'"'s fine", "user": "ops"}' https://h/login"#,
        ] {
            assert_eq!(command_line(line), line);
        }
    }

    /// A field's value that is an object, in a process's argument: hidden to the bracket that
    /// closes it, and never past the argument's end.
    #[test]
    fn an_object_in_an_argument_goes_whole_and_ends_with_its_argument() {
        let safe = |args: &[&str]| {
            let args: Vec<String> = args.iter().map(ToString::to_string).collect();
            arguments(&args).join(" ")
        };
        let closed = safe(&[
            "curl",
            "-d",
            "{\"password\": {\"value\": \"S3cret\"}, \"user\": \"ops\"}",
            "https://h/x",
        ]);
        assert_eq!(
            closed,
            "curl -d {\"password\": ***, \"user\": \"ops\"} https://h/x"
        );
        // An object that never closes hides the rest of its argument, and nothing after it.
        let open = safe(&[
            "curl",
            "-d",
            "{\"password\": {\"value\": \"S3cret\"",
            "https://h/x",
        ]);
        assert_eq!(open, "curl -d {\"password\": *** https://h/x");
    }

    /// What stands right after a closing quote: more of the same value, or its end.
    #[test]
    fn a_value_goes_on_after_its_quote_closes_unless_something_ends_it() {
        for (line, safe) in [
            // The shell's way to put a quote inside a quoted password.
            ("mysql -p'S3'\"'\"'S3cret' shop", "mysql -p'***' shop"),
            (
                "app --password \"S3cret with\"S3cret --port 80",
                "app --password \"***\" --port 80",
            ),
            (
                "curl -u admin:'S3c'S3cret https://h/x",
                "curl -u admin:'***' https://h/x",
            ),
            ("TOKEN=\"abc\"S3cret app", "TOKEN=\"***\" app"),
            // A bracket after an unquoted value may be the value's own last character.
            ("mysql -pS3cret] shop", "mysql -p*** shop"),
            // An address is no program, so a user option after it still names a user.
            (
                "curl -s https://repo.internal/repository/install -u admin:S3cret",
                "curl -s https://repo.internal/repository/install -u admin:***",
            ),
            (
                "curl -o /usr/local/bin/date -u admin:S3cret https://h/x",
                "curl -o /usr/local/bin/date -u admin:*** https://h/x",
            ),
            (
                "redis-cli -a S3cret --no-auth-warning ping",
                "redis-cli -a *** --no-auth-warning ping",
            ),
            // After a quote closed, a comma or a bracket is more of an option's value.
            ("mysql -p'S3c',S3cret shop", "mysql -p'***' shop"),
            ("mysql -p'S3c']S3cret shop", "mysql -p'***' shop"),
            ("PASSWORD='S3c',S3cret app", "PASSWORD='***' app"),
            (
                "app --password \"S3c S3cret\",S3cret --port 80",
                "app --password \"***\" --port 80",
            ),
            // An escaped quote does not close a string.
            (
                "curl -d '{\"password\":\"S3\\\",S3cret\",\"user\":\"ops\"}' https://h/login",
                "curl -d '{\"password\":\"***\",\"user\":\"ops\"}' https://h/login",
            ),
            // A password may start with `/`: what follows a user's colon always goes, so the
            // place a copy goes to after a plain `-u` goes with it.
            (
                "curl -u admin:/S3cret https://h/x",
                "curl -u admin:*** https://h/x",
            ),
            (
                "wget --user=admin:/S3cret https://h/x",
                "wget --user=admin:*** https://h/x",
            ),
            (
                "rsync -a -u backup:/S3cret/www /srv/www",
                "rsync -a -u backup:*** /srv/www",
            ),
        ] {
            let out = command_line(line);
            assert!(!out.contains("S3cret"), "{line} -> {out}");
            assert_eq!(out, safe, "{line}");
        }
        // The control: what ends a value is kept (a closing quote, a `;`, the next piece).
        for (line, safe) in [
            (
                "sh -c \"mysql -uroot -p'x'\"; echo next",
                "sh -c \"mysql -uroot -p'***'\"; echo next",
            ),
            (
                "curl -d '{\"password\":\"x\",\"user\":\"ops\"}' https://h/login",
                "curl -d '{\"password\":\"***\",\"user\":\"ops\"}' https://h/login",
            ),
        ] {
            assert_eq!(command_line(line), safe, "{line}");
        }
    }
}
