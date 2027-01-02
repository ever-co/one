//! The manifest's JSON Schema. The validator it is checked with lives in the resources contract
//! (`ever_one_resources_api::schema`, spec 022 / H01 decision 2), so every resource kind uses the
//! same fail-closed code; it is re-exported here so this crate's paths are unchanged.

use std::sync::OnceLock;

use serde_json::Value;

pub use ever_one_resources_api::schema::{Problem, Schema, child};

/// The manifest schema, as committed (`specs/021-container-apps/contracts/` holds the same bytes).
pub const SCHEMA_JSON: &str = include_str!("../schema/ever-app.schema.json");

/// The manifest schema, compiled once.
///
/// # Errors
/// The committed schema does not compile (a build defect a unit test catches first).
pub fn manifest_schema() -> Result<&'static Schema, &'static str> {
    static SCHEMA: OnceLock<Result<Schema, String>> = OnceLock::new();
    SCHEMA
        .get_or_init(|| {
            let root: Value = serde_json::from_str(SCHEMA_JSON).map_err(|e| e.to_string())?;
            Schema::compile(root)
        })
        .as_ref()
        .map_err(String::as_str)
}

#[cfg(test)]
mod tests {
    use super::{SCHEMA_JSON, manifest_schema};

    #[test]
    fn the_committed_schema_compiles() {
        manifest_schema().expect("the manifest schema compiles");
    }

    /// The spec's contract and the crate's copy are the same bytes (the image build only copies
    /// `crates/`, so the crate holds the copy the platform validates with).
    #[test]
    fn the_spec_contract_is_the_crate_copy() {
        let spec = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../../specs/021-container-apps/contracts/ever-app.schema.json");
        let text = std::fs::read_to_string(&spec).expect("the spec's schema");
        assert_eq!(
            text.replace("\r\n", "\n"),
            SCHEMA_JSON.replace("\r\n", "\n"),
            "copy crates/plugins/apps/schema/ever-app.schema.json to {}",
            spec.display()
        );
    }

    /// The re-export is the contract's validator (the move kept one implementation).
    #[test]
    fn the_validator_is_the_contracts() {
        let schema: &ever_one_resources_api::schema::Schema = manifest_schema().unwrap();
        assert_ne!(
            schema.validate(&serde_json::json!({})),
            Vec::<ever_one_resources_api::schema::Problem>::new()
        );
    }
}
