//! The marks vectors (spec 089 / H68 decision 40, S6 §2.3, T20) in `tests/marks.json`: each case's
//! files with the marks its configuration declares. Without values, the build's check
//! ([`check_marks`]) gives exactly the case's issues, each at its code, file and line; with values,
//! an installation's [`fill`] gives exactly those issues, or, with none, exactly the filled files.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    reason = "a failed unwrap is the test failing"
)]

use std::collections::BTreeMap;

use ever_one_app_package::{MarkedFile, PackIssue, PackageMark, check_marks, fill};
use serde::Deserialize;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Vectors {
    #[allow(dead_code, reason = "what the file holds, for its reader")]
    about: String,
    cases: Vec<Case>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Case {
    name: String,
    files: BTreeMap<String, String>,
    marks: Vec<PackageMark>,
    #[serde(default)]
    values: Option<BTreeMap<String, String>>,
    issues: Vec<Issue>,
    #[serde(default)]
    filled: Option<BTreeMap<String, String>>,
}

#[derive(Debug, Deserialize, Eq, Ord, PartialEq, PartialOrd)]
#[serde(deny_unknown_fields)]
struct Issue {
    code: String,
    file: String,
    line: Option<usize>,
}

fn issues(found: &[PackIssue]) -> Vec<Issue> {
    let mut issues: Vec<_> = found
        .iter()
        .map(|issue| Issue {
            code: issue.code.to_owned(),
            file: issue.path.clone(),
            line: issue.line,
        })
        .collect();
    issues.sort();
    issues
}

#[test]
fn every_marks_vector_holds() {
    let vectors: Vectors = serde_json::from_str(include_str!("marks.json")).unwrap();
    assert!(!vectors.cases.is_empty());
    for case in vectors.cases {
        let files: Vec<MarkedFile<'_>> = case
            .files
            .iter()
            .map(|(path, text)| MarkedFile {
                path: path.as_str(),
                bytes: text.as_bytes(),
            })
            .collect();
        let mut expected = case.issues;
        expected.sort();
        let Some(values) = case.values else {
            assert!(
                case.filled.is_none(),
                "{}: filled without values",
                case.name
            );
            assert_eq!(
                issues(&check_marks(&files, &case.marks)),
                expected,
                "{}",
                case.name
            );
            continue;
        };
        match fill(&files, &case.marks, &values) {
            Ok(filled) => {
                assert_eq!(expected, [], "{}: filled", case.name);
                let texts: BTreeMap<String, String> = filled
                    .files
                    .into_iter()
                    .map(|(path, bytes)| (path, String::from_utf8(bytes).unwrap()))
                    .collect();
                assert_eq!(Some(texts), case.filled, "{}", case.name);
            }
            Err(found) => assert_eq!(issues(&found), expected, "{}", case.name),
        }
    }
}
