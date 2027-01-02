//! What is never in a package (spec 089 decision 37, S6 §2): files by their name, what version
//! control keeps (left out, not refused), and values that look like secrets. Those are the shapes
//! the redaction hides in text it knows no secret of (`secrets::redact::scrub_key_shapes`), and by
//! `secrets::looks` a URL with a password or a value under a secret's name. A value that only
//! looks like one is an alarm a person may clear by its digest and a reason; a file kept out by its
//! name is never cleared.

use std::collections::BTreeSet;

use ever_one_secrets_api::looks::{secret_name, secret_value};
use ever_one_secrets_api::redact::scrub_key_shapes;
use sha2::{Digest as _, Sha256};

/// `secret_value`'s answer for a URL with a password.
const URL_PASSWORD: &str = "a URL with a password in it";

/// A value that looks like a secret.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct Alarm {
    /// The line it stands on, from 1.
    pub(crate) line: usize,
    /// `private_key`, `key_shape`, `url_password` or `secret_value`.
    pub(crate) reason: &'static str,
    /// What it looks like, in words: never the value.
    pub(crate) why: &'static str,
    /// `sha256:` of the value: what a person clears it by.
    pub(crate) digest: String,
}

/// `sha256:` and the 64 digits of `bytes`.
pub(crate) fn digest_of(bytes: &[u8]) -> String {
    format!("sha256:{}", hex::encode(Sha256::digest(bytes)))
}

/// Why a file of this name is never in a package, if it is: its reason and a sentence.
pub(crate) fn kept_out(name: &str) -> Option<(&'static str, &'static str)> {
    let lower = name.to_ascii_lowercase();
    if lower.starts_with(".env") {
        return Some((
            "env_file",
            "An environment file (`.env…`) is never in a package; values reach the app at run time.",
        ));
    }
    if matches!(
        lower.as_str(),
        "id_rsa" | "id_dsa" | "id_ecdsa" | "id_ed25519"
    ) || [".p12", ".pfx", ".jks", ".keystore", ".key"]
        .iter()
        .any(|end| lower.ends_with(end))
    {
        return Some((
            "key_file",
            "A private key or a key store is never in a package.",
        ));
    }
    None
}

/// Whether a folder or file of this name belongs to version control: it is left out of a package.
pub(crate) fn version_control(name: &str) -> bool {
    [".git", ".hg", ".svn", ".bzr"]
        .iter()
        .any(|folder| name.eq_ignore_ascii_case(folder))
}

/// How much of a file that is not UTF-8 is read for alarms.
const LOSSY_BYTES: usize = 16 * 1024 * 1024;

/// The alarms in a file. A file that is not UTF-8 (a Latin-1 configuration, a stray UTF-16 file,
/// an image) is read as text as well as it goes, its first [`LOSSY_BYTES`] only, for the rules
/// specific enough not to fire on noise: a private key, the shape of a credential and a URL with a
/// password. A value under a secret's name counts only in UTF-8 text.
pub(crate) fn alarms(bytes: &[u8]) -> Vec<Alarm> {
    let head = &bytes[..bytes.len().min(LOSSY_BYTES)];
    // UTF-16 of ASCII text is valid UTF-8 too, its every other byte a zero: it is looked for first.
    if let Some(text) = utf16(head) {
        return alarms_in(&text, false);
    }
    if let Ok(text) = std::str::from_utf8(bytes) {
        alarms_in(text, true)
    } else {
        alarms_in(&String::from_utf8_lossy(head), false)
    }
}

