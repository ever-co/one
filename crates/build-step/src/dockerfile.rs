//! Which Dockerfile a job builds (decisions 7, 8, 10, 11): the repository's, the one One wrote,
//! the one the detector writes here from the checkout with what the resource says
//! ([`DetectSpec`]: commands, port, a static site's output directory and fallback), or the one
//! that runs the buildpacks lifecycle ([`crate::buildpacks`]).
//!
//! A written Dockerfile goes in its own folder, never the checkout: the build context stays the
//! repository's. When the context has no `.dockerignore`, the detector's goes beside the
//! Dockerfile as `Dockerfile.dockerignore`, which `BuildKit` reads in its place. A `buildpacks`
//! build gets an empty one, so the whole context reaches the lifecycle (buildpacks read their
//! exclusions from the repository's `project.toml`, never `.dockerignore`).

use std::path::{Path, PathBuf};

use ever_one_build_api::{BuildJob, DetectSpec, SecretsMode, Strategy};
use ever_one_build_detect::{Builder, DirTree, Options, analyze, builtin, generate};

/// The name a written Dockerfile has.
pub const WRITTEN: &str = "Dockerfile";

/// The Dockerfile a build reads.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Chosen {
    /// The build context.
    pub context: PathBuf,
    /// The folder the Dockerfile is in.
    pub dir: PathBuf,
    /// Its name there.
    pub filename: String,
    /// What the detector found, in a line, when it wrote the Dockerfile.
    pub detected: Option<String>,
}

/// Why no Dockerfile: the source's (a missing file, nothing detected) or the step's.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NoDockerfile {
    /// The source has none, or the detector made none of it.
    Source(String),
    /// The step could not write it, or does not build this strategy.
    Step(String),
}

/// The Dockerfile of `job`, its source checked out in `checkout`; a written one goes in
/// `written`.
///
/// # Errors
/// [`NoDockerfile`].
pub async fn choose(
    job: &BuildJob,
    checkout: &Path,
    written: &Path,
) -> Result<Chosen, NoDockerfile> {
    let chosen = pick(job, checkout, written).await?;
    if job.secrets_mode != SecretsMode::Rewrite
        || job.secrets.is_empty()
        || job.strategy == Strategy::Buildpacks
    {
        return Ok(chosen);
    }
    // `rewrite` (decision 7): the Dockerfile built is the chosen one with every `RUN` mounting
    // every secret, written beside the checkout; a Dockerfile-specific `.dockerignore` goes with it.
    let file = chosen.dir.join(&chosen.filename);
    let text = std::fs::read_to_string(&file)
        .map_err(|e| NoDockerfile::Step(format!("the Dockerfile could not be read: {e}")))?;
    let names: Vec<&str> = job.secrets.keys().map(String::as_str).collect();
    let ignore =
        std::fs::read_to_string(chosen.dir.join(format!("{}.dockerignore", chosen.filename))).ok();
    write(
        written,
        &crate::rewrite::rewrite(&text, &names),
        ignore.as_deref(),
    )?;
    Ok(Chosen {
        dir: written.to_path_buf(),
        filename: WRITTEN.into(),
        ..chosen
    })
}

/// The Dockerfile the strategy builds, before `rewrite`.
async fn pick(job: &BuildJob, checkout: &Path, written: &Path) -> Result<Chosen, NoDockerfile> {
    let context = within(checkout, &job.context);
    if let Some(text) = &job.dockerfile_inline {
        write(written, text, None)?;
        return Ok(Chosen {
            context,
            dir: written.to_path_buf(),
            filename: WRITTEN.into(),
            detected: None,
        });
    }
    match job.strategy {
        Strategy::Detect | Strategy::Static => {
            let spec = job.detect.clone().unwrap_or_default();
            let (text, ignore, detected) =
                detect(job.strategy, checkout, &job.root_dir, &spec).await?;
            let ignore = (!context.join(".dockerignore").exists()).then_some(ignore);
            write(written, &text, ignore.as_deref())?;
            Ok(Chosen {
                context,
                dir: written.to_path_buf(),
                filename: WRITTEN.into(),
                detected: Some(detected),
            })
        }
        Strategy::Buildpacks => {
            let text = crate::buildpacks::dockerfile(job, !job.registry_cas.is_empty())
                .map_err(NoDockerfile::Step)?;
            write(written, &text, Some(""))?;
            Ok(Chosen {
                context,
                dir: written.to_path_buf(),
                filename: WRITTEN.into(),
                detected: None,
            })
        }
        _ => {
            let path = job.dockerfile.clone().unwrap_or_else(|| {
                if job.root_dir == "." {
                    WRITTEN.into()
                } else {
                    format!("{}/{WRITTEN}", job.root_dir.trim_end_matches('/'))
                }
            });
            let file = within(checkout, &path);
            if !file.is_file() {
                return Err(NoDockerfile::Source(format!(
                    "there is no Dockerfile at `{path}` in this commit"
                )));
            }
            let dir = file
                .parent()
                .map_or_else(|| checkout.to_path_buf(), Path::to_path_buf);
            let filename = file
                .file_name()
                .map_or_else(|| WRITTEN.into(), |n| n.to_string_lossy().into_owned());
            Ok(Chosen {
                context,
                dir,
                filename,
                detected: None,
            })
        }
    }
}

