//! A-H67-40, the part that a machine shows: every action of the gateway itself is in the `OpenAPI` file of the
//! program, and the file names nothing that the gateway does not do. The program writes the file it was
//! built with, so the image carries the same.
#![allow(clippy::expect_used, clippy::panic, reason = "this is a test")]

use std::collections::BTreeSet;
use std::process::Command;

use ever_one_app_gateway_core::local_actions;
use serde_json::Value;

const FILE: &str = include_str!("../openapi.json");

/// The prefix that the file's server carries, so its paths are short.
const PREFIX: &str = "/.ever/admin/v1";

/// Every operation of the file, as (method, path) with the prefix of its server.
fn operations(file: &Value) -> BTreeSet<(String, String)> {
    let paths = file["paths"].as_object().expect("paths");
    let mut operations = BTreeSet::new();
    for (path, item) in paths {
        for (method, _) in item.as_object().expect("an item") {
            operations.insert((method.to_uppercase(), format!("{PREFIX}{path}")));
        }
    }
    operations
}

#[test]
fn every_local_action_is_in_the_file_and_nothing_else() {
    let file: Value = serde_json::from_str(FILE).expect("the file is JSON");
    assert_eq!(file["openapi"], "3.1.0");
    let server = file["servers"][0]["url"].as_str().expect("a server");
    assert!(server.ends_with(PREFIX), "{server}");
    let actions: BTreeSet<(String, String)> = local_actions()
        .into_iter()
        .map(|(method, path)| (method.to_owned(), path.to_owned()))
        .collect();
    assert_eq!(actions.len(), 7, "including fresh-admin recovery notices");
    assert!(actions.contains(&("GET".into(), "/.ever/admin/v1/recovery".into())));
    assert_eq!(operations(&file), actions);

    // Each change takes a body that says no to fields it does not know, as the core does.
    let paths = file["paths"].as_object().expect("paths");
    for (path, item) in paths {
        if let Some(post) = item.get("post") {
            let schema = &post["requestBody"]["content"]["application/json"]["schema"];
            assert_eq!(schema["additionalProperties"], false, "{path}");
            assert_eq!(post["requestBody"]["required"], true, "{path}");
        }
    }
}

#[test]
fn the_program_writes_the_file_it_was_built_with() {
    let written = Command::new(env!("CARGO_BIN_EXE_ever-app-gateway"))
        .arg("openapi")
        .output()
        .expect("the program runs");
    assert!(written.status.success(), "{written:?}");
    assert_eq!(String::from_utf8(written.stdout).expect("text"), FILE);
}