/// The text of UTF-16 bytes, when a byte order mark or the zero bytes of the first characters say
/// they are; what does not decode is replaced.
fn utf16(bytes: &[u8]) -> Option<String> {
    let decode = |little: bool, body: &[u8]| -> String {
        let (pairs, _) = body.as_chunks::<2>();
        let units = pairs.iter().map(|&pair| {
            if little {
                u16::from_le_bytes(pair)
            } else {
                u16::from_be_bytes(pair)
            }
        });
        char::decode_utf16(units)
            .map(|c| c.unwrap_or(char::REPLACEMENT_CHARACTER))
            .collect()
    };
    let head = &bytes[..bytes.len().min(512)];
    let zero_at = |odd: bool| {
        head.len() >= 4
            && head
                .iter()
                .skip(usize::from(odd))
                .step_by(2)
                .all(|b| *b == 0)
    };
    match bytes {
        [0xff, 0xfe, body @ ..] => Some(decode(true, body)),
        [0xfe, 0xff, body @ ..] => Some(decode(false, body)),
        _ if zero_at(true) => Some(decode(true, bytes)),
        _ if zero_at(false) => Some(decode(false, bytes)),
        _ => None,
    }
}

/// The alarms in `text`; a value under a secret's name only when `by_name`.
fn alarms_in(text: &str, by_name: bool) -> Vec<Alarm> {
    let mut found = Vec::new();
    let mut seen = BTreeSet::new();
    let mut raise = |line: usize, reason, why, value: &str| {
        let digest = digest_of(value.as_bytes());
        if seen.insert(digest.clone()) {
            found.push(Alarm {
                line,
                reason,
                why,
                digest,
            });
        }
    };
    let lines: Vec<&str> = text.lines().collect();
    let mut at = 0;
    while at < lines.len() {
        let line = lines[at];
        if line.contains("-----BEGIN") && line.contains("PRIVATE KEY") {
            // The whole block is the value: two keys of one kind never share a digest.
            let end = (at..lines.len())
                .find(|n| lines[*n].contains("-----END"))
                .unwrap_or(lines.len() - 1);
            raise(
                at + 1,
                "private_key",
                "a private key",
                &lines[at..=end].join("\n"),
            );
            at = end + 1;
            continue;
        }
        let tokens = line.split(|c: char| c.is_whitespace() || "\"'`()<>[]{},;".contains(c));
        for token in tokens {
            if token.contains("://") && secret_value(token) == Some(URL_PASSWORD) {
                raise(at + 1, "url_password", URL_PASSWORD, token);
            }
        }
        // The redaction's shapes (a known prefix and its token, the platform's keys, an access key
        // id, a JSON Web Token), each run of token characters on its own, so a value is its run.
        if scrub_key_shapes(line) != line {
            for run in line.split(|c: char| !token_char(c)) {
                if let Some(value) = shaped(run) {
                    raise(at + 1, "key_shape", "the shape of a credential", value);
                }
            }
        }
        for value in named_values(line).into_iter().filter(|_| by_name) {
            if secret_value(value).is_some() {
                raise(
                    at + 1,
                    "secret_value",
                    "a value under a secret's name",
                    value,
                );
            }
        }
        at += 1;
    }
    found
}

/// The characters a credential runs over, as the redaction reads them.
fn token_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.' | '+' | '/' | '=')
}

/// The part of `run` the redaction would hide, if any: what differs between it and its scrubbed
/// text, from the first changed character to the last.
fn shaped(run: &str) -> Option<&str> {
    let scrubbed = scrub_key_shapes(run);
    if scrubbed == run {
        return None;
    }
    let head = run
        .bytes()
        .zip(scrubbed.bytes())
        .take_while(|(a, b)| a == b)
        .count();
    let tail = run
        .bytes()
        .rev()
        .zip(scrubbed.bytes().rev())
        .take_while(|(a, b)| a == b)
        .count()
        .min(run.len() - head);
    // A run is ASCII token characters, so both ends are character boundaries.
    let value = &run[head..run.len() - tail];
    (!value.is_empty()).then_some(value)
}

