//! The vectors of the shared crates through One's reader (A-H68-1), read from the commit of
//! `ever-co/primitives` that the workspace pins, so a rule changed there and not here fails:
//! - `spec/app-spec/vectors/yaml.json`: each text gives exactly its value, or its refusal (code and
//!   path), or a value that nests that many levels;
//! - `spec/app-spec/vectors/documents.json`: each document, written as text, gives its issues;
//! - `spec/app-capability/vectors/comparisons.json`: each document, written as text, compares with
//!   its target as the vector says;
//! - `spec/app-spec/vectors/patch.json`: each change writes exactly the text of its row, or is refused
//!   with its code (spec 089 decision 28).

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "a failed unwrap is the test failing"
)]

use ever_one_app_document::{
    AppFacts, AppPlace, CapabilityReport, Change, ComparisonOptions, ResolvedNeed,
    compare_with_target, export, patch, read, read_with,
};
use serde::Deserialize;
use serde_json::Value;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

/// The checkout of the pinned `ever-co/primitives`. Cargo says where it is when every package of
/// the lock is on the machine; a test machine has fetched only what its own platform builds (cargo
/// then answers nothing offline), so there the checkout is found where cargo keeps git checkouts:
/// `git/checkouts/primitives-<hash>/<the commit's first 7>`, the commit read from the workspace's
/// manifest.
fn primitives() -> PathBuf {
    from_metadata().unwrap_or_else(from_checkouts)
}

fn from_metadata() -> Option<PathBuf> {
    let cargo = std::env::var("CARGO").unwrap_or_else(|_| "cargo".to_owned());
    let output = std::process::Command::new(cargo)
        .args(["metadata", "--format-version", "1", "--offline"])
        .current_dir(env!("CARGO_MANIFEST_DIR"))
        .output()
        .ok()?;
    let metadata: Value = serde_json::from_slice(&output.stdout).ok()?;
    let spec = metadata["packages"]
        .as_array()?
        .iter()
        .find(|package| package["name"] == "ever-app-spec")?;
    let manifest = PathBuf::from(spec["manifest_path"].as_str()?);
    Some(manifest.ancestors().nth(3)?.to_path_buf())
}

fn from_checkouts() -> PathBuf {
    let workspace = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let manifest = std::fs::read_to_string(workspace.join("Cargo.toml")).expect("the manifest");
    let rev = manifest
        .lines()
        .find(|line| line.starts_with("ever-app-spec "))
        .and_then(|line| line.split_once("rev = \"")?.1.get(..7))
        .expect("ever-app-spec is pinned to a commit")
        .to_owned();
    let home = std::env::var_os("CARGO_HOME")
        .map(PathBuf::from)
        .or_else(|| {
            std::env::var_os("HOME")
                .or_else(|| std::env::var_os("USERPROFILE"))
                .map(|home| PathBuf::from(home).join(".cargo"))
        })
        .expect("a home for cargo");
    let checkouts = home.join("git").join("checkouts");
    std::fs::read_dir(&checkouts)
        .unwrap_or_else(|e| panic!("{}: {e}", checkouts.display()))
        .filter_map(Result::ok)
        .filter(|entry| {
            entry
                .file_name()
                .to_string_lossy()
                .starts_with("primitives-")
        })
        .map(|entry| entry.path().join(&rev))
        .find(|checkout| checkout.join("spec").is_dir())
        .unwrap_or_else(|| {
            panic!(
                "no checkout of primitives at {rev} in {}",
                checkouts.display()
            )
        })
}

fn vectors(path: &str) -> Value {
    let file = primitives().join(path);
    let text = std::fs::read_to_string(&file).unwrap_or_else(|e| panic!("{}: {e}", file.display()));
    serde_json::from_str(&text).expect("vectors are JSON")
}

/// `@@PAD@@` made as many `a` as give the text `size` bytes.
fn padded(text: &str, size: usize) -> (String, String) {
    let pad = "a".repeat(size + "@@PAD@@".len() - text.len());
    (text.replace("@@PAD@@", &pad), pad)
}

fn padded_value(value: &Value, pad: &str) -> Value {
    match value {
        Value::String(text) => Value::String(text.replace("@@PAD@@", pad)),
        Value::Array(items) => {
            Value::Array(items.iter().map(|item| padded_value(item, pad)).collect())
        }
        Value::Object(entries) => Value::Object(
            entries
                .iter()
                .map(|(key, item)| (key.clone(), padded_value(item, pad)))
                .collect(),
        ),
        other => other.clone(),
    }
}

fn levels(value: &Value) -> usize {
    match value {
        Value::Array(items) => 1 + items.iter().map(levels).max().unwrap_or(0),
        Value::Object(entries) => 1 + entries.values().map(levels).max().unwrap_or(0),
        _ => 0,
    }
}

