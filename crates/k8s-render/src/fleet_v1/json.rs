//! The JSON the render writes: two-space indentation, `\n` line ends, a final newline, and keys
//! in a fixed order (`apiVersion`, `kind`, `metadata` first, the rest sorted), whatever order
//! `serde_json`'s map keeps. The output is committed as a fixture, so it must not depend on a
//! cargo feature some other crate turns on.
//!
//! It is also what the repository's formatter (Biome, line width 100) would write, so the
//! committed render passes `biome check` unchanged: objects are always expanded (Biome keeps an
//! expanded object as it is), and an array of scalars goes on one line when that line fits.

use serde_json::Value;

const FIRST: [&str; 3] = ["apiVersion", "kind", "metadata"];

/// Biome's `formatter.lineWidth` in `biome.json`.
const LINE_WIDTH: usize = 100;

/// `value` as the render writes it.
#[must_use]
pub fn pretty(value: &Value) -> String {
    let mut out = String::new();
    write(value, 0, 0, false, &mut out);
    out.push('\n');
    out
}

/// Writes `value` starting at `column`; `comma` says whether a `,` follows it on its line.
fn write(value: &Value, depth: usize, column: usize, comma: bool, out: &mut String) {
    match value {
        Value::Object(map) if map.is_empty() => out.push_str("{}"),
        Value::Object(map) => {
            let mut keys: Vec<&String> = map.keys().collect();
            keys.sort_by_key(|k| {
                (
                    FIRST.iter().position(|f| f == k).unwrap_or(FIRST.len()),
                    k.as_str(),
                )
            });
            out.push_str("{\n");
            for (i, key) in keys.iter().enumerate() {
                let last = i + 1 == keys.len();
                indent(depth + 1, out);
                let name = Value::from(key.as_str()).to_string();
                out.push_str(&name);
                out.push_str(": ");
                if let Some(v) = map.get(key.as_str()) {
                    let at = (depth + 1) * 2 + name.chars().count() + 2;
                    write(v, depth + 1, at, !last, out);
                }
                if !last {
                    out.push(',');
                }
                out.push('\n');
            }
            indent(depth, out);
            out.push('}');
        }
        Value::Array(items) if items.is_empty() => out.push_str("[]"),
        Value::Array(items) => {
            if items.iter().all(|v| !v.is_object() && !v.is_array()) {
                let inline = format!(
                    "[{}]",
                    items
                        .iter()
                        .map(Value::to_string)
                        .collect::<Vec<_>>()
                        .join(", ")
                );
                if column + inline.chars().count() + usize::from(comma) <= LINE_WIDTH {
                    out.push_str(&inline);
                    return;
                }
            }
            out.push_str("[\n");
            for (i, item) in items.iter().enumerate() {
                let last = i + 1 == items.len();
                indent(depth + 1, out);
                write(item, depth + 1, (depth + 1) * 2, !last, out);
                if !last {
                    out.push(',');
                }
                out.push('\n');
            }
            indent(depth, out);
            out.push(']');
        }
        scalar => out.push_str(&scalar.to_string()),
    }
}

fn indent(depth: usize, out: &mut String) {
    for _ in 0..depth {
        out.push_str("  ");
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::pretty;

    #[test]
    fn kubernetes_keys_come_first_and_the_rest_sorted() {
        let text = pretty(&json!({
            "spec": { "b": [1, "two", {}], "a": [], "c": ["x", "y"] },
            "metadata": { "name": "x" },
            "kind": "ConfigMap",
            "apiVersion": "v1",
            "data": { "Q": "a \"quoted\" value" }
        }));
        assert_eq!(
            text,
            "{\n  \"apiVersion\": \"v1\",\n  \"kind\": \"ConfigMap\",\n  \"metadata\": {\n    \"name\": \"x\"\n  },\n  \"data\": {\n    \"Q\": \"a \\\"quoted\\\" value\"\n  },\n  \"spec\": {\n    \"a\": [],\n    \"b\": [\n      1,\n      \"two\",\n      {}\n    ],\n    \"c\": [\"x\", \"y\"]\n  }\n}\n"
        );
    }

    #[test]
    fn a_scalar_array_breaks_only_when_its_line_would_pass_100_columns() {
        // `  "k": ["` is 9 columns and `"]` 2: 89 a's make exactly 100.
        let fits = "a".repeat(89);
        let text = pretty(&json!({ "k": [fits] }));
        assert!(text.contains("\"k\": [\"a"), "{text}");
        let long = "a".repeat(90);
        let text = pretty(&json!({ "k": [long] }));
        assert!(text.contains("\"k\": [\n"), "{text}");
    }
}
