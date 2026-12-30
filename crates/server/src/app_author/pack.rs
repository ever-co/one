//! Build S6 from the selected output folders. Nothing is evaluated, fetched or executed.

use super::{DOCUMENT, SPEC_LIMIT, create_file, read_bytes, read_file};
use anyhow::{Context as _, bail, ensure};
use ever_app_package::{
    PackageBuild, PackageFile, PackageForm, PackageInput, WrittenPackage, write_package,
};
use ever_one_secrets_api::looks;
use serde_json::Value;
use std::fs;
use std::path::{Component, Path, PathBuf};

const MAX_BYTES: u64 = 64 * 1024 * 1024;
const MAX_ENTRIES: usize = 100_000;

#[derive(Debug, clap::Args)]
pub(crate) struct Options {
    /// Public GitHub repository URL, without a branch or credentials.
    #[arg(long)]
    repository: String,
    /// Published version, optionally prefixed with v.
    #[arg(long)]
    tag: String,
    /// Private signing key (PKCS#8 DER). Keep this outside the project.
    #[arg(long)]
    key: PathBuf,
    /// Full 40-character source commit.
    #[arg(long)]
    commit: String,
    #[arg(long, default_value = ".")]
    dir: PathBuf,
    /// New attachment file. Existing releases are never replaced.
    #[arg(long, default_value = "ever-app-release.json")]
    out: PathBuf,
    /// Digest-pinned image for a container app, registry/repository@sha256:…
    #[arg(long)]
    image: Option<String>,
    /// Print package and attachment digests as JSON.
    #[arg(long)]
    json: bool,
}

pub(super) fn publish(options: &Options) -> anyhow::Result<String> {
    let key = read_file(&options.key, 4096)?;
    ever_one_crypto::ecdsa::public_pem_of(&key).context("expected a P-256 PKCS#8 key")?;
    let package = assemble(options, &key)?;
    let bytes = crate::app_release::seal(
        &package,
        &options.repository,
        &options.tag,
        options.image.as_deref(),
        &key,
    )?;
    ensure!(
        bytes.len() <= 96 * 1024 * 1024,
        "release exceeds the 96 MiB attachment limit"
    );
    create_file(&options.out, &bytes, false)?;
    if options.json {
        use sha2::Digest as _;
        return Ok(serde_json::json!({
            "status":"packed", "package":package.head.digest, "tag":options.tag,
            "attachment": format!("sha256:{}", hex::encode(sha2::Sha256::digest(&bytes))),
            "file":options.out, "size": bytes.len()
        })
        .to_string());
    }
    Ok(format!(
        "Signed {} ({})\nAttach this file to the GitHub release for {}.",
        options.out.display(),
        package.head.digest,
        options.tag
    ))
}

fn checked_document(root: &Path, key: Option<&[u8]>) -> anyhow::Result<(Vec<u8>, Value)> {
    ensure!(
        is_directory(&root.join(".works"))?,
        ".works must be a regular directory"
    );
    let spec = read_file(&root.join(DOCUMENT), SPEC_LIMIT)?;
    check_content(&spec, key)?;
    let read = read_bytes(&spec);
    ensure!(
        read.is_clean() && read.version == Some(2),
        "expected a valid version 2 app document. Run ever-one app check"
    );
    let doc = read.value.context("missing document")?;
    ensure!(
        doc["spec"]["runtime"].get("alternatives").is_none(),
        "package one runtime form at a time"
    );
    ensure!(
        (key.is_none() && doc["spec"]["runtime"]["form"] == "worker")
            || !doc["spec"]["needs"]
                .as_array()
                .is_some_and(|needs| needs.iter().any(|need| need.get("migrations").is_some())),
        "this command cannot package migration files yet"
    );
    ensure!(
        doc["spec"].get("tools").is_none(),
        "this command cannot package tool definitions yet"
    );
    Ok((spec, doc))
}

