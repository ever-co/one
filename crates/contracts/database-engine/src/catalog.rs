//! An engine's catalogue (decision 4): versions with their images by digest and end-of-life
//! dates, flavours with their licences and extensions, default sizes. A driver ships it as
//! `catalog.toml` and parses it with [`Catalog::from_toml`]; `GET /v1/databases/engines` serves
//! it with each entry's licence class and whether Ever-managed capacity may run it.

use ever_one_deploy_api::workload::ImageRef;
use ever_one_licences_api::{Class, classify};
use serde::{Deserialize, Serialize};
use time::Date;

/// Why a catalogue could not be read.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("catalogue `{engine}`: {why}")]
pub struct CatalogError {
    /// The engine, as far as it was read.
    pub engine: String,
    /// What is wrong.
    pub why: String,
}

/// One engine's catalogue.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Catalog {
    /// The engine's id (`postgres`, `valkey`).
    pub engine: String,
    /// How people name it.
    pub label: String,
    /// The engine's own SPDX licence expression.
    pub licence: String,
    /// The major version new instances get when none is named.
    pub default_version: String,
    /// The flavour new instances get when none is named.
    #[serde(default = "standard")]
    pub default_flavour: String,
    /// The port clients connect to.
    pub port: u16,
    /// Sizes when none is named.
    pub defaults: Sizes,
    /// The flavours (at least `standard`).
    pub flavours: Vec<Flavour>,
    /// The images: one per flavour and major version.
    pub images: Vec<CatalogImage>,
    /// An engine Ever-managed capacity runs, offered when this engine's licence is
    /// service-restricted (`mongodb` → `ferretdb`, decision 9).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub alternative: Option<String>,
}

fn standard() -> String {
    "standard".to_owned()
}

/// Default sizes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Sizes {
    /// CPU in thousandths of a core.
    pub cpu_millis: u32,
    /// Memory in MiB.
    pub memory_mib: u32,
    /// Storage in GiB.
    pub storage_gib: u32,
}

/// A flavour: the engine with a set of extensions, possibly under a further licence.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Flavour {
    /// `standard`, `postgis`, `vector`.
    pub id: String,
    /// The flavour's licence expression when it adds to the engine's (`PostgreSQL AND GPL-2.0-only`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub licence: Option<String>,
    /// The extensions it carries (decision 5).
    #[serde(default)]
    pub extensions: Vec<String>,
    /// Built by Ever from upstream sources (`full`, `documentdb`) rather than upstream's own image.
    #[serde(default)]
    pub ever_built: bool,
    /// Offered to workspaces; an internal flavour (`documentdb`, `ferretdb`'s backend) is not.
    #[serde(default = "yes")]
    pub listed: bool,
    /// A flavour of the same engine that Ever-managed capacity runs, offered when this one's
    /// licence is service-restricted (`timescale` → `standard`, decision 9).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub alternative: Option<String>,
}

const fn yes() -> bool {
    true
}

/// One image of the catalogue.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CatalogImage {
    /// The flavour.
    pub flavour: String,
    /// The major version (`18`, `8.4`, `25.8`).
    pub major: String,
    /// The full version the digest is (`18.1`).
    pub version: String,
    /// `registry/repository@sha256:…`.
    pub image: String,
    /// The end of upstream support for the major (`YYYY-MM-DD`).
    pub eol: String,
}

impl CatalogImage {
    /// The end of upstream support, as a date (`None` when it is not `YYYY-MM-DD`).
    #[must_use]
    pub fn eol_date(&self) -> Option<Date> {
        Date::parse(
            &self.eol,
            time::macros::format_description!("[year]-[month]-[day]"),
        )
        .ok()
    }

    /// The image as a reference.
    #[must_use]
    pub fn image_ref(&self) -> Option<ImageRef> {
        let (name, digest) = self.image.split_once('@')?;
        let (registry, repository) = name.split_once('/')?;
        (digest.starts_with("sha256:") && digest.len() == 71).then(|| ImageRef {
            registry: registry.to_owned(),
            repository: repository.to_owned(),
            digest: digest.to_owned(),
        })
    }
}

impl Catalog {
    /// Reads `catalog.toml` and checks it: a default flavour and version that exist, every image
    /// by digest, every flavour with at least one image.
    ///
    /// # Errors
    /// What is malformed or missing.
    pub fn from_toml(text: &str) -> Result<Self, CatalogError> {
        let catalog: Self = toml::from_str(text).map_err(|e| CatalogError {
            engine: String::new(),
            why: e.to_string(),
        })?;
        let fail = |why: String| CatalogError {
            engine: catalog.engine.clone(),
            why,
        };
        if !catalog
            .flavours
            .iter()
            .any(|f| f.id == catalog.default_flavour)
        {
            return Err(fail(format!(
                "the default flavour `{}` is not listed",
                catalog.default_flavour
            )));
        }
        for image in &catalog.images {
            if image.eol_date().is_none() {
                return Err(fail(format!(
                    "`{}` is not a date (`YYYY-MM-DD`)",
                    image.eol
                )));
            }
            if image.image_ref().is_none() {
                return Err(fail(format!(
                    "`{}` is not `registry/repository@sha256:…`",
                    image.image
                )));
            }
            if !catalog.flavours.iter().any(|f| f.id == image.flavour) {
                return Err(fail(format!(
                    "an image names the unknown flavour `{}`",
                    image.flavour
                )));
            }
        }
        for flavour in &catalog.flavours {
            if !catalog.images.iter().any(|i| i.flavour == flavour.id) {
                return Err(fail(format!("the flavour `{}` has no image", flavour.id)));
            }
            if let Some(other) = &flavour.alternative {
                let usable = catalog.flavour(other).is_some_and(|f| {
                    f.listed && catalog.class_of(&f.id) != Class::ServiceRestricted
                });
                if !usable {
                    return Err(fail(format!(
                        "the flavour `{}` offers `{other}`, which is not a listed flavour Ever-managed capacity runs",
                        flavour.id
                    )));
                }
            }
        }
        if catalog
            .image(&catalog.default_flavour, &catalog.default_version)
            .is_none()
        {
            return Err(fail(format!(
                "no `{}` image for the default version `{}`",
                catalog.default_flavour, catalog.default_version
            )));
        }
        Ok(catalog)
    }