/// `path` (checked by the job: relative, inside) under `root`.
fn within(root: &Path, path: &str) -> PathBuf {
    let path = path.trim_matches('/');
    if path.is_empty() || path == "." {
        root.to_path_buf()
    } else {
        root.join(path)
    }
}

fn write(dir: &Path, text: &str, ignore: Option<&str>) -> Result<(), NoDockerfile> {
    let step =
        |e: std::io::Error| NoDockerfile::Step(format!("the Dockerfile could not be written: {e}"));
    std::fs::create_dir_all(dir).map_err(step)?;
    std::fs::write(dir.join(WRITTEN), text).map_err(step)?;
    if let Some(ignore) = ignore {
        std::fs::write(dir.join(format!("{WRITTEN}.dockerignore")), ignore).map_err(step)?;
    }
    Ok(())
}

/// The detector's Dockerfile and `.dockerignore` for the checkout's `root_dir`, with what the
/// resource says in place of what was detected; and what was detected, in a line.
async fn detect(
    strategy: Strategy,
    checkout: &Path,
    root_dir: &str,
    spec: &DetectSpec,
) -> Result<(String, String, String), NoDockerfile> {
    let presets =
        builtin().map_err(|e| NoDockerfile::Step(format!("the detector's presets: {e}")))?;
    let root = (root_dir != "." && !root_dir.is_empty()).then(|| root_dir.to_owned());
    // The strategy is the builder asked for: the detector's plan, or the static server, even beside
    // a Dockerfile, which would otherwise build it and leave no plan.
    let builder = if strategy == Strategy::Static {
        Builder::Static
    } else {
        Builder::Detect
    };
    let mut analysis = analyze(
        &DirTree::new(checkout),
        &presets,
        &Options {
            root,
            port: spec.port,
            builder: Some(builder),
            ..Options::default()
        },
    )
    .await
    .map_err(|e| NoDockerfile::Source(format!("the checkout could not be read: {e}")))?;
    let plan = &mut analysis.plan;
    for (field, value) in [
        (&mut plan.install, &spec.install),
        (&mut plan.build, &spec.build),
        (&mut plan.start, &spec.start),
    ] {
        if value.is_some() {
            field.clone_from(value);
        }
    }
    if spec.port.is_some() {
        plan.port = spec.port;
    }
    if let Some(output) = &spec.output_dir {
        plan.static_output = Some(output.clone());
    }
    let detected = [plan.language.as_deref(), plan.framework.as_deref()]
        .into_iter()
        .flatten()
        .collect::<Vec<_>>()
        .join(" / ");
    let detected = if detected.is_empty() {
        "nothing recognised".to_owned()
    } else {
        detected
    };
    let generated = if strategy == Strategy::Static {
        let mut serving = generate::serving(plan, &presets).ok_or_else(|| {
            NoDockerfile::Source(
                "no output directory: name the folder the build leaves its files in".into(),
            )
        })?;
        if let Some(spa) = spec.spa {
            serving.spa = spa;
        }
        generate::static_site(plan, &serving)
    } else {
        generate::for_analysis(&analysis, &presets)
    };
    let text = generated
        .map_err(|e| NoDockerfile::Source(format!("the detector wrote no Dockerfile: {e}")))?;
    let ignore = generate::dockerignore(&analysis.plan);
    Ok((text, ignore, detected))
}

#[cfg(test)]
mod tests {
    use std::path::{Path, PathBuf};

    use ever_one_build_api::{DetectSpec, Strategy};

