//! The package vectors of the shared crate through One's packer (A-H68-18), read from the commit of
//! `ever-co/primitives` that the workspace pins: each package of `spec/app-package/vectors/packages.json`
//! that has a digest, its files laid out as a build result (code below `dist/server/`, static files
//! below `dist/client/` or `public/`, the migrations of a need below `sql/<need>/`), packed by
//! [`pack_layout`] through One's walk of the folders, gives exactly the vector's digest and
//! manifest. The digests hold only when a file's name in the package is relative to the folder of
//! its part, so the entry of a worker stands as the file name of `worker.entry`; the same files
//! named from the root of the result give another digest. A vector with a tools part is left out:
//! the packer writes none until H69's builder does (decision 39).

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    reason = "a failed unwrap is the test failing"
)]

use std::path::{Path, PathBuf};

use ever_app_package::PackageMark;
use ever_one_app_package::{
    BuildFacts, ClearedFinding, Layout, Limits, Migrations, PackError, PackageForm, Worker,
    pack_layout,
};
use serde_json::Value;

/// The checkout of the pinned `ever-co/primitives`, as the reader's vector test finds it: from
/// cargo's metadata, or where cargo keeps git checkouts, by the commit the workspace pins.
fn primitives() -> PathBuf {
    from_metadata().unwrap_or_else(from_checkouts)
}

fn from_metadata() -> Option<PathBuf> {
    let cargo = std::env::var("CARGO").unwrap_or_else(|_| "cargo".to_owned());
    let output = std::process::Command::new(cargo)
        .args(["metadata", "--format-version", "1", "--offline"])
        .current_dir(env!("CARGO_MANIFEST_DIR"))
        .output()
        .ok()?;
    let metadata: Value = serde_json::from_slice(&output.stdout).ok()?;
    let package = metadata["packages"]
        .as_array()?
        .iter()
        .find(|package| package["name"] == "ever-app-package")?;
    let manifest = PathBuf::from(package["manifest_path"].as_str()?);
    Some(manifest.ancestors().nth(3)?.to_path_buf())
}

fn from_checkouts() -> PathBuf {
    let workspace = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let manifest = std::fs::read_to_string(workspace.join("Cargo.toml")).expect("the manifest");
    let rev = manifest
        .lines()
        .find(|line| line.starts_with("ever-app-package "))
        .and_then(|line| line.split_once("rev = \"")?.1.get(..7))
        .expect("ever-app-package is pinned to a commit")
        .to_owned();
    let home = std::env::var_os("CARGO_HOME")
        .map(PathBuf::from)
        .or_else(|| {
            std::env::var_os("HOME")
                .or_else(|| std::env::var_os("USERPROFILE"))
                .map(|home| PathBuf::from(home).join(".cargo"))
        })
        .expect("a home for cargo");
    let checkouts = home.join("git").join("checkouts");
    std::fs::read_dir(&checkouts)
        .unwrap_or_else(|e| panic!("{}: {e}", checkouts.display()))
        .filter_map(Result::ok)
        .filter(|entry| {
            entry
                .file_name()
                .to_string_lossy()
                .starts_with("primitives-")
        })
        .map(|entry| entry.path().join(&rev))
        .find(|checkout| checkout.join("spec").is_dir())
        .unwrap_or_else(|| {
            panic!(
                "no checkout of primitives at {rev} in {}",
                checkouts.display()
            )
        })
}

/// A folder of its own below the system's temporary one, removed when the test ends.
struct Scratch(PathBuf);

