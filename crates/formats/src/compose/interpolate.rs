//! A stack's `ports` read after interpolation (spec 083 / H62, plan §4), in Compose's order: the
//! person's values, then the repository's `.env`, then the file's inline default, then the sample
//! file (`.env.example`) last, only for what nothing else gave. Only the variables a `ports` entry
//! names are looked up, in memory; only the port is kept (its numbers, and a host address and a
//! protocol, each checked), with a note of the source that gave each variable (never its value).
//! Every other value stays as written (H37 interpolates the rest).

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::net::IpAddr;

use serde::Serialize;
use serde_json::{Map, Value};

use super::{interpolates, port};
use crate::Finding;

/// The values a stack's `ports` are read with ([`super::read_yaml_with`]).
#[derive(Clone, Default, PartialEq, Eq)]
pub struct Variables {
    /// The person's own values: first.
    pub given: BTreeMap<String, String>,
    /// The repository's `.env`, as its text, when it has one: next, as Compose reads it.
    pub dotenv: Option<String>,
    /// The repository's sample of it (`.env.example`), as its text: last, only for a variable
    /// nothing else gave, and then a guess.
    pub sample: Option<String>,
}

impl fmt::Debug for Variables {
    /// The names given and which files there are, never a value: they may be secrets.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Variables")
            .field("given", &self.given.keys().collect::<Vec<_>>())
            .field("dotenv", &self.dotenv.is_some())
            .field("sample", &self.sample.is_some())
            .finish()
    }
}

/// Which source gave a variable its value. In JSON, one shape for every source: its name in
/// `source`, beside the variable, and a replacement's setter in `set_by` beside it (`"source":
/// "replacement", "set_by": "given"`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(tag = "source", rename_all = "snake_case")]
pub enum Source {
    /// The person's values.
    Given,
    /// The repository's `.env`.
    Dotenv,
    /// The file's inline default (`${VAR:-default}`, `${VAR-default}`).
    Default,
    /// The file's own word for a variable that is set (`${VAR:+word}`, `${VAR+word}`), and the
    /// source that set it.
    Replacement {
        /// The person's values or `.env` (the sample file alone gives [`Source::Sample`]).
        set_by: Setter,
    },
    /// The sample file: a guess, since nothing else gave the variable a value.
    Sample,
}

/// The source that set a variable the file's own word replaces ([`Source::Replacement`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Setter {
    /// The person's values.
    Given,
    /// The repository's `.env`.
    Dotenv,
}

impl Source {
    /// As a finding or a report says it (`the file's default`).
    #[must_use]
    pub const fn said(self) -> &'static str {
        match self {
            Self::Given => "the values given",
            Self::Dotenv => "`.env`",
            Self::Default => "the file's default",
            Self::Replacement {
                set_by: Setter::Given,
            } => {
                "the file's word for it, since the values given set it (`${VAR:+word}` or \
                 `${VAR+word}`)"
            }
            Self::Replacement {
                set_by: Setter::Dotenv,
            } => "the file's word for it, since `.env` sets it (`${VAR:+word}` or `${VAR+word}`)",
            Self::Sample => "the sample file (a guess)",
        }
    }
}

/// A variable a `ports` entry named, and the source that gave its value (never the value: only
/// the port it makes is kept, in the service's `ports`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Interpolated {
    /// The entry (`services.web.ports.0`).
    pub path: String,
    /// The variable.
    pub variable: String,
    /// Where its value came from (`source`, and `set_by` for a replacement, beside the variable).
    #[serde(flatten)]
    pub source: Source,
}

/// Why the reader without values publishes no port from an entry with a variable.
const NO_VALUES: &str = "interpolation (`$VAR`, `${VAR}`) is resolved by spec H37";

