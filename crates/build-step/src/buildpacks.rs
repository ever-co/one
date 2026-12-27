//! Strategy `buildpacks` (decision 10): the Cloud Native Buildpacks lifecycle's `creator` runs
//! inside the builder image, as a step `BuildKit` runs, and publishes the image to the registry
//! itself; no container engine is needed.
//!
//! The Dockerfile One writes ([`dockerfile`]) has two stages:
//!
//! - **`build`**, from the builder image (pinned by digest): the context is copied to `/workspace`;
//!   the build's plain variables become the platform's environment (`/platform/env/<NAME>`, how a
//!   buildpack reads `BP_*` settings); `creator` runs as root, so it reads the registry
//!   credentials (a secret mount only root can read) before it drops to the builder's user for
//!   the buildpacks. It pushes under every tag of the build's outputs, with the registry cache
//!   image of a trusted build (`<cache>-cnb`; `-skip-restore` when the build asks for no cache).
//!   The step names the build, so `BuildKit` never answers it from its cache.
//! - the **last stage** holds only the lifecycle's report (the pushed digest) and the image's SBOM
//!   files, which `buildctl` writes to a local folder ([`digest`], [`sbom`]).
//!
//! The registries' certificate authorities reach the lifecycle the same way, as a bundle in a
//! directory added to `SSL_CERT_DIR`.

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::path::Path;

use ever_one_build_api::{BuildJob, SbomSummary, Trust};
use ever_one_image_registry_api::Digest;

/// The platform API the lifecycle is asked for (lifecycle 0.17 and later serve it).
pub const PLATFORM_API: &str = "0.13";
/// The secret the registry credentials are mounted from (`config.json`).
pub const REGISTRY_SECRET: &str = "ever-registry";
/// The secret the registries' certificate authorities are mounted from (one PEM bundle).
pub const CAS_SECRET: &str = "ever-cas";
/// The lifecycle's report, in the folder `buildctl` writes.
pub const REPORT: &str = "report.toml";
/// The image's SBOM files, in the folder `buildctl` writes (`<buildpack>/[<layer>/]sbom.*.json`).
pub const SBOM_DIR: &str = "sbom";

/// Where the registry credentials appear in the step (`DOCKER_CONFIG`).
const REGISTRY_DIR: &str = "/run/ever/registry";
/// Where the certificate authorities appear in the step.
const CAS_DIR: &str = "/run/ever/cas";
/// The folder the last stage takes from the step.
const OUT: &str = "/ever-out";
/// The longest SBOM file read.
const SBOM_FILE_MAX: u64 = 32 * 1024 * 1024;
/// The most SBOM files read.
const SBOM_FILES_MAX: usize = 256;
/// The longest tag.
const TAG_MAX: usize = 128;

/// The image `creator` publishes and its other names: every tag of every output, the first one
/// first.
#[must_use]
pub fn image_names(job: &BuildJob) -> Vec<String> {
    job.outputs
        .iter()
        .flat_map(|o| {
            o.tags
                .iter()
                .map(move |t| format!("{}/{}:{t}", o.grant.registry, o.repository))
        })
        .collect()
}

/// The registry cache image of a trusted build that keeps cache: its `BuildKit` cache reference
/// with `-cnb` after the tag, so the two formats never share a tag.
#[must_use]
pub fn cache_image(job: &BuildJob) -> Option<String> {
    if job.no_cache || job.trust != Trust::Trusted {
        return None;
    }
    let export = job.cache.export.as_deref()?;
    let slash = export.rfind('/').unwrap_or(0);
    Some(match export[slash..].rfind(':') {
        Some(at) => {
            let (name, tag) = export.split_at(slash + at);
            let tag = &tag[1..];
            let keep = tag.len().min(TAG_MAX - 4);
            format!("{name}:{}-cnb", &tag[..keep])
        }
        None => format!("{export}:cnb"),
    })
}

/// `text` as one shell word.
fn quoted(text: &str) -> String {
    format!("'{}'", text.replace('\'', r"'\''"))
}

