//! A validator for the part of JSON Schema draft 2020-12 that resource kinds and the App manifest
//! use (moved here from the `apps` plugin, spec 022 / H01 decision 2, so every kind validates
//! with the same code; `apps::schema` re-exports it).
//!
//! The workspace has no JSON Schema crate, and the documents need a small, fixed set of keywords,
//! so the validator is written here. It **fails closed**: compiling a schema refuses any keyword
//! it does not implement, so a schema can never ask for a check that silently does not happen.
//! Patterns use the `regex` crate, so schemas keep to the syntax both it and ECMA-262 read the
//! same way (no look-around, no back-references).

use std::collections::BTreeMap;
use std::fmt;

use regex::Regex;
use serde::Serialize;
use serde_json::Value;

/// One thing wrong with a document: where (a JSON Pointer, `""` for the whole document) and what.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Problem {
    /// RFC 6901 pointer into the document.
    pub pointer: String,
    /// What is wrong, for a person.
    pub message: String,
}

impl Problem {
    /// A problem at `pointer`.
    #[must_use]
    pub fn new(pointer: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            pointer: pointer.into(),
            message: message.into(),
        }
    }
}

impl fmt::Display for Problem {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.pointer.is_empty() {
            write!(f, "(document): {}", self.message)
        } else {
            write!(f, "{}: {}", self.pointer, self.message)
        }
    }
}

/// Appends one reference token to a JSON Pointer (RFC 6901 escaping).
#[must_use]
pub fn child(pointer: &str, token: &str) -> String {
    format!("{pointer}/{}", token.replace('~', "~0").replace('/', "~1"))
}

/// Keywords that assert something about the instance: each is implemented below.
const ASSERTIONS: &[&str] = &[
    "$ref",
    "oneOf",
    "type",
    "enum",
    "const",
    "properties",
    "required",
    "additionalProperties",
    "propertyNames",
    "minProperties",
    "maxProperties",
    "items",
    "minItems",
    "maxItems",
    "uniqueItems",
    "pattern",
    "minLength",
    "maxLength",
    "minimum",
    "maximum",
];

/// Keywords that only describe (no check is owed for them).
const ANNOTATIONS: &[&str] = &[
    "$schema",
    "$id",
    "$comment",
    "$defs",
    "title",
    "description",
    "default",
    "examples",
];

/// A compiled schema.
#[derive(Debug)]
pub struct Schema {
    root: Value,
    patterns: BTreeMap<String, Regex>,
}

impl Schema {
    /// Compiles `root`: every keyword known, every `pattern` a valid regex, every `$ref` local
    /// (`#/$defs/<name>`) and resolvable.
    ///
    /// # Errors
    /// What is wrong with the schema, with its pointer.
    pub fn compile(root: Value) -> Result<Self, String> {
        let mut patterns = BTreeMap::new();
        compile_node(&root, &root, "", &mut patterns)?;
        Ok(Self { root, patterns })
    }

    /// Every problem `doc` has against the schema (empty when it is valid).
    #[must_use]
    pub fn validate(&self, doc: &Value) -> Vec<Problem> {
        let mut out = Vec::new();
        self.check(&self.root, doc, "", &mut out);
        out
    }

    fn check(&self, schema: &Value, doc: &Value, at: &str, out: &mut Vec<Problem>) {
        let node = match schema {
            Value::Object(node) => node,
            Value::Bool(false) => {
                out.push(Problem::new(at, "is not allowed here"));
                return;
            }
            // `true` allows anything; compiling refused every other kind of schema.
            _ => return,
        };
        if let Some(target) = node.get("$ref").and_then(Value::as_str)
            && let Some(resolved) = resolve(&self.root, target)
        {
            self.check(resolved, doc, at, out);
        }
        if let Some(expected) = node.get("type")
            && !type_matches(expected, doc)
        {
            out.push(Problem::new(
                at,
                format!("expected {}, found {}", type_names(expected), kind_of(doc)),
            ));
            return;
        }
        if let Some(Value::Array(options)) = node.get("enum")
            && !options.contains(doc)
        {
            let listed: Vec<String> = options.iter().map(short).collect();
            out.push(Problem::new(
                at,
                format!("must be one of {}", listed.join(", ")),
            ));
        }
        if let Some(expected) = node.get("const")
            && expected != doc
        {
            out.push(Problem::new(at, format!("must be {}", short(expected))));
        }
        if let Some(Value::Array(alternatives)) = node.get("oneOf") {
            self.check_one_of(alternatives, doc, at, out);
        }
        match doc {
            Value::String(text) => self.check_string(node, text, at, out),
            Value::Number(_) => check_number(node, doc, at, out),
            Value::Object(map) => self.check_object(node, map, at, out),
            Value::Array(items) => self.check_array(node, items, at, out),
            Value::Bool(_) | Value::Null => {}
        }
    }

