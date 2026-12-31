//! An App's declared access and needs take precedence over a language or image guess.
//! Keep only bounded facts and issue locations, never document values or commands.

use ever_one_app_document::{AppIssueLevel, Read, read_bytes};
use ever_one_build_detect::{BudgetTree, EntryKind, FileTree, Listing, TreeError};
use ever_one_core::OneError;
use ever_one_preflight_api::Finding;
use serde_json::{Value, json};

use crate::errors::from_host;

const PATH: &str = ".works/works.yml";
const UNSAFE: &str = "Check that .works/works.yml is a regular App document and that the repository can be read in full. Run ever one app check in a checkout.";
const INVALID: &str = "Correct .works/works.yml with ever one app check before deploying. A builder choice cannot replace the App document.";
const DECLARED: &str = "This App needs its declared access and services. For a signed GitHub release use ever one install with its repository URL. For source, run ever one app check in a checkout before ever one deploy.";
const MULTIPLE: &str =
    "Select the intended App in a checkout. A generic build cannot choose between App documents.";

pub(super) async fn first(
    tree: &BudgetTree<'_>,
    listing: &Listing,
    root: Option<&str>,
) -> Result<Option<Value>, OneError> {
    let entry = |path: &str| listing.entries.iter().find(|e| e.path == path);
    let sibling = listing.entries.iter().any(|e| {
        e.path
            .strip_prefix(".works/apps/")
            .is_some_and(|p| p.strip_suffix(".yml").is_some() && !p.contains('/'))
    });
    let nested = root
        .map(|r| r.trim_matches('/'))
        .filter(|r| !r.is_empty())
        .is_some_and(|r| entry(&format!("{r}/{PATH}")).is_some());
    let beside = [
        "ever-app.json",
        "compose.yaml",
        "compose.yml",
        "docker-compose.yml",
        "docker-compose.yaml",
    ]
    .iter()
    .any(|path| entry(path).is_some());
    let other = || {
        if sibling || nested {
            Some(stop("app_document.select", MULTIPLE))
        } else if listing.truncated {
            Some(stop("app_document.incomplete", UNSAFE))
        } else {
            None
        }
    };
    let Some(file) = entry(PATH) else {
        return Ok(
            if entry(".works").is_some_and(|e| e.kind != EntryKind::Dir) {
                Some(stop("app_document.unreadable", UNSAFE))
            } else {
                other()
            },
        );
    };
    if file.kind != EntryKind::File || entry(".works").is_some_and(|e| e.kind != EntryKind::Dir) {
        return Ok(Some(stop("app_document.unreadable", UNSAFE)));
    }
    let bytes = match tree.read(PATH, u64::MAX).await {
        Ok(Some(bytes)) => bytes,
        Err(TreeError::Source(e)) => return Err(from_host(e)),
        Err(TreeError::TooLarge { .. }) => {
            return Ok(Some(stop("app_document.too_large", INVALID)));
        }
        _ => return Ok(Some(stop("app_document.unreadable", UNSAFE))),
    };
    let read = read_bytes(&bytes);
    // An explicit different kind belongs to another reader. A broken or
    // missing kind is ambiguous and must never enable a generic deployment.
    if read
        .value
        .as_ref()
        .and_then(|v| v["kind"].as_str())
        .is_some_and(|k| !k.is_empty() && k != "app")
    {
        return Ok(other());
    }
    Ok(Some(summary(&read, beside)))
}

fn stop(code: &str, fix: &str) -> Value {
    let blocker = Finding::blocker("app_document", code, PATH, fix);
    json!({
        "kind": "app", "builder": null, "framework": null, "port": null,
        "variables": [], "wants": [], "roots": [], "plan": {},
        "app_document": {"status":code,"detected":[],"guessed":[],"targets_that_fit":[]},
        "findings": [blocker], "next_actions": [], "evidence": []
    })
}

