#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    reason = "a failed unwrap is the test failing"
)]

use std::path::PathBuf;

use ever_app_package::{MigrationPhase, read_package};
use serde_json::json;

use crate::{
    BuildFacts, Limits, PACKAGE_TOO_LARGE, PackError, Package, PackageForm, Worker, layout_of,
    pack, pack_layout,
};

/// A folder of its own below the system's temporary one, removed when the test ends.
struct Scratch(PathBuf);

impl Scratch {
    fn new(name: &str) -> Self {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or_default();
        let dir = std::env::temp_dir().join(format!(
            "ever-one-app-package-{name}-{}-{nanos}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }

    fn file(&self, path: &str, text: &str) -> &Self {
        let at = self.0.join(path);
        std::fs::create_dir_all(at.parent().unwrap()).unwrap();
        std::fs::write(at, text).unwrap();
        self
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn facts() -> BuildFacts {
    BuildFacts {
        version: "1.0.0".into(),
        strategy: "app".into(),
        repeatable: true,
        ..BuildFacts::default()
    }
}

const WORKER: &str = "kind: app\nname: notes\nspec:\n  appSpecVersion: 2\n  runtime:\n    \
                      form: worker\n    worker:\n      entry: dist/server/index.js\n      \
                      assets: { dir: dist/client }\n      compatibilityDate: 2026-10-01\n  \
                      needs:\n    - name: db\n      type: sql\n      engines: [postgres]\n      \
                      migrations: { dir: migrations, contract: [migrations/0002_drop.sql] }\n";

fn packed(scratch: &Scratch, document: &str, facts: &BuildFacts) -> Package {
    pack(&scratch.0, document.as_bytes(), facts, &[]).unwrap_or_else(|e| panic!("{e}"))
}

fn worker_names(package: &Package) -> Vec<String> {
    let content = read_package(&package.digest, &package.manifest, &package.parts).unwrap();
    content.worker.iter().map(|f| f.path.to_string()).collect()
}

fn refused(error: PackError) -> Vec<(&'static str, String)> {
    match error {
        PackError::Refused(issues) => issues.into_iter().map(|i| (i.code, i.path)).collect(),
        PackError::Read { path, error } => panic!("read {}: {error}", path.display()),
    }
}

/// A-H68-18: names relative to the folders of their parts, the same digest in any order of
/// writing, and nothing of the result the document does not name.
#[test]
fn a_worker_is_packed_with_names_below_the_folders_of_its_parts() {
    let files = [
        ("dist/server/index.js", "export default {};\n"),
        ("dist/server/chunks/a.js", "export const a = 1;\n"),
        ("dist/client/index.html", "<!doctype html>"),
        ("migrations/0001_init.sql", "CREATE TABLE a (id int);\n"),
        ("migrations/0002_drop.sql", "DROP TABLE a;\n"),
        ("README.md", "not packed\n"),
    ];
    let first = Scratch::new("order-a");
    for (path, text) in files {
        first.file(path, text);
    }
    let second = Scratch::new("order-b");
    for (path, text) in files.iter().rev() {
        second.file(path, text);
    }
    let a = packed(&first, WORKER, &facts());
    let b = packed(&second, WORKER, &facts());
    assert_eq!(
        a.digest, b.digest,
        "another order of writing changes nothing"
    );

    assert_eq!(worker_names(&a), ["chunks/a.js", "index.js"]);
    let assets: Vec<&str> = a
        .config
        .assets
        .as_ref()
        .unwrap()
        .files
        .iter()
        .map(|f| f.path.as_str())
        .collect();
    assert_eq!(assets, ["index.html"]);
    let migrations: Vec<(&str, MigrationPhase)> = a
        .config
        .migrations
        .as_ref()
        .unwrap()
        .files
        .iter()
        .map(|f| (f.path.as_str(), f.phase))
        .collect();
    assert_eq!(
        migrations,
        [
            ("db/0001_init.sql", MigrationPhase::Expand),
            ("db/0002_drop.sql", MigrationPhase::Contract)
        ]
    );
    assert_eq!(a.config.name, "notes");
    assert!(
        a.config.build.cleared.is_none(),
        "an empty list is left out"
    );
}

#[test]
fn a_folder_of_one_part_below_another_is_packed_once() {
    let scratch = Scratch::new("nested");
    scratch
        .file("dist/index.js", "export default {};\n")
        .file("dist/client/app.css", "body{}");
    std::fs::create_dir_all(scratch.0.join("migrations")).unwrap();
    let document = WORKER.replace("dist/server/index.js", "dist/index.js");
    let package = packed(&scratch, &document, &facts());
    assert_eq!(
        worker_names(&package),
        ["index.js"],
        "the static files stay out of the code"
    );
    assert_eq!(package.config.assets.unwrap().files[0].path, "app.css");
}

#[test]
fn the_limits_are_checked_on_the_sizes_before_a_byte_is_read() {
    let scratch = Scratch::new("limits");
    scratch
        .file("dist/server/index.js", "export default {};\n")
        .file("dist/client/a.css", "a")
        .file("dist/client/b.css", "b")
        .file("migrations/0001_init.sql", "SELECT 1;\n");
    let value = json!({
        "name": "notes",
        "spec": { "runtime": { "form": "worker", "worker": {
            "entry": "dist/server/index.js", "assets": { "dir": "dist/client" } } } }
    });
    let layout = layout_of(&value, Some(2), None).unwrap();
    let small = Limits {
        code_bytes: 4,
        static_files: 1,
        all_bytes: 10,
    };
    let issues = refused(
        pack_layout(&scratch.0, b"kind: app\n", &layout, &facts(), &[], small).unwrap_err(),
    );
    assert_eq!(
        issues,
        [
            (PACKAGE_TOO_LARGE, "worker".to_owned()),
            (PACKAGE_TOO_LARGE, "assets".to_owned()),
            (PACKAGE_TOO_LARGE, String::new()),
        ]
    );
    assert_eq!(Limits::PACKER.code_bytes, 64 << 20);
    assert_eq!(Limits::PACKER.static_files, 100_000);
    assert_eq!(Limits::PACKER.all_bytes, 2 << 30);
}

#[test]
fn a_document_with_errors_or_a_missing_entry_is_never_packed() {
    let scratch = Scratch::new("missing");
    let broken = refused(
        pack(
            &scratch.0,
            b"kind: app\nname: notes\nspec: [\n",
            &facts(),
            &[],
        )
        .unwrap_err(),
    );
    assert_eq!(broken[0].0, "yaml_syntax", "{broken:?}");

    let issues = refused(pack(&scratch.0, WORKER.as_bytes(), &facts(), &[]).unwrap_err());
    let missing = |path: &str| ("file_missing", path.to_owned());
    assert_eq!(
        issues,
        [
            missing("dist/server"),
            missing("dist/client"),
            missing("migrations"),
            missing("dist/server/index.js"),
        ]
    );
}

#[test]
fn a_static_app_and_an_alternative_are_packed_from_their_own_blocks() {
    let scratch = Scratch::new("static");
    scratch
        .file("public/index.html", "<!doctype html>")
        .file("dist/server/index.js", "export default {};\n");
    let document = "kind: app\nname: notes\nspec:\n  appSpecVersion: 2\n  runtime:\n    \
                    form: worker\n    worker:\n      entry: dist/server/index.js\n      \
                    compatibilityDate: 2026-10-01\n    alternatives:\n      - form: static\n        \
                    static: { dir: public }\n";
    let as_static = BuildFacts {
        form: Some(PackageForm::Static),
        ..facts()
    };
    let package = packed(&scratch, document, &as_static);
    assert_eq!(package.config.form, PackageForm::Static);
    assert_eq!(package.config.assets.unwrap().files[0].path, "index.html");
    assert!(package.config.worker.is_none());
}

#[test]
fn a_layout_is_read_from_the_document_alone() {
    let value = json!({
        "name": "notes",
        "spec": { "runtime": { "form": "worker", "worker": { "entry": "./index.js" } } }
    });
    let layout = layout_of(&value, Some(2), None).unwrap();
    assert_eq!(
        layout.worker,
        Some(Worker {
            folder: String::new(),
            entry: "index.js".into()
        })
    );
    let old = layout_of(&json!({ "name": "notes", "spec": {} }), Some(1), None).unwrap();
    assert_eq!(old.form, PackageForm::Container);
    let none = layout_of(&value, Some(2), Some(PackageForm::Static)).unwrap_err();
    assert_eq!(none[0].code, "required");
    assert_eq!(none[0].path, "/spec/runtime/alternatives");
}

#[cfg(unix)]
#[test]
fn a_link_is_never_followed() {
    let scratch = Scratch::new("link");
    scratch.file("dist/server/index.js", "export default {};\n");
    std::os::unix::fs::symlink("/etc", scratch.0.join("dist/server/etc")).unwrap();
    std::fs::create_dir_all(scratch.0.join("dist/client")).unwrap();
    std::fs::create_dir_all(scratch.0.join("migrations")).unwrap();
    let issues = match pack(&scratch.0, WORKER.as_bytes(), &facts(), &[]).unwrap_err() {
        PackError::Refused(issues) => issues,
        PackError::Read { path, error } => panic!("read {}: {error}", path.display()),
    };
    assert_eq!(issues[0].code, "package_unsafe", "{issues:?}");
    assert_eq!(issues[0].reason, Some("not_a_file"));
    assert_eq!(issues[0].path, "dist/server/etc");
}