#[test]
fn every_text_row_reads_as_the_vector_says() {
    let rows = vectors("spec/app-spec/vectors/yaml.json");
    let rows = rows.as_array().expect("rows");
    assert_eq!(rows.len(), 191);
    let mut wrong = Vec::new();
    for row in rows {
        let id = row["id"].as_str().unwrap_or_default();
        let given = row["text"].as_str().expect("text");
        let (text, pad) = match row["size"].as_u64() {
            Some(size) => padded(given, usize::try_from(size).unwrap()),
            None => (given.to_owned(), String::new()),
        };
        let read = read(&text);
        let refused = read.value.is_none().then(|| read.issues.first()).flatten();
        let found = match (&read.value, refused) {
            (Some(value), _) if row.get("levels").is_some() => Value::from(levels(value)),
            // Through serde_json's own float reading, as the vector was read.
            (Some(value), _) => serde_json::from_str(&value.to_string()).expect("JSON"),
            (None, Some(issue)) => {
                serde_json::json!({ "code": issue.code.as_str(), "path": issue.path })
            }
            (None, None) => Value::Null,
        };
        let expected = match (row.get("read"), row.get("refused"), row.get("levels")) {
            (Some(value), ..) => padded_value(value, &pad),
            (_, Some(refused), _) => refused.clone(),
            (.., Some(levels)) => levels.clone(),
            _ => Value::Null,
        };
        if found != expected {
            let found = if found.to_string().len() > 300 {
                "(long)".into()
            } else {
                found.to_string()
            };
            wrong.push(format!(
                "{id}: found {found}, wanted {}",
                row.get("refused").unwrap_or(&Value::Null)
            ));
        }
    }
    assert!(
        wrong.is_empty(),
        "{} of 191 rows differ:\n{}",
        wrong.len(),
        wrong.join("\n")
    );
}

#[derive(Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
struct Facts {
    repository_is_public: Option<bool>,
    licenses: BTreeMap<String, String>,
    secrets: Vec<String>,
    require_pinned_image: bool,
    patterns: Option<BTreeMap<String, Vec<String>>>,
    described: BTreeMap<String, Vec<String>>,
    target: Option<String>,
    environment: Option<String>,
}

/// Writes a value at a JSON Pointer; without a value the field goes.
fn change(document: &mut Value, pointer: &str, value: Option<Value>) {
    let Some((block, last)) = pointer.rsplit_once('/') else {
        *document = value.unwrap_or(Value::Null);
        return;
    };
    let last = last.replace("~1", "/").replace("~0", "~");
    match (document.pointer_mut(block).expect("a place"), value) {
        (Value::Object(fields), Some(value)) => drop(fields.insert(last, value)),
        (Value::Object(fields), None) => drop(fields.remove(&last)),
        (Value::Array(entries), Some(value)) => entries[last.parse::<usize>().unwrap()] = value,
        _ => panic!("{pointer} cannot be changed"),
    }
}

#[test]
fn every_document_row_gives_its_issues_through_the_text() {
    let vectors = vectors("spec/app-spec/vectors/documents.json");
    let rows = vectors["rows"].as_array().expect("rows");
    assert_eq!(rows.len(), 431);
    let mut wrong = Vec::new();
    for row in rows {
        let mut document = vectors["documents"][row["base"].as_str().expect("base")].clone();
        for step in row["change"].as_array().expect("change") {
            change(
                &mut document,
                step[0].as_str().expect("pointer"),
                step.get(1).cloned(),
            );
        }
        let facts: Facts = serde_json::from_value(row.get("facts").cloned().unwrap_or(Value::Null))
            .unwrap_or_default();
        let class = |spdx: &str| facts.licenses.get(spdx).cloned();
        let secret = |text: &str| facts.secrets.iter().any(|one| one == text);
        let matches = |pattern: &str, text: &str| {
            let texts = facts.patterns.as_ref()?.get(pattern)?;
            Some(texts.iter().any(|one| one == text))
        };
        let matches: &dyn Fn(&str, &str) -> Option<bool> = &matches;
        let described = |right: ever_app_spec::AppRight, name: &str| {
            let kind = match right {
                ever_app_spec::AppRight::Model => "model",
                ever_app_spec::AppRight::Connection => "connection",
                ever_app_spec::AppRight::Host => "host",
            };
            facts
                .described
                .get(kind)
                .is_some_and(|names| names.iter().any(|one| one == name))
        };
        let app_facts = AppFacts {
            place: AppPlace {
                target: facts.target.as_deref(),
                environment: facts.environment.as_deref(),
            },
            repository_is_public: facts.repository_is_public,
            license_class: Some(&class),
            looks_secret: Some(&secret),
            require_pinned_image: facts.require_pinned_image,
            matches_pattern: facts.patterns.as_ref().map(|_| matches),
            has_description: Some(&described),
        };
        let text = serde_json::to_string_pretty(&document).expect("JSON");
        let read = read_with(&text, app_facts);
        let exported: Value = serde_json::from_str(&export(&read)).expect("the export is JSON");
        // One reports the first 200 issues (spec 089 decision 3).
        let expected: Vec<Value> = row["issues"]
            .as_array()
            .expect("issues")
            .iter()
            .take(200)
            .cloned()
            .collect();
        if exported.get("issues") != Some(&Value::Array(expected)) {
            wrong.push(format!(
                "{}: {}",
                row["note"],
                exported.get("refused").unwrap_or(&Value::Null)
            ));
        }
    }
    assert!(
        wrong.is_empty(),
        "{} of 431 rows differ:\n{}",
        wrong.len(),
        wrong.join("\n")
    );
}