/// The Dockerfile of a `buildpacks` build; `with_cas` mounts the registries' certificate
/// authorities ([`CAS_SECRET`]).
///
/// # Errors
/// A job without a builder or an image to push.
pub fn dockerfile(job: &BuildJob, with_cas: bool) -> Result<String, String> {
    let builder = job
        .buildpacks
        .as_ref()
        .map(|b| b.builder.as_str())
        .ok_or("a `buildpacks` build names its builder image")?;
    let names = image_names(job);
    let (image, others) = names
        .split_first()
        .ok_or("a `buildpacks` build pushes at least one tag")?;
    let mut text = String::new();
    let _ = writeln!(
        text,
        "# Written by One for a `buildpacks` build: the lifecycle's creator, in the builder image,\n\
         # publishes the image itself; the last stage hands back its report and SBOM.\n\
         FROM {builder} AS build\n\
         USER root"
    );
    for name in job.args.keys() {
        let _ = writeln!(text, "ARG {name}");
    }
    let _ = writeln!(text, "COPY . /workspace");
    let mut run =
        format!("RUN --mount=type=secret,id={REGISTRY_SECRET},target={REGISTRY_DIR}/config.json");
    if with_cas {
        let _ = write!(
            run,
            " \\\n    --mount=type=secret,id={CAS_SECRET},target={CAS_DIR}/registries.pem"
        );
    }
    let mut lines = vec![
        "set -e".to_owned(),
        format!(": build {}", job.build_id),
        "mkdir -p /platform/env".to_owned(),
    ];
    for name in job.args.keys() {
        lines.push(format!("printf '%s' \"${name}\" > /platform/env/{name}"));
    }
    lines.push(r#"chown -R "$CNB_USER_ID:$CNB_GROUP_ID" /workspace"#.to_owned());
    let mut exports =
        format!("export DOCKER_CONFIG={REGISTRY_DIR} CNB_PLATFORM_API={PLATFORM_API}");
    if with_cas {
        let _ = write!(exports, " SSL_CERT_DIR=/etc/ssl/certs:{CAS_DIR}");
    }
    lines.push(exports);
    let mut creator = vec![
        "/cnb/lifecycle/creator".to_owned(),
        "-app=/workspace".to_owned(),
        "-layers=/layers".to_owned(),
        "-platform=/platform".to_owned(),
        "-report=/layers/report.toml".to_owned(),
    ];
    if let Some(cache) = cache_image(job) {
        creator.push(format!("-cache-image={}", quoted(&cache)));
    }
    if job.no_cache {
        creator.push("-skip-restore".to_owned());
    }
    for other in others {
        creator.push(format!("-tag={}", quoted(other)));
    }
    creator.push(quoted(image));
    lines.push(creator.join(" "));
    lines.push(format!("mkdir -p {OUT}"));
    lines.push(format!("cp /layers/report.toml {OUT}/{REPORT}"));
    lines.push(format!(
        "if [ -d /layers/sbom/launch ]; then cp -R /layers/sbom/launch {OUT}/{SBOM_DIR}; fi"
    ));
    let _ = writeln!(text, "{run} \\\n    {}", lines.join("; \\\n    "));
    let _ = writeln!(text, "\nFROM scratch\nCOPY --from=build {OUT}/ /");
    Ok(text)
}

/// The digest the lifecycle pushed, from its report in `out`.
///
/// # Errors
/// No report, or one without the image's digest.
pub fn digest(out: &Path) -> Result<Digest, String> {
    let text = std::fs::read_to_string(out.join(REPORT))
        .map_err(|e| format!("the lifecycle left no report: {e}"))?;
    let report: toml::Value =
        toml::from_str(&text).map_err(|e| format!("the lifecycle's report is not TOML: {e}"))?;
    report
        .get("image")
        .and_then(|i| i.get("digest"))
        .and_then(toml::Value::as_str)
        .ok_or_else(|| "the lifecycle's report names no pushed digest".to_owned())?
        .parse::<Digest>()
        .map_err(|e| format!("the lifecycle's report names no digest: {e}"))
}

/// The summary of the image's SPDX SBOM files in `out` (every buildpack's and layer's, added
/// up); `None` when the buildpacks wrote none.
#[must_use]
pub fn sbom(out: &Path) -> Option<SbomSummary> {
    let mut files = Vec::new();
    spdx_files(&out.join(SBOM_DIR), &mut files);
    files.sort();
    let mut total: Option<SbomSummary> = None;
    for file in files.into_iter().take(SBOM_FILES_MAX) {
        let Ok(bytes) = std::fs::read(&file) else {
            continue;
        };
        let Some(one) = serde_json::from_slice(&bytes)
            .ok()
            .and_then(|d| SbomSummary::of_spdx(&d))
        else {
            continue;
        };
        total = Some(match total {
            None => one,
            Some(mut sum) => {
                sum.packages += one.packages;
                for (licence, n) in one.licences {
                    *sum.licences.entry(licence).or_default() += n;
                }
                sum
            }
        });
    }
    total
}

/// The `sbom.spdx.json` files under `dir`, at most [`SBOM_FILE_MAX`] bytes each.
fn spdx_files(dir: &Path, found: &mut Vec<std::path::PathBuf>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let Ok(kind) = entry.file_type() else {
            continue;
        };
        let path = entry.path();
        if kind.is_dir() {
            spdx_files(&path, found);
        } else if kind.is_file()
            && entry.file_name() == "sbom.spdx.json"
            && entry.metadata().is_ok_and(|m| m.len() <= SBOM_FILE_MAX)
        {
            found.push(path);
        }
    }
}

