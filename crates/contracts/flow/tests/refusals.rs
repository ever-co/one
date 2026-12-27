//! The refusal fixture (`fixtures/refusals.json`): documents the server's reader refuses, each with
//! how many problems it reports and the code and path of its first, and documents it reads, each
//! with its canonical text. The console's reader is checked against the same file (spec 082), so
//! both refuse the same documents at the same place and read the others to the same document.
//!
//! `EVER_FLOW_BLESS=1` rewrites the file from the Rust reader (review the diff).

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    reason = "a test: a failed assertion is the failure"
)]

use std::path::PathBuf;

use ever_one_flow_api::doc;
use serde_json::{Value, json};

/// The document every case changes (the console test's sample).
fn sample() -> Value {
    json!({
        "schema": "ever-flow/v1", "name": "Deploy",
        "steps": {
            "backup": { "kind": "backup", "on": { "resource": "{{inputs.app}}" }, "with": { "scope": "databases" } },
            "deploy": { "kind": "deploy", "timeout": "20m", "retry": { "attempts": 2, "backoff": "30s" } }
        },
        "edges": [{ "from": "backup", "to": "deploy", "when": "success" }]
    })
}

/// The sample with `change` made.
fn changed(change: impl FnOnce(&mut Value)) -> Value {
    let mut document = sample();
    change(&mut document);
    document
}

/// The sample with `value` at `pointer` (its parent must exist).
fn set(pointer: &str, value: Value) -> Value {
    changed(|document| {
        let (parent, key) = pointer.rsplit_once('/').unwrap();
        let parent = document.pointer_mut(parent).unwrap();
        match parent {
            Value::Object(map) => {
                map.insert(key.to_owned(), value);
            }
            Value::Array(items) => items[key.parse::<usize>().unwrap()] = value,
            _ => panic!("{pointer}: no object or list holds it"),
        }
    })
}

/// An object of `members`.
fn object(members: &[(&str, Value)]) -> Value {
    Value::Object(
        members
            .iter()
            .map(|(key, value)| ((*key).to_owned(), value.clone()))
            .collect(),
    )
}

/// The sample with `n` unknown top-level fields (`qa_unknown_01`, …).
fn unknown_fields(n: usize) -> Value {
    changed(|document| {
        for i in 1..=n {
            document[format!("qa_unknown_{i:02}")] = json!(1);
        }
    })
}

/// The sample with `n` keys that are not printable ASCII (`é_01`, …) in the backup's `with`.
fn bad_keys(n: usize) -> Value {
    set(
        "/steps/backup/with",
        Value::Object(
            (1..=n)
                .map(|i| (format!("\u{e9}_{i:02}"), json!(1)))
                .collect(),
        ),
    )
}

/// The sample with `n` more steps that do not read (`bad_01`, …, each a number).
fn bad_steps(n: usize) -> Value {
    changed(|document| {
        for i in 1..=n {
            document["steps"][format!("bad_{i:02}")] = json!(5);
        }
    })
}

/// `with` nested `levels` objects deeper under `n`.
fn nested(levels: usize) -> Value {
    let mut value = json!({});
    for _ in 0..levels {
        value = json!({ "n": value });
    }
    value
}