fn summary(read: &Read, beside: bool) -> Value {
    let valid = read.is_clean()
        && read.document.is_some()
        && read.version == Some(2)
        && read.value.as_ref().is_some_and(|v| v["kind"] == "app");
    let mut doc = if valid {
        stop("app_document.required", DECLARED)
    } else {
        stop("app_document.invalid", INVALID)
    };
    let info = &mut doc["app_document"];
    info["digest"] = json!(format!("sha256:{}", read.hash));
    info["version"] = json!(read.version);
    info["issues"] = json!(
        read.issues
            .iter()
            .map(|issue| json!({
                "code":issue.code.as_str(),"line":issue.line,"column":issue.column,
                "error":issue.level == AppIssueLevel::Error
            }))
            .collect::<Vec<_>>()
    );
    if valid {
        let v = read.value.as_ref().unwrap_or(&Value::Null);
        let runtime = v["spec"]["runtime"]["form"]
            .as_str()
            .filter(|form| matches!(*form, "worker" | "static" | "container"))
            .unwrap_or("unspecified");
        info["detected"] = json!(["app", "v2", runtime]);
        info["runtime"] = json!(runtime);
        info["public_default"] = json!(v["spec"]["access"]["default"] == "public");
        doc["evidence"] =
            json!([{"file":PATH,"decided":"App document takes precedence over build detection"}]);
    }
    if beside && let Some(findings) = doc["findings"].as_array_mut() {
        findings.push(json!(Finding::warning(
            "app_document",
            "two_documents",
            PATH,
            "Use .works/works.yml before the other project files."
        )));
    }
    doc
}

#[cfg(test)]
mod tests {
    use super::*;
    use ever_one_build_detect::{Budget, MemoryTree, Options, builtin};

    const APP: &str = "kind: app\nname: paper\nspec:\n  appSpecVersion: 2\n  runtime:\n    form: static\n    static:\n      dir: public\n      notFound: 404\n";

    async fn examine(tree: &MemoryTree) -> Value {
        let options = Options::default();
        let input = serde_json::from_value(json!({"repository":"fake:owner/repo"})).unwrap();
        super::super::examine(tree, &builtin().unwrap(), &options, &input)
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn app_read_has_priority_and_a_single_budget() {
        let base = MemoryTree::new()
            .with("Dockerfile", "FROM scratch\nEXPOSE 80\n")
            .with("wrangler.toml", "account_id = 'hidden-value'")
            .with(
                "package.json",
                r#"{"scripts":{"start":"echo hidden-value"}}"#,
            );
        for (text, expected) in [
            (APP.to_owned(), "app_document.required"),
            (format!("version: 2\n{APP}"), "app_document.required"),
            (
                APP.replace("Version: 2", "Version: 3"),
                "app_document.invalid",
            ),
            (
                APP.replace("Version: 2", "Version: 1"),
                "app_document.invalid",
            ),
            (
                "kind: app\nspec: [hidden-value".into(),
                "app_document.invalid",
            ),
            ("not: an-app\n".into(), "app_document.invalid"),
            ("#".repeat(262_145), "app_document.too_large"),
        ] {
            let d = examine(&base.clone().with(PATH, text)).await;
            assert_eq!(d["app_document"]["status"], expected, "{d}");
            assert!(d["read"]["files"].as_u64().unwrap() <= 1);
            assert!(d["read"]["bytes"].as_u64().unwrap() <= Budget::default().per_file);
            assert_eq!(d["next_actions"], json!([]));
            assert_eq!(d["plan"], json!({}));
            assert_eq!(d["findings"][0]["level"], "blocker");
            assert!(!d.to_string().contains("hidden-value"));
        }
        let plain = examine(&base).await;
        let other = examine(&base.with(PATH, "kind: workspace\n")).await;
        assert!(other.get("app_document").is_none());
        assert_eq!(plain["builder"], other["builder"]);
        assert_eq!(
            plain["read"]["files"].as_u64().unwrap() + 1,
            other["read"]["files"]
        );
    }

    #[tokio::test]
    async fn incomplete_inputs_do_not_fall_back_to_a_public_build() {
        let source = MemoryTree::new().with(PATH, APP);
        let budget = BudgetTree::new(&source, Budget::default());
        let mut files = budget.list(10).await.unwrap();
        files
            .entries
            .iter_mut()
            .find(|e| e.path == PATH)
            .unwrap()
            .kind = EntryKind::Other;
        assert_eq!(
            first(&budget, &files, None).await.unwrap().unwrap()["app_document"]["status"],
            "app_document.unreadable"
        );
        let truncated = budget.list(1).await.unwrap();
        assert_eq!(
            first(&budget, &truncated, None).await.unwrap().unwrap()["app_document"]["status"],
            "app_document.incomplete"
        );
        assert_eq!(budget.stats().files, 0);
        let d = examine(&MemoryTree::new().with(".works/apps/shop.yml", APP)).await;
        assert_eq!(d["app_document"]["status"], "app_document.select");
        let monorepo = MemoryTree::new().with("web/.works/works.yml", APP);
        let listed = monorepo.list(10).await.unwrap();
        let budget = BudgetTree::new(&monorepo, Budget::default());
        assert_eq!(
            first(&budget, &listed, Some("web")).await.unwrap().unwrap()["app_document"]["status"],
            "app_document.select"
        );
    }
}
