//! `ever-one deploy --dir <path> --resource <res_…>` (spec 029 / H08 decision 27): the
//! "deploy without a Git host" path. The folder is packed with its `.gitignore`, `.everignore`
//! and `.dockerignore` rules (always without `.git/`, `.env` and `.env.*`, unless
//! `--include-dotenv`), the file count and size are printed, the archive is uploaded
//! (`POST /v1/sources/resources/{id}/uploads` up to 100 MiB, a presigned upload above), and once
//! the platform has validated it the resource's source becomes that upload: a new generation of
//! its spec, deployed like any other source change.
//!
//! A resource that builds from a Git repository or an image keeps it unless `--replace-source`
//! says otherwise. Reads `ONE_URL` and `ONE_API_KEY` like every platform command. Exit codes:
//! 0 done, 1 refused, 2 an error.
//!
//! Before packing it prints what the detector makes of the folder (spec 083), read through the
//! detection's budget: a file larger than a read allows is skipped with a finding, never read.

use std::fmt::Write as _;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context as _, bail};
use serde_json::{Value, json};

use crate::resources_cli::{EXIT_ERROR, EXIT_OK, EXIT_REFUSED, invoke};

/// Entries the platform accepts in one upload (decision 26).
const ENTRIES_MAX: u64 = 100_000;
/// Bytes of content the platform accepts in one upload (decision 26).
const CONTENT_MAX: u64 = 2 << 30;
/// Sent through the platform up to this size; presigned above it.
const DIRECT_MAX: u64 = 100 << 20;
/// How long the platform may take to validate an upload.
const VALIDATE_WAIT: Duration = Duration::from_secs(600);

/// What `ever-one deploy` was asked.
#[derive(Debug, Clone)]
#[allow(
    clippy::struct_excessive_bools,
    reason = "one field per command-line switch"
)]
pub(crate) struct Options {
    pub(crate) dir: PathBuf,
    pub(crate) resource: String,
    pub(crate) include_dotenv: bool,
    pub(crate) replace_source: bool,
    pub(crate) dry_run: bool,
    pub(crate) json: bool,
}

/// A packed folder.
#[derive(Debug)]
pub(crate) struct Packed {
    /// The `.tar.zst`.
    pub(crate) archive: PathBuf,
    /// Files (and links) packed, by path.
    pub(crate) paths: Vec<String>,
    /// Bytes of content packed.
    pub(crate) content_bytes: u64,
    /// The archive's size.
    pub(crate) size_bytes: u64,
}

/// Whether a file name is one `.env` rule leaves out (`.env`, `.env.*`).
fn is_dotenv(name: &str) -> bool {
    name == ".env" || name.starts_with(".env.")
}

/// A path relative to the folder, with `/` separators.
fn relative(root: &Path, path: &Path) -> anyhow::Result<String> {
    let rel = path
        .strip_prefix(root)
        .context("a path outside the folder")?;
    let text = rel
        .to_str()
        .with_context(|| format!("`{}` is not a UTF-8 name", rel.display()))?;
    Ok(text.replace('\\', "/"))
}