/// A worker dev build and the packer read the same dedicated module folder.
pub(crate) fn preview_worker(
    root: &Path,
) -> anyhow::Result<Option<crate::app_dev::worker::Bundle>> {
    let (_, doc) = checked_document(root, None)?;
    let spec = &doc["spec"];
    if spec["runtime"]["form"] != "worker" {
        return Ok(None);
    }
    let entry = spec["runtime"]["worker"]["entry"]
        .as_str()
        .context("missing worker entry")?;
    let (dir, _) = entry
        .rsplit_once('/')
        .context("put prebuilt modules in a dedicated folder")?;
    let mut budget = Budget {
        remaining: MAX_BYTES,
        entries: 0,
        key: None,
    };
    let files = budget
        .folder(root, &Value::String(dir.to_owned()))?
        .into_iter()
        .map(|(path, data)| (path, axum::body::Bytes::from(data)))
        .collect();
    let mut assets = std::collections::BTreeMap::new();
    if let Some(block) = spec["runtime"]["worker"].get("assets") {
        for (path, data) in budget.folder(root, &block["dir"])? {
            assets.insert(path, axum::body::Bytes::from(data));
        }
    }
    let mut schemas = std::collections::BTreeMap::new();
    for need in spec["needs"].as_array().into_iter().flatten() {
        let Some(migration) = need.get("migrations") else {
            continue;
        };
        ensure!(
            need["type"] == "sql"
                && migration
                    .as_object()
                    .is_some_and(|object| object.len() == 1 && object.contains_key("dir")),
            "local workers only support an additive SQL migrations directory"
        );
        let name = need["name"].as_str().context("missing SQL need name")?;
        let mut files = budget.folder(root, &migration["dir"])?;
        ensure!(
            files.len() <= 128,
            "use at most 128 local migrations per database"
        );
        files.sort_by(|a, b| a.0.cmp(&b.0));
        let mut steps = Vec::new();
        for (file, bytes) in files {
            ensure!(
                file.is_ascii()
                    && file.ends_with(".sql")
                    && !file.contains('/')
                    && bytes.len() <= 65536,
                "use flat ASCII .sql files of at most 64 KiB"
            );
            let sql = String::from_utf8(bytes).context("expected UTF-8 migration")?;
            for (i, line) in sql.lines().enumerate() {
                let mark = line.trim_start().strip_prefix("--").map(|s| {
                    s.split_ascii_whitespace()
                        .collect::<String>()
                        .to_ascii_lowercase()
                });
                ensure!(
                    !mark.is_some_and(|mark| mark.starts_with("ever:"))
                        || (i == 0 && line == "-- ever: expand"),
                    "migration_mark: local development supports additive migrations only"
                );
            }
            steps.push((file, sql));
        }
        ensure!(
            schemas.insert(name.to_owned(), steps).is_none(),
            "duplicate SQL need"
        );
    }
    crate::app_dev::worker::preview(
        doc["name"].as_str().context("missing app name")?,
        spec,
        &files,
        &assets,
        schemas,
    )
    .map(Some)
}

/// Read the same files and apply the same publication checks without signing or writing anything.
pub(crate) fn preview(root: &Path) -> anyhow::Result<crate::app_dev::Snapshot> {
    let (document, doc) = checked_document(root, None)?;
    let spec = &doc["spec"];
    ensure!(
        spec["runtime"]["form"] == "static",
        "dev requires a static App"
    );
    crate::app_release::compatible_spec(spec, false)?;
    let config = &spec["runtime"]["static"];
    let mut budget = Budget {
        remaining: MAX_BYTES,
        entries: 0,
        key: None,
    };
    let files = budget.folder(root, &config["dir"])?;
    crate::app_dev::Snapshot::new(
        document,
        spec["access"]["default"] == "public",
        config["dir"] == "public",
        doc["name"].as_str().context("missing app name")?.to_owned(),
        files,
        config["notFound"] == "index",
    )
}