/// The documents the reader refuses: (name, document).
fn refused() -> Vec<(&'static str, Value)> {
    vec![
        ("float", set("/steps/deploy/retry/attempts", json!(2.5))),
        (
            "negative_zero",
            set("/steps/deploy/retry/attempts", json!(-0.0)),
        ),
        (
            "non_ascii_key",
            set("/steps/backup/with", json!({ "sc\u{f6}pe": "databases" })),
        ),
        (
            "huge_integer",
            set(
                "/steps/backup/with",
                json!({ "n": 9_007_199_254_740_994_u64 }),
            ),
        ),
        (
            "long_key",
            set("/steps/backup/with", object(&[(&"k".repeat(65), json!(1))])),
        ),
        (
            "placeholder_key",
            set("/steps/backup/with", json!({ "{{inputs.app}}": 1 })),
        ),
        (
            "nul_text",
            set("/steps/backup/with/scope", json!("data\u{0}bases")),
        ),
        // `with` is 3 levels down: 30 more put an object at level 33.
        ("too_deep", set("/steps/backup/with", nested(30))),
        ("unknown_field", set("/steps/deploy/surprise", json!(1))),
        ("unknown_top_level_field", set("/extra", json!(true))),
        (
            "two_targets",
            set("/steps/backup/on", json!({ "resource": "a", "node": "b" })),
        ),
        (
            "bad_duration",
            set("/steps/deploy/retry/backoff", json!("soon")),
        ),
        ("other_schema", set("/schema", json!("ever-flow/v2"))),
        (
            "no_steps",
            changed(|document| {
                document.as_object_mut().unwrap().remove("steps");
            }),
        ),
        ("null_with", set("/steps/deploy/with", Value::Null)),
        (
            "null_required",
            set(
                "/inputs",
                json!({ "app": { "type": "resource", "required": null } }),
            ),
        ),
        ("null_hosts", set("/settings", json!({ "hosts": null }))),
        ("step_as_a_list", set("/steps/deploy", json!(["deploy"]))),
        (
            "edge_as_a_list",
            set("/edges/0", json!(["backup", "deploy", "success"])),
        ),
        (
            "retry_as_a_list",
            set("/steps/deploy/retry", json!([2, "30s"])),
        ),
        (
            "when_as_an_object",
            set("/edges/0/when", json!({ "success": null })),
        ),
        // Refused, never read as no settings.
        ("settings_as_a_list", set("/settings", json!([]))),
        (
            "concurrency_as_an_object",
            set("/settings", json!({ "concurrency": { "queue": null } })),
        ),
        (
            "input_type_as_an_object",
            set(
                "/inputs",
                json!({ "app": { "type": { "resource": null } } }),
            ),
        ),
        // The count, capped at 50 wherever the reader finds them (the top-level loop, `scan`'s key
        // loop, `part_map`), and the order of an object's keys: code point order (`10` before `9`),
        // where a JSON reader of the console puts integer-like keys first.
        ("fifty_one_unknown_fields", unknown_fields(51)),
        ("fifty_one_bad_keys", bad_keys(51)),
        ("fifty_one_bad_steps", bad_steps(51)),
        (
            "integer_like_keys",
            set("/steps/backup/with", json!({ "10": 1.5, "9": 2.5 })),
        ),
    ]
}

/// The documents the reader reads (the controls of the refusals): (name, document).
fn read() -> Vec<(&'static str, Value)> {
    vec![
        ("sample", sample()),
        (
            "edge_values",
            set(
                "/steps/backup/with",
                object(&[
                    (&"k".repeat(64), json!(9_007_199_254_740_992_u64)),
                    ("low", json!(-9_007_199_254_740_992_i64)),
                ]),
            ),
        ),
        (
            "astral_text",
            set("/steps/backup/with/scope", json!("data\u{1F680}")),
        ),
        ("deep_enough", set("/steps/backup/with", nested(29))),
        (
            "null_options",
            changed(|document| {
                let deploy = document.pointer_mut("/steps/deploy").unwrap();
                for field in ["name", "timeout", "on"] {
                    deploy[field] = Value::Null;
                }
            }),
        ),
        (
            "null_top_level_lists",
            changed(|document| {
                for field in ["inputs", "triggers", "edges", "settings", "description"] {
                    document[field] = Value::Null;
                }
            }),
        ),
        // `steps` null reads as no steps, as every other top-level part's null reads as absent (a
        // missing `steps` is refused, `no_steps`). A document with no steps is a blank workflow,
        // which the save refuses (`entry.count`).
        (
            "null_steps",
            changed(|document| {
                document["steps"] = Value::Null;
                document["edges"] = Value::Null;
            }),
        ),
    ]
}

