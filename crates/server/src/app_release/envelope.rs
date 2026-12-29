//! Adapt shared signed releases to the local static gateway.
use anyhow::Result;
use serde_json::Value;

pub(super) use ever_one_app_release::Details as Verified;
pub(crate) use ever_one_app_release::seal;

pub(super) fn verify(
    source: &super::Source,
    tag: Option<&str>,
    bytes: &[u8],
    pem: &str,
) -> Result<Verified> {
    Ok(ever_one_app_release::verify(source, tag, bytes, pem)?.into_details())
}

/// Carry the authenticated document and immutable files through to both static paths.
pub(super) fn snapshot(app: Verified) -> crate::app_dev::Snapshot {
    let runtime = &app.spec["runtime"];
    let selected = if runtime["form"] == "static" {
        runtime
    } else {
        runtime
            .get("alternatives")
            .and_then(Value::as_array)
            .and_then(|list| list.iter().find(|r| r["form"] == "static"))
            .unwrap_or(runtime)
    };
    let config = &selected["static"];
    crate::app_dev::Snapshot {
        document: app.document,
        public_access: app.spec["access"]["default"] == "public",
        standard_output: config["dir"] == "public",
        name: app.config.name,
        files: app.assets,
        index: config["notFound"] == "index",
    }
}
