use super::*;
use std::fs;

fn project() -> std::path::PathBuf {
    let root = std::env::temp_dir().join(format!("one-app-draft-{}", ulid::Ulid::new()));
    fs::create_dir(&root).unwrap();
    root.canonicalize().unwrap()
}

#[tokio::test]
async fn drafting_and_acceptance_require_the_same_folder_and_document() {
    let root = project();
    fs::create_dir(root.join("public")).unwrap();
    fs::write(root.join("public/index.html"), "hello").unwrap();
    let result = inspect(&root, Some("demo")).await.unwrap();
    let pin = result["digest"].as_str().unwrap();
    assert!(
        result["document"]
            .as_str()
            .unwrap()
            .contains("dir: 'public'")
    );
    assert_eq!(result["fields"]["runtime.static.dir"]["source"], "found");
    assert!(!root.join(".works").exists());
    assert!(
        render(&root, Some("other"), false, Some(pin))
            .await
            .is_err()
    );
    let other = project();
    fs::create_dir(other.join("public")).unwrap();
    fs::write(other.join("public/index.html"), "hello").unwrap();
    assert!(
        render(&other, Some("demo"), false, Some(pin))
            .await
            .is_err()
    );
    assert!(!other.join(".works").exists());
    render(&root, Some("demo"), false, Some(pin)).await.unwrap();
    assert_eq!(
        fs::read_to_string(root.join(DOCUMENT)).unwrap(),
        result["document"]
    );
    assert!(render(&root, Some("demo"), false, Some(pin)).await.is_err());
}

#[tokio::test]
async fn provider_values_and_source_commands_stay_out_of_a_draft() {
    let root = project();
    fs::write(root.join("package.json"),r#"{"scripts":{"start":"echo PRIVATE_VALUE","postinstall":"touch never"},"dependencies":{"express":"*"}}"#).unwrap();
    fs::write(root.join(".env"), "SECRET=PRIVATE_VALUE").unwrap();
    let plan = inspect(&root, Some("demo")).await.unwrap();
    assert_eq!(plan["start"], "npm start");
    assert!(
        plan["document"]
            .as_str()
            .unwrap()
            .contains("form: container")
    );
    assert!(!plan.to_string().contains("PRIVATE_VALUE"));
    assert!(!root.join("never").exists());
    fs::write(root.join("wrangler.json"),r#"{"main":"dist/index.js","compatibility_date":"2026-01-01","account_id":"PRIVATE_VALUE","vars":{"SECRET":"PRIVATE_VALUE"},"d1_databases":[{"database_id":"PRIVATE_VALUE"}]}"#).unwrap();
    let plan = inspect(&root, Some("demo")).await.unwrap();
    assert!(!plan.to_string().contains("PRIVATE_VALUE"));
    assert!(plan["document"].as_str().unwrap().contains("form: worker"));
    assert_eq!(plan["providerNeeds"], json!(["sql", "settings"]));
    assert!(!root.join(".works").exists());
}

#[tokio::test]
async fn ambiguous_or_unsafe_inputs_cannot_write() {
    let root = project();
    assert!(inspect(&root, Some("demo")).await.is_err());
    fs::write(
        root.join("wrangler.json"),
        r#"{"main":"../dist/index.js","compatibility_date":"2026-01-01"}"#,
    )
    .unwrap();
    assert!(inspect(&root, Some("demo")).await.is_err());
    fs::write(root.join("wrangler.toml"), "main='dist/app.js'").unwrap();
    assert!(inspect(&root, Some("demo")).await.is_err());
    assert!(!root.join(".works").exists());
}
