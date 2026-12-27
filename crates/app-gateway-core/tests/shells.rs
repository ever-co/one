//! Decision 5: a shell carries and the core decides. A shell that reads a role, a cookie or a name of the
//! gateway decides for itself, and then the two forms differ one day.
#![allow(clippy::unwrap_used, reason = "this is a test")]

use std::path::{Path, PathBuf};

/// The shells of this core. A folder that is not there yet is skipped; it is read from its first file on.
const SHELLS: [&str; 2] = ["app-gateway-server", "app-gateway-worker"];
/// What only the core may know, in lower case.
const CORE_ONLY: [&str; 8] = [
    "cookie",
    "role",
    "x-ever-",
    "evg_",
    "/.ever",
    "grant",
    "is_admin",
    "sec-fetch",
];

/// The words of the core that stand in the code of a shell, by line. Comments and tests may name them.
fn found(source: &str) -> Vec<(usize, &'static str)> {
    let code = source
        .split("#[cfg(test)]")
        .next()
        .unwrap_or_default()
        .to_lowercase();
    let mut found = Vec::new();
    for (at, line) in code.lines().enumerate() {
        let line = if line.trim_start().starts_with("//") {
            ""
        } else {
            line
        };
        let words = CORE_ONLY.into_iter().filter(|word| line.contains(word));
        found.extend(words.map(|word| (at + 1, word)));
    }
    found
}

fn sources(folder: &Path, into: &mut Vec<PathBuf>) {
    let Ok(entries) = std::fs::read_dir(folder) else {
        return;
    };
    for path in entries.map(|entry| entry.unwrap().path()) {
        if path.is_dir() {
            sources(&path, into);
        } else if path
            .extension()
            .is_some_and(|kind| kind == "rs" || kind == "ts" || kind == "mjs")
        {
            into.push(path);
        }
    }
}

#[test]
fn no_shell_decides_anything() {
    let crates = Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap();
    let mut files = Vec::new();
    for shell in SHELLS {
        sources(&crates.join(shell).join("src"), &mut files);
    }
    for file in files {
        let found = found(&std::fs::read_to_string(&file).unwrap());
        assert!(
            found.is_empty(),
            "{}: {found:?} belongs to the core",
            file.display()
        );
    }
}

/// The control case: the check sees what it is there for.
#[test]
fn the_check_finds_a_shell_that_decides() {
    let shell = "// a cookie in a comment\nif person.roles.contains(\"admin\") {\n    head.get(\"Cookie\");\n}\n\
                 #[cfg(test)]\nmod tests { const C: &str = \"X-Ever-Identity\"; }\n";
    assert_eq!(found(shell), [(2, "role"), (3, "cookie")]);
    assert_eq!(found("let step = core.resume(&mut flow, answers);\n"), []);
}
