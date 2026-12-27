//! What an image's SBOM holds, in brief (decision 32): the builder attaches the SBOM itself (SPDX
//! JSON) to the image as an attestation, and reports this summary — the number of packages and
//! how many carry each licence — which the build keeps (`sbom_summary`) for H30's scanning.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use serde_json::Value;

/// The format of the SBOMs builders attach.
pub const SPDX_JSON: &str = "spdx-json";
/// The most distinct licences a summary names; the rest are counted under [`OTHER`].
pub const LICENCES_MAX: usize = 100;
/// Where licences past [`LICENCES_MAX`] are counted.
pub const OTHER: &str = "other";
/// A package that states no licence.
pub const UNKNOWN: &str = "unknown";

/// An SBOM in brief.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SbomSummary {
    /// The SBOM's format ([`SPDX_JSON`]).
    pub format: String,
    /// How many packages it lists.
    pub packages: u64,
    /// How many packages carry each licence (an SPDX expression; [`UNKNOWN`] for none).
    pub licences: BTreeMap<String, u64>,
}

impl SbomSummary {
    /// The summary of an SPDX JSON document: each package's concluded licence, else its declared
    /// one, else [`UNKNOWN`]. `None` for a document that is not SPDX (no `spdxVersion`).
    #[must_use]
    pub fn of_spdx(document: &Value) -> Option<Self> {
        document.get("spdxVersion")?.as_str()?;
        let packages = document
            .get("packages")
            .and_then(Value::as_array)
            .map_or(&[][..], Vec::as_slice);
        let mut licences: BTreeMap<String, u64> = BTreeMap::new();
        for package in packages {
            let stated = ["licenseConcluded", "licenseDeclared"]
                .iter()
                .filter_map(|field| package.get(*field).and_then(Value::as_str))
                .map(str::trim)
                .find(|l| !l.is_empty() && *l != "NOASSERTION" && *l != "NONE");
            let name = stated.unwrap_or(UNKNOWN);
            let key = if licences.contains_key(name) || licences.len() < LICENCES_MAX {
                name
            } else {
                OTHER
            };
            *licences.entry(key.to_owned()).or_default() += 1;
        }
        Some(Self {
            format: SPDX_JSON.into(),
            packages: u64::try_from(packages.len()).unwrap_or(u64::MAX),
            licences,
        })
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn a_summary_counts_packages_by_licence() {
        let doc = json!({
            "spdxVersion": "SPDX-2.3",
            "packages": [
                { "name": "a", "licenseConcluded": "MIT" },
                { "name": "b", "licenseConcluded": "NOASSERTION", "licenseDeclared": "Apache-2.0" },
                { "name": "c", "licenseDeclared": "MIT" },
                { "name": "d", "licenseConcluded": "NONE" },
            ]
        });
        let summary = SbomSummary::of_spdx(&doc).unwrap();
        assert_eq!(summary.packages, 4);
        assert_eq!(
            summary.licences,
            BTreeMap::from([
                ("Apache-2.0".to_owned(), 1),
                ("MIT".to_owned(), 2),
                (UNKNOWN.to_owned(), 1),
            ])
        );
        assert_eq!(
            SbomSummary::of_spdx(&json!({ "bomFormat": "CycloneDX" })),
            None
        );
        let many: Vec<Value> = (0..150)
            .map(|i| json!({ "licenseConcluded": format!("L-{i}") }))
            .collect();
        let wide =
            SbomSummary::of_spdx(&json!({ "spdxVersion": "SPDX-2.3", "packages": many })).unwrap();
        assert_eq!(wide.licences.len(), LICENCES_MAX + 1);
        assert_eq!(wide.licences[OTHER], 50);
    }
}