#[test]
fn every_comparison_row_compares_through_the_text() {
    let vectors = vectors("spec/app-capability/vectors/comparisons.json");
    let rows = vectors["rows"].as_array().expect("rows");
    assert_eq!(rows.len(), 196);
    let report = |name: &Value| {
        CapabilityReport::deserialize(&vectors["reports"][name.as_str().unwrap()]).unwrap()
    };
    let mut wrong = Vec::new();
    for row in rows {
        let text = serde_json::to_string_pretty(&row["document"]).expect("JSON");
        let read = read(&text);
        let Some(document) = read.value else {
            // S1 §1 refuses a whole number beyond ±(2^53 - 1) in the text, so such a row is judged
            // on its value only: the text must be refused at that number.
            let refused = &read.issues[0];
            let beyond = row["document"]
                .pointer(&refused.path)
                .and_then(Value::as_f64)
                .is_some_and(|n| n.abs() > 9_007_199_254_740_991.0);
            if refused.code.as_str() != "out_of_range" || !beyond {
                wrong.push(format!("{}: refused", row["note"]));
            }
            continue;
        };
        let others: Vec<CapabilityReport> = row["others"]
            .as_array()
            .into_iter()
            .flatten()
            .map(report)
            .collect();
        let settled: Vec<ResolvedNeed> =
            serde_json::from_value(row.get("settled").cloned().unwrap_or(Value::Array(vec![])))
                .unwrap();
        let options = ComparisonOptions {
            environment: row["environment"].as_str(),
            settled: &settled,
            others: &others,
        };
        let found = serde_json::to_value(compare_with_target(
            &document,
            &report(&row["report"]),
            options,
        ))
        .unwrap();
        if found != row["result"] {
            wrong.push(format!("{}", row["note"]));
        }
    }
    assert!(
        wrong.is_empty(),
        "{} of 196 rows differ:\n{}",
        wrong.len(),
        wrong.join("\n")
    );
}

/// The patch rows: the text written, or the refusal. A document with CRLF line ends keeps them on the
/// lines One adds (S1 §8: line ends stay), where the rows, taken from another writer, end them with
/// a line feed alone: those rows are compared with their line ends made CRLF.
#[test]
fn every_patch_row_writes_the_text_the_vector_says() {
    let vectors = vectors("spec/app-spec/vectors/patch.json");
    let documents = vectors["documents"].as_object().expect("documents");
    let rows = vectors["rows"].as_array().expect("rows");
    assert_eq!(rows.len(), 239);
    let mut wrong = Vec::new();
    for row in rows {
        let name = row["document"].as_str().expect("document");
        let text = documents[name].as_str().expect("a text");
        let steps = row["path"].as_array().expect("path");
        let path = steps.iter().fold(String::new(), |mut path, step| {
            let step = step.as_str().expect("a step");
            path.push('/');
            path.push_str(&step.replace('~', "~0").replace('/', "~1"));
            path
        });
        let change = Change {
            path: path.clone(),
            value: Some(row["value"].clone()),
            was: None,
        };
        let got = patch(text, &change);
        let right = match (row.get("refused").and_then(Value::as_str), &got) {
            (Some(code), Err(refused)) => refused.as_str() == code,
            (None, Ok(written)) => {
                let wanted = row["written"].as_str().expect("written");
                if text.contains("\r\n") {
                    *written == wanted.replace("\r\n", "\n").replace('\n', "\r\n")
                } else {
                    written == wanted
                }
            }
            _ => false,
        };
        if !right {
            wrong.push(format!("{name} {path} ({}): {got:?}", row["note"]));
        }
    }
    assert!(
        wrong.is_empty(),
        "{} of {} rows differ:\n{}",
        wrong.len(),
        rows.len(),
        wrong.join("\n")
    );
}