/// The registries' certificate authorities as one PEM bundle, by host.
#[must_use]
pub fn ca_bundle(cas: &BTreeMap<String, String>) -> Option<String> {
    if cas.is_empty() {
        return None;
    }
    Some(cas.values().fold(String::new(), |mut all, pem| {
        all.push_str(pem.trim_end());
        all.push('\n');
        all
    }))
}

#[cfg(test)]
mod tests {
    use ever_one_build_api::{BuildpacksSpec, DEFAULT_CNB_BUILDER, Strategy, Trust};
    use serde_json::json;

    use super::{ca_bundle, cache_image, digest, dockerfile, image_names, sbom};

    fn job() -> ever_one_build_api::BuildJob {
        let mut job = crate::test_job::job();
        job.strategy = Strategy::Buildpacks;
        job.buildpacks = Some(BuildpacksSpec {
            builder: DEFAULT_CNB_BUILDER.into(),
        });
        job.secrets.clear();
        job.platforms.truncate(1);
        job.args = [
            ("BP_JVM_VERSION".to_owned(), "21".to_owned()),
            ("EVER_ONE_BUILD".to_owned(), job.build_id.clone()),
        ]
        .into();
        job.cache.export = Some("registry.example.com/acme/shop/web/cache:main".into());
        job
    }

