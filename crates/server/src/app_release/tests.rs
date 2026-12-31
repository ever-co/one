use super::*;
use ever_app_package::{PackageBuild, PackageFile, PackageInput, write_package};
use ever_one_crypto::ecdsa;
use serde_json::from_slice;

const REPO: &str = "https://github.com/acme/notes";
const SPEC: &[u8] = b"kind: app\nname: notes\nspec:\n  appSpecVersion: 2\n  runtime:\n    form: static\n    static:\n      dir: public\n";

fn package(spec: &[u8]) -> ever_app_package::WrittenPackage {
    write_package(PackageInput {
        name: "notes",
        version: "1.0.0",
        form: PackageForm::Static,
        commit: Some("0123456789abcdef0123456789abcdef01234567"),
        build: PackageBuild {
            strategy: "app".into(),
            adapter: None,
            repeatable: true,
            cleared: None,
        },
        marks: vec![],
        spec,
        worker: vec![],
        assets: vec![PackageFile::new("index.html", b"Notes")],
        migrations: vec![],
        tools: None,
        image: None,
    })
    .expect("fixture package")
}

#[test]
fn workspace_trust_is_a_single_explicit_local_choice() {
    #[derive(clap::Parser)]
    struct Command {
        #[command(flatten)]
        install: Install,
    }
    let base = [
        "install",
        REPO,
        "--publisher-workspace",
        "01ARZ3NDEKTSV4RRFFQ69G5FAV",
    ];
    let command = Command::try_parse_from(base).unwrap();
    assert_eq!(
        command.install.publisher_workspace.as_deref(),
        Some("01ARZ3NDEKTSV4RRFFQ69G5FAV")
    );
    assert!(!command.install.remember_publisher);
    for extra in [
        &["--remember-publisher"][..],
        &["--release-file", "untrusted.json"],
        &["--publisher-key", "key.pem"],
        &["--publisher-sha256", "other"],
        &["--target", "tgt_test"],
        &["--resource", "res_test"],
        &["--server-group", "g1", "--project", "test"],
        &["--approve-plan", "digest"],
    ] {
        assert!(Command::try_parse_from(base.into_iter().chain(extra.iter().copied())).is_err());
    }
}

#[test]
fn repository_links_are_unambiguous() {
    let source = Source::parse("https://github.com/Acme/Notes.git/").unwrap();
    assert_eq!(source.repository(), REPO);
    assert_eq!(source.tag(), None);
    assert_eq!(
        Source::parse(&format!("{REPO}/releases/tag/v1.0.0"))
            .unwrap()
            .tag(),
        Some("v1.0.0")
    );
    for input in [
        "https://user@github.com/org/repo",
        "https://github.com:443/org/repo",
        "https://github.com/org/repo?key=value",
        "https://github.com/org/%2e%2e",
        "https://github.com/org/repo#tag",
        "https://github.com/org/repo/releases/tag/..",
        "https://github.com/org/repo/tree/main",
        "http://github.com/org/repo",
        "file:///tmp/app",
        "https://github.com/org/repo/../repo",
        "https://github.com/org/a\\b",
        "https://github.com/a/b/releases/tag/aa/bb",
    ] {
        assert!(Source::parse(input).is_err());
    }
}

#[test]
fn unlisted_release_is_bound_to_a_publisher_repository_version_and_content() {
    let (key, pem) = ecdsa::generate_p256().unwrap();
    let source = Source::parse(REPO).unwrap();
    let package = package(SPEC);
    let bytes = seal(&package, REPO, "v1.0.0", None, &key).unwrap();
    let app = envelope::verify(&source, Some("v1.0.0"), &bytes, &pem).unwrap();
    assert_eq!(app.digest, package.head.digest);
    assert_eq!(app.assets["index.html"].as_ref(), b"Notes");
    assert!(compatible(&app, false).is_ok());
    assert!(compatible(&app, true).is_err());
    let other = Source::parse("https://github.com/acme/other").unwrap();
    assert!(envelope::verify(&other, None, &bytes, &pem).is_err());
    assert!(envelope::verify(&source, Some("v2.0.0"), &bytes, &pem).is_err());
    let (_, wrong) = ecdsa::generate_p256().unwrap();
    assert!(envelope::verify(&source, None, &bytes, &wrong).is_err());
    for pointer in [
        "/signature",
        "/manifest",
        "/digest",
        "/tag",
        "/blobs/0/bytes",
        "/blobs/0/digest",
    ] {
        let mut doc: Value = from_slice(&bytes).unwrap();
        *doc.pointer_mut(pointer).unwrap() = json!("dGFtcGVyZWQ=");
        assert!(
            envelope::verify(&source, None, &serde_json::to_vec(&doc).unwrap(), &pem).is_err(),
            "{pointer}"
        );
    }
    let mut doc: Value = from_slice(&bytes).unwrap();
    doc["blobs"][1] = doc["blobs"][0].clone();
    assert!(envelope::verify(&source, None, &serde_json::to_vec(&doc).unwrap(), &pem).is_err());
    assert!(seal(&package, REPO, "v2.0.0", None, &key).is_err());
    assert!(
        seal(
            &package,
            REPO,
            "1.0.0",
            Some("registry.invalid/app:mutable"),
            &key
        )
        .is_err()
    );
}

#[test]
fn author_and_installer_share_document_rules() {
    let (key, _) = ecdsa::generate_p256().unwrap();
    for spec in [
        "kind: app\nname: other\nspec:\n  appSpecVersion: 2\n  runtime:\n    form: static\n    static:\n      dir: public\n",
        "kind: app\nname: notes\nspec:\n  appSpecVersion: 2\n  runtime:\n    form: container\n",
        "kind: app\nname: notes\nspec:\n  appSpecVersion: 1\n",
    ] {
        assert!(seal(&package(spec.as_bytes()), REPO, "1.0.0", None, &key).is_err());
    }
}

#[test]
fn new_rights_and_private_targets_are_never_silently_granted() {
    let (key, pem) = ecdsa::generate_p256().unwrap();
    let bytes = seal(&package(SPEC), REPO, "1.0.0", None, &key).unwrap();
    let mut app = envelope::verify(&Source::parse(REPO).unwrap(), None, &bytes, &pem).unwrap();
    for spec in [
        json!({"needs":[{"name":"db"}]}),
        json!({"env":[{"name":"secret"}]}),
        json!({"access":{"roles":[{}]}}),
        json!({"provisioning":{}}),
    ] {
        app.spec = spec;
        assert!(compatible(&app, false).is_err());
    }
    app.config.form = PackageForm::Container;
    app.spec = json!({"access":{"default":"members"}});
    assert!(compatible(&app, true).is_err());
}