    /// `oneOf`: exactly one alternative holds. The problems reported when none does are the ones
    /// a person can act on: for alternatives told apart by a `kind` constant (the source block),
    /// those of the alternative the document's `kind` names; for alternatives that each only
    /// require one field, which fields; otherwise those of the closest alternative.
    fn check_one_of(&self, alternatives: &[Value], doc: &Value, at: &str, out: &mut Vec<Problem>) {
        let results: Vec<Vec<Problem>> = alternatives
            .iter()
            .map(|alt| {
                let mut problems = Vec::new();
                self.check(alt, doc, at, &mut problems);
                problems
            })
            .collect();
        let holding = results.iter().filter(|p| p.is_empty()).count();
        if holding == 1 {
            return;
        }
        let required_only: Option<Vec<&str>> = alternatives
            .iter()
            .map(|alt| match alt.as_object() {
                Some(map) if map.len() == 1 => match map.get("required") {
                    Some(Value::Array(names)) if names.len() == 1 => names[0].as_str(),
                    _ => None,
                },
                _ => None,
            })
            .collect();
        if let Some(names) = required_only {
            let listed: Vec<String> = names.iter().map(|n| format!("`{n}`")).collect();
            out.push(Problem::new(
                at,
                format!("needs exactly one of {}", listed.join(", ")),
            ));
            return;
        }
        if holding > 1 {
            out.push(Problem::new(at, "matches more than one alternative"));
            return;
        }
        let kinds: Option<Vec<&Value>> = alternatives
            .iter()
            .map(|alt| {
                let alt = match alt.get("$ref").and_then(Value::as_str) {
                    Some(target) => resolve(&self.root, target)?,
                    None => alt,
                };
                alt.get("properties")?.get("kind")?.get("const")
            })
            .collect();
        if let (Some(kinds), Some(doc_kind)) = (kinds, doc.get("kind")) {
            if let Some(i) = kinds.iter().position(|k| *k == doc_kind) {
                out.extend(results.into_iter().nth(i).unwrap_or_default());
            } else {
                let listed: Vec<String> = kinds.iter().map(|k| short(k)).collect();
                out.push(Problem::new(
                    child(at, "kind"),
                    format!("must be one of {}", listed.join(", ")),
                ));
            }
            return;
        }
        // The closest: an alternative of the document's own type first, then the fewest problems.
        let wrong_type = |p: &[Problem]| {
            p.iter()
                .any(|p| p.pointer == at && p.message.starts_with("expected "))
        };
        if let Some(closest) = results.into_iter().min_by_key(|p| (wrong_type(p), p.len())) {
            out.extend(closest);
        }
    }

    fn check_string(
        &self,
        node: &serde_json::Map<String, Value>,
        text: &str,
        at: &str,
        out: &mut Vec<Problem>,
    ) {
        let length = text.chars().count();
        if let Some(min) = node.get("minLength").and_then(Value::as_u64)
            && (length as u64) < min
        {
            out.push(Problem::new(
                at,
                format!("must be at least {min} characters"),
            ));
        }
        if let Some(max) = node.get("maxLength").and_then(Value::as_u64)
            && (length as u64) > max
        {
            out.push(Problem::new(
                at,
                format!("must be at most {max} characters"),
            ));
        }
        if let Some(pattern) = node.get("pattern").and_then(Value::as_str)
            && let Some(regex) = self.patterns.get(pattern)
            && !regex.is_match(text)
        {
            out.push(Problem::new(
                at,
                format!("{} does not match {pattern}", short(&Value::from(text))),
            ));
        }
    }