/// `service`'s `ports` entries written with a variable. With `variables`, each is replaced by its
/// value once interpolated, and `interpolated` says which source gave each variable. Without, or
/// when an entry cannot be (a variable with no value, a required one unset, not a port), a
/// finding at it says why and nothing is published: no port is ever read from text with a `$`
/// left in it, nor guessed. The container port the file writes with no variable is kept,
/// unpublished, as Compose runs it (an unset variable is blank, and `:5432` publishes on a port
/// the host picks), and a long form's published port too when no variable is in its port or its
/// host address; an entry whose container side has a variable is dropped. Each entry whose
/// variables gave no port is in `unresolved`, by its key path.
pub(super) fn ports(
    service: &mut Value,
    path: &str,
    variables: Option<&Variables>,
    findings: &mut Vec<Finding>,
    interpolated: &mut Vec<Interpolated>,
    unresolved: &mut BTreeSet<String>,
) {
    let Some(Value::Array(entries)) = service.get_mut("ports") else {
        return;
    };
    for (i, entry) in entries.iter_mut().enumerate() {
        if !written_with_variables(entry) {
            continue;
        }
        let at = format!("{path}.ports.{i}");
        let read = variables.map_or_else(|| Err(NO_VALUES.to_owned()), |v| resolve(entry, v));
        match read {
            Ok((value, used)) => {
                *entry = value;
                interpolated.extend(used.into_iter().map(|(variable, source)| Interpolated {
                    path: at.clone(),
                    variable,
                    source,
                }));
            }
            Err(why) => {
                let message = if let Some((kept, said)) = container(entry) {
                    *entry = kept;
                    format!("{why}; {said}")
                } else {
                    *entry = Value::Null;
                    format!("{why}: no port is read from it")
                };
                unresolved.insert(at.clone());
                findings.push(Finding::unsupported(at, message));
            }
        }
    }
}

/// `entry`'s container side when the file writes it with no variable, strictly a port (or a range)
/// with a protocol Compose knows, if any: the entry as kept, unpublished, and what is kept, as the
/// finding says it. None when the container side has a variable, or is no port. A long-form entry
/// keeps the published port the file writes too when no variable chooses its address: a host taken
/// from a variable never leaves it published on every interface.
fn container(entry: &Value) -> Option<(Value, String)> {
    let unpublished = |target: &str| {
        format!("only the container port the file writes ({target}) is kept, unpublished")
    };
    match entry {
        Value::String(text) => {
            let (target, protocol) = container_text(text)?;
            if !a_port_or_range(target) || !protocol.is_none_or(a_protocol) {
                return None;
            }
            let kept = protocol.map_or_else(|| target.to_owned(), |p| format!("{target}/{p}"));
            Some((Value::String(kept), unpublished(target)))
        }
        Value::Object(map) => {
            let target = literal_port(map.get("target")?)?;
            let mut kept = Map::new();
            kept.insert("target".into(), Value::from(target));
            let protocol = match map.get("protocol") {
                Some(protocol) => Some(protocol.as_str().filter(|p| a_protocol(p))?),
                None => None,
            };
            if let Some(protocol) = protocol {
                kept.insert("protocol".into(), Value::from(protocol));
            }
            let host = match map.get("host_ip") {
                None => Some(None),
                Some(Value::String(host)) if host.is_empty() => Some(None),
                Some(Value::String(host)) if an_address(host) => Some(Some(host.as_str())),
                Some(_) => None,
            };
            let published = map.get("published").and_then(literal_port);
            let (Some(host), Some(published)) = (host, published) else {
                return Some((Value::Object(kept), unpublished(&target.to_string())));
            };
            kept.insert("published".into(), Value::from(published));
            if let Some(host) = host {
                kept.insert("host_ip".into(), Value::from(host));
            }
            let written = format!(
                "{}{published}:{target}{}",
                host.map_or_else(String::new, |h| format!("{h}:")),
                protocol.map_or_else(String::new, |p| format!("/{p}"))
            );
            Some((
                Value::Object(kept),
                format!("the port the file writes ({written}) is kept"),
            ))
        }
        _ => None,
    }
}

/// A long-form port the file writes with no variable: a number, or a text that is one.
fn literal_port(value: &Value) -> Option<u16> {
    match value {
        Value::Number(n) => u16::try_from(n.as_u64()?).ok(),
        Value::String(text) => a_port(text),
        _ => None,
    }
}

/// A short-form entry's container side: the text after its last `:` and before its `/`, both
/// outside any `${…}`, and the protocol after that `/`. None when a `${` is never closed.
fn container_text(text: &str) -> Option<(&str, Option<&str>)> {
    let bytes = text.as_bytes();
    let (mut start, mut slash, mut i) = (0, None, 0);
    while i < bytes.len() {
        match (bytes[i], bytes.get(i + 1)) {
            (b'$', Some(b'{')) => {
                i += text[i..].find('}')? + 1;
                continue;
            }
            (b'$', Some(b'$')) => i += 1,
            (b':', _) if slash.is_none() => start = i + 1,
            (b'/', _) if slash.is_none() => slash = Some(i),
            _ => {}
        }
        i += 1;
    }
    let end = slash.unwrap_or(text.len());
    Some((&text[start..end], slash.map(|s| &text[s + 1..])))
}

/// `text` as a port: digits only (no sign, no space), at most 65535.
fn a_port(text: &str) -> Option<u16> {
    if text.is_empty() || !text.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    text.parse().ok()
}