    use super::{NoDockerfile, choose};
    use crate::test_job::job;

    fn folder(name: &str, files: &[(&str, &str)]) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("ever-build-step-df-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        for (path, text) in files {
            let file = dir.join(path);
            std::fs::create_dir_all(file.parent().unwrap()).unwrap();
            std::fs::write(file, text).unwrap();
        }
        dir
    }

    #[tokio::test]
    async fn the_repositorys_dockerfile_is_built_in_place() {
        let src = folder("own", &[("apps/web/Dockerfile", "FROM scratch\n")]);
        let chosen = choose(&job(), &src, &src.join("../written")).await.unwrap();
        assert_eq!(chosen.context, src.join("apps/web"));
        assert_eq!(chosen.dir, src.join("apps/web"));
        assert_eq!(chosen.filename, "Dockerfile");
        let mut missing = job();
        missing.dockerfile = Some("apps/api/Dockerfile.prod".into());
        assert!(matches!(
            choose(&missing, &src, Path::new("/unused")).await,
            Err(NoDockerfile::Source(why)) if why.contains("apps/api/Dockerfile.prod")
        ));
        let _ = std::fs::remove_dir_all(&src);
    }

    #[tokio::test]
    async fn rewrite_builds_a_rewritten_copy_and_leaves_the_checkout_alone() {
        let src = folder(
            "rewrite",
            &[
                (
                    "apps/web/Dockerfile",
                    "FROM node:22
RUN npm ci
",
                ),
                (
                    "apps/web/Dockerfile.dockerignore",
                    "node_modules
",
                ),
            ],
        );
        let written = folder("rewrite-written", &[]);
        let mut job = job();
        job.secrets_mode = ever_one_build_api::SecretsMode::Rewrite;
        job.secrets.insert(
            "NPM_TOKEN".into(),
            ever_one_build_api::Sensitive::new("npm-secret-value"),
        );
        let chosen = choose(&job, &src, &written).await.unwrap();
        assert_eq!(chosen.context, src.join("apps/web"));
        assert_eq!(chosen.dir, written);
        assert_eq!(
            std::fs::read_to_string(written.join("Dockerfile")).unwrap(),
            "FROM node:22
RUN --mount=type=secret,id=NPM_TOKEN,env=NPM_TOKEN npm ci
"
        );
        assert_eq!(
            std::fs::read_to_string(written.join("Dockerfile.dockerignore")).unwrap(),
            "node_modules
"
        );
        assert_eq!(
            std::fs::read_to_string(src.join("apps/web/Dockerfile")).unwrap(),
            "FROM node:22
RUN npm ci
"
        );
        // Without secrets the repository's Dockerfile is built in place.
        job.secrets.clear();
        assert_eq!(
            choose(&job, &src, &written).await.unwrap().dir,
            src.join("apps/web")
        );
        let _ = std::fs::remove_dir_all(&src);
        let _ = std::fs::remove_dir_all(&written);
    }

    #[tokio::test]
    async fn an_inline_dockerfile_is_written_beside_the_checkout() {
        let src = folder("inline", &[("apps/web/index.html", "<p>hi</p>\n")]);
        let written = folder("inline-written", &[]);
        let mut job = job();
        job.strategy = Strategy::Detect;
        job.dockerfile_inline = Some("FROM scratch\nCOPY . /srv\n".into());
        let chosen = choose(&job, &src, &written).await.unwrap();
        assert_eq!(chosen.dir, written);
        assert_eq!(
            std::fs::read_to_string(written.join("Dockerfile")).unwrap(),
            "FROM scratch\nCOPY . /srv\n"
        );
        assert!(!src.join("apps/web/Dockerfile").exists());
        let _ = std::fs::remove_dir_all(&src);
        let _ = std::fs::remove_dir_all(&written);
    }

    #[tokio::test]
    async fn the_detector_writes_the_dockerfile_with_the_resources_commands() {
        let src = folder(
            "detect",
            &[(
                "apps/web/package.json",
                r#"{ "name": "web", "scripts": { "build": "vite build", "start": "node server.js" }, "dependencies": { "express": "4.0.0" } }"#,
            )],
        );
        let written = folder("detect-written", &[]);
        let mut job = job();
        job.strategy = Strategy::Detect;
        job.dockerfile = None;
        job.detect = Some(DetectSpec {
            start: Some("node dist/main.js".into()),
            ..DetectSpec::default()
        });
        let chosen = choose(&job, &src, &written).await.unwrap();
        assert_eq!(chosen.context, src.join("apps/web"));
        assert!(chosen.detected.unwrap().contains("node"));
        let text = std::fs::read_to_string(written.join("Dockerfile")).unwrap();
        assert!(text.contains("dist/main.js"), "{text}");
        assert!(written.join("Dockerfile.dockerignore").exists());
        let _ = std::fs::remove_dir_all(&src);
        let _ = std::fs::remove_dir_all(&written);
    }

    #[tokio::test]
    async fn a_static_site_is_served_from_its_output_directory() {
        let src = folder(
            "static",
            &[
                ("apps/web/index.html", "<p>hi</p>\n"),
                ("apps/web/.dockerignore", "node_modules\n"),
            ],
        );
        let written = folder("static-written", &[]);
        let mut job = job();
        job.strategy = Strategy::Static;
        job.dockerfile = None;
        job.detect = Some(DetectSpec {
            output_dir: Some(".".into()),
            spa: Some(true),
            ..DetectSpec::default()
        });
        choose(&job, &src, &written).await.unwrap();
        let text = std::fs::read_to_string(written.join("Dockerfile")).unwrap();
        assert!(text.contains("ever-one-static"), "{text}");
        // The context's own `.dockerignore` stays the one read.
        assert!(!written.join("Dockerfile.dockerignore").exists());
        let mut packs = job.clone();
        packs.strategy = Strategy::Buildpacks;
        assert!(matches!(
            choose(&packs, &src, &written).await,
            Err(NoDockerfile::Step(why)) if why.contains("builder image")
        ));
        packs.buildpacks = Some(ever_one_build_api::BuildpacksSpec {
            builder: ever_one_build_api::DEFAULT_CNB_BUILDER.into(),
        });
        let chosen = choose(&packs, &src, &written).await.unwrap();
        assert_eq!(chosen.dir, written);
        let text = std::fs::read_to_string(written.join("Dockerfile")).unwrap();
        assert!(text.contains("/cnb/lifecycle/creator"), "{text}");
        // The context's `.dockerignore` is not the lifecycle's.
        assert_eq!(
            std::fs::read_to_string(written.join("Dockerfile.dockerignore")).unwrap(),
            ""
        );
        let _ = std::fs::remove_dir_all(&src);
        let _ = std::fs::remove_dir_all(&written);
    }

    /// The strategy is the builder asked for, even beside a Dockerfile, which would otherwise build
    /// it and leave the detector no plan. `detect` writes the language's Dockerfile (never "no
    /// start command"); `static` serves the framework's output folder (never "no output
    /// directory").
    #[tokio::test]
    async fn the_strategy_is_the_builder_even_beside_a_dockerfile() {
        let src = folder(
            "beside",
            &[
                ("apps/web/Dockerfile", "FROM scratch\n"),
                (
                    "apps/web/package.json",
                    r#"{ "name": "web", "scripts": { "start": "node server.js" }, "dependencies": { "express": "4.0.0" } }"#,
                ),
                ("apps/site/Dockerfile", "FROM scratch\n"),
                (
                    "apps/site/package.json",
                    r#"{ "name": "site", "scripts": { "build": "vite build" }, "devDependencies": { "vite": "5.0.0" } }"#,
                ),
            ],
        );
        let written = folder("beside-written", &[]);
        let mut job = job();
        job.strategy = Strategy::Detect;
        job.dockerfile = None;
        choose(&job, &src, &written).await.unwrap();
        let text = std::fs::read_to_string(written.join("Dockerfile")).unwrap();
        assert!(text.contains("FROM node:"), "{text}");
        assert!(text.contains("npm start"), "{text}");

        let site_written = folder("beside-site-written", &[]);
        job.strategy = Strategy::Static;
        job.root_dir = "apps/site".into();
        job.context = "apps/site".into();
        choose(&job, &src, &site_written).await.unwrap();
        let text = std::fs::read_to_string(site_written.join("Dockerfile")).unwrap();
        assert!(text.contains("ever-one-static"), "{text}");
        assert!(text.contains("COPY --from=build /app/dist /srv"), "{text}");
        let _ = std::fs::remove_dir_all(&src);
        let _ = std::fs::remove_dir_all(&written);
        let _ = std::fs::remove_dir_all(&site_written);
    }
}