    fn check_object(
        &self,
        node: &serde_json::Map<String, Value>,
        map: &serde_json::Map<String, Value>,
        at: &str,
        out: &mut Vec<Problem>,
    ) {
        if let Some(Value::Array(required)) = node.get("required") {
            for name in required.iter().filter_map(Value::as_str) {
                if !map.contains_key(name) {
                    out.push(Problem::new(at, format!("missing required field `{name}`")));
                }
            }
        }
        let properties = node.get("properties").and_then(Value::as_object);
        for (key, value) in map {
            let here = child(at, key);
            if let Some(names) = node.get("propertyNames") {
                let mut named = Vec::new();
                self.check(names, &Value::from(key.as_str()), &here, &mut named);
                out.extend(named.into_iter().map(|p| Problem {
                    message: format!("the name `{key}`: {}", p.message),
                    ..p
                }));
            }
            if let Some(schema) = properties.and_then(|p| p.get(key)) {
                self.check(schema, value, &here, out);
                continue;
            }
            match node.get("additionalProperties") {
                Some(Value::Bool(false)) => {
                    out.push(Problem::new(&here, format!("unknown field `{key}`")));
                }
                Some(schema @ Value::Object(_)) => self.check(schema, value, &here, out),
                _ => {}
            }
        }
        let count = map.len() as u64;
        if let Some(min) = node.get("minProperties").and_then(Value::as_u64)
            && count < min
        {
            out.push(Problem::new(
                at,
                format!("must have at least {min} entries"),
            ));
        }
        if let Some(max) = node.get("maxProperties").and_then(Value::as_u64)
            && count > max
        {
            out.push(Problem::new(at, format!("must have at most {max} entries")));
        }
    }

    fn check_array(
        &self,
        node: &serde_json::Map<String, Value>,
        items: &[Value],
        at: &str,
        out: &mut Vec<Problem>,
    ) {
        if let Some(schema) = node.get("items") {
            for (i, item) in items.iter().enumerate() {
                self.check(schema, item, &child(at, &i.to_string()), out);
            }
        }
        let count = items.len() as u64;
        if let Some(min) = node.get("minItems").and_then(Value::as_u64)
            && count < min
        {
            out.push(Problem::new(at, format!("must have at least {min} items")));
        }
        if let Some(max) = node.get("maxItems").and_then(Value::as_u64)
            && count > max
        {
            out.push(Problem::new(at, format!("must have at most {max} items")));
        }
        if node.get("uniqueItems") == Some(&Value::Bool(true)) {
            for (i, item) in items.iter().enumerate() {
                if items[..i].contains(item) {
                    out.push(Problem::new(
                        child(at, &i.to_string()),
                        format!("{} is listed twice", short(item)),
                    ));
                }
            }
        }
    }
}

fn check_number(
    node: &serde_json::Map<String, Value>,
    doc: &Value,
    at: &str,
    out: &mut Vec<Problem>,
) {
    let Some(n) = doc.as_f64() else { return };
    if let Some(min) = node.get("minimum").and_then(Value::as_f64)
        && n < min
    {
        out.push(Problem::new(
            at,
            format!("must be at least {}", short(&node["minimum"])),
        ));
    }
    if let Some(max) = node.get("maximum").and_then(Value::as_f64)
        && n > max
    {
        out.push(Problem::new(
            at,
            format!("must be at most {}", short(&node["maximum"])),
        ));
    }
}

fn compile_node(
    node: &Value,
    root: &Value,
    at: &str,
    patterns: &mut BTreeMap<String, Regex>,
) -> Result<(), String> {
    let map = match node {
        Value::Bool(_) => return Ok(()),
        Value::Object(map) => map,
        _ => return Err(format!("{at}: a schema is an object or a boolean")),
    };
    for (key, value) in map {
        let here = child(at, key);
        if !ASSERTIONS.contains(&key.as_str()) && !ANNOTATIONS.contains(&key.as_str()) {
            return Err(format!("{here}: the keyword `{key}` is not implemented"));
        }
        match key.as_str() {
            "$ref" => {
                let target = value
                    .as_str()
                    .ok_or_else(|| format!("{here}: `$ref` is a string"))?;
                if resolve(root, target).is_none() {
                    return Err(format!(
                        "{here}: `{target}` does not resolve (only #/$defs/<name>)"
                    ));
                }
            }
            "pattern" => {
                let source = value
                    .as_str()
                    .ok_or_else(|| format!("{here}: `pattern` is a string"))?;
                let regex = Regex::new(source).map_err(|e| format!("{here}: {e}"))?;
                patterns.insert(source.to_owned(), regex);
            }
            "properties" | "$defs" => {
                let children = value
                    .as_object()
                    .ok_or_else(|| format!("{here}: `{key}` is an object"))?;
                for (name, schema) in children {
                    compile_node(schema, root, &child(&here, name), patterns)?;
                }
            }
            "additionalProperties" | "propertyNames" | "items" => {
                compile_node(value, root, &here, patterns)?;
            }
            "oneOf" => {
                let alternatives = value
                    .as_array()
                    .filter(|a| !a.is_empty())
                    .ok_or_else(|| format!("{here}: `oneOf` is a non-empty array"))?;
                for (i, alt) in alternatives.iter().enumerate() {
                    compile_node(alt, root, &child(&here, &i.to_string()), patterns)?;
                }
            }
            "type" => {
                let names: Vec<&Value> = match value {
                    Value::Array(names) => names.iter().collect(),
                    one => vec![one],
                };
                for name in names {
                    let ok = name.as_str().is_some_and(|n| {
                        [
                            "object", "array", "string", "integer", "number", "boolean", "null",
                        ]
                        .contains(&n)
                    });
                    if !ok {
                        return Err(format!("{here}: unknown type {name}"));
                    }
                }
            }
            "required" | "enum" if !value.is_array() => {
                return Err(format!("{here}: `{key}` is an array"));
            }
            _ => {}
        }
    }
    Ok(())
}

