//! The golden runner (feature `testing`): an importer's plan for a fixture, compared with the
//! plan stored next to the fixture (`<name>.plan.json`). A change of the importer or of the fixture
//! that changes the plan fails the run until the stored plan is updated on purpose with
//! [`write_golden`] (a test calls it when its own switch says so; this crate reads no environment).

use std::path::Path;

use crate::{ImportSource, Importer};

/// Runs `importer` on `source` and compares the plan with the JSON at `expected` (whitespace and
/// key order do not matter).
///
/// # Errors
/// A message naming the difference: no plan, no stored plan, or another plan.
pub fn golden(
    importer: &dyn Importer,
    source: &ImportSource,
    expected: &Path,
) -> Result<(), String> {
    let plan = importer
        .plan(source)
        .map_err(|e| format!("{}: no plan: {e}", importer.id()))?;
    let got = serde_json::to_value(&plan).map_err(|e| e.to_string())?;
    let text = std::fs::read_to_string(expected)
        .map_err(|e| format!("{}: no stored plan: {e}", expected.display()))?;
    let want: serde_json::Value = serde_json::from_str(&text)
        .map_err(|e| format!("{}: not JSON: {e}", expected.display()))?;
    if got == want {
        Ok(())
    } else {
        Err(format!(
            "{}: the plan differs from {}\n--- stored\n{}\n--- now\n{}",
            importer.id(),
            expected.display(),
            serde_json::to_string_pretty(&want).unwrap_or_default(),
            serde_json::to_string_pretty(&got).unwrap_or_default()
        ))
    }
}

/// Writes `importer`'s plan for `source` to `expected` as pretty JSON: how a stored plan is
/// updated on purpose.
///
/// # Errors
/// No plan, or the file cannot be written.
pub fn write_golden(
    importer: &dyn Importer,
    source: &ImportSource,
    expected: &Path,
) -> Result<(), String> {
    let plan = importer
        .plan(source)
        .map_err(|e| format!("{}: no plan: {e}", importer.id()))?;
    let text = serde_json::to_string_pretty(&plan).map_err(|e| e.to_string())?;
    std::fs::write(expected, format!("{text}\n")).map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use serde_json::{Value, json};

    use super::{golden, write_golden};
    use crate::{ImportError, ImportPlan, ImportSource, Importer, Reads};

    /// Plans from a JSON file's `repository`.
    struct FromFile;

    impl Importer for FromFile {
        fn id(&self) -> &'static str {
            "from_file"
        }
        fn reads(&self) -> Reads {
            Reads {
                item_kinds: Vec::new(),
                files: vec!["*.json"],
            }
        }
        fn plan(&self, source: &ImportSource) -> Result<ImportPlan, ImportError> {
            let ImportSource::ProjectFile { content, .. } = source else {
                return Err(ImportError::Unsupported("items".into()));
            };
            let file: Value = serde_json::from_slice(content)
                .map_err(|e| ImportError::Unreadable(e.to_string()))?;
            Ok(ImportPlan {
                flow_input: json!({ "version": 1, "repository": file["repository"] }),
                findings: Vec::new(),
                unmapped: Vec::new(),
                variables: Vec::new(),
            })
        }
    }

    fn file(repository: &str) -> ImportSource {
        ImportSource::ProjectFile {
            name: "project.json".into(),
            content: serde_json::to_vec(&json!({ "repository": repository })).unwrap(),
        }
    }

    #[test]
    fn a_golden_run_fails_when_the_fixture_changes() {
        let dir = std::env::temp_dir().join(format!("one-golden-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let stored = dir.join("project.plan.json");
        std::fs::write(
            &stored,
            r#"{ "unmapped": [], "findings": [],
                 "flow_input": { "repository": "github.com:acme/shop", "version": 1 } }"#,
        )
        .unwrap();
        // Control: the unchanged fixture passes (formatting and key order do not matter).
        assert_eq!(
            golden(&FromFile, &file("github.com:acme/shop"), &stored),
            Ok(())
        );
        // The fixture changed: the plan differs, and the run says how.
        let error = golden(&FromFile, &file("github.com:acme/other"), &stored).unwrap_err();
        assert!(
            error.contains("acme/other") && error.contains("differs"),
            "{error}"
        );
        // Writing it on purpose makes the changed fixture pass.
        write_golden(&FromFile, &file("github.com:acme/other"), &stored).unwrap();
        assert_eq!(
            golden(&FromFile, &file("github.com:acme/other"), &stored),
            Ok(())
        );
        // No stored plan is a failure, not a pass.
        assert!(golden(&FromFile, &file("x"), &dir.join("missing.plan.json")).is_err());
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
