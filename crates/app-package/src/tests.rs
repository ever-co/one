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
    BuildFacts, ClearedFinding, Limits, MARK_IN_HASHED_FILE, MARK_UNDECLARED, MARK_UNSAFE_PLACE,
    MarkContext, MarkedFile, PACKAGE_TOO_LARGE, PackError, PackIssue, Package, PackageForm,
    PackageMark, Worker, fill, layout_of, pack, pack_layout,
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

/// A build result of the `WORKER` document that packs as it is.
fn built(name: &str) -> Scratch {
    let scratch = Scratch::new(name);
    scratch
        .file("dist/server/index.js", "export default {};\n")
        .file("dist/client/index.html", "<!doctype html>")
        .file("migrations/0001_init.sql", "CREATE TABLE a (id int);\n");
    scratch
}

fn issues_of(error: PackError) -> Vec<PackIssue> {
    match error {
        PackError::Refused(issues) => issues,
        PackError::Read { path, error } => panic!("read {}: {error}", path.display()),
    }
}

/// Each issue as its code, its reason and its path, sorted.
fn named(issues: &[PackIssue]) -> Vec<(&'static str, Option<&'static str>, &str)> {
    let mut named: Vec<_> = issues
        .iter()
        .map(|issue| (issue.code, issue.reason, issue.path.as_str()))
        .collect();
    named.sort_unstable();
    named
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

/// Two parts in one folder would pack the same files twice, the worker's code as static files for
/// anyone to read: the layout is refused at the second folder.
#[test]
fn two_parts_never_share_a_folder() {
    let shared = |document: &str| {
        let read = ever_one_app_document::read_bytes(document.as_bytes());
        let layout = layout_of(read.value.as_ref().unwrap(), read.version, None);
        named(&layout.unwrap_err())
            .into_iter()
            .map(|(code, reason, path)| (code, reason, path.to_owned()))
            .collect::<Vec<_>>()
    };
    let twice = |path: &str| ("package_unsafe", Some("path_twice"), path.to_owned());
    let assets = "/spec/runtime/worker/assets/dir";
    let migrations = "/spec/needs/0/migrations/dir";
    assert_eq!(
        shared(&WORKER.replace("dist/client", "dist/server")),
        [twice(assets)]
    );
    assert_eq!(
        shared(&WORKER.replace("dist/client", "./dist/server/")),
        [twice(assets)],
        "the same folder written otherwise"
    );
    assert_eq!(
        shared(&WORKER.replace("dir: migrations", "dir: dist/client")),
        [twice(migrations)]
    );
    assert_eq!(
        shared(&WORKER.replace("dir: migrations", "dir: dist/server")),
        [twice(migrations)]
    );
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

/// A-H68-19: an environment file and a key by their names, wherever they stand; none of them is
/// cleared.
#[test]
fn what_is_never_in_a_package_is_refused_by_its_name() {
    let scratch = built("kept-out");
    scratch
        .file("dist/client/.env.production", "A=1\n")
        .file("migrations/keys/id_ed25519", "not a key\n")
        .file("dist/server/tls/site.key", "not a key\n");
    let issues = issues_of(pack(&scratch.0, WORKER.as_bytes(), &facts(), &[]).unwrap_err());
    assert_eq!(
        named(&issues),
        [
            (
                "secret_found",
                Some("env_file"),
                "dist/client/.env.production"
            ),
            ("secret_found", Some("key_file"), "dist/server/tls/site.key"),
            (
                "secret_found",
                Some("key_file"),
                "migrations/keys/id_ed25519"
            ),
        ]
    );
}

/// What version control keeps (a folder, or the file a submodule leaves) is left out of every part,
/// so a part whose folder is a checkout still packs, and the package lists what it left out.
#[test]
fn what_version_control_keeps_is_left_out() {
    let scratch = built("version-control");
    scratch
        .file("dist/server/.git/config", "[core]\n")
        .file("dist/server/.hg/hgrc", "[ui]\n")
        .file(
            "dist/client/vendor/.git",
            "gitdir: ../../.git/modules/vendor\n",
        )
        .file("dist/client/vendor/a.css", "a {}\n");
    let package = packed(&scratch, WORKER, &facts());
    let mut left_out: Vec<(&str, &str)> = package
        .left_out
        .iter()
        .map(|out| (out.path.as_str(), out.kind))
        .collect();
    left_out.sort_unstable();
    assert_eq!(
        left_out,
        [
            ("dist/client/vendor/.git", "version_control"),
            ("dist/server/.git", "version_control"),
            ("dist/server/.hg", "version_control"),
        ],
        "what is left out is said"
    );
    assert_eq!(worker_names(&package), ["index.js"]);
    let assets: Vec<&str> = package
        .config
        .assets
        .as_ref()
        .unwrap()
        .files
        .iter()
        .map(|f| f.path.as_str())
        .collect();
    assert_eq!(assets, ["index.html", "vendor/a.css"]);
}

/// A-H68-19: a value that looks like a secret stops the build at its line, named by its digest and
/// never quoted; cleared by that digest, the build packs, the configuration holds the clearing and
/// the package says where the value stands.
#[test]
fn a_value_that_looks_like_a_secret_is_packed_only_once_cleared() {
    let value = "q7Xk2Lm9Pz4Rt8Vb3Nw6Hy1Jc5Fd0Gs";
    let scratch = built("alarm");
    scratch.file(
        "dist/server/settings.js",
        &format!("// settings\nexport const API_TOKEN = \"{value}\";\n"),
    );
    let issues = issues_of(pack(&scratch.0, WORKER.as_bytes(), &facts(), &[]).unwrap_err());
    assert_eq!(issues.len(), 1, "{issues:?}");
    let alarm = &issues[0];
    assert_eq!(
        (alarm.code, alarm.reason, alarm.path.as_str(), alarm.line),
        (
            "secret_found",
            Some("secret_value"),
            "dist/server/settings.js",
            Some(2)
        )
    );
    let digest = alarm.digest.clone().unwrap();
    assert_eq!(digest, crate::scan::digest_of(value.as_bytes()));
    assert!(!alarm.message.contains(value), "{}", alarm.message);
    let shown = serde_json::to_string(&issues).unwrap();
    assert!(!shown.contains(value), "{shown}");

    let cleared = [ClearedFinding {
        digest: digest.clone(),
        reason: "A value for the local example, no key.".into(),
    }];
    let package =
        pack(&scratch.0, WORKER.as_bytes(), &facts(), &cleared).unwrap_or_else(|e| panic!("{e}"));
    assert_eq!(package.config.build.cleared.as_deref(), Some(&cleared[..]));
    assert_eq!(package.cleared.len(), 1);
    assert_eq!(package.cleared[0].path, "dist/server/settings.js");
    assert_eq!(package.cleared[0].digest.as_deref(), Some(digest.as_str()));

    let other = [ClearedFinding {
        digest: crate::scan::digest_of(b"another value"),
        reason: "Another one.".into(),
    }];
    let still = issues_of(pack(&scratch.0, WORKER.as_bytes(), &facts(), &other).unwrap_err());
    assert_eq!(
        named(&still),
        named(&issues),
        "only its own digest clears it"
    );
}

/// A-H68-28: an `expand` migration whose SQL takes something away is refused at that statement's
/// line; the same file marked `contract` packs.
#[test]
fn an_expand_migration_that_takes_away_is_refused() {
    let scratch = built("expand");
    scratch.file(
        "migrations/0003_rename.sql",
        "-- the column's new name\nALTER TABLE a RENAME COLUMN id TO key;\n",
    );
    let issues = issues_of(pack(&scratch.0, WORKER.as_bytes(), &facts(), &[]).unwrap_err());
    assert_eq!(
        named(&issues),
        [("migration_mark", None, "migrations/0003_rename.sql")]
    );
    assert_eq!(issues[0].line, Some(2));
    assert!(
        issues[0].message.contains("RENAME"),
        "{}",
        issues[0].message
    );

    scratch.file(
        "migrations/0003_rename.sql",
        "-- ever: contract\nALTER TABLE a RENAME COLUMN id TO key;\n",
    );
    let package = packed(&scratch, WORKER, &facts());
    let phases: Vec<MigrationPhase> = package
        .config
        .migrations
        .as_ref()
        .unwrap()
        .files
        .iter()
        .map(|f| f.phase)
        .collect();
    assert_eq!(phases, [MigrationPhase::Expand, MigrationPhase::Contract]);
}

/// A-H68-19: a link to a file inside its part's folder is packed as a copy under its own name; a
/// link to a folder is not followed; a link out of the folder, or to nothing, is refused. Where a
/// link leads is its fully resolved path: through every further link and every `..`.
#[cfg(unix)]
#[test]
fn a_link_is_packed_as_a_copy_only_inside_its_part() {
    use std::os::unix::fs::symlink;
    let scratch = built("link");
    scratch.file("dist/server/chunks/a.js", "export const a = 1;\n");
    symlink("chunks/a.js", scratch.0.join("dist/server/a.js")).unwrap();
    // A chain that stays inside: b.js -> chunks/b.js -> a.js.
    symlink("a.js", scratch.0.join("dist/server/chunks/b.js")).unwrap();
    symlink("chunks/b.js", scratch.0.join("dist/server/b.js")).unwrap();
    let package = packed(&scratch, WORKER, &facts());
    assert_eq!(
        worker_names(&package),
        ["a.js", "b.js", "chunks/a.js", "chunks/b.js", "index.js"]
    );

    // A chain that leaves through its second link: hop.js -> chunks/hop.js -> ../../client.
    symlink(
        "../../client/index.html",
        scratch.0.join("dist/server/chunks/hop.js"),
    )
    .unwrap();
    symlink("chunks/hop.js", scratch.0.join("dist/server/hop.js")).unwrap();
    // A `..` in the target that leads out past a folder inside: up.js -> chunks/../../client.
    symlink(
        "chunks/../../client/index.html",
        scratch.0.join("dist/server/up.js"),
    )
    .unwrap();

    symlink("chunks", scratch.0.join("dist/server/again")).unwrap();
    symlink("/etc", scratch.0.join("dist/server/etc")).unwrap();
    symlink(
        "../client/index.html",
        scratch.0.join("dist/server/page.html"),
    )
    .unwrap();
    symlink("nowhere.js", scratch.0.join("dist/server/gone.js")).unwrap();
    let issues = issues_of(pack(&scratch.0, WORKER.as_bytes(), &facts(), &[]).unwrap_err());
    assert_eq!(
        named(&issues),
        [
            ("link_outside", None, "dist/server/chunks/hop.js"),
            ("link_outside", None, "dist/server/etc"),
            ("link_outside", None, "dist/server/gone.js"),
            ("link_outside", None, "dist/server/hop.js"),
            ("link_outside", None, "dist/server/page.html"),
            ("link_outside", None, "dist/server/up.js"),
            ("package_unsafe", Some("not_a_file"), "dist/server/again"),
        ]
    );
}

/// A link gives a file another name, never another judgement: what a part leaves out or refuses by
/// its name stays so behind a link.
#[cfg(unix)]
#[test]
fn a_link_to_what_its_part_leaves_out_is_refused() {
    use std::os::unix::fs::symlink;
    let scratch = Scratch::new("link-left-out");
    scratch
        .file("dist/index.js", "export default {};\n")
        .file("dist/.git/config", "[core]\n")
        .file("dist/client/index.html", "<!doctype html>")
        .file("dist/client/a.css", "a {}\n")
        .file("migrations/0001_init.sql", "CREATE TABLE a (id int);\n")
        .file("dist/keys/site.key", "not a key\n");
    symlink(".git/config", scratch.0.join("dist/config.txt")).unwrap();
    symlink("client/a.css", scratch.0.join("dist/a.css")).unwrap();
    symlink("keys/site.key", scratch.0.join("dist/site.txt")).unwrap();
    let document = WORKER.replace("dist/server/index.js", "dist/index.js");
    let issues = issues_of(pack(&scratch.0, document.as_bytes(), &facts(), &[]).unwrap_err());
    assert_eq!(
        named(&issues),
        [
            ("link_outside", None, "dist/a.css"),
            ("link_outside", None, "dist/config.txt"),
            ("secret_found", Some("key_file"), "dist/keys/site.key"),
            ("secret_found", Some("key_file"), "dist/site.txt"),
        ]
    );
}

fn mark(name: &str, file: &str, context: MarkContext) -> PackageMark {
    PackageMark {
        name: name.to_owned(),
        file: file.to_owned(),
        context,
    }
}

/// A-H68-21: one package installs in two places with different hosts and names, without a build.
/// The build declares its marks, which the configuration lists; each installation fills them in
/// the package's own files, a value with `</script>` or `</title>` written so it stays text; the
/// package and its digest stay as they are.
#[test]
fn a_package_with_marks_installs_in_two_places_without_a_build() {
    use MarkContext::{Html, Script};

    let scratch = built("marks");
    scratch
        .file(
            "dist/server/index.js",
            "export const host = \"@@EVER:HOST@@\";\nexport default {};\n",
        )
        .file(
            "dist/client/index.html",
            "<!doctype html>\n<title>@@EVER:NAME@@</title>\n\
             <script>window.host = \"@@EVER:HOST@@\";</script>\n",
        );
    // Declared out of order: the configuration lists them sorted.
    let marks = vec![
        mark("NAME", "assets/index.html", Html),
        mark("HOST", "worker/index.js", Script),
        mark("HOST", "assets/index.html", Script),
    ];
    let package = packed(&scratch, WORKER, &BuildFacts { marks, ..facts() });
    let listed = package.config.marks.clone().unwrap();
    assert_eq!(
        listed
            .iter()
            .map(|m| (m.name.as_str(), m.file.as_str()))
            .collect::<Vec<_>>(),
        [
            ("HOST", "assets/index.html"),
            ("HOST", "worker/index.js"),
            ("NAME", "assets/index.html")
        ]
    );
    let content = read_package(&package.digest, &package.manifest, &package.parts).unwrap();
    let places: Vec<(String, &[u8])> = content
        .worker
        .iter()
        .map(|f| (format!("worker/{}", f.path), f.bytes))
        .chain(
            content
                .assets
                .iter()
                .map(|f| (format!("assets/{}", f.path), f.bytes)),
        )
        .collect();
    let files: Vec<MarkedFile<'_>> = places
        .iter()
        .map(|(path, bytes)| MarkedFile {
            path: path.as_str(),
            bytes,
        })
        .collect();
    let install = |host: &str, name: &str| {
        let values = [("HOST", host), ("NAME", name)]
            .into_iter()
            .map(|(k, v)| (k.to_owned(), v.to_owned()))
            .collect();
        fill(&files, &listed, &values).unwrap()
    };
    let first = install("a.example.com", "Shop A");
    let second = install(
        "b.example.com</script><script>alert(2)//",
        "</title><script>alert(1)</script>",
    );
    let text =
        |filled: &crate::Filled, path: &str| String::from_utf8(filled.files[path].clone()).unwrap();
    assert_eq!(
        text(&first, "worker/index.js"),
        "export const host = \"a.example.com\";\nexport default {};\n"
    );
    assert_eq!(
        text(&first, "assets/index.html"),
        "<!doctype html>\n<title>Shop A</title>\n<script>window.host = \"a.example.com\";</script>\n"
    );
    let page = text(&second, "assets/index.html");
    assert_eq!(page.matches("</title>").count(), 1, "{page}");
    assert_eq!(page.matches("</script>").count(), 1, "{page}");
    assert_eq!(page.matches("<script>").count(), 1, "{page}");
    assert_ne!(first.digest, second.digest);
    assert_eq!(first, install("a.example.com", "Shop A"));
    let again = read_package(&package.digest, &package.manifest, &package.parts).unwrap();
    assert_eq!(
        again.worker[0].bytes, content.worker[0].bytes,
        "the package is as it was"
    );
}

/// Decision 40 at build: a mark that is not declared, one in a file that carries its own hash, and
/// one in code stop the build, each at the file of the build result.
#[test]
fn a_build_with_a_wrong_mark_is_not_packed() {
    use sha2::{Digest, Sha256};

    let scratch = built("marks-wrong");
    let chunk = "export const api = \"@@EVER:API@@\";\n";
    let hashed = format!(
        "app.{}.js",
        &hex::encode(Sha256::digest(chunk.as_bytes()))[..8]
    );
    scratch
        .file(
            "dist/server/index.js",
            "export default \"@@EVER:OTHER@@\";\nconst x = @@EVER:API@@;\n",
        )
        .file(&format!("dist/client/{hashed}"), chunk);
    let facts = BuildFacts {
        marks: vec![
            mark("API", &format!("assets/{hashed}"), MarkContext::Script),
            mark("API", "worker/index.js", MarkContext::Script),
        ],
        ..facts()
    };
    let mut found = refused(pack(&scratch.0, WORKER.as_bytes(), &facts, &[]).unwrap_err());
    found.sort();
    assert_eq!(
        found,
        [
            (MARK_IN_HASHED_FILE, format!("dist/client/{hashed}")),
            (MARK_UNDECLARED, "dist/server/index.js".to_owned()),
            (MARK_UNSAFE_PLACE, "dist/server/index.js".to_owned()),
        ]
    );
}
