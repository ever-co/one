//! Small helpers every probe of this crate shares: text bounds, the executable of a command, the
//! schedule hash, and a bounded directory listing for `/proc`.

use ever_one_discovery_api::{Host, Item, redact};

/// The longest text one attribute carries, in characters.
pub(crate) const MAX_TEXT: usize = 500;

/// The longest item name, in characters (the contract's `MAX_NAME`).
pub(crate) const MAX_NAME: usize = 200;

/// `text` trimmed, with every control character replaced by a space, at most `max` characters.
pub(crate) fn clip(text: &str, max: usize) -> String {
    let cleaned: String = text
        .trim()
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .take(max)
        .collect();
    cleaned.trim_end().to_owned()
}

/// [`clip`] of `text`, or `None` when nothing is left.
pub(crate) fn some_text(text: &str, max: usize) -> Option<String> {
    let clipped = clip(text, max);
    (!clipped.is_empty()).then_some(clipped)
}

/// An item name: `text` as [`clip`] leaves it at [`MAX_NAME`] characters, else `fallback`, else
/// `unnamed` (an item's name is never empty).
pub(crate) fn name(text: &str, fallback: &str) -> String {
    some_text(text, MAX_NAME)
        .or_else(|| some_text(fallback, MAX_NAME))
        .unwrap_or_else(|| "unnamed".to_owned())
}

/// A command line as an attribute carries it: values of credential-like options and the
/// user-info of URLs removed ([`redact::command_line`]), at most `max` characters.
pub(crate) fn command(text: &str, max: usize) -> String {
    clip(&redact::command_line(text), max)
}

/// The base name of the executable a command line starts with (`/usr/bin/node app.js` → `node`).
/// The first word honours one level of quotes and is redacted like any argument.
pub(crate) fn program(command: &str) -> Option<String> {
    let first = first_word(command);
    if first.is_empty() {
        return None;
    }
    // A quoted path may hold spaces: `arguments` answers its words, which make the path again.
    let safe = redact::arguments(&[first.to_owned()]).join(" ");
    some_text(basename(&safe), MAX_TEXT)
}

/// The first word of `text`: up to the closing quote when it starts with one, else up to the
/// first whitespace.
pub(crate) fn first_word(text: &str) -> &str {
    let text = text.trim_start();
    for quote in ['"', '\''] {
        if let Some(rest) = text.strip_prefix(quote) {
            return rest.split(quote).next().unwrap_or_default();
        }
    }
    text.split_whitespace().next().unwrap_or_default()
}

/// The last component of a slash-separated path (`/usr/sbin/nginx` → `nginx`).
pub(crate) fn basename(path: &str) -> &str {
    let path = path.trim_end_matches('/');
    path.rsplit('/').next().unwrap_or(path)
}

/// `name` without `suffix`, when it has it and something is left (`a.service` → `a`).
pub(crate) fn stem<'a>(name: &'a str, suffix: &str) -> Option<&'a str> {
    name.strip_suffix(suffix).filter(|stem| !stem.is_empty())
}

/// FNV-1a (64 bits) of `parts` joined with NUL bytes, as 16 lower-case hex digits.
pub(crate) fn fnv1a(parts: &[&str]) -> String {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    let mut feed = |byte: u8| {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(0x0100_0000_01b3);
    };
    for (at, part) in parts.iter().enumerate() {
        if at > 0 {
            feed(0);
        }
        part.bytes().for_each(&mut feed);
    }
    format!("{hash:016x}")
}

/// The numeric entries of the host's directory `path` (the pids of `/proc`), ascending, at most
/// `limit`. [`Host::list`] stops at 2,000 entries, which a busy host's `/proc` exceeds, so this
/// reads the directory itself, still resolved inside the host's root.
pub(crate) fn numeric_entries(host: &Host, path: &str, limit: usize) -> Vec<u32> {
    let Some(dir) = host.resolve(path) else {
        return Vec::new();
    };
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut numbers: Vec<u32> = entries
        .filter_map(Result::ok)
        .filter_map(|entry| entry.file_name().to_str()?.parse::<u32>().ok())
        .take(limit)
        .collect();
    numbers.sort_unstable();
    numbers
}

/// `items` marked as found by the probe `id`.
pub(crate) fn found_by(mut items: Vec<Item>, id: &str) -> Vec<Item> {
    for item in &mut items {
        id.clone_into(&mut item.probe);
    }
    items
}

#[cfg(test)]
mod tests {
    use super::{basename, clip, command, first_word, fnv1a, program, stem};

    #[test]
    fn clip_bounds_and_cleans() {
        assert_eq!(clip("  a\tb\u{7}c  ", 500), "a b c");
        assert_eq!(clip("abcdef", 3), "abc");
        assert_eq!(clip("ééé", 2), "éé", "characters, not bytes");
        assert_eq!(clip("   ", 5), "");
    }

    #[test]
    fn the_program_is_the_base_name_of_the_first_word() {
        assert_eq!(
            program("/usr/bin/node /srv/app/server.js").as_deref(),
            Some("node")
        );
        assert_eq!(
            program("\"/opt/my app/bin/run\" --x").as_deref(),
            Some("run")
        );
        assert_eq!(program("gunicorn app:app").as_deref(), Some("gunicorn"));
        assert_eq!(program("   ").as_deref(), None);
        // A first word that is itself a credential is redacted before it becomes a name.
        let leaked = program("TOKEN=hunter2 /app").unwrap_or_default();
        assert!(!leaked.contains("hunter2"), "{leaked}");
        assert_eq!(first_word("'a b' c"), "a b");
        assert_eq!(basename("/usr/sbin/nginx"), "nginx");
        assert_eq!(basename("dir/"), "dir");
        assert_eq!(stem("a.service", ".service"), Some("a"));
        assert_eq!(stem(".service", ".service"), None);
        assert_eq!(stem("a.timer", ".service"), None);
    }

    #[test]
    fn commands_lose_credential_values() {
        let safe = command("/usr/bin/app --password hunter2 --port 80", 500);
        assert_eq!(safe, "/usr/bin/app --password *** --port 80");
        assert_eq!(command(&"x ".repeat(400), 10).chars().count(), 9);
    }

    #[test]
    fn fnv1a_matches_the_reference_vectors() {
        assert_eq!(fnv1a(&[""]), "cbf29ce484222325");
        assert_eq!(fnv1a(&["a"]), "af63dc4c8601ec8c");
        assert_eq!(fnv1a(&["foobar"]), "85944171f73967e8");
        assert_ne!(
            fnv1a(&["ab", "c"]),
            fnv1a(&["a", "bc"]),
            "parts are separated"
        );
    }
}