/// A local reference: `#/$defs/<name>` (all this schema needs).
fn resolve<'a>(root: &'a Value, target: &str) -> Option<&'a Value> {
    let name = target.strip_prefix("#/$defs/")?;
    root.get("$defs")?.get(name)
}

fn type_matches(expected: &Value, doc: &Value) -> bool {
    match expected {
        Value::String(name) => is_type(name, doc),
        Value::Array(names) => names
            .iter()
            .filter_map(Value::as_str)
            .any(|name| is_type(name, doc)),
        _ => true,
    }
}

fn is_type(name: &str, doc: &Value) -> bool {
    match name {
        "object" => doc.is_object(),
        "array" => doc.is_array(),
        "string" => doc.is_string(),
        "boolean" => doc.is_boolean(),
        "null" => doc.is_null(),
        "number" => doc.is_number(),
        "integer" => doc.is_i64() || doc.is_u64() || doc.as_f64().is_some_and(|f| f.fract() == 0.0),
        _ => false,
    }
}

fn type_names(expected: &Value) -> String {
    match expected {
        Value::Array(names) => names
            .iter()
            .filter_map(Value::as_str)
            .collect::<Vec<_>>()
            .join(" or "),
        Value::String(name) => name.clone(),
        other => other.to_string(),
    }
}

fn kind_of(doc: &Value) -> &'static str {
    match doc {
        Value::Null => "null",
        Value::Bool(_) => "a boolean",
        Value::Number(_) => "a number",
        Value::String(_) => "a string",
        Value::Array(_) => "an array",
        Value::Object(_) => "an object",
    }
}

