//! The build plan (spec 032 / H11 decision 8): what the detector concluded about building and
//! starting an app. H11's Dockerfile generator fills `dockerfile`; until then it stays `None`.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

/// How an app is built and started.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct BuildPlan {
    /// The language (`node`, `python`, `go`, `static`, …).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub language: Option<String>,
    /// The framework preset's id, when one was chosen.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub framework: Option<String>,
    /// The package manager (`npm`, `pnpm`, `yarn`, `bun`, `pip`, `poetry`, `uv`, `pipenv`, `go`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub package_manager: Option<String>,
    /// Runtime and tool versions (`node` → `20`), from the repository's version files.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub versions: BTreeMap<String, String>,
    /// The install command.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub install: Option<String>,
    /// The build command.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub build: Option<String>,
    /// The start command.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub start: Option<String>,
    /// The port the app listens on.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub port: Option<u16>,
    /// The directory a static build leaves its files in (`.` for files served as they are).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub static_output: Option<String>,
    /// System packages the build needs.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub system_packages: Vec<String>,
    /// What the detector is unsure of, in words a person acts on.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<String>,
    /// The Dockerfile H11's generator writes from this plan; `None` until it exists.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dockerfile: Option<String>,
}