/// `N` or `N-M` with `M` ≥ `N`, each a port.
fn a_port_or_range(text: &str) -> bool {
    match text.split_once('-') {
        None => a_port(text).is_some(),
        Some((low, high)) => {
            matches!((a_port(low), a_port(high)), (Some(low), Some(high)) if high >= low)
        }
    }
}

/// An IP address, an IPv6 one in brackets or not.
fn an_address(host: &str) -> bool {
    let host = host
        .strip_prefix('[')
        .and_then(|h| h.strip_suffix(']'))
        .unwrap_or(host);
    host.parse::<IpAddr>().is_ok()
}

/// A host address once interpolated: an IP address, or none (empty), which binds every interface,
/// as Compose reads it. A reader of the services checks a port's host address with it too (spec
/// 083).
#[must_use]
pub fn a_host(host: &str) -> bool {
    host.is_empty() || an_address(host)
}

/// A protocol Compose knows for a port. A reader of the services checks a port's protocol with it
/// too (spec 083).
#[must_use]
pub fn a_protocol(protocol: &str) -> bool {
    matches!(protocol, "tcp" | "udp")
}

/// The variables `service`'s `ports` entries name, with values or without (spec 083): the only ones
/// [`resolve`] looks up, so a caller asks the person for these alone. Names, in Compose's syntax
/// (`$VAR`, `${VAR…}`; `$$` writes a `$`); a text that is no interpolation Compose reads names what
/// it names up to there, and a name it then never looks up is harmless.
pub(super) fn port_variables(service: &Value, names: &mut BTreeSet<String>) {
    let Some(Value::Array(entries)) = service.get("ports") else {
        return;
    };
    for entry in entries {
        named(entry, names);
    }
}

/// The variables the texts of `entry` name.
fn named(entry: &Value, names: &mut BTreeSet<String>) {
    match entry {
        Value::String(text) => {
            let mut rest = text.as_str();
            while let Some(at) = rest.find('$') {
                let after = &rest[at + 1..];
                if let Some(next) = after.strip_prefix('$') {
                    rest = next;
                } else if let Some(body) = after.strip_prefix('{') {
                    let len = name_len(body);
                    if len > 0 {
                        names.insert(body[..len].to_owned());
                    }
                    rest = body.find('}').map_or("", |end| &body[end + 1..]);
                } else {
                    let len = name_len(after);
                    if len > 0 {
                        names.insert(after[..len].to_owned());
                    }
                    rest = &after[len..];
                }
            }
        }
        Value::Object(map) => map.values().for_each(|item| named(item, names)),
        _ => {}
    }
}

/// Whether a text of `entry` interpolates (a `$` that is not a `$$`).
fn written_with_variables(entry: &Value) -> bool {
    match entry {
        Value::String(text) => interpolates(text),
        Value::Object(map) => map.values().any(written_with_variables),
        _ => false,
    }
}

/// Whether any text of `value` holds a `$`.
fn has_dollar(value: &Value) -> bool {
    match value {
        Value::String(text) => text.contains('$'),
        Value::Object(map) => map.values().any(has_dollar),
        _ => false,
    }
}

/// The variables used, each once, with the source that gave it.
type Used = Vec<(String, Source)>;

/// `entry` once interpolated, strictly a port; or why it is not one.
fn resolve(entry: &Value, variables: &Variables) -> Result<(Value, Used), String> {
    let mut used = Used::new();
    let value = match entry {
        Value::String(text) => Value::String(substitute(text, variables, &mut used)?),
        Value::Object(map) => {
            let mut out = Map::new();
            for (key, item) in map {
                let item = match item {
                    Value::String(text) => {
                        let text = substitute(text, variables, &mut used)?;
                        if matches!(key.as_str(), "target" | "published") {
                            // A number once read, as the long form writes it.
                            Value::from(a_port(&text).ok_or_else(|| not_a_port(&used))?)
                        } else {
                            Value::String(text)
                        }
                    }
                    other => other.clone(),
                };
                out.insert(key.clone(), item);
            }
            Value::Object(out)
        }
        _ => return Err(not_a_port(&used)),
    };
    if !has_dollar(&value) && strictly_a_port(&value) {
        Ok((value, used))
    } else {
        Err(not_a_port(&used))
    }
}