/// Packs `dir` into `out` (`.tar.zst`, deterministic: sorted, owners and times cleared).
///
/// # Errors
/// An unreadable folder or file, a name that is not UTF-8, or more than the platform accepts.
pub(crate) fn pack(dir: &Path, include_dotenv: bool, out: &Path) -> anyhow::Result<Packed> {
    let root = dir
        .canonicalize()
        .with_context(|| format!("the folder `{}`", dir.display()))?;
    anyhow::ensure!(root.is_dir(), "`{}` is not a folder", dir.display());
    let walker = ignore::WalkBuilder::new(&root)
        .hidden(false)
        .ignore(false)
        .git_ignore(true)
        .git_global(false)
        .git_exclude(false)
        .require_git(false)
        .follow_links(false)
        .add_custom_ignore_filename(".everignore")
        .add_custom_ignore_filename(".dockerignore")
        .sort_by_file_name(std::cmp::Ord::cmp)
        .filter_entry(move |entry| {
            let name = entry.file_name().to_string_lossy();
            if entry.depth() != 0 && name.eq_ignore_ascii_case(".ever") {
                return false;
            }
            let is_dir = entry.file_type().is_some_and(|t| t.is_dir());
            if is_dir {
                name != ".git"
            } else {
                include_dotenv || !is_dotenv(&name)
            }
        })
        .build();
    let tar_path = out.with_extension("tar-building");
    let tar_file = std::fs::File::create(&tar_path).context("a temporary archive")?;
    let mut builder = tar::Builder::new(std::io::BufWriter::new(tar_file));
    builder.mode(tar::HeaderMode::Deterministic);
    builder.follow_symlinks(false);
    let mut paths = Vec::new();
    let mut content_bytes = 0u64;
    for entry in walker {
        let entry = entry.context("read the folder")?;
        if entry.depth() == 0 {
            continue;
        }
        let path = entry.path();
        let name = relative(&root, path)?;
        let kind = entry.file_type().context("an entry without a type")?;
        if kind.is_dir() {
            builder
                .append_dir(&name, path)
                .with_context(|| name.clone())?;
            continue;
        }
        if kind.is_symlink() {
            let target = std::fs::read_link(path).with_context(|| name.clone())?;
            let target = target
                .to_str()
                .with_context(|| format!("the link `{name}` has a non-UTF-8 target"))?
                .replace('\\', "/");
            let mut header = tar::Header::new_gnu();
            header.set_entry_type(tar::EntryType::Symlink);
            header.set_size(0);
            header.set_mode(0o777);
            builder
                .append_link(&mut header, &name, &target)
                .with_context(|| name.clone())?;
        } else {
            let len = entry.metadata().with_context(|| name.clone())?.len();
            content_bytes += len;
            anyhow::ensure!(
                content_bytes <= CONTENT_MAX,
                "the folder holds more than {} GiB of files the platform accepts in one upload",
                CONTENT_MAX >> 30
            );
            builder
                .append_path_with_name(path, &name)
                .with_context(|| name.clone())?;
        }
        paths.push(name);
        anyhow::ensure!(
            paths.len() as u64 <= ENTRIES_MAX,
            "the folder holds more than {ENTRIES_MAX} files the platform accepts in one upload"
        );
    }
    anyhow::ensure!(
        !paths.is_empty(),
        "nothing to deploy: every file of `{}` is ignored",
        dir.display()
    );
    builder
        .into_inner()
        .context("finish the archive")?
        .flush()
        .context("finish the archive")?;
    compress(&tar_path, out)?;
    let _ = std::fs::remove_file(&tar_path);
    let size_bytes = std::fs::metadata(out).context("the archive")?.len();
    Ok(Packed {
        archive: out.to_owned(),
        paths,
        content_bytes,
        size_bytes,
    })
}

/// Zstandard (`ruzstd`, which panics on an I/O error: the panic is caught and reported).
fn compress(tar: &Path, out: &Path) -> anyhow::Result<()> {
    let source = std::io::BufReader::new(std::fs::File::open(tar).context("the archive")?);
    let mut target = std::io::BufWriter::new(std::fs::File::create(out).context("the archive")?);
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        ruzstd::encoding::compress(
            source,
            &mut target,
            ruzstd::encoding::CompressionLevel::Fastest,
        );
    }))
    .map_err(|_| anyhow::anyhow!("compressing the archive failed (is the disk full?)"))?;
    target.flush().context("write the archive")?;
    Ok(())
}

fn mib(bytes: u64) -> String {
    #[allow(clippy::cast_precision_loss, reason = "a size shown to a person")]
    let m = bytes as f64 / f64::from(1u32 << 20);
    format!("{m:.1} MiB")
}

/// The platform's address and key.
fn platform() -> anyhow::Result<(String, String)> {
    let url = std::env::var("ONE_URL").context("ONE_URL is not set")?;
    let key = std::env::var("ONE_API_KEY").context("ONE_API_KEY is not set")?;
    Ok((url.trim_end_matches('/').to_owned(), key))
}

