//! Exercise the public command shapes and the real offline author path.

use super::*;
use clap::Parser;

#[derive(Debug, Parser)]
struct Cli {
    #[command(subcommand)]
    action: Action,
}

struct Folder(PathBuf);

impl Folder {
    fn new() -> Self {
        let path = std::env::temp_dir().join(format!("ever-author-{}", ulid::Ulid::new()));
        fs::create_dir(&path).unwrap();
        Self(path)
    }
}

impl Drop for Folder {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn action(args: &[&str]) -> Action {
    Cli::try_parse_from(std::iter::once("app").chain(args.iter().copied()))
        .unwrap()
        .action
}

#[test]
fn the_starter_works_without_a_git_install_or_a_network_and_never_replaces_files() {
    assert!(matches!(
        action(&["new", "paper", "--no-git"]),
        Action::New { no_git: true, .. }
    ));
    let root = Folder::new();
    let dir = root.0.join("paper");
    starter::create(
        &dir,
        "paper",
        false,
        false,
        false,
        starter::Template::Static,
    )
    .unwrap();
    let html = fs::read_to_string(dir.join("public/index.html")).unwrap();
    assert!(html.contains("<h1>Paper</h1>"));
    assert!(html.contains("href=\"health.json\""));
    assert!(dir.join("public/health.json").is_file());
    assert!(dir.join("public/ever-app.css").is_file());
    assert!(!dir.join(".git").exists());
    let file = dir.join(DOCUMENT);
    assert_eq!(
        run(action(&["check", file.to_str().unwrap(), "--json"])).unwrap(),
        0
    );
    fs::write(&file, "edited").unwrap();
    assert!(
        starter::create(
            &dir,
            "paper",
            false,
            false,
            false,
            starter::Template::Static
        )
        .is_err()
    );
    assert!(starter::create(&dir, "paper", true, false, false, starter::Template::Static).is_err());
    assert!(starter::init(&dir, Some("paper"), false).is_err());
    assert_eq!(fs::read_to_string(&file).unwrap(), "edited");
    assert_eq!(run(action(&["check", file.to_str().unwrap()])).unwrap(), 1);
}

#[test]
fn only_an_explicit_flag_requests_public_access() {
    let root = Folder::new();
    for (name, public) in [("paper", false), ("open", true)] {
        let dir = root.0.join(name);
        starter::create(&dir, name, false, false, public, starter::Template::Static).unwrap();
        assert_eq!(preview(&dir).unwrap().public_access, public);
    }
    let adopted = root.0.join("adopted");
    fs::create_dir(&adopted).unwrap();
    starter::init(&adopted, None, true).unwrap();
    assert!(
        fs::read_to_string(adopted.join(DOCUMENT))
            .unwrap()
            .contains("default: public")
    );
}

#[test]
fn init_only_adds_a_document_to_an_existing_project() {
    let root = Folder::new();
    let existing = root.0.join("index.html");
    fs::write(&existing, b"existing").unwrap();
    for invalid in [
        "",
        "notes/",
        "A",
        "title<",
        "two words",
        "..",
        "-first",
        "end-",
    ] {
        assert!(starter::init(&root.0, Some(invalid), false).is_err());
    }
    assert!(!root.0.join(".works").exists());
    let target = root.0.to_str().unwrap();
    assert_eq!(
        run(action(&["init", "--dir", target, "--name", "true"])).unwrap(),
        0
    );
    let read = read_bytes(&fs::read(root.0.join(DOCUMENT)).unwrap());
    assert!(read.is_clean());
    assert_eq!(read.value.unwrap()["name"], "true");
    assert_eq!(fs::read(&existing).unwrap(), b"existing");
    assert!(!root.0.join("public").exists());
}

#[test]
fn diagnostics_do_not_reproduce_the_document() {
    let read = read_bytes(b"kind: app\nname: 'do-not-echo'\nspec: []\n");
    assert!(!read.is_clean());
    let json: serde_json::Value = serde_json::from_str(&check_report(&read, true)).unwrap();
    assert_eq!(json["valid"], false);
    assert!(json["issues"][0]["code"].is_string());
    assert!(json["issues"][0]["line"].is_number());
    assert!(!json.to_string().contains("do-not-echo"));
    assert!(!check_report(&read, false).contains("do-not-echo"));
}

#[test]
fn keygen_writes_the_public_half_separately_and_never_overwrites_a_key() {
    let root = Folder::new();
    let key = root.0.join("author.der");
    let public = root.0.join("author.pem");
    let args = ["keygen", "--out", key.to_str().unwrap()];
    assert_eq!(run(action(&args)).unwrap(), 0);
    let original = fs::read(&key).unwrap();
    let expected = ever_one_crypto::ecdsa::public_pem_of(&original).unwrap();
    assert_eq!(fs::read_to_string(&public).unwrap(), expected);
    assert!(run(action(&args)).is_err());
    assert_eq!(fs::read(&key).unwrap(), original);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        assert_eq!(key.metadata().unwrap().permissions().mode() & 0o777, 0o600);
    }
}

