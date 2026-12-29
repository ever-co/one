//! Re-open exactly the S6 artifact that was approved. No deployment directives
//! or credentials are taken from the package.

use ever_app_package::{PackageContent, PackageFile, PackageForm, read_manifest, read_package};
use ever_one_edge_cloud_api::{Package, ProviderError as Error, UploadPlan};
use reqwest::multipart::{Form, Part};
use serde_json::{Value, json};

const MAX_BYTES: usize = 64 * 1024 * 1024;
const INVALID: Error = Error::Refused("invalid app package");

pub(super) struct Bundle<'a> {
    pub(super) assets: Vec<PackageFile<'a>>,
    pub(super) form: Form,
    pub(super) metadata: Value,
    pub(super) asset_binding: bool,
}

impl<'a> Bundle<'a> {
    pub(super) fn read(plan: &UploadPlan, raw: Package<'a>) -> Result<Self, Error> {
        let total = raw
            .blobs
            .values()
            .fold(raw.manifest.len(), |n, b| n.saturating_add(b.len()));
        if total > MAX_BYTES {
            return Err(Error::Quota("package size"));
        }
        let parts = read_manifest(&plan.package, raw.manifest).map_err(|_| INVALID)?;
        if raw
            .blobs
            .keys()
            .any(|id| !parts.iter().any(|part| *id == part.digest))
        {
            return Err(INVALID);
        }
        let content = read_package(&plan.package, raw.manifest, raw.blobs).map_err(|_| INVALID)?;
        let config = &content.head.config;
        if config.spec != plan.document
            || config.marks.is_some()
            || !content.migrations.is_empty()
            || content.tools.is_some()
            || config.form == PackageForm::Container
        {
            return Err(Error::Unsupported(
                "package requires a different release path",
            ));
        }
        if content.assets.len() as u64 > u64::from(plan.max_assets)
            || content
                .assets
                .iter()
                .any(|f| f.bytes.len() as u64 > plan.max_asset_bytes)
            || content
                .worker
                .iter()
                .map(|f| f.bytes.len() as u64)
                .sum::<u64>()
                > plan.max_code_bytes
        {
            return Err(Error::Quota("limit_above_target"));
        }
        if content
            .assets
            .iter()
            .chain(&content.worker)
            .any(|f| f.bytes.windows(7).any(|w| w == b"@@EVER:"))
        {
            return Err(Error::Refused("unresolved mark"));
        }
        let reading = ever_one_app_document::read_bytes(content.spec);
        if !reading.is_clean() || reading.version != Some(2) || reading.document.is_none() {
            return Err(INVALID);
        }
        let doc = reading.value.ok_or(INVALID)?;
        let spec = &doc["spec"];
        let runtime = &spec["runtime"];
        if doc["name"] != config.name
            || doc["kind"] != "app"
            || runtime["form"] != config.form.name()
        {
            return Err(INVALID);
        }
        if [
            "components",
            "needs",
            "dependencies",
            "env",
            "jobs",
            "cron",
            "ai",
            "connections",
            "mail",
            "tools",
            "events",
            "targets",
            "environments",
            "provisioning",
        ]
        .iter()
        .any(|key| !spec[*key].is_null())
        {
            return Err(Error::Unsupported(
                "needs or settings require a prepared plan",
            ));
        }

        Self::assemble(content, runtime)
    }

    fn assemble(content: PackageContent<'a>, runtime: &Value) -> Result<Self, Error> {
        let worker = content.head.config.form == PackageForm::Worker;
        let asset_binding = worker && !content.assets.is_empty();
        let mut metadata = json!({"bindings": [], "compatibility_date": "2025-04-01"});
        let mut form = Form::new();
        let assets = if worker {
            let code = &runtime["worker"];
            if !code["limits"].is_null() {
                return Err(Error::Unsupported("worker limits"));
            }
            let entry = code["entry"]
                .as_str()
                .and_then(|s| s.rsplit('/').next())
                .ok_or(INVALID)?;
            if !matches!(entry.rsplit_once('.'), Some((_, "js" | "mjs")))
                || !content.worker.iter().any(|f| f.path == entry)
            {
                return Err(Error::Refused("worker entry missing"));
            }
            metadata["main_module"] = json!(entry);
            metadata["compatibility_date"] =
                json!(code["compatibilityDate"].as_str().ok_or(INVALID)?);
            if code["nodeCompatibility"] != false {
                metadata["compatibility_flags"] = json!(["nodejs_compat"]);
            }
            for file in content.worker {
                let mime = match file.path.rsplit_once('.').map(|(_, ext)| ext) {
                    Some("js" | "mjs") => "application/javascript+module",
                    Some("wasm") => "application/wasm",
                    Some("txt") => "text/plain",
                    Some("bin") => "application/octet-stream",
                    _ => return Err(Error::Unsupported("worker module type")),
                };
                let path = file.path.into_owned();
                let part = Part::bytes(file.bytes.to_vec())
                    .file_name(path.clone())
                    .mime_str(mime)
                    .map_err(|_| INVALID)?;
                form = form.part(path, part);
            }
            if asset_binding {
                metadata["bindings"] = json!([{"name":"ASSETS", "type":"assets"}]);
            }
            &code["assets"]
        } else {
            &runtime["static"]
        };
        if assets.is_null() != content.assets.is_empty() {
            return Err(Error::Refused("asset declaration mismatch"));
        }
        if !assets.is_null() {
            let handling = match assets["notFound"].as_str() {
                Some("404") => "404-page",
                None if assets["notFound"] == 404 => "404-page",
                Some("index") if content.assets.iter().any(|f| f.path == "index.html") => {
                    "single-page-application"
                }
                None | Some("none") => "none",
                _ => return Err(Error::Refused("invalid static fallback")),
            };
            metadata["assets"] = json!({"config": {"not_found_handling":handling}});
            if let Some(paths) = assets["runWorkerFirst"].as_array() {
                metadata["assets"]["config"]["run_worker_first"] = json!(paths);
            }
        }
        Ok(Self {
            assets: content.assets,
            form,
            metadata,
            asset_binding,
        })
    }
}