/// A refusal the platform answered, as the person reads it.
fn detail(body: &Value) -> String {
    body["detail"]
        .as_str()
        .map_or_else(|| body.to_string(), str::to_owned)
}

/// Why the command stopped short of an error.
struct Refused(String);

/// Uploads the archive; the upload's view once it is received.
async fn upload(packed: &Packed, resource: &str) -> anyhow::Result<Result<Value, Refused>> {
    let (url, key) = platform()?;
    let http = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .build()?;
    let file = tokio::fs::File::open(&packed.archive)
        .await
        .context("the archive")?;
    if packed.size_bytes <= DIRECT_MAX {
        let response = http
            .post(format!("{url}/v1/sources/resources/{resource}/uploads"))
            .bearer_auth(&key)
            .header("content-type", "application/octet-stream")
            .header("content-length", packed.size_bytes)
            .body(reqwest::Body::from(file))
            .send()
            .await
            .context("reach the platform")?;
        let status = response.status();
        let body: Value = response.json().await.unwrap_or(Value::Null);
        if status.is_server_error() {
            bail!("the platform answered {status}: {body}");
        }
        return Ok(if status.is_success() {
            Ok(body)
        } else {
            Err(Refused(detail(&body)))
        });
    }
    let (ok, started) = invoke(
        "sources.upload",
        &json!({ "resource": resource, "size_bytes": packed.size_bytes }),
    )
    .await?;
    if !ok {
        return Ok(Err(Refused(detail(&started))));
    }
    let put = &started["put"];
    let mut request = http
        .put(
            put["url"]
                .as_str()
                .context("the platform gave no upload address")?,
        )
        .body(reqwest::Body::from(file));
    if let Some(headers) = put["headers"].as_object() {
        for (k, v) in headers {
            request = request.header(k.as_str(), v.as_str().unwrap_or_default());
        }
    }
    if put["then"] == "none" {
        // The platform's own address: it authenticates like every call.
        request = request.bearer_auth(&key);
    }
    let response = request.send().await.context("upload the archive")?;
    if !response.status().is_success() {
        bail!("the upload was refused: {}", response.status());
    }
    let id = started["upload"]["id"]
        .as_str()
        .unwrap_or_default()
        .to_owned();
    if put["then"] == "complete" {
        let (ok, body) = invoke("sources.upload_complete", &json!({ "upload": id })).await?;
        if !ok {
            return Ok(Err(Refused(detail(&body))));
        }
        return Ok(Ok(body));
    }
    let (_, body) = invoke("sources.upload_get", &json!({ "upload": id })).await?;
    Ok(Ok(body))
}