    #[test]
    fn the_dockerfile_runs_creator_in_the_builder_and_hands_back_its_report() {
        let job = job();
        let names = image_names(&job);
        assert!(names.len() >= 2, "{names:?}");
        let text = dockerfile(&job, false).unwrap();
        assert!(text.contains(&format!("FROM {DEFAULT_CNB_BUILDER} AS build\nUSER root\n")));
        assert!(text.contains("ARG BP_JVM_VERSION\nARG EVER_ONE_BUILD\nCOPY . /workspace\n"));
        assert!(text.contains(
            "RUN --mount=type=secret,id=ever-registry,target=/run/ever/registry/config.json \\\n"
        ));
        assert!(text.contains(&format!(": build {}", job.build_id)));
        assert!(text.contains(r#"printf '%s' "$BP_JVM_VERSION" > /platform/env/BP_JVM_VERSION"#));
        assert!(text.contains("export DOCKER_CONFIG=/run/ever/registry CNB_PLATFORM_API=0.13;"));
        let creator = text
            .lines()
            .find(|l| l.contains("/cnb/lifecycle/creator"))
            .unwrap();
        assert!(
            creator.contains("-cache-image='registry.example.com/acme/shop/web/cache:main-cnb'")
        );
        assert!(!creator.contains("-skip-restore"));
        assert!(creator.contains(&format!("-tag='{}'", names[1])));
        assert!(
            creator
                .trim_end_matches("; \\")
                .ends_with(&format!("'{}'", names[0]))
        );
        assert!(text.ends_with("FROM scratch\nCOPY --from=build /ever-out/ /\n"));
        assert!(!text.contains("SSL_CERT_DIR"));
        assert_eq!(
            dockerfile(&job, false).unwrap(),
            text,
            "the same job, the same text"
        );
    }

    #[test]
    fn an_untrusted_or_fresh_build_keeps_no_cache_and_certificate_authorities_are_mounted() {
        let mut untrusted = job();
        untrusted.trust = Trust::Untrusted;
        untrusted.cache.export = None;
        assert_eq!(cache_image(&untrusted), None);
        let mut fresh = job();
        fresh.no_cache = true;
        let text = dockerfile(&fresh, true).unwrap();
        assert!(text.contains("-skip-restore"));
        assert!(!text.contains("-cache-image"));
        assert!(
            text.contains("--mount=type=secret,id=ever-cas,target=/run/ever/cas/registries.pem")
        );
        assert!(text.contains("SSL_CERT_DIR=/etc/ssl/certs:/run/ever/cas"));
        let mut long = job();
        long.cache.export = Some(format!("r.example.com:5000/c:{}", "t".repeat(128)));
        let cache = cache_image(&long).unwrap();
        assert!(cache.starts_with("r.example.com:5000/c:t") && cache.ends_with("-cnb"));
        assert_eq!(cache.rsplit_once(':').unwrap().1.len(), 128);
        long.cache.export = Some("r.example.com:5000/c".into());
        assert_eq!(cache_image(&long).unwrap(), "r.example.com:5000/c:cnb");
        let mut none = job();
        none.buildpacks = None;
        assert!(
            dockerfile(&none, false)
                .unwrap_err()
                .contains("builder image")
        );
        let bundle = ca_bundle(&[("a".into(), "A\n".into()), ("b".into(), "B".into())].into());
        assert_eq!(bundle.as_deref(), Some("A\nB\n"));
        assert_eq!(ca_bundle(&std::collections::BTreeMap::new()), None);
    }

    #[test]
    fn the_report_names_the_digest_and_the_sbom_files_are_added_up() {
        let dir = std::env::temp_dir().join(format!("ever-cnb-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        assert!(digest(&dir).unwrap_err().contains("no report"));
        assert_eq!(sbom(&dir), None);
        let d = format!("sha256:{}", "b".repeat(64));
        std::fs::write(
            dir.join("report.toml"),
            format!("[image]\n  tags = [\"x\"]\n  digest = \"{d}\"\n  manifest-size = 1\n"),
        )
        .unwrap();
        assert_eq!(digest(&dir).unwrap().to_string(), d);
        let spdx = |packages: serde_json::Value| {
            json!({ "spdxVersion": "SPDX-2.3", "packages": packages }).to_string()
        };
        let jre = dir.join("sbom/paketo-buildpacks_bellsoft-liberica/jre");
        let app = dir.join("sbom/paketo-buildpacks_maven");
        std::fs::create_dir_all(&jre).unwrap();
        std::fs::create_dir_all(&app).unwrap();
        std::fs::write(
            jre.join("sbom.spdx.json"),
            spdx(json!([{ "name": "jre", "licenseDeclared": "GPL-2.0-only WITH Classpath-exception-2.0" }])),
        )
        .unwrap();
        std::fs::write(
            app.join("sbom.spdx.json"),
            spdx(json!([
                { "name": "spring-core", "licenseConcluded": "Apache-2.0" },
                { "name": "x", "licenseDeclared": "NOASSERTION" }
            ])),
        )
        .unwrap();
        std::fs::write(app.join("sbom.cdx.json"), "{}").unwrap();
        let summary = sbom(&dir).unwrap();
        assert_eq!(summary.packages, 3);
        assert_eq!(summary.licences.get("Apache-2.0"), Some(&1));
        assert_eq!(summary.licences.values().sum::<u64>(), 3);
        std::fs::write(dir.join("report.toml"), "[image]\ntags = []\n").unwrap();
        assert!(digest(&dir).unwrap_err().contains("no pushed digest"));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
