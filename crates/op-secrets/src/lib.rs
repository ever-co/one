//! `ever-one-op-secrets` — how a password reaches another process's session, and what of that
//! process's output is kept (spec 035 / H14; spec 036 / H15). One crate, so the `databases`
//! plugin's ops, the `backups` plugin's runs and the backup helper hold one rule:
//!
//! - a value is written into a session only if it has a password's shape ([`password_shaped`]:
//!   40 letters and digits), which needs no quoting and cannot inject anything;
//! - what a process printed is kept only with every value it was given replaced, and only its
//!   end, cut so that no part of a value can stay at either edge ([`kept`]).
//!
//! No dependencies: the backup helper is a small static binary.

#![cfg_attr(
    test,
    allow(
        clippy::unwrap_used,
        clippy::expect_used,
        clippy::panic,
        reason = "assertions in tests are the point; a failed expect IS the test failing"
    )
)]

/// A password's length (spec 035 decision 17).
pub const PASSWORD_LEN: usize = 40;

/// How much of a failed process's output is kept, from its end.
pub const OUTPUT_KEPT: usize = 2048;

/// What stands in a kept output for a value.
pub const REDACTED: &str = "[redacted]";

/// Whether `value` has a password's shape (spec 035 decision 17), the only shape written into a
/// session.
#[must_use]
pub fn password_shaped(value: &str) -> bool {
    value.len() == PASSWORD_LEN && value.bytes().all(|b| b.is_ascii_alphanumeric())
}

/// What is kept of a failed process's `output`: every value of `values` replaced, then its end,
/// from which a value's length is cut at each edge where the text was cut (a value split there
/// would leave up to 39 of its characters, which no replacement finds). `truncated`: the read
/// stopped before the output ended.
#[must_use]
pub fn kept<S: AsRef<str>>(output: &str, truncated: bool, values: &[S]) -> String {
    let mut text = output.to_owned();
    if truncated {
        // The read stopped mid-output: a value may end past the cut.
        text = drop_end(&text, PASSWORD_LEN);
    }
    for value in values {
        let value = value.as_ref();
        if !value.is_empty() {
            text = text.replace(value, REDACTED);
        }
    }
    if text.chars().count() <= OUTPUT_KEPT {
        return text;
    }
    let tail: String = text
        .chars()
        .skip(text.chars().count() - OUTPUT_KEPT)
        .skip(PASSWORD_LEN)
        .collect();
    format!("…{tail}")
}

fn drop_end(text: &str, n: usize) -> String {
    let keep = text.chars().count().saturating_sub(n);
    text.chars().take(keep).collect()
}

#[cfg(test)]
mod tests {
    use super::{OUTPUT_KEPT, REDACTED, kept, password_shaped};

    const VALUE: &str = "Abcdefghij0123456789Abcdefghij0123456789";

    /// Only a password's shape is written into a session.
    #[test]
    fn only_a_passwords_shape_is_written() {
        assert!(password_shaped(VALUE));
        for bad in [
            "",
            "short",
            "Abcdefghij0123456789Abcdefghij012345678 ",
            "Abcdefghij0123456789Abcdefghij012345678'",
            "Abcdefghij0123456789Abcdefghij012345678\n",
            "Abcdefghij0123456789Abcdefghij0123456789x",
        ] {
            assert!(!password_shaped(bad), "{bad:?}");
        }
    }

    /// A failed process's output holds no value, whole or cut, at either edge.
    #[test]
    fn a_kept_output_holds_no_value_whole_or_cut() {
        let values = [VALUE];
        let whole = format!("PW={VALUE}\nERROR: role exists\n");
        let out = kept(&whole, false, &values);
        assert!(!out.contains(VALUE) && out.contains(REDACTED), "{out}");

        // The kept end starts inside a value: none of it stays.
        let cut = format!("{}{VALUE}{}", "x".repeat(10), "y".repeat(OUTPUT_KEPT - 20));
        let out = kept(&cut, false, &[] as &[&str]);
        assert!(
            !out.contains(&VALUE[20..]) && !out.contains(&VALUE[30..]),
            "{out}"
        );

        // The read stopped inside a value: its start does not stay either.
        let read = format!("ERROR\n{}", &VALUE[..25]);
        let out = kept(&read, true, &values);
        assert!(!out.contains(&VALUE[..10]), "{out}");
    }
}