fn assemble(options: &Options, key: &[u8]) -> anyhow::Result<WrittenPackage> {
    ensure!(
        options.commit.len() == 40
            && options
                .commit
                .bytes()
                .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase()),
        "expected 40 lowercase hex digits for --commit"
    );
    let root = options
        .dir
        .canonicalize()
        .context("open project directory")?;
    let (spec, doc) = checked_document(&root, Some(key))?;
    let name = doc["name"].as_str().context("the app must have a name")?;
    let runtime = &doc["spec"]["runtime"];
    let mut files = Budget {
        remaining: MAX_BYTES,
        entries: 0,
        key: Some(key),
    };
    let mut assets = Vec::new();
    let mut worker = Vec::new();
    let form = match runtime["form"].as_str().unwrap_or("container") {
        "static" => {
            assets = files.folder(&root, &runtime["static"]["dir"])?;
            PackageForm::Static
        }
        "worker" => {
            let code = &runtime["worker"];
            let entry = code["entry"].as_str().context("missing worker entry")?;
            let (dir, filename) = entry
                .rsplit_once('/')
                .context("put the prebuilt worker in its own output directory")?;
            worker = files.folder(&root, &Value::String(dir.to_owned()))?;
            ensure!(
                worker.iter().any(|(path, _)| path == filename),
                "worker entry not found in output"
            );
            if let Some(asset_block) = code.get("assets") {
                assets = files.folder(&root, &asset_block["dir"])?;
            }
            PackageForm::Worker
        }
        "container" => PackageForm::Container,
        _ => bail!("unsupported runtime form"),
    };
    let image = match (form, options.image.as_deref()) {
        (PackageForm::Container, Some(image)) => {
            let (repo, digest) = image
                .rsplit_once('@')
                .context("--image must name a digest")?;
            ensure!(
                repo.contains('/') && !repo.contains('@'),
                "expected registry/repository@sha256:…"
            );
            Some(digest)
        }
        (PackageForm::Container, None) => {
            bail!("a container requires --image registry/repository@sha256:…")
        }
        (_, Some(_)) => bail!("--image is only for a container app"),
        (_, None) => None,
    };
    let package = write_package(PackageInput {
        name,
        form,
        version: options.tag.strip_prefix('v').unwrap_or(&options.tag),
        commit: Some(&options.commit),
        spec: &spec,
        build: PackageBuild {
            strategy: "prebuilt".to_owned(),
            ..PackageBuild::default()
        },
        worker: package_files(&worker),
        assets: package_files(&assets),
        migrations: vec![],
        marks: vec![],
        tools: None,
        image,
    })
    .map_err(|issues| {
        if issues.iter().any(|issue| issue.reason == ever_app_package::PackageReason::NotAscii) {
            return anyhow::anyhow!("worker modules require ASCII JavaScript. Enable ASCII output in the bundler or escape non-ASCII characters");
        }
        let reason = issues.first().map_or("invalid package", |issue|issue.code());
        anyhow::anyhow!("invalid release package: {reason}")
    })?;
    let total = package.blobs.values().map(Vec::len).sum::<usize>() + package.manifest.len();
    ensure!(
        total as u64 <= MAX_BYTES,
        "package exceeds the 64 MiB limit"
    );
    Ok(package)
}

type Files = Vec<(String, Vec<u8>)>;

fn package_files(files: &Files) -> Vec<PackageFile<'_>> {
    files
        .iter()
        .map(|(path, bytes)| PackageFile::new(path, bytes))
        .collect()
}

fn is_directory(path: &Path) -> anyhow::Result<bool> {
    let meta = fs::symlink_metadata(path)?;
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt as _;
        ensure!(
            meta.file_attributes() & 0x400 == 0,
            "cannot package reparse points"
        );
    }
    ensure!(!meta.is_symlink(), "cannot package symbolic links");
    Ok(meta.is_dir())
}