impl Scratch {
    fn new(index: usize) -> Self {
        let dir = std::env::temp_dir().join(format!(
            "ever-one-app-package-vector-{}-{index}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }

    fn put(&self, path: &str, bytes: &[u8]) {
        let at = self.0.join(path);
        std::fs::create_dir_all(at.parent().unwrap()).unwrap();
        std::fs::write(at, bytes).unwrap();
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn bytes_of(file: &Value) -> Vec<u8> {
    if let Some(text) = file["text"].as_str() {
        return text.as_bytes().to_vec();
    }
    let hex = file["hex"].as_str().expect("a file is text or hex");
    (0..hex.len())
        .step_by(2)
        .map(|at| u8::from_str_radix(&hex[at..at + 2], 16).unwrap())
        .collect()
}

fn files(input: &Value, part: &str) -> Vec<Value> {
    input[part].as_array().cloned().unwrap_or_default()
}

fn form_of(input: &Value) -> PackageForm {
    serde_json::from_value(input["form"].clone()).unwrap()
}

/// The vector's files laid out as a build result, and the layout that names their folders.
fn laid_out(scratch: &Scratch, input: &Value, worker_folder: &str) -> Layout {
    let form = form_of(input);
    let worker = files(input, "worker");
    for file in &worker {
        let path = file["path"].as_str().unwrap();
        scratch.put(&format!("dist/server/{path}"), &bytes_of(file));
    }
    let assets_dir = if form == PackageForm::Static {
        "public"
    } else {
        "dist/client"
    };
    let assets = files(input, "assets");
    for file in &assets {
        let path = file["path"].as_str().unwrap();
        scratch.put(&format!("{assets_dir}/{path}"), &bytes_of(file));
    }
    let mut migrations: Vec<Migrations> = Vec::new();
    for file in files(input, "migrations") {
        let path = file["path"].as_str().unwrap();
        let (need, rest) = path
            .split_once('/')
            .expect("a migration starts with its need");
        let dir = format!("sql/{need}");
        scratch.put(&format!("{dir}/{rest}"), &bytes_of(&file));
        let index = migrations
            .iter()
            .position(|m| m.need == need)
            .unwrap_or_else(|| {
                migrations.push(Migrations {
                    need: need.to_owned(),
                    dir: dir.clone(),
                    contract: Vec::new(),
                });
                migrations.len() - 1
            });
        if file["phase"] == "contract" {
            migrations[index].contract.push(format!("{dir}/{rest}"));
        }
    }
    let entry = worker
        .first()
        .map(|file| file["path"].as_str().unwrap().to_owned());
    Layout {
        name: input["name"].as_str().unwrap().to_owned(),
        form,
        worker: entry.map(|entry| {
            let (folder, entry) = if worker_folder.is_empty() {
                (String::new(), format!("dist/server/{entry}"))
            } else {
                (worker_folder.to_owned(), entry)
            };
            Worker { folder, entry }
        }),
        assets: (!assets.is_empty()).then(|| assets_dir.to_owned()),
        migrations,
    }
}

fn facts_of(input: &Value) -> (BuildFacts, Vec<ClearedFinding>) {
    let build = &input["build"];
    let marks: Vec<PackageMark> = input
        .get("marks")
        .map(|marks| serde_json::from_value(marks.clone()).unwrap())
        .unwrap_or_default();
    let cleared: Vec<ClearedFinding> = build
        .get("cleared")
        .map(|cleared| serde_json::from_value(cleared.clone()).unwrap())
        .unwrap_or_default();
    let facts = BuildFacts {
        version: input["version"].as_str().unwrap().to_owned(),
        commit: input["commit"].as_str().map(str::to_owned),
        strategy: build["strategy"].as_str().unwrap().to_owned(),
        adapter: build["adapter"].as_str().map(str::to_owned),
        repeatable: build["repeatable"].as_bool().unwrap(),
        form: None,
        image: input["image"].as_str().map(str::to_owned),
        marks,
    };
    (facts, cleared)
}

#[test]
fn the_shared_package_vectors_give_their_digests_through_ones_walk() {
    let file = primitives().join("spec/app-package/vectors/packages.json");
    let text = std::fs::read_to_string(&file).unwrap_or_else(|e| panic!("{}: {e}", file.display()));
    let vectors: Value = serde_json::from_str(&text).unwrap();
    let mut checked = 0;
    let mut named_from_the_root = 0;
    for (index, vector) in vectors["written"].as_array().unwrap().iter().enumerate() {
        let (Some(digest), input) = (vector["digest"].as_str(), &vector["input"]) else {
            continue;
        };
        if input.get("tools").is_some() {
            continue;
        }
        let note = vector["note"].as_str().unwrap_or_default();
        let spec = input["spec"].as_str().unwrap().as_bytes();
        let (facts, cleared) = facts_of(input);

        let scratch = Scratch::new(index);
        let layout = laid_out(&scratch, input, "dist/server");
        let package = pack_layout(&scratch.0, spec, &layout, &facts, &cleared, Limits::PACKER)
            .unwrap_or_else(|e: PackError| panic!("{note}: {e}"));
        assert_eq!(package.digest, digest, "{note}");
        assert_eq!(
            String::from_utf8(package.manifest).unwrap(),
            vector["manifest"].as_str().unwrap(),
            "{note}"
        );
        checked += 1;

        // The same files named from the root of the result are another package, or none (a mark
        // then names a file the code does not have).
        if layout.worker.is_some() {
            let root = laid_out(&scratch, input, "");
            match pack_layout(&scratch.0, spec, &root, &facts, &cleared, Limits::PACKER) {
                Ok(other) => {
                    assert_ne!(other.digest, digest, "{note}");
                    named_from_the_root += 1;
                }
                Err(PackError::Refused(_)) => {}
                Err(error) => panic!("{note}: {error}"),
            }
        }
    }
    assert!(checked >= 15, "only {checked} vectors were packed");
    assert!(named_from_the_root > 0);
}