    /// The image of `flavour` at `major`.
    #[must_use]
    pub fn image(&self, flavour: &str, major: &str) -> Option<&CatalogImage> {
        self.images
            .iter()
            .find(|i| i.flavour == flavour && i.major == major)
    }

    /// A flavour by id.
    #[must_use]
    pub fn flavour(&self, id: &str) -> Option<&Flavour> {
        self.flavours.iter().find(|f| f.id == id)
    }

    /// The licence expression of `flavour`: the engine's, and the flavour's own where it adds one.
    #[must_use]
    pub fn licence_of(&self, flavour: &str) -> String {
        match self.flavour(flavour).and_then(|f| f.licence.as_deref()) {
            Some(more) => format!("({}) AND ({more})", self.licence),
            None => self.licence.clone(),
        }
    }

    /// The licence class of `flavour`.
    #[must_use]
    pub fn class_of(&self, flavour: &str) -> Class {
        classify(&self.licence_of(flavour))
    }

    /// The majors a new instance may use on `today`: those not past their end of life (decision
    /// 5), for `flavour`.
    #[must_use]
    pub fn open_majors(&self, flavour: &str, today: Date) -> Vec<&str> {
        let mut majors: Vec<&str> = self
            .images
            .iter()
            .filter(|i| i.flavour == flavour && i.eol_date().is_some_and(|eol| eol > today))
            .map(|i| i.major.as_str())
            .collect();
        majors.dedup();
        majors
    }

    /// The flavour that carries `extension`, when `flavour` does not (A-H14-10: "postgis on
    /// standard is refused naming the flavour that has it").
    #[must_use]
    pub fn flavour_with(&self, extension: &str) -> Option<&Flavour> {
        self.flavours
            .iter()
            .find(|f| f.listed && f.extensions.iter().any(|e| e == extension))
    }
}

#[cfg(test)]
mod tests {
    use time::macros::date;

    use super::Catalog;

    const DIGEST: &str = "sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";

    fn catalog(extra: &str) -> String {
        format!(
            r#"
engine = "toy"
label = "Toy"
licence = "PostgreSQL"
default_version = "2"
port = 5432
defaults = {{ cpu_millis = 1000, memory_mib = 1024, storage_gib = 10 }}

[[flavours]]
id = "standard"
extensions = ["plpgsql"]

[[flavours]]
id = "geo"
licence = "GPL-2.0-only"
extensions = ["postgis"]

[[images]]
flavour = "standard"
major = "1"
version = "1.9"
image = "registry.example/toy@{DIGEST}"
eol = "2026-01-01"

[[images]]
flavour = "standard"
major = "2"
version = "2.3"
image = "registry.example/toy@{DIGEST}"
eol = "2030-01-01"

[[images]]
flavour = "geo"
major = "2"
version = "2.3"
image = "registry.example/toy-geo@{DIGEST}"
eol = "2030-01-01"
{extra}"#
        )
    }

    /// Decisions 4 and 5: the catalogue reads, a flavour adds its licence, an EOL major is closed
    /// to new instances, and an extension names the flavour that carries it.
    #[test]
    fn a_catalogue_reads_and_answers_its_questions() {
        let c = Catalog::from_toml(&catalog("")).unwrap();
        assert_eq!(c.image("standard", "2").unwrap().version, "2.3");
        assert_eq!(
            c.image("geo", "2").unwrap().image_ref().unwrap().repository,
            "toy-geo"
        );
        assert_eq!(c.class_of("standard").as_str(), "permissive");
        assert_eq!(c.class_of("geo").as_str(), "copyleft");
        assert_eq!(c.open_majors("standard", date!(2026 - 11 - 16)), ["2"]);
        assert_eq!(c.open_majors("standard", date!(2025 - 06 - 01)), ["1", "2"]);
        assert_eq!(c.flavour_with("postgis").unwrap().id, "geo");
        assert!(c.flavour_with("nothing").is_none());
    }

    /// A catalogue that would mislead is refused: an image by tag, a flavour without an image, a
    /// default that does not exist.
    #[test]
    fn a_broken_catalogue_is_refused() {
        let by_tag = catalog("").replace(&format!("toy-geo@{DIGEST}"), "toy-geo:2");
        assert!(
            Catalog::from_toml(&by_tag)
                .unwrap_err()
                .why
                .contains("sha256")
        );
        let lonely = catalog("\n[[flavours]]\nid = \"empty\"\n");
        assert!(
            Catalog::from_toml(&lonely)
                .unwrap_err()
                .why
                .contains("no image")
        );
        let no_default = catalog("").replace("default_version = \"2\"", "default_version = \"9\"");
        assert!(
            Catalog::from_toml(&no_default)
                .unwrap_err()
                .why
                .contains("default version")
        );
        assert!(Catalog::from_toml("engine = ").is_err());
    }
}
