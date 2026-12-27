//! A reading as JSON in one canonical form, the same in both products (A-H68-2): keys sorted by their
//! UTF-16 code units, numbers as JavaScript writes them, no spaces. A text the YAML step refuses
//! gives `{"refused":{"code","path"}}`, as the rows of `spec/app-spec/vectors/yaml.json` do; a text
//! read gives `{"issues":[…],"read":…}` with the issues as `ever-app-spec` writes them (code, rule,
//! level, path, parameters, the shared fix). Places and sentences are One's and are left out.

use crate::Read;
use serde_json::{Map, Value, json};
use std::fmt::Write as _;

/// `read` as canonical JSON.
#[must_use]
pub fn export(read: &Read) -> String {
    let issue = |issue: &crate::Issue| {
        let mut shared = Map::new();
        shared.insert("code".into(), json!(issue.code.as_str()));
        if let Some(rule) = issue.rule {
            shared.insert("rule".into(), json!(rule));
        }
        shared.insert("level".into(), json!(issue.level));
        shared.insert("path".into(), json!(issue.path));
        shared.insert("params".into(), json!(issue.params));
        if let Some(fix) = &issue.suggested {
            shared.insert("fix".into(), json!(fix));
        }
        Value::Object(shared)
    };
    let value = match (&read.value, read.issues.first()) {
        (Some(value), _) => {
            json!({ "issues": read.issues.iter().map(issue).collect::<Vec<_>>(), "read": value })
        }
        (None, Some(refused)) => {
            json!({ "refused": { "code": refused.code.as_str(), "path": refused.path } })
        }
        (None, None) => Value::Null,
    };
    let mut out = String::new();
    write(&mut out, &value);
    out
}

fn write(out: &mut String, value: &Value) {
    match value {
        Value::Null | Value::Bool(_) | Value::String(_) => out.push_str(&value.to_string()),
        Value::Number(number) => match (number.as_i64(), number.as_u64(), number.as_f64()) {
            (Some(i), ..) => drop(write!(out, "{i}")),
            (None, Some(u), _) => drop(write!(out, "{u}")),
            (.., Some(f)) => out.push_str(&js_number(f)),
            _ => out.push_str(&number.to_string()),
        },
        Value::Array(items) => {
            out.push('[');
            for (at, item) in items.iter().enumerate() {
                if at > 0 {
                    out.push(',');
                }
                write(out, item);
            }
            out.push(']');
        }
        Value::Object(entries) => {
            let mut keys: Vec<&String> = entries.keys().collect();
            keys.sort_by(|a, b| a.encode_utf16().cmp(b.encode_utf16()));
            out.push('{');
            for (at, key) in keys.into_iter().enumerate() {
                if at > 0 {
                    out.push(',');
                }
                out.push_str(&Value::String(key.clone()).to_string());
                out.push(':');
                write(out, &entries[key]);
            }
            out.push('}');
        }
    }
}

/// A finite number as JavaScript's `Number.prototype.toString` writes it: the shortest digits that
/// read back as the same number, in plain form for a decimal exponent from -7 to 20.
fn js_number(number: f64) -> String {
    if number == 0.0 {
        return "0".to_owned();
    }
    let scientific = format!("{:e}", number.abs());
    let (mantissa, exponent) = scientific.split_once('e').unwrap_or((&scientific, "0"));
    let digits: String = mantissa.chars().filter(char::is_ascii_digit).collect();
    let k = i64::try_from(digits.len()).unwrap_or(1);
    let n = exponent.parse::<i64>().unwrap_or(0) + 1;
    let zeros = |count: i64| "0".repeat(usize::try_from(count).unwrap_or(0));
    let split = usize::try_from(n).unwrap_or(0);
    let body = if k <= n && n <= 21 {
        digits + &zeros(n - k)
    } else if 0 < n && n <= 21 {
        format!("{}.{}", &digits[..split], &digits[split..])
    } else if -6 < n && n <= 0 {
        format!("0.{}{digits}", zeros(-n))
    } else {
        let (first, rest) = digits.split_at(1);
        let sign = if n > 0 { '+' } else { '-' };
        let point = if rest.is_empty() {
            String::new()
        } else {
            format!(".{rest}")
        };
        format!("{first}{point}e{sign}{}", (n - 1).abs())
    };
    if number < 0.0 {
        format!("-{body}")
    } else {
        body
    }
}

#[cfg(test)]
mod tests {
    use super::js_number;

    #[test]
    fn numbers_read_as_javascript_writes_them() {
        for (number, written) in [
            (0.5, "0.5"),
            (1e-7, "1e-7"),
            (1.5e-300, "1.5e-300"),
            (0.000_001, "0.000001"),
            (1e21, "1e+21"),
            (123.456, "123.456"),
            (-2.5, "-2.5"),
            (1.5e20, "150000000000000000000"),
        ] {
            assert_eq!(js_number(number), written);
        }
    }
}