/// Whether `value`, an entry once interpolated, is strictly a port: every part that names a port is
/// one (or a range), a host address is an IP address (or empty: every interface) and a protocol
/// `tcp` or `udp`. The reader of a file with no variable leaves out a part it cannot read; text
/// made from a variable is checked, never guessed.
fn strictly_a_port(value: &Value) -> bool {
    if port(value).is_none() {
        return false;
    }
    match value {
        Value::String(text) => {
            let (spec, protocol) = text
                .split_once('/')
                .map_or((text.as_str(), None), |(s, p)| (s, Some(p)));
            let parts: Vec<&str> = spec.rsplitn(3, ':').collect();
            protocol.is_none_or(a_protocol)
                && match parts.as_slice() {
                    [target] => a_port_or_range(target),
                    [target, published] => a_port_or_range(target) && a_port_or_range(published),
                    // `127.0.0.1::80`: the host picks the port.
                    [target, published, host] => {
                        a_port_or_range(target)
                            && (published.is_empty() || a_port_or_range(published))
                            && a_host(host)
                    }
                    _ => false,
                }
        }
        Value::Object(map) => {
            let a_number = |key: &str| {
                map.get(key)
                    .is_none_or(|v| v.as_u64().is_some_and(|n| u16::try_from(n).is_ok()))
            };
            let a_text = |key: &str, check: fn(&str) -> bool| {
                map.get(key).is_none_or(|v| v.as_str().is_some_and(check))
            };
            map.contains_key("target")
                && a_number("target")
                && a_number("published")
                && a_text("host_ip", a_host)
                && a_text("protocol", a_protocol)
        }
        _ => false,
    }
}

/// The most variables a finding names: the first, then how many more.
const NAMED_MAX: usize = 4;

/// Why an entry once interpolated is no port, with the variables that gave it a value, if any (one
/// unset under `:+` gives none): the first [`NAMED_MAX`], each as a refusal shows the file's text
/// ([`ever_one_yaml::shown`]), then how many more.
fn not_a_port(used: &Used) -> String {
    if used.is_empty() {
        return "not a port once interpolated".to_owned();
    }
    let mut from: Vec<String> = used
        .iter()
        .take(NAMED_MAX)
        .map(|(name, source)| format!("`{}` from {}", ever_one_yaml::shown(name), source.said()))
        .collect();
    if used.len() > NAMED_MAX {
        from.push(format!("{} more", used.len() - NAMED_MAX));
    }
    format!("not a port once interpolated ({})", from.join(", "))
}

/// What `text` reads as once its variables are replaced (Compose's syntax: `$VAR`, `${VAR}`,
/// `${VAR:-default}`, `${VAR-default}`, `${VAR:?message}`, `${VAR?message}`, `${VAR:+other}`,
/// `${VAR+other}`, and `$$` for a `$`).
fn substitute(text: &str, variables: &Variables, used: &mut Used) -> Result<String, String> {
    let mut out = String::new();
    let mut rest = text;
    while let Some(at) = rest.find('$') {
        out.push_str(&rest[..at]);
        let after = &rest[at + 1..];
        if let Some(next) = after.strip_prefix('$') {
            out.push('$');
            rest = next;
        } else if let Some(body) = after.strip_prefix('{') {
            let end = body
                .find('}')
                .ok_or_else(|| unreadable("a `${` never closed"))?;
            out.push_str(&braced(&body[..end], variables, used)?);
            rest = &body[end + 1..];
        } else {
            let len = name_len(after);
            if len == 0 {
                return Err(unreadable(
                    "a `$` with no name after it (`$$` writes a `$`)",
                ));
            }
            let name = &after[..len];
            out.push_str(&value_of(name, "", "", variables, used)?);
            rest = &after[len..];
        }
    }
    out.push_str(rest);
    Ok(out)
}

/// Why an interpolation is not read: `what` names the case.
fn unreadable(what: &str) -> String {
    format!("an interpolation Compose does not read: {what}")
}

/// The length of the variable name `text` starts with (0: none).
fn name_len(text: &str) -> usize {
    text.char_indices()
        .find(|&(i, c)| !(c == '_' || c.is_ascii_alphabetic() || (i > 0 && c.is_ascii_digit())))
        .map_or(text.len(), |(i, _)| i)
}

