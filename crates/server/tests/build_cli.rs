//! `ever-one build detect|eject` as a person runs them (spec 032 / H11): the built binary on
//! folders of the detector's fixture corpus, the exit codes (0 done, 1 nothing to do, 2 an error),
//! what they print and what eject writes.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "assertions in tests are the point; a failed expect IS the test failing"
)]

use std::path::PathBuf;
use std::process::Command;

fn fixture(name: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../build-detect/fixtures/repos")
        .join(name)
}

fn ever_one(args: &[&str]) -> (i32, String, String) {
    let out = Command::new(env!("CARGO_BIN_EXE_ever-one"))
        .args(args)
        .output()
        .expect("run ever-one");
    (
        out.status.code().unwrap_or(-1),
        String::from_utf8_lossy(&out.stdout).into_owned(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
    )
}

#[test]
fn detect_prints_the_plan_and_the_dockerfile_of_a_folder() {
    let dir = fixture("node-express-pnpm");
    let (code, out, err) = ever_one(&["build", "detect", dir.to_str().unwrap()]);
    assert_eq!(code, 0, "{out}{err}");
    assert!(out.contains("language        node"), "{out}");
    assert!(out.contains("package manager pnpm"), "{out}");
    assert!(out.contains("FROM node:"), "{out}");
    assert!(out.contains("RUN corepack enable"), "{out}");
    // The JSON form carries the same Dockerfile.
    let (code, json, _) = ever_one(&["build", "detect", dir.to_str().unwrap(), "--json"]);
    assert_eq!(code, 0);
    let doc: serde_json::Value = serde_json::from_str(&json).unwrap();
    assert_eq!(doc["analysis"]["plan"]["language"], "node");
    assert!(doc["dockerfile"].as_str().unwrap().contains("FROM node:"));
}

#[test]
fn a_folder_without_a_plan_says_why_and_a_missing_one_is_an_error() {
    let empty = std::env::temp_dir().join(format!("ever-one-detect-empty-{}", std::process::id()));
    std::fs::create_dir_all(&empty).unwrap();
    std::fs::write(empty.join("notes.txt"), "nothing to build").unwrap();
    let (code, out, _) = ever_one(&["build", "detect", empty.to_str().unwrap()]);
    assert_eq!(code, 1, "{out}");
    assert!(out.contains("no Dockerfile"), "{out}");
    let _ = std::fs::remove_dir_all(&empty);
    let (code, _, err) = ever_one(&["build", "detect", "Z:/no/such/folder/anywhere"]);
    assert_eq!(code, 2, "{err}");
}

#[test]
fn eject_writes_the_dockerfile_and_the_dockerignore_once() {
    let dir = std::env::temp_dir().join(format!("ever-one-eject-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    for name in ["package.json", "package-lock.json", "server.js"] {
        std::fs::copy(fixture("node-express-npm").join(name), dir.join(name)).unwrap();
    }
    let path = dir.to_str().unwrap();
    let (_, detected, _) = ever_one(&["build", "detect", path, "--json"]);
    let detected: serde_json::Value = serde_json::from_str(&detected).unwrap();

    let (code, out, err) = ever_one(&["build", "eject", path]);
    assert_eq!(code, 0, "{out}{err}");
    let written = std::fs::read_to_string(dir.join("Dockerfile")).unwrap();
    assert_eq!(Some(written.as_str()), detected["dockerfile"].as_str());
    let ignore = std::fs::read_to_string(dir.join(".dockerignore")).unwrap();
    assert!(ignore.contains("\nnode_modules\n"), "{ignore}");

    // Once there, it is kept unless --force.
    std::fs::write(dir.join("Dockerfile"), "FROM scratch\n").unwrap();
    let (code, out, _) = ever_one(&["build", "eject", path]);
    assert_eq!(code, 1, "{out}");
    assert!(out.contains("is there already"), "{out}");
    assert_eq!(
        std::fs::read_to_string(dir.join("Dockerfile")).unwrap(),
        "FROM scratch\n"
    );
    let (code, _, _) = ever_one(&["build", "eject", path, "--force"]);
    assert_eq!(code, 0);
    assert_eq!(
        std::fs::read_to_string(dir.join("Dockerfile")).unwrap(),
        written
    );
    let _ = std::fs::remove_dir_all(&dir);
}