struct Budget<'a> {
    remaining: u64,
    entries: usize,
    key: Option<&'a [u8]>,
}

impl Budget<'_> {
    fn folder(&mut self, root: &Path, dir: &Value) -> anyhow::Result<Files> {
        let dir = dir.as_str().context("missing output folder")?;
        let mut path = root.to_path_buf();
        for part in Path::new(dir).components() {
            let Component::Normal(name) = part else {
                bail!("expected a relative output folder")
            };
            check_name(name.to_str().context("expected UTF-8 output path")?)?;
            path.push(name);
            ensure!(is_directory(&path)?, "expected a directory for app output");
        }
        ensure!(
            path != root,
            "put prebuilt files in a dedicated output folder"
        );
        let mut files = Vec::new();
        self.visit(&path, "", &mut files, 0)?;
        ensure!(!files.is_empty(), "the declared output directory is empty");
        Ok(files)
    }

    fn visit(
        &mut self,
        dir: &Path,
        prefix: &str,
        files: &mut Files,
        depth: usize,
    ) -> anyhow::Result<()> {
        ensure!(depth <= 64, "output folders are nested too deeply");
        for entry in fs::read_dir(dir)? {
            let entry = entry?;
            self.entries += 1;
            ensure!(self.entries <= MAX_ENTRIES, "too many output files");
            let name = entry
                .file_name()
                .into_string()
                .map_err(|_| anyhow::anyhow!("expected a UTF-8 file name"))?;
            check_name(&name)?;
            let relative = format!("{prefix}{name}");
            let path = entry.path();
            if is_directory(&path)? {
                self.visit(&path, &format!("{relative}/"), files, depth + 1)?;
            } else {
                let bytes = read_file(&path, self.remaining)?;
                self.remaining -= bytes.len() as u64;
                check_content(&bytes, self.key)?;
                files.push((relative, bytes));
            }
        }
        Ok(())
    }
}

/// Apply publisher-side output restrictions to third-party packages before upload too.
pub(crate) fn check_upload(app: &crate::app_dev::Snapshot) -> anyhow::Result<()> {
    check_content(&app.document, None)?;
    for (path, data) in &app.files {
        for component in path.split('/') {
            ensure!(!component.is_empty(), "expected a relative asset path");
            check_name(component)?;
        }
        check_content(data, None)?;
    }
    Ok(())
}

fn check_name(name: &str) -> anyhow::Result<()> {
    let name = name.to_ascii_lowercase();
    ensure!(
        !name.starts_with('.')
            && !name.contains([':', '\\'])
            && !name.chars().any(char::is_control)
            && !matches!(
                name.as_str(),
                "node_modules" | "ever-app-release.json" | "id_rsa" | "id_ed25519"
            )
            && !name.rsplit_once('.').is_some_and(|(_, ext)| matches!(
                ext,
                "der" | "pem" | "key" | "p12" | "pfx" | "env"
            )),
        "refusing a hidden, private, dependency or unsafe path in the release"
    );
    Ok(())
}

fn check_content(bytes: &[u8], key: Option<&[u8]>) -> anyhow::Result<()> {
    ensure!(
        key.is_none_or(|key| !key.is_empty() && !bytes.windows(key.len()).any(|part| part == key)),
        "the release includes the signing key"
    );
    let text = String::from_utf8_lossy(bytes);
    ensure!(!text.contains("@@EVER:"), "unresolved release mark");
    ensure!(
        looks::secret_value(&text).is_none()
            && !text.lines().any(|line| {
                let line = line.trim();
                looks::secret_value(line).is_some()
                    || line.split_once('=').is_some_and(|(key, value)| {
                        looks::secret_name(key.trim()) && !value.trim().is_empty()
                    })
            }),
        "refusing a potential credential in release contents"
    );
    Ok(())
}