/// `${…}`'s inside: a name, then an operator and its word, if any.
fn braced(body: &str, variables: &Variables, used: &mut Used) -> Result<String, String> {
    let len = name_len(body);
    if len == 0 {
        return Err(unreadable(
            "a name that is not one in `${…}` (a letter or `_` first, then letters, digits or \
             `_`)",
        ));
    }
    let (name, rest) = body.split_at(len);
    let (op, word) = if rest.is_empty() {
        ("", "")
    } else {
        [":-", ":?", ":+", "-", "?", "+"]
            .into_iter()
            .find_map(|op| rest.strip_prefix(op).map(|word| (op, word)))
            .ok_or_else(|| {
                unreadable(&format!(
                    "an operator it does not know in `${{{}…}}` (it reads `:-`, `-`, `:?`, `?`, \
                     `:+` and `+`)",
                    ever_one_yaml::shown(name)
                ))
            })?
    };
    if word.contains('$') {
        return Err(format!(
            "a variable in a default or a message (`{}`'s) is not read here",
            ever_one_yaml::shown(name)
        ));
    }
    value_of(name, op, word, variables, used)
}

/// Who gave the file's word under `:+` or `+`, when `source` set the variable: the file, noted
/// with the source that set it, unless only the sample file set it (a guess).
const fn replaced(source: Source) -> Source {
    match source {
        Source::Given => Source::Replacement {
            set_by: Setter::Given,
        },
        Source::Dotenv => Source::Replacement {
            set_by: Setter::Dotenv,
        },
        // The sample file; nothing else sets a variable.
        other => other,
    }
}

/// `name`'s value under `op` (`""` for none), from the first source that has it.
fn value_of(
    name: &str,
    op: &str,
    word: &str,
    variables: &Variables,
    used: &mut Used,
) -> Result<String, String> {
    let set = variables
        .given
        .get(name)
        .map(|v| (v.clone(), Source::Given))
        .or_else(|| {
            variables
                .dotenv
                .as_deref()
                .and_then(|text| env_value(text, name))
                .map(|v| (v, Source::Dotenv))
        });
    // The sample file fills only what nothing else did, and an empty value there is none.
    let sample = || {
        variables
            .sample
            .as_deref()
            .and_then(|text| env_value(text, name))
            .filter(|v| !v.is_empty())
            .map(|v| (v, Source::Sample))
    };
    let chosen = match op {
        ":-" => match set {
            Some((v, s)) if !v.is_empty() => Some((v, s)),
            _ => Some((word.to_owned(), Source::Default)),
        },
        "-" => set.or_else(|| Some((word.to_owned(), Source::Default))),
        // Set but empty is refused, as Compose does; the sample only fills an unset variable.
        ":?" => match set {
            Some((v, _)) if v.is_empty() => None,
            None => sample(),
            set => set,
        },
        // The file's own word, when the variable is set: noted as the file's, or as the sample's
        // guess when only the sample sets it.
        ":+" => match set.or_else(sample) {
            Some((v, s)) if !v.is_empty() => Some((word.to_owned(), replaced(s))),
            _ => return Ok(String::new()),
        },
        "+" => match set.or_else(sample) {
            Some((_, s)) => Some((word.to_owned(), replaced(s))),
            None => return Ok(String::new()),
        },
        // `""` and `?`.
        _ => set.or_else(sample),
    };
    match chosen {
        Some((value, source)) => {
            if !used.iter().any(|(n, s)| n == name && *s == source) {
                used.push((name.to_owned(), source));
            }
            Ok(value)
        }
        // The name and the file's own message as a refusal shows the file's text: escaped, and cut.
        None if op.ends_with('?') => Err(format!(
            "`{}` is required and has no value{}",
            ever_one_yaml::shown(name),
            if word.is_empty() {
                String::new()
            } else {
                format!(" (the file says: {})", ever_one_yaml::shown(word))
            }
        )),
        None => Err(format!(
            "`{}` has no value (none given, none in `.env`, no default in the file, none in the \
             sample file)",
            ever_one_yaml::shown(name)
        )),
    }
}

/// `name`'s value in a `.env` text (`NAME=value`, `export NAME=value`, quoted or not; the last
/// line wins, as Compose reads it). Only the line naming `name` is read: nothing else is copied.
fn env_value(text: &str, name: &str) -> Option<String> {
    let mut found = None;
    for line in text.lines() {
        let line = line.trim_start();
        let line = line.strip_prefix("export ").map_or(line, str::trim_start);
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        if key.trim_end() == name {
            found = Some(unquote(value.trim()));
        }
    }
    found
}

/// A `.env` value without its quotes, or an unquoted one without its ` #` comment.
fn unquote(value: &str) -> String {
    for quote in ['"', '\''] {
        if let Some(inner) = value
            .strip_prefix(quote)
            .and_then(|v| v.find(quote).map(|end| &v[..end]))
        {
            return inner.to_owned();
        }
    }
    value
        .split_once(" #")
        .map_or(value, |(v, _)| v)
        .trim_end()
        .to_owned()
}
