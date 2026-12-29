//! Separate worker and asset services. Data stays in JSON bindings, never JavaScript source.
use anyhow::{Context as _, Result, ensure};
use axum::body::Bytes;
use base64::{Engine as _, engine::general_purpose::STANDARD};
use serde_json::Value;
use std::collections::BTreeMap;
use std::path::Path;

use super::literal;

#[derive(Default)]
pub(super) struct Services {
    pub(super) binding: String,
    pub(super) services: String,
}

fn pattern(path: &str) -> bool {
    let literal = path.strip_suffix("/*").unwrap_or(path);
    path.len() <= 256
        && path.starts_with('/')
        && !path.contains("//")
        && literal
            .split('/')
            .all(|segment| !matches!(segment, "." | ".."))
        && literal
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || b"/_.-".contains(&c))
}

pub(super) fn services(
    worker: &Value,
    date: &str,
    files: &BTreeMap<String, Bytes>,
) -> Result<Services> {
    let Some(block) = worker.get("assets") else {
        ensure!(files.is_empty(), "undeclared worker assets");
        return Ok(Services::default());
    };
    ensure!(
        block.as_object().is_some_and(|o| o
            .keys()
            .all(|f| matches!(f.as_str(), "dir" | "notFound" | "runWorkerFirst"))),
        "unknown worker asset setting"
    );
    let dir = Path::new(block["dir"].as_str().context("missing assets directory")?);
    let modules = Path::new(worker["entry"].as_str().context("missing worker entry")?)
        .parent()
        .context("missing modules directory")?;
    ensure!(
        !dir.starts_with(modules)
            && !modules.starts_with(dir)
            && !dir.to_string_lossy().contains('\\'),
        "use separate worker and asset directories"
    );
    ensure!(
        !files.is_empty()
            && files.len() <= 4096
            && files.values().map(Bytes::len).sum::<usize>() <= 10 * 1024 * 1024,
        "expected 1 to 4096 local worker assets totaling at most 10 MiB"
    );
    let fallback = match &block["notFound"] {
        Value::Null => "none",
        v if v == "none" => "none",
        v if v == "404" || v == 404 => "404",
        v if v == "index" && files.contains_key("index.html") => "index",
        _ => anyhow::bail!("choose none, 404 or index with an index.html for worker assets"),
    };
    let paths = match block.get("runWorkerFirst") {
        None => vec![],
        Some(value) => serde_json::from_value::<Vec<String>>(value.clone())
            .context("expected worker-first paths")?,
    };
    ensure!(
        paths.len() <= 100 && paths.iter().all(|s| pattern(s)),
        "use exact paths or /prefix/* for local worker routes"
    );
    let items = files
        .iter()
        .map(|(path, bytes)| {
            (
                path,
                (
                    ever_app_package::media_type_of(path),
                    STANDARD.encode(bytes),
                ),
            )
        })
        .collect::<BTreeMap<_, _>>();
    let files = literal(&serde_json::to_string(&items)?);
    let first = literal(&serde_json::to_string(&paths)?);
    let assets = literal(include_str!("assets.js"));
    let dispatch = literal(include_str!("dispatch.js"));
    Ok(Services {
        binding: r#"(name="ASSETS", service="assets")"#.to_owned(),
        services: format!(
            r#"
   (name="assets",worker=(modules=[(name="assets.js",esModule={assets})],
       compatibilityDate="{date}", globalOutbound="internet",
       bindings=[(name="FILES",json={files}), (name="FALLBACK",text="{fallback}")])),
   (name="dispatch",worker=(modules=[(name="dispatch.js",esModule={dispatch})],
       compatibilityDate="{date}", globalOutbound="internet",
       bindings=[(name="FIRST",json={first}), (name="FALLBACK",text="{fallback}"),
          (name="APP",service="app"),(name="ASSETS",service="assets")])),"#
        ),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn only_understood_patterns_can_change_asset_precedence() {
        for good in ["/", "/api/*", "/health.json", "/*"] {
            assert!(pattern(good));
        }
        for bad in [
            "foo", "!/api/*", "/a/*/b", "//", "/a/..", "/a?", "/**", "/a%2fb",
        ] {
            assert!(!pattern(bad));
        }
    }
}