/// The values a line gives to names that say they hold a secret: `API_KEY=…`, `secret: …`,
/// `"token":"…"`, the value quoted or not.
fn named_values(line: &str) -> Vec<&str> {
    let bytes = line.as_bytes();
    let mut values = Vec::new();
    let mut at = 0;
    while at < bytes.len() {
        if !(bytes[at].is_ascii_alphabetic() || bytes[at] == b'_') {
            at += 1;
            continue;
        }
        let start = at;
        while at < bytes.len() && (bytes[at].is_ascii_alphanumeric() || bytes[at] == b'_') {
            at += 1;
        }
        let name = &line[start..at];
        let mut next = at;
        if matches!(bytes.get(next), Some(b'"' | b'\'')) {
            next += 1;
        }
        while bytes.get(next) == Some(&b' ') {
            next += 1;
        }
        let assigns = match bytes.get(next) {
            Some(b'=') => !matches!(bytes.get(next + 1), Some(b'=' | b'>')),
            Some(b':') => bytes.get(next + 1) != Some(&b':'),
            _ => false,
        };
        if !assigns || !secret_name(name) {
            continue;
        }
        next += 1;
        while bytes.get(next) == Some(&b' ') {
            next += 1;
        }
        // A quoted value runs to its closing quote, a bare one to a blank or a closing sign.
        let quote = bytes.get(next).filter(|b| matches!(b, b'"' | b'\'' | b'`'));
        let from = next + usize::from(quote.is_some());
        let to = bytes[from..]
            .iter()
            .position(|b| {
                quote.map_or_else(
                    || b.is_ascii_whitespace() || b",;)}]".contains(b),
                    |quote| b == quote,
                )
            })
            .map_or(bytes.len(), |p| from + p);
        let value = &line[from..to];
        if !value.is_empty() {
            values.push(value);
        }
        at = next;
    }
    values
}

#[cfg(test)]
mod tests {
    use super::{alarms, digest_of, kept_out, version_control};

    /// A value of `len` characters that looks random: letters and digits mixed.
    fn random(len: usize) -> String {
        "q7Xk2Lm9Pz4Rt8Vb3Nw6Hy1Jc5Fd0Gs"
            .chars()
            .cycle()
            .take(len)
            .collect()
    }

    fn reasons(text: &str) -> Vec<(usize, &'static str)> {
        alarms(text.as_bytes())
            .into_iter()
            .map(|alarm| (alarm.line, alarm.reason))
            .collect()
    }

    #[test]
    fn files_kept_out_by_their_names() {
        for name in [
            ".env",
            ".env.local",
            ".ENV.production",
            "id_rsa",
            "id_ed25519",
            "server.key",
            "store.p12",
            "app.jks",
        ] {
            assert!(kept_out(name).is_some(), "{name}");
        }
        for name in [
            "env.js",
            "index.html",
            "id_rsa.pub",
            "keys.js",
            "monkey.png",
        ] {
            assert!(kept_out(name).is_none(), "{name}");
        }
        assert!(version_control(".git") && version_control(".SVN") && version_control(".hg"));
        assert!(!version_control(".github"));
    }

    #[test]
    fn values_that_look_like_secrets_are_alarms_at_their_lines() {
        let begin = ["-----BEGIN", "PRIVATE KEY-----"].join(" ");
        let key = format!("a\n{begin}\n{}\n-----END PRIVATE KEY-----\nb\n", random(64));
        assert_eq!(reasons(&key), [(2, "private_key")]);

        let value = ["sk", "live"].join("_") + "_" + &random(24);
        let found = alarms(format!("const k = \"{value}\";").as_bytes());
        assert_eq!(found.len(), 1, "{found:?}");
        assert_eq!((found[0].line, found[0].reason), (1, "key_shape"));
        assert_eq!(
            found[0].digest,
            digest_of(value.as_bytes()),
            "the value is the key alone"
        );
        let assigned = alarms(format!("KEY={value}").as_bytes());
        assert_eq!(assigned.len(), 1, "one value, one alarm: {assigned:?}");
        assert_eq!(assigned[0].digest, found[0].digest);
        let aws = format!("x = {}{};", "AK".to_owned() + "IA", "QW3RTY7UIOP2ASDF");
        assert_eq!(reasons(&aws), [(1, "key_shape")]);

        let url = format!("fetch(\"https://app:{}@db.example.com/x\")", random(12));
        assert_eq!(reasons(&url), [(1, "url_password")]);

        let named = format!("\n\nSTRIPE_SECRET = \"{}\"\n", random(32));
        assert_eq!(reasons(&named), [(3, "secret_value")]);
        let json = format!("{{\"apiKey\":1,\"api_key\":\"{}\"}}", random(40));
        assert_eq!(reasons(&json), [(1, "secret_value")]);
    }

