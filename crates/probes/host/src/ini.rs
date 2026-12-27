//! The syntax of the service manager's unit files (`systemd.syntax(7)`), as far as the probes
//! need it: `[Section]` headers, `Key=Value` assignments, `#` and `;` comment lines, and lines
//! continued with a trailing backslash (the backslash becomes a space; comment lines inside a
//! continued line are skipped).

/// The longest logical line kept, in bytes. A unit file line is short; a longer one is cut here.
const MAX_LINE: usize = 64 * 1024;

/// One assignment of a unit file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Entry {
    /// The section it is in (`Service`), without brackets.
    pub(crate) section: String,
    /// The key (`ExecStart`).
    pub(crate) key: String,
    /// The value, trimmed. Empty for an assignment that resets a list (`ExecStart=`).
    pub(crate) value: String,
}

/// The assignments of the unit file `text`, in order.
pub(crate) fn parse(text: &str) -> Vec<Entry> {
    let mut out = Vec::new();
    let mut section = String::new();
    let mut lines = text.lines();
    while let Some(line) = lines.next() {
        let trimmed = line.trim();
        if trimmed.is_empty() || is_comment(trimmed) {
            continue;
        }
        if let Some(header) = trimmed.strip_prefix('[') {
            if let Some(name) = header.strip_suffix(']') {
                name.trim().clone_into(&mut section);
            }
            continue;
        }
        let mut logical = trimmed.to_owned();
        while logical.ends_with('\\') && logical.len() < MAX_LINE {
            logical.pop();
            logical.push(' ');
            let Some(next) = lines.by_ref().map(str::trim).find(|l| !is_comment(l)) else {
                break;
            };
            logical.push_str(next);
        }
        let Some((key, value)) = logical.split_once('=') else {
            continue;
        };
        let key = key.trim();
        if key.is_empty() {
            continue;
        }
        out.push(Entry {
            section: section.clone(),
            key: key.to_owned(),
            value: value.trim().to_owned(),
        });
    }
    out
}

fn is_comment(line: &str) -> bool {
    line.starts_with('#') || line.starts_with(';')
}

#[cfg(test)]
mod tests {
    use super::{Entry, parse};

    fn entry(section: &str, key: &str, value: &str) -> Entry {
        Entry {
            section: section.into(),
            key: key.into(),
            value: value.into(),
        }
    }

    #[test]
    fn sections_keys_comments_and_continuations() {
        let text = "# leading comment\n\
                    ; another\n\
                    [Unit]\n\
                    Description = Shop API \n\
                    \n\
                    [Service]\n\
                    ExecStart=/usr/bin/shop \\\n\
                    # a comment inside the continuation\n\
                    \t--port 8080 \\\n\
                    \t--verbose\n\
                    ExecStart=\n\
                    no equals sign here\n\
                    =no key\n";
        assert_eq!(
            parse(text),
            vec![
                entry("Unit", "Description", "Shop API"),
                entry(
                    "Service",
                    "ExecStart",
                    "/usr/bin/shop  --port 8080  --verbose"
                ),
                entry("Service", "ExecStart", ""),
            ]
        );
    }

    #[test]
    fn a_continuation_at_the_end_of_the_file_ends_the_value() {
        assert_eq!(
            parse("[Service]\nUser=app \\\n"),
            vec![entry("Service", "User", "app")]
        );
    }
}