fn pack(root: &Path) -> Action {
    action(&[
        "pack",
        "--repository",
        "https://github.com/acme/paper",
        "--tag",
        "v1.0.0",
        "--commit",
        "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
        "--dir",
        root.join("paper").to_str().unwrap(),
        "--key",
        root.join("author.der").to_str().unwrap(),
        "--out",
        root.join("ever-app-release.json").to_str().unwrap(),
    ])
}

fn publisher() -> Folder {
    let root = Folder::new();
    starter::create(
        &root.0.join("paper"),
        "paper",
        false,
        false,
        false,
        starter::Template::Static,
    )
    .unwrap();
    keygen(&root.0.join("author.der"), &root.0.join("author.pem")).unwrap();
    root
}

#[test]
fn worker_entry_and_container_digest_are_checked_before_signing() {
    let root = publisher();
    let app = root.0.join("paper");
    let doc = app.join(DOCUMENT);
    fs::write(&doc, "version: 2\nkind: app\nname: paper\nspec:\n  appSpecVersion: 2\n  runtime:\n    form: worker\n    worker:\n      entry: dist/index.js\n      compatibilityDate: '2026-12-01'\n").unwrap();
    assert!(run(pack(&root.0)).is_err());
    fs::create_dir(app.join("dist")).unwrap();
    fs::write(
        app.join("dist/index.js"),
        "export default { fetch() { return new Response('ok') } };",
    )
    .unwrap();
    run(pack(&root.0)).unwrap();

    let root = publisher();
    fs::write(root.0.join("paper").join(DOCUMENT),
        "version: 2\nkind: app\nname: paper\nspec:\n  appSpecVersion: 2\n  runtime:\n    form: container\n").unwrap();
    assert!(run(pack(&root.0)).is_err());
    let image = format!("ghcr.io/acme/paper@sha256:{}", "a".repeat(64));
    let with_image = |reference: &str| {
        run(action(&[
            "pack",
            "--repository",
            "https://github.com/acme/paper",
            "--tag",
            "1.0.0",
            "--commit",
            "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
            "--dir",
            root.0.join("paper").to_str().unwrap(),
            "--key",
            root.0.join("author.der").to_str().unwrap(),
            "--out",
            root.0.join("release.json").to_str().unwrap(),
            "--image",
            reference,
        ]))
    };
    assert!(with_image("ghcr.io/acme/paper:latest").is_err());
    with_image(&image).unwrap();
}

#[test]
fn signed_package_digest_is_stable_and_changes_with_the_build() {
    let mut digests = Vec::new();
    for changed in [false, false, true] {
        let root = publisher();
        if changed {
            fs::write(root.0.join("paper/public/index.html"), "new").unwrap();
        }
        run(pack(&root.0)).unwrap();
        let release: serde_json::Value =
            serde_json::from_slice(&fs::read(root.0.join("ever-app-release.json")).unwrap())
                .unwrap();
        digests.push(release["digest"].as_str().unwrap().to_owned());
    }
    assert_eq!(digests[0], digests[1]);
    assert_ne!(digests[0], digests[2]);
}

#[test]
fn the_publisher_writes_one_nonempty_json_release_and_refuses_a_second_write() {
    let root = publisher();
    let output = root.0.join("ever-app-release.json");
    run(pack(&root.0)).unwrap();
    let bytes = fs::read(&output).unwrap();
    let release: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
    assert!(release.is_object());
    assert!(run(pack(&root.0)).is_err());
    assert_eq!(fs::read(output).unwrap(), bytes);
}

#[test]
fn hidden_files_and_credentials_stop_publication_before_writing_the_release() {
    for name in [".env", "publisher.pem", "plain.js", "renamed.bin"] {
        let root = publisher();
        let body = if name == "renamed.bin" {
            fs::read(root.0.join("author.der")).unwrap()
        } else if name == "plain.js" {
            b"-----BEGIN PRIVATE KEY-----".to_vec()
        } else {
            b"sample".to_vec()
        };
        fs::write(root.0.join("paper/public").join(name), body).unwrap();
        assert!(run(pack(&root.0)).is_err());
        assert!(!root.0.join("ever-app-release.json").exists());
    }
}

#[cfg(unix)]
#[test]
fn symlinked_output_and_document_folders_are_refused() {
    use std::os::unix::fs::symlink;
    let root = publisher();
    let app = root.0.join("paper");
    symlink(root.0.join("author.der"), app.join("public/file")).unwrap();
    assert!(run(pack(&root.0)).is_err());
    let other = root.0.join("other");
    fs::create_dir(&other).unwrap();
    symlink(&app, other.join(".works")).unwrap();
    assert!(starter::init(&other, Some("other"), false).is_err());
    assert!(!app.join("works.yml").exists());
}