    #[test]
    fn what_only_looks_random_is_no_alarm() {
        let data = format!("url(data:image/png;base64,{})", random(400));
        let integrity = format!("integrity=\"sha384-{}\"", random(64));
        let chunk = format!("import(\"./chunk-{}.js\")", random(20));
        let code = "export default { async fetch(request) { return new Response(\"ok\"); } };";
        let placeholder = "DATABASE_URL=postgres://app:${PASSWORD}@db/app";
        let plain = "password: hunter2\nconst token = useToken();\nconst one_time_password_1 = 2;";
        for text in [
            data.as_str(),
            integrity.as_str(),
            chunk.as_str(),
            code,
            placeholder,
            plain,
        ] {
            assert!(reasons(text).is_empty(), "{text}");
        }
        assert!(
            alarms(&[0xff, 0xfe, b'k']).is_empty(),
            "half a character is none"
        );
    }

    #[test]
    fn a_file_that_is_not_utf8_is_read_for_keys_as_well_as_it_goes() {
        let key = format!("{}{}", "AK".to_owned() + "IA", "QW3RTY7UIOP2ASDF");
        let digest = digest_of(key.as_bytes());
        let found = |bytes: &[u8]| -> Vec<(usize, &'static str, String)> {
            alarms(bytes)
                .into_iter()
                .map(|alarm| (alarm.line, alarm.reason, alarm.digest))
                .collect()
        };
        let latin1 = [
            b"caf\xe9 = 1\nid = ".as_slice(),
            key.as_bytes(),
            b"\n".as_slice(),
        ]
        .concat();
        assert_eq!(found(&latin1), [(2, "key_shape", digest.clone())]);

        let text = format!("a\nid = {key}\n");
        let le: Vec<u8> = text.encode_utf16().flat_map(u16::to_le_bytes).collect();
        let be: Vec<u8> = text.encode_utf16().flat_map(u16::to_be_bytes).collect();
        let marked = [[0xff, 0xfe].as_slice(), le.as_slice()].concat();
        for utf16 in [&le, &be, &marked] {
            assert_eq!(found(utf16), [(2, "key_shape", digest.clone())]);
        }

        let begin = ["-----BEGIN", "EC PRIVATE KEY-----"].join(" ");
        let end = b"\nAAAA\n-----END EC PRIVATE KEY-----\n";
        let pem = [b"\xff\n".as_slice(), begin.as_bytes(), end.as_slice()].concat();
        assert_eq!(found(&pem)[0].1, "private_key");

        let url = format!("https://app:{}@db.example.com", random(12));
        let in_bytes = found(&[b"\xff\n".as_slice(), url.as_bytes()].concat());
        assert_eq!(in_bytes.len(), 1);
        assert_eq!((in_bytes[0].0, in_bytes[0].1), (2, "url_password"));
        // Under a name, a value counts only in a file that reads as UTF-8.
        let named = [b"\xff\nAPI_TOKEN = ".as_slice(), random(32).as_bytes()].concat();
        assert!(found(&named).is_empty());
    }

    #[test]
    fn an_alarm_is_named_by_the_digest_of_its_value_never_by_the_value() {
        let value = random(32);
        let found = alarms(format!("API_TOKEN={value}").as_bytes());
        assert_eq!(found[0].digest, digest_of(value.as_bytes()));
        assert!(!found[0].why.contains(&value));
        // The same value twice in a file is one alarm.
        let twice = alarms(format!("API_TOKEN={value}\nAPI_TOKEN={value}").as_bytes());
        assert_eq!(twice.len(), 1);
    }
}