/// The text `-0`, read as a request body is (`serde_json::from_str`), is refused where the float
/// `-0.0` of `negative_zero` is, with its code. A `serde_json` feature that kept the text `-0`
/// apart from `-0.0` would let it through here. Control: the text `0` reads.
#[test]
fn the_text_minus_zero_is_refused_where_the_float_is() {
    let text = serde_json::to_string(&sample()).unwrap();
    let attempts = "\"attempts\":2";
    assert!(text.contains(attempts), "{text}");
    let read = |zero: &str| {
        let value: Value =
            serde_json::from_str(&text.replace(attempts, &format!("\"attempts\":{zero}"))).unwrap();
        doc::from_value(&value).map(|_| ())
    };
    let first = |problems: Vec<ever_one_flow_api::Problem>| {
        format!("{} at {}", problems[0].code, problems[0].path)
    };
    let float = doc::from_value(&set("/steps/deploy/retry/attempts", json!(-0.0)))
        .map(|_| ())
        .unwrap_err();
    let from_text = read("-0").unwrap_err();
    assert_eq!(first(from_text), first(float));
    assert!(read("0").is_ok(), "control");
}

/// The reader reports at most 50 problems wherever it finds them, as the console's reader does, the
/// first ones in code point order: 51 unknown top-level fields (the top-level loop), 51 keys that
/// are not printable ASCII in one `with` (`scan`'s key loop) and 51 steps that do not read
/// (`part_map`) each give the first 50. The failure it guards against: 51 each (with the cap held
/// only at `scan`'s entry). Control: 50 of each give all 50.
#[test]
fn the_reader_reports_at_most_fifty_problems_in_code_point_order() {
    let paths = |document: Value| -> Vec<String> {
        doc::from_value(&document)
            .map(|_| ())
            .unwrap_err()
            .into_iter()
            .map(|p| p.path)
            .collect()
    };
    let numbered = |n: usize, path: &dyn Fn(usize) -> String| (1..=n).map(path).collect::<Vec<_>>();
    let unknown = |i: usize| format!("/qa_unknown_{i:02}");
    let key = |i: usize| format!("/steps/backup/with/\u{e9}_{i:02}");
    let step = |i: usize| format!("/steps/bad_{i:02}");
    assert_eq!(paths(unknown_fields(51)), numbered(50, &unknown));
    assert_eq!(paths(bad_keys(51)), numbered(50, &key));
    assert_eq!(paths(bad_steps(51)), numbered(50, &step));
    // Controls: 50 of each, all 50.
    assert_eq!(paths(unknown_fields(50)), numbered(50, &unknown));
    assert_eq!(paths(bad_keys(50)), numbered(50, &key));
    assert_eq!(paths(bad_steps(50)), numbered(50, &step));
}

fn path() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("fixtures/refusals.json")
}

#[test]
fn every_refusal_case_is_what_the_server_says() {
    let refused: Vec<Value> = refused()
        .into_iter()
        .map(|(name, document)| {
            let problems = doc::from_value(&document)
                .map(|_| ())
                .expect_err(&format!("{name}: read"));
            json!({ "name": name, "document": document, "count": problems.len(),
                    "code": problems[0].code, "path": problems[0].path })
        })
        .collect();
    let read: Vec<Value> = read()
        .into_iter()
        .map(|(name, document)| {
            let read = match doc::from_value(&document) {
                Ok(read) => read,
                Err(problems) => panic!("{name}: refused: {problems:?}"),
            };
            let canonical = String::from_utf8(read.canonical()).unwrap();
            json!({ "name": name, "document": document, "canonical": canonical })
        })
        .collect();
    let fixture = json!({
        "about": "Written by every_refusal_case_is_what_the_server_says (crates/contracts/flow/tests/refusals.rs): documents the server's reader refuses, each with how many problems it reports and the code and path of its first, and documents it reads, each with its canonical text. The console's reader is checked against it (spec 082). EVER_FLOW_BLESS=1 rewrites it.",
        "refused": refused,
        "read": read,
    });
    let text = format!("{}\n", serde_json::to_string_pretty(&fixture).unwrap());
    if std::env::var_os("EVER_FLOW_BLESS").is_some() {
        std::fs::write(path(), &text).unwrap();
    }
    let committed = std::fs::read_to_string(path()).unwrap_or_default();
    assert!(
        committed == text,
        "fixtures/refusals.json is stale: run the test with EVER_FLOW_BLESS=1"
    );
}