/// Waits until the platform has validated the upload.
async fn validated(upload: &str) -> anyhow::Result<Result<Value, Refused>> {
    let deadline = tokio::time::Instant::now() + VALIDATE_WAIT;
    loop {
        let (ok, body) = invoke("sources.upload_get", &json!({ "upload": upload })).await?;
        if !ok {
            return Ok(Err(Refused(detail(&body))));
        }
        match body["status"].as_str() {
            Some("ready") => return Ok(Ok(body)),
            Some("refused") => {
                return Ok(Err(Refused(format!(
                    "the archive was refused: {}",
                    body["refused_reason"].as_str().unwrap_or("no reason given")
                ))));
            }
            Some("expired") => return Ok(Err(Refused("the upload expired".into()))),
            _ => {}
        }
        anyhow::ensure!(
            tokio::time::Instant::now() < deadline,
            "the platform has not validated the upload after {} minutes",
            VALIDATE_WAIT.as_secs() / 60
        );
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
}

/// Validate a frozen App snapshot using the ordinary source upload contract.
/// The caller separately checks placement, approval, and the original generation.
pub(crate) async fn upload_checked_app(archive: &Path, resource: &str) -> anyhow::Result<String> {
    let packed = Packed {
        size_bytes: std::fs::metadata(archive)?.len(),
        archive: archive.to_owned(),
        paths: Vec::new(),
        content_bytes: 0,
    };
    anyhow::ensure!(packed.size_bytes <= DIRECT_MAX, "expected a direct upload");
    let received = upload(&packed, resource)
        .await
        .map_err(|_| anyhow::anyhow!("could not upload the App"))?
        .map_err(|_| anyhow::anyhow!("the platform refused the App upload"))?;
    let id = received["id"].as_str().context("missing upload id")?;
    let ready = validated(id)
        .await
        .map_err(|_| anyhow::anyhow!("App upload validation did not complete"))?
        .map_err(|_| anyhow::anyhow!("the platform refused this archive"))?;
    anyhow::ensure!(
        ready["resource"] == resource && ready["id"] == id && ready["stripped"].is_null(),
        "unexpected upload identity or stripped directory"
    );
    Ok(id.to_owned())
}

/// Points the resource's source at the upload: a new generation of its spec.
async fn set_source(
    resource: &str,
    upload: &str,
    replace_source: bool,
) -> anyhow::Result<Result<Value, Refused>> {
    let (ok, current) = invoke("resources.get", &json!({ "resource": resource })).await?;
    if !ok {
        return Ok(Err(Refused(detail(&current))));
    }
    let mut spec = current["spec"].clone();
    let kind = spec["source"]["kind"].as_str().unwrap_or("none").to_owned();
    if matches!(kind.as_str(), "git" | "image") && !replace_source {
        return Ok(Err(Refused(format!(
            "the resource builds from its {kind} source; --replace-source switches it to this folder"
        ))));
    }
    let Some(map) = spec.as_object_mut() else {
        bail!("the resource's spec is not an object");
    };
    map.insert(
        "source".into(),
        json!({ "kind": "upload", "upload_id": upload }),
    );
    let mut input = json!({ "resource": resource, "spec": spec });
    if let Some(generation) = current["generation"].as_i64() {
        input["expected_generation"] = json!(generation);
    }
    let (ok, body) = invoke("resources.update", &input).await?;
    Ok(if ok {
        Ok(body)
    } else {
        Err(Refused(detail(&body)))
    })
}

/// What the detector makes of the folder, read through the detection's budget (spec 083): printed
/// before the folder is packed, and in the JSON. It only informs: a folder the detector cannot read
/// is still packed and uploaded.
async fn detection(options: &Options, out: &mut String) -> Value {
    match crate::deploy_flow_cli::detect_dir(&options.dir).await {
        Ok(analysis) => {
            for line in crate::deploy_flow_cli::folder_lines(&analysis) {
                let _ = writeln!(out, "{line}");
            }
            analysis
        }
        Err(e) => {
            let _ = writeln!(out, "detected   nothing: {e:#}");
            Value::Null
        }
    }
}

async fn run(options: &Options, out: &mut String) -> anyhow::Result<Result<Value, Refused>> {
    if options.dir.join(".works/works.yml").is_file() {
        crate::app_dev::check_secrets(&options.dir)?;
    }
    let detected = detection(options, out).await;
    let scratch = std::env::temp_dir().join(format!("ever-one-deploy-{}", ulid::Ulid::new()));
    std::fs::create_dir_all(&scratch).context("a temporary folder")?;
    let result = async {
        let archive = scratch.join("source.tar.zst");
        let (dir, dotenv) = (options.dir.clone(), options.include_dotenv);
        let packed = tokio::task::spawn_blocking(move || pack(&dir, dotenv, &archive))
            .await
            .context("the packer stopped")??;
        let _ = writeln!(
            out,
            "packed {} files ({}) into {}",
            packed.paths.len(),
            mib(packed.content_bytes),
            mib(packed.size_bytes)
        );
        if options.dry_run {
            for p in &packed.paths {
                let _ = writeln!(out, "  {p}");
            }
            return Ok(Ok(
                json!({ "files": packed.paths, "content_bytes": packed.content_bytes,
                        "size_bytes": packed.size_bytes, "dry_run": true,
                        "detection": detected }),
            ));
        }
        let received = match upload(&packed, &options.resource).await? {
            Ok(v) => v,
            Err(r) => return Ok(Err(r)),
        };
        let id = received["id"].as_str().unwrap_or_default().to_owned();
        let ready = match validated(&id).await? {
            Ok(v) => v,
            Err(r) => return Ok(Err(r)),
        };
        let updated = match set_source(&options.resource, &id, options.replace_source).await? {
            Ok(v) => v,
            Err(r) => return Ok(Err(r)),
        };
        let _ = writeln!(
            out,
            "{} now builds from {id} (sha256 {}); generation {}",
            options.resource,
            ready["sha256"].as_str().unwrap_or_default(),
            updated["generation"]
        );
        Ok(Ok(
            json!({ "upload": ready, "resource": updated, "detection": detected }),
        ))
    }
    .await;
    let _ = std::fs::remove_dir_all(&scratch);
    result
}

/// `ever-one deploy`.
pub(crate) async fn deploy(options: Options) -> i32 {
    let mut out = String::new();
    match run(&options, &mut out).await {
        Ok(Ok(body)) => {
            let text = if options.json {
                serde_json::to_string_pretty(&body).unwrap_or_default()
            } else {
                out.trim_end().to_owned()
            };
            let _ = writeln!(std::io::stdout(), "{text}");
            EXIT_OK
        }
        Ok(Err(Refused(why))) => {
            let _ = write!(std::io::stderr(), "{out}");
            let _ = writeln!(std::io::stderr(), "refused: {why}");
            EXIT_REFUSED
        }
        Err(error) => {
            let _ = write!(std::io::stderr(), "{out}");
            let _ = writeln!(std::io::stderr(), "error: {error:#}");
            EXIT_ERROR
        }
    }
}

#[cfg(test)]
mod tests {
    use std::io::Read as _;
    use std::path::{Path, PathBuf};

    use super::pack;

    struct Tmp(PathBuf);

    impl Tmp {
        fn new() -> Self {
            let d = std::env::temp_dir().join(format!("one-pack-{}", ulid::Ulid::new()));
            std::fs::create_dir_all(&d).unwrap();
            Self(d)
        }

        fn file(&self, rel: &str, body: &str) {
            let p = self.0.join(rel);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(p, body).unwrap();
        }
    }

    impl Drop for Tmp {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn fixture() -> Tmp {
        let t = Tmp::new();
        for (rel, body) in [
            ("src/main.rs", "fn main() {}\n"),
            ("Dockerfile", "FROM scratch\n"),
            (".git/config", "[core]\n"),
            (".git/HEAD", "ref: refs/heads/main\n"),
            (".ever/link.json", "local only"),
            (".ever/secrets.env", "local only"),
            (".env", "SECRET=1\n"),
            (".env.local", "SECRET=2\n"),
            (".envrc", "use nix\n"),
            ("config/.env.production", "SECRET=3\n"),
            (".gitignore", "node_modules/\n*.log\n"),
            ("node_modules/dep/index.js", "x\n"),
            ("debug.log", "x\n"),
            (".everignore", "secret.txt\n"),
            ("secret.txt", "x\n"),
            (".dockerignore", "tmp/\n"),
            ("tmp/cache.bin", "x\n"),
            ("web/.gitignore", "dist/\n"),
            ("web/dist/app.js", "x\n"),
            ("web/index.html", "<h1>hi</h1>\n"),
        ] {
            t.file(rel, body);
        }
        t
    }

    fn listed(archive: &Path) -> Vec<String> {
        let file = std::fs::File::open(archive).unwrap();
        let decoder = ruzstd::decoding::StreamingDecoder::new(file).unwrap();
        let mut a = tar::Archive::new(decoder);
        let mut out = Vec::new();
        for e in a.entries().unwrap() {
            let mut e = e.unwrap();
            assert_eq!(e.header().uid().unwrap(), 0);
            if e.header().entry_type() == tar::EntryType::Directory {
                continue;
            }
            let mut sink = Vec::new();
            e.read_to_end(&mut sink).unwrap();
            out.push(String::from_utf8(e.path_bytes().into_owned()).unwrap());
        }
        out
    }

    /// Packer fixtures (decision 27): ignore rules from `.gitignore` (nested too), `.everignore`
    /// and `.dockerignore`; `.git/`, `.env` and `.env.*` always left out.
    #[test]
    fn the_folder_is_packed_with_its_ignore_rules_and_without_dotenv_files() {
        let t = fixture();
        let out =
            t.0.join("..")
                .join(format!("{}.tar.zst", ulid::Ulid::new()));
        let packed = pack(&t.0, false, &out).unwrap();
        let files = listed(&out);
        assert_eq!(
            files,
            [
                ".dockerignore",
                ".envrc",
                ".everignore",
                ".gitignore",
                "Dockerfile",
                "src/main.rs",
                "web/.gitignore",
                "web/index.html",
            ]
        );
        assert_eq!(packed.size_bytes, std::fs::metadata(&out).unwrap().len());
        assert!(packed.paths.iter().all(|p| !p.contains(".git/")));
        let again =
            t.0.join("..")
                .join(format!("{}.tar.zst", ulid::Ulid::new()));
        pack(&t.0, false, &again).unwrap();
        assert_eq!(
            std::fs::read(&out).unwrap(),
            std::fs::read(&again).unwrap(),
            "packing is deterministic"
        );
        let _ = std::fs::remove_file(out);
        let _ = std::fs::remove_file(again);
    }

    #[test]
    fn dotenv_files_ride_along_only_when_asked() {
        let t = fixture();
        let out =
            t.0.join("..")
                .join(format!("{}.tar.zst", ulid::Ulid::new()));
        pack(&t.0, true, &out).unwrap();
        let files = listed(&out);
        for want in [".env", ".env.local", "config/.env.production"] {
            assert!(files.iter().any(|f| f == want), "{want}: {files:?}");
        }
        assert!(
            files
                .iter()
                .all(|f| !f.starts_with(".git/") && !f.starts_with(".ever/"))
        );
        let _ = std::fs::remove_file(out);
    }

    /// Spec 083: `deploy --dir` prints what the detector makes of the folder, read through the
    /// detection's budget. A 20 MiB manifest is skipped with a finding and never read (the
    /// detection's bytes stay under one file's cap), and the folder is still packed whole (the
    /// control: the large file is in the archive).
    #[tokio::test]
    async fn a_large_file_in_the_folder_is_skipped_by_the_detection_with_a_finding() {
        let t = Tmp::new();
        std::fs::write(t.0.join("package.json"), vec![b' '; 20 * 1024 * 1024]).unwrap();
        t.file("requirements.txt", "example-lib==1.0\n");
        let options = super::Options {
            dir: t.0.clone(),
            resource: "res_1".into(),
            include_dotenv: false,
            replace_source: false,
            dry_run: true,
            json: true,
        };
        let mut out = String::new();
        let ran = super::run(&options, &mut out).await;
        let Ok(Ok(body)) = ran else {
            panic!("the dry run failed: {out}")
        };
        let detection = &body["detection"];
        assert_eq!(
            detection["read"]["skipped"],
            serde_json::json!(["package.json"]),
            "{detection}"
        );
        assert!(
            detection["read"]["bytes"].as_u64().unwrap() < 256 * 1024,
            "never read whole: {detection}"
        );
        assert!(
            out.contains("detect.manifest_unreadable") && out.contains("skipped    package.json"),
            "{out}"
        );
        assert_eq!(
            body["files"],
            serde_json::json!(["package.json", "requirements.txt"]),
            "the control: the folder is packed whole"
        );
    }

    #[test]
    fn a_folder_with_nothing_to_deploy_is_refused() {
        let t = Tmp::new();
        t.file(".gitignore", "*\n");
        let out =
            t.0.join("..")
                .join(format!("{}.tar.zst", ulid::Ulid::new()));
        let err = pack(&t.0, false, &out).unwrap_err().to_string();
        assert!(err.contains("nothing to deploy"), "{err}");
        assert!(pack(&t.0.join("missing"), false, &out).is_err());
    }
}
