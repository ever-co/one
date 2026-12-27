//! What a scalar is, as `serde_norway` reads one into a value: YAML 1.2's core schema, with `0x`,
//! `0o` and `0b` integers. The Compose reader (`crates/formats`) builds its values from it, and the
//! stack's reader (`crates/build-detect`) reads the same file's tags by it, so the two never take
//! one scalar two ways.

use std::num::ParseIntError;

use crate::{Refused, TScalarStyle, Tag};

/// The handle of YAML's core tags (`!!int` and the like).
const CORE: &str = "tag:yaml.org,2002:";

/// A scalar read ([`typed`]).
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Scalar {
    /// Null.
    Null,
    /// A boolean.
    Bool(bool),
    /// A whole number of zero or more.
    Unsigned(u64),
    /// A whole number written with a `-` (`-0` is one).
    Negative(i64),
    /// A float, `.inf` and `.nan` included.
    Float(f64),
    /// Text: the scalar's text as written.
    Text,
}

/// A scalar of `text`, written in `style` with `tag`, and the tag when it is a local one
/// (`!reset`), which a reader keeps around the value:
///
/// - a plain scalar with no tag is null, a boolean, an integer, a float or text;
/// - a quoted or block one is text;
/// - `!!bool`, `!!int`, `!!float` and `!!null` read strictly, whatever the style;
/// - any other core tag (`!!str`) is text;
/// - under a local tag, the scalar reads as with no tag.
///
/// # Errors
/// [`Refused::NotItsTag`] for a scalar that is not what its core tag says, and
/// [`Refused::TooLargeInteger`] for an integer past 64 bits.
pub fn typed(
    text: &str,
    style: TScalarStyle,
    tag: Option<&Tag>,
) -> Result<(Scalar, Option<String>), Refused> {
    let plain = style == TScalarStyle::Plain;
    let Some(tag) = tag else {
        return Ok((if plain { untagged(text)? } else { Scalar::Text }, None));
    };
    let tag = format!("{}{}", tag.handle, tag.suffix);
    if tag.starts_with('!') {
        let scalar = if plain { untagged(text)? } else { Scalar::Text };
        return Ok((scalar, Some(tag)));
    }
    let not = |what: &'static str| Refused::NotItsTag { what };
    let scalar = match tag.strip_prefix(CORE) {
        Some("bool") => boolean(text)
            .map(Scalar::Bool)
            .ok_or_else(|| not("a boolean"))?,
        Some("int") => integer(text)?.ok_or_else(|| not("an integer"))?,
        Some("float") => float(text)
            .map(Scalar::Float)
            .ok_or_else(|| not("a float"))?,
        Some("null") if null(text) => Scalar::Null,
        Some("null") => return Err(not("null")),
        _ => Scalar::Text,
    };
    Ok((scalar, None))
}

/// A plain scalar with no tag.
fn untagged(text: &str) -> Result<Scalar, Refused> {
    if text.is_empty() || null(text) {
        return Ok(Scalar::Null);
    }
    if let Some(b) = boolean(text) {
        return Ok(Scalar::Bool(b));
    }
    if let Some(n) = integer(text)? {
        return Ok(n);
    }
    if !leading_zero(text)
        && let Some(f) = float(text)
    {
        return Ok(Scalar::Float(f));
    }
    Ok(Scalar::Text)
}

fn null(text: &str) -> bool {
    matches!(text, "null" | "Null" | "NULL" | "~")
}

fn boolean(text: &str) -> Option<bool> {
    match text {
        "true" | "True" | "TRUE" => Some(true),
        "false" | "False" | "FALSE" => Some(false),
        _ => None,
    }
}

/// An integer that fits 64 bits, unsigned first. One that fits only 128 bits is refused, as
/// `serde_norway`'s value refuses it.
fn integer(text: &str) -> Result<Option<Scalar>, Refused> {
    if let Some(n) = unsigned(text, u64::from_str_radix) {
        return Ok(Some(Scalar::Unsigned(n)));
    }
    if let Some(n) = negative(text, i64::from_str_radix) {
        return Ok(Some(Scalar::Negative(n)));
    }
    if unsigned(text, u128::from_str_radix).is_some()
        || negative(text, i128::from_str_radix).is_some()
    {
        return Err(Refused::TooLargeInteger);
    }
    Ok(None)
}

/// A whole number with no sign, or a `+` (`0x`, `0o` and `0b` too).
fn unsigned<T>(text: &str, parse: fn(&str, u32) -> Result<T, ParseIntError>) -> Option<T> {
    let digits = text.strip_prefix('+').unwrap_or(text);
    for (prefix, radix) in [("0x", 16), ("0o", 8), ("0b", 2)] {
        if let Some(rest) = digits.strip_prefix(prefix) {
            if rest.starts_with(['+', '-']) {
                return None;
            }
            if let Ok(n) = parse(rest, radix) {
                return Some(n);
            }
        }
    }
    if digits.starts_with(['+', '-']) || leading_zero(text) {
        return None;
    }
    parse(digits, 10).ok()
}

/// A whole number with a `-` (`-0x`, `-0o` and `-0b` too).
fn negative<T>(text: &str, parse: fn(&str, u32) -> Result<T, ParseIntError>) -> Option<T> {
    for (prefix, radix) in [("-0x", 16), ("-0o", 8), ("-0b", 2)] {
        if let Some(rest) = text.strip_prefix(prefix)
            && let Ok(n) = parse(&format!("-{rest}"), radix)
        {
            return Some(n);
        }
    }
    if leading_zero(text) {
        return None;
    }
    parse(text, 10).ok()
}

/// A finite float, or `.inf`, `-.inf` or `.nan` as YAML writes them.
fn float(text: &str) -> Option<f64> {
    let unsigned = match text.strip_prefix('+') {
        Some(rest) if rest.starts_with(['+', '-']) => return None,
        Some(rest) => rest,
        None => text,
    };
    if matches!(unsigned, ".inf" | ".Inf" | ".INF") {
        return Some(f64::INFINITY);
    }
    if matches!(text, "-.inf" | "-.Inf" | "-.INF") {
        return Some(f64::NEG_INFINITY);
    }
    if matches!(text, ".nan" | ".NaN" | ".NAN") {
        return Some(f64::NAN);
    }
    unsigned.parse::<f64>().ok().filter(|f| f.is_finite())
}

/// Digits after a leading zero (`007`): text, as YAML 1.2 reads them.
fn leading_zero(text: &str) -> bool {
    let digits = text.strip_prefix(['-', '+']).unwrap_or(text);
    digits.len() > 1
        && digits.starts_with('0')
        && digits.bytes().skip(1).all(|b| b.is_ascii_digit())
}