/// A value as a message quotes it: JSON, cut at 60 characters.
fn short(value: &Value) -> String {
    let text = value.to_string();
    if text.chars().count() <= 60 {
        return text;
    }
    let cut: String = text.chars().take(57).collect();
    format!("{cut}...")
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::{Problem, Schema};

    #[test]
    fn an_unknown_keyword_is_refused_when_compiling() {
        let error = Schema::compile(json!({ "type": "object", "anyOf": [] })).unwrap_err();
        assert!(error.contains("`anyOf` is not implemented"), "{error}");
        let error = Schema::compile(json!({ "oneOf": [] })).unwrap_err();
        assert!(error.contains("non-empty array"), "{error}");
        let error = Schema::compile(json!({ "$ref": "#/$defs/missing" })).unwrap_err();
        assert!(error.contains("does not resolve"), "{error}");
        let error = Schema::compile(json!({ "pattern": "(?=x)" })).unwrap_err();
        assert!(error.contains("/pattern"), "{error}");
    }

    /// `oneOf` holds for exactly one alternative, and says why in the terms a person acts on.
    #[test]
    fn one_of_holds_for_exactly_one_alternative() {
        let schema = Schema::compile(json!({
            "$ref": "#/$defs/thing",
            "$defs": {
                "thing": { "oneOf": [{ "$ref": "#/$defs/a" }, { "$ref": "#/$defs/b" }] },
                "a": { "type": "object", "additionalProperties": false, "required": ["kind"],
                       "properties": { "kind": { "const": "a" }, "n": { "type": "integer" } } },
                "b": { "type": "object", "additionalProperties": false, "required": ["kind"],
                       "oneOf": [{ "required": ["x"] }, { "required": ["y"] }],
                       "properties": { "kind": { "const": "b" }, "x": { "type": "string" }, "y": { "type": "string" } } }
            }
        }))
        .expect("compiles");
        // Known-good controls: each alternative holds on its own.
        assert_eq!(
            schema.validate(&json!({ "kind": "a", "n": 1 })),
            [] as [crate::schema::Problem; 0]
        );
        assert_eq!(
            schema.validate(&json!({ "kind": "b", "x": "1" })),
            [] as [crate::schema::Problem; 0]
        );
        let text = |doc| -> Vec<String> {
            schema
                .validate(&doc)
                .iter()
                .map(Problem::to_string)
                .collect()
        };
        assert_eq!(
            text(json!({ "kind": "a", "n": "x" })),
            ["/n: expected integer, found a string"]
        );
        assert_eq!(
            text(json!({ "kind": "c" })),
            ["/kind: must be one of \"a\", \"b\""]
        );
        assert_eq!(
            text(json!({ "kind": "b", "x": "1", "y": "2" })),
            ["(document): needs exactly one of `x`, `y`"]
        );
        assert_eq!(
            text(json!({ "kind": "b" })),
            ["(document): needs exactly one of `x`, `y`"]
        );
        // Without a discriminator, the closest alternative's problems.
        let plain = Schema::compile(
            json!({ "oneOf": [{ "type": "string" }, { "type": "integer", "minimum": 5 }] }),
        )
        .expect("compiles");
        assert_eq!(
            plain.validate(&json!("s")),
            [] as [crate::schema::Problem; 0]
        );
        assert_eq!(
            plain
                .validate(&json!(3))
                .iter()
                .map(Problem::to_string)
                .collect::<Vec<_>>(),
            ["(document): must be at least 5"]
        );
        let both =
            Schema::compile(json!({ "oneOf": [{ "type": "integer" }, { "type": "number" }] }))
                .expect("compiles");
        assert_eq!(
            both.validate(&json!(3))
                .iter()
                .map(Problem::to_string)
                .collect::<Vec<_>>(),
            ["(document): matches more than one alternative"]
        );
    }

    #[test]
    fn each_keyword_can_fail() {
        let schema = Schema::compile(json!({
            "type": "object",
            "additionalProperties": false,
            "required": ["a"],
            "properties": {
                "a": { "type": "string", "pattern": "^x+$", "minLength": 2, "maxLength": 3 },
                "b": { "type": "integer", "minimum": 1, "maximum": 2 },
                "c": { "type": "array", "items": { "enum": ["p", "q"] }, "minItems": 1, "maxItems": 2, "uniqueItems": true },
                "d": { "const": 1 },
                "e": { "$ref": "#/$defs/name" },
                "f": { "type": "object", "propertyNames": { "pattern": "^[a-z]+$" }, "minProperties": 1, "maxProperties": 1,
                       "additionalProperties": { "type": "boolean" } }
            },
            "$defs": { "name": { "type": "string", "maxLength": 1 } }
        }))
        .expect("compiles");
        assert_eq!(
            schema.validate(&json!({ "a": "xx" })),
            [] as [crate::schema::Problem; 0]
        );
        let problems = schema.validate(&json!({
            "a": "yyyy", "b": 3, "c": ["p", "p", "r"], "d": 2, "e": "long",
            "f": { "A": true, "b": 1 }, "z": null
        }));
        let text: Vec<String> = problems.iter().map(Problem::to_string).collect();
        for want in [
            "/a: \"yyyy\" does not match ^x+$",
            "/a: must be at most 3 characters",
            "/b: must be at most 2",
            "/c/2: must be one of \"p\", \"q\"",
            "/c: must have at most 2 items",
            "/c/1: \"p\" is listed twice",
            "/d: must be 1",
            "/e: must be at most 1 characters",
            "/f/A: the name `A`: \"A\" does not match ^[a-z]+$",
            "/f/b: expected boolean, found a number",
            "/f: must have at most 1 entries",
            "/z: unknown field `z`",
        ] {
            assert!(
                text.iter().any(|t| t == want),
                "missing {want:?} in {text:#?}"
            );
        }
        let problems = schema.validate(&json!({ "c": [] }));
        let text: Vec<String> = problems.iter().map(Problem::to_string).collect();
        assert!(
            text.contains(&"(document): missing required field `a`".to_owned()),
            "{text:?}"
        );
        assert!(
            text.contains(&"/c: must have at least 1 items".to_owned()),
            "{text:?}"
        );
        assert_eq!(
            schema
                .validate(&json!([]))
                .first()
                .map(Problem::to_string)
                .as_deref(),
            Some("(document): expected object, found an array")
        );
    }
}
