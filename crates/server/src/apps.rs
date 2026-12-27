//! `ever-one apps …` (spec 021): check app manifests, render an app into the `fleet-v1` repository
//! layout, print the manifest schema. No database and no platform configuration: it runs on any
//! checkout, and in CI.
//!
//! ```text
//! ever-one apps validate <manifest>...                      exit 0 valid, 1 a problem
//! ever-one apps render <manifest> --env dev,stage,prod --out <dir> [--digest <role>=sha256:…] [--check]
//! ever-one apps schema                                      the ever-app.json JSON Schema
//! ```

use std::path::PathBuf;

/// What a run prints and how it exits.
pub(crate) struct Outcome {
    pub(crate) stdout: String,
    pub(crate) stderr: String,
    pub(crate) code: i32,
}

/// A manifest has a problem, or a `--check` found a difference.
#[cfg_attr(
    not(feature = "plugin-apps"),
    allow(dead_code, reason = "only the apps plugin's commands report problems")
)]
pub(crate) const EXIT_PROBLEMS: i32 = 1;
/// The command could not run (an unreadable file, a bad argument).
pub(crate) const EXIT_ERROR: i32 = 2;

/// `ever-one apps …`.
#[derive(Debug, clap::Subcommand)]
pub(crate) enum Action {
    /// Check manifests against the schema and the cross-checks. Prints every problem with its
    /// JSON Pointer; exits 1 when any manifest has one.
    Validate {
        /// Manifest files (`ever-app.json`, `*.app.json`).
        #[arg(required = true)]
        manifests: Vec<PathBuf>,
    },
    /// Render an app into the `fleet-v1` repository layout: `apps/<id>-<env>/` (the objects, the
    /// `kustomization.yaml` and a README of the steps left to do by hand),
    /// `argocd/applications/<id>-<env>.json` and, on the shared cluster,
    /// `apps/databases/database-<id>-<env>.json`. Writes only its own files, and refuses (exit 2,
    /// nothing written) when an environment's folder exists without the render's marker.
    ///
    /// Dev and stage run the environment's tag, followed by the Argo CD Image Updater. Production
    /// is pinned: its Application has no Image Updater annotation, each image keeps the digest
    /// `--out` pins it at, and an image with no digest there or in `--digest` is refused (exit 2,
    /// nothing written).
    Render {
        /// The manifest.
        manifest: PathBuf,
        /// The environments: `dev`, `stage`, `prod` (comma-separated or repeated), or `all`.
        #[arg(long, required = true, value_delimiter = ',')]
        env: Vec<String>,
        /// The root to write under: a checkout of the deployment repository, or a scratch folder.
        #[arg(long)]
        out: PathBuf,
        /// The digest an image role runs in production, `<role>=sha256:<digest>` (comma-separated
        /// or repeated). Needed once per image, and again for a release; without it production
        /// keeps the digest `--out` has.
        #[arg(long, value_delimiter = ',', value_name = "ROLE=DIGEST")]
        digest: Vec<String>,
        /// Compare with what is under `--out` instead of writing; exit 1 on any difference.
        #[arg(long)]
        check: bool,
        /// The deployment repository's Git URL, as Argo CD knows it: where the rendered
        /// applications point. Required; there is no default.
        #[arg(long, env = "ONE_GITOPS_REPO")]
        gitops_repo: Option<String>,
        /// The Image Updater's write-back credentials in dev and stage, `<namespace>/<secret>`.
        /// Unset, it writes back with the credentials Argo CD holds for the repository.
        #[arg(long, env = "ONE_GITOPS_WRITE_BACK_SECRET")]
        gitops_write_back_secret: Option<String>,
    },
    /// Print the manifest's JSON Schema (`ever-app.json`, version 1).
    Schema,
}

/// Runs one `ever-one apps` command.
///
/// # Errors
/// An unreadable file or a bad argument (exit 2); manifest problems are an [`Outcome`] (exit 1).
#[cfg(feature = "plugin-apps")]
pub(crate) fn command(action: Action) -> anyhow::Result<Outcome> {
    let mut out = Outcome {
        stdout: String::new(),
        stderr: String::new(),
        code: 0,
    };
    match action {
        Action::Schema => ever_one_plugin_apps::schema::SCHEMA_JSON
            .trim_end()
            .clone_into(&mut out.stdout),
        Action::Validate { manifests } => validate(&manifests, &mut out)?,
        Action::Render {
            manifest,
            env,
            out: root,
            digest,
            check,
            gitops_repo,
            gitops_write_back_secret,
        } => {
            let url = gitops_repo
                .map(|url| url.trim().to_owned())
                .filter(|url| !url.is_empty())
                .ok_or_else(|| {
                    anyhow::anyhow!(
                        "--gitops-repo (or ONE_GITOPS_REPO) is required: the Git URL of the deployment \
                         repository Argo CD reads"
                    )
                })?;
            let repo = ever_one_plugin_apps::render::Repo {
                url,
                write_back_secret: gitops_write_back_secret,
            };
            render(&manifest, &env, &root, &digest, check, &repo, &mut out)?;
        }
    }
    Ok(out)
}

#[cfg(feature = "plugin-apps")]
fn validate(manifests: &[PathBuf], out: &mut Outcome) -> anyhow::Result<()> {
    use std::fmt::Write as _;

    use anyhow::Context as _;
    use ever_one_plugin_apps::manifest::Env;

    let mut valid = Vec::new();
    for path in manifests {
        let text =
            std::fs::read_to_string(path).with_context(|| format!("read {}", path.display()))?;
        // Spec 022: a schema version 2 document is checked by its own schema and cross-checks;
        // version 1 goes the way it always did.
        if let Ok(doc) = serde_json::from_str::<serde_json::Value>(&text)
            && doc["schema_version"] == 2
        {
            match ever_one_plugin_apps::v2::declare(&doc) {
                Ok(declared) => {
                    let _ = writeln!(
                        out.stdout,
                        "{}: ok (schema version 2, `{}`: {} resource(s) over {})",
                        path.display(),
                        declared.manifest,
                        declared.resources.len(),
                        declared.environments.join(", "),
                    );
                }
                Err(problems) => {
                    out.code = EXIT_PROBLEMS;
                    for problem in problems {
                        let _ = writeln!(out.stderr, "{}: {problem}", path.display());
                    }
                }
            }
            continue;
        }
        match ever_one_plugin_apps::validate::parse_manifest(&text) {
            Ok(app) => valid.push((path, app)),
            Err(problems) => {
                out.code = EXIT_PROBLEMS;
                for problem in problems {
                    let _ = writeln!(out.stderr, "{}: {problem}", path.display());
                }
            }
        }
    }
    // Manifests of different apps checked together must not claim one host, repository or
    // database (two files with one id are two versions of one app, and are not compared).
    let apps: Vec<&ever_one_plugin_apps::manifest::AppManifest> =
        valid.iter().map(|(_, app)| app).collect();
    for (path, app) in &valid {
        let problems = ever_one_plugin_apps::validate::conflicts(app, &apps);
        if problems.is_empty() {
            let served: usize = Env::ALL.iter().map(|e| app.served_routes(*e).count()).sum();
            let _ = writeln!(
                out.stdout,
                "{}: ok ({} `{}`: {} process(es), {} route(s), {served} ingress(es) over dev, stage and prod)",
                path.display(),
                app.name,
                app.id,
                app.processes.len(),
                app.routes.len(),
            );
        } else {
            out.code = EXIT_PROBLEMS;
            for problem in problems {
                let _ = writeln!(out.stderr, "{}: {problem}", path.display());
            }
        }
    }
    Ok(())
}

/// Refuses to write over an app folder the render did not write: `apps/<id>-<env>/` (or the
/// environment's Application or Database file) may exist only when the folder's
/// `kustomization.yaml` carries the render's marker. Another app's folder, or one the fleet keeps
/// by hand, is never overwritten.
///
/// # Errors
/// Each environment whose files exist without the marker.
#[cfg(feature = "plugin-apps")]
fn refuse_foreign_folders(
    app: &ever_one_plugin_apps::manifest::AppManifest,
    envs: &[ever_one_plugin_apps::manifest::Env],
    root: &std::path::Path,
) -> anyhow::Result<()> {
    use ever_one_plugin_apps::render::{claimed_paths, foreign_folder};

    // Spec 021's rule, shared with a `fleet-v1` `GitOps` target (spec 028 / H07).
    let mut refused = Vec::new();
    for env in envs {
        let ns = app.namespace(*env);
        let folder = root.join("apps").join(&ns);
        let occupied = std::fs::read_dir(&folder).is_ok_and(|mut d| d.next().is_some())
            || claimed_paths(&ns)
                .iter()
                .any(|path| root.join(path).exists());
        let kustomization = std::fs::read_to_string(folder.join("kustomization.yaml")).ok();
        if let Some(why) = foreign_folder(&ns, occupied, kustomization.as_deref()) {
            // The same words, with the folder's full path in front.
            let why = why.strip_prefix(&format!("apps/{ns}: ")).unwrap_or(&why);
            refused.push(format!("{}: {why}", folder.display()));
        }
    }
    if refused.is_empty() {
        Ok(())
    } else {
        anyhow::bail!(
            "refusing to write over files `ever-one apps render` did not write (another app's, or \
             the fleet's own); nothing was written:\n{}",
            refused.join("\n")
        )
    }
}

/// Production's image pins: what `root` (a checkout of the deployment repository) holds in the
/// app's production folder, with the digests given on the command line.
///
/// # Errors
/// What [`ever_one_plugin_apps::pins::Pins`] refuses, or a file that cannot be read.
#[cfg(feature = "plugin-apps")]
fn production_pins(
    app: &ever_one_plugin_apps::manifest::AppManifest,
    root: &std::path::Path,
    digests: &[String],
) -> anyhow::Result<ever_one_plugin_apps::pins::Pins> {
    use anyhow::Context as _;
    use ever_one_plugin_apps::manifest::Env;
    use ever_one_plugin_apps::pins::{Pins, is_pin_file};

    let dir = root.join("apps").join(app.namespace(Env::Prod));
    let mut folder = std::collections::BTreeMap::new();
    // No folder yet: nothing is pinned.
    for entry in std::fs::read_dir(&dir).into_iter().flatten().flatten() {
        let path = entry.path();
        let name = entry.file_name().to_string_lossy().into_owned();
        if is_pin_file(&name) {
            let text = std::fs::read_to_string(&path)
                .with_context(|| format!("read {}", path.display()))?;
            folder.insert(name, text);
        }
    }
    Pins::read(app, &folder)
        .and_then(|pins| pins.with(app, digests))
        .map_err(anyhow::Error::msg)
}

#[cfg(feature = "plugin-apps")]
fn render(
    manifest: &std::path::Path,
    env: &[String],
    root: &std::path::Path,
    digests: &[String],
    check: bool,
    repo: &ever_one_plugin_apps::render::Repo,
    out: &mut Outcome,
) -> anyhow::Result<()> {
    use std::fmt::Write as _;

    use anyhow::Context as _;
    use ever_one_plugin_apps::manifest::Env;

    let text = std::fs::read_to_string(manifest)
        .with_context(|| format!("read {}", manifest.display()))?;
    let app = match ever_one_plugin_apps::validate::parse_manifest(&text) {
        Ok(app) => app,
        Err(problems) => {
            out.code = EXIT_PROBLEMS;
            for problem in problems {
                let _ = writeln!(out.stderr, "{}: {problem}", manifest.display());
            }
            return Ok(());
        }
    };
    let mut envs = Vec::new();
    for name in env {
        let chosen = if name == "all" {
            Env::ALL.to_vec()
        } else {
            vec![Env::parse(name).with_context(|| {
                format!("unknown environment `{name}`: dev, stage, prod or all")
            })?]
        };
        for e in chosen {
            if !envs.contains(&e) {
                envs.push(e);
            }
        }
    }
    if !check {
        refuse_foreign_folders(&app, &envs, root)?;
    }
    let pins = if envs.contains(&Env::Prod) {
        production_pins(&app, root, digests)?
    } else {
        anyhow::ensure!(
            digests.is_empty(),
            "--digest: {}",
            ever_one_plugin_apps::pins::PROD_ONLY
        );
        ever_one_plugin_apps::pins::Pins::default()
    };
    let mut files = std::collections::BTreeMap::new();
    for e in &envs {
        files.extend(
            ever_one_plugin_apps::render::render(&app, *e, repo, &pins)
                .map_err(anyhow::Error::msg)?,
        );
    }
    if check {
        let stale: Vec<&String> = files
            .iter()
            .filter(|(path, want)| {
                std::fs::read_to_string(root.join(path))
                    .map(|t| t.replace("\r\n", "\n"))
                    .ok()
                    .as_deref()
                    != Some(want.as_str())
            })
            .map(|(path, _)| path)
            .collect();
        if stale.is_empty() {
            let _ = writeln!(
                out.stdout,
                "{} file(s) under {} match the render of {}",
                files.len(),
                root.display(),
                manifest.display()
            );
        } else {
            out.code = EXIT_PROBLEMS;
            for path in stale {
                let _ = writeln!(
                    out.stderr,
                    "{}: missing or not what `ever-one apps render` writes",
                    root.join(path).display()
                );
            }
        }
        return Ok(());
    }
    for (path, text) in &files {
        let target = root.join(path);
        if let Some(parent) = target.parent() {
            std::fs::create_dir_all(parent)
                .with_context(|| format!("create {}", parent.display()))?;
        }
        std::fs::write(&target, text).with_context(|| format!("write {}", target.display()))?;
        let _ = writeln!(out.stdout, "{}", target.display());
    }
    Ok(())
}

/// Without the `apps` plugin there is nothing to run.
///
/// # Errors
/// Always.
#[cfg(not(feature = "plugin-apps"))]
pub(crate) fn command(action: Action) -> anyhow::Result<Outcome> {
    let _ = action;
    anyhow::bail!("this build has no apps plugin (cargo feature `plugin-apps`)")
}

#[cfg(all(test, feature = "plugin-apps"))]
mod tests {
    use std::path::{Path, PathBuf};

    use ever_one_plugin_apps::pins::EXAMPLE_DIGEST;

    use super::{Action, EXIT_PROBLEMS, command};

    fn repo(path: &str) -> PathBuf {
        PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../..")
            .join(path)
    }

    #[test]
    fn validate_passes_the_example_and_names_each_problem_of_a_bad_one() {
        let ok = command(Action::Validate {
            manifests: vec![repo("examples/apps/acme-shop.app.json")],
        })
        .unwrap();
        assert_eq!(ok.code, 0, "{}", ok.stderr);
        assert!(
            ok.stdout.contains("ok (Acme Shop `acme-shop`"),
            "{}",
            ok.stdout
        );
        let bad = command(Action::Validate {
            manifests: vec![
                repo("examples/apps/acme-shop.app.json"),
                repo("crates/plugins/apps/fixtures/bad/dangling-route.app.json"),
            ],
        })
        .unwrap();
        assert_eq!(bad.code, EXIT_PROBLEMS);
        assert!(
            bad.stderr
                .contains("/routes/0/process: no process named `api`"),
            "{}",
            bad.stderr
        );
    }

    /// No deployment repository, no render: the command refuses and writes nothing.
    #[test]
    fn render_refuses_without_a_deployment_repository() {
        let out = std::env::temp_dir().join(format!("ever-one-apps-{}", ulid::Ulid::new()));
        let Err(err) = command(Action::Render {
            manifest: repo("examples/apps/acme-shop.app.json"),
            env: vec!["dev".into()],
            out: out.clone(),
            check: false,
            digest: Vec::new(),
            gitops_repo: None,
            gitops_write_back_secret: None,
        }) else {
            panic!("rendered without a deployment repository");
        };
        assert!(err.to_string().contains("--gitops-repo"), "{err}");
        assert!(!out.exists(), "nothing written");
    }

    #[test]
    fn render_writes_the_committed_fixture_and_check_sees_a_difference() {
        let out = std::env::temp_dir().join(format!("ever-one-apps-{}", ulid::Ulid::new()));
        let written = command(Action::Render {
            manifest: repo("examples/apps/acme-shop.app.json"),
            env: vec!["all".into()],
            out: out.clone(),
            check: false,
            digest: vec![format!("server={EXAMPLE_DIGEST}")],
            gitops_repo: Some(ever_one_plugin_apps::render::Repo::EXAMPLE_URL.into()),
            gitops_write_back_secret: None,
        })
        .unwrap();
        assert_eq!(written.code, 0, "{}", written.stderr);
        let same = command(Action::Render {
            manifest: repo("examples/apps/acme-shop.app.json"),
            env: vec!["dev".into(), "stage".into(), "prod".into()],
            out: repo("examples/apps/rendered/acme-shop"),
            check: true,
            digest: Vec::new(),
            gitops_repo: Some(ever_one_plugin_apps::render::Repo::EXAMPLE_URL.into()),
            gitops_write_back_secret: None,
        })
        .unwrap();
        assert_eq!(same.code, 0, "the fixture is the render: {}", same.stderr);
        // A known-bad control: change one rendered file and the check fails on it.
        let readme = out.join("apps/acme-shop-dev/README.md");
        std::fs::write(&readme, "edited by hand\n").unwrap();
        let differs = command(Action::Render {
            manifest: repo("examples/apps/acme-shop.app.json"),
            env: vec!["dev".into()],
            out: out.clone(),
            check: true,
            digest: Vec::new(),
            gitops_repo: Some(ever_one_plugin_apps::render::Repo::EXAMPLE_URL.into()),
            gitops_write_back_secret: None,
        })
        .unwrap();
        assert_eq!(differs.code, EXIT_PROBLEMS);
        assert!(differs.stderr.contains("README.md"), "{}", differs.stderr);
        let _ = std::fs::remove_dir_all(&out);
        assert!(
            command(Action::Render {
                manifest: repo("examples/apps/acme-shop.app.json"),
                env: vec!["qa".into()],
                out,
                check: true,
                digest: Vec::new(),
                gitops_repo: Some(ever_one_plugin_apps::render::Repo::EXAMPLE_URL.into()),
                gitops_write_back_secret: None,
            })
            .is_err(),
            "an unknown environment is refused"
        );
    }

    fn render_all_into(out: &std::path::Path) -> anyhow::Result<super::Outcome> {
        command(Action::Render {
            manifest: repo("examples/apps/acme-shop.app.json"),
            env: vec!["all".into()],
            out: out.to_path_buf(),
            check: false,
            digest: vec![format!("server={EXAMPLE_DIGEST}")],
            gitops_repo: Some(ever_one_plugin_apps::render::Repo::EXAMPLE_URL.into()),
            gitops_write_back_secret: None,
        })
    }

    #[test]
    fn render_never_writes_over_a_folder_it_did_not_write() {
        // What the render wrote, it writes again.
        let ours = std::env::temp_dir().join(format!("ever-one-apps-{}", ulid::Ulid::new()));
        assert_eq!(render_all_into(&ours).unwrap().code, 0);
        let again = render_all_into(&ours).unwrap();
        assert_eq!(again.code, 0, "{}", again.stderr);
        let _ = std::fs::remove_dir_all(&ours);

        // A folder kept by hand (the fleet's, or another app's) is left alone, and so is every
        // other environment: nothing is written.
        let theirs = std::env::temp_dir().join(format!("ever-one-apps-{}", ulid::Ulid::new()));
        let folder = theirs.join("apps/acme-shop-stage");
        std::fs::create_dir_all(&folder).unwrap();
        let hand = "apiVersion: kustomize.config.k8s.io/v1beta1\nkind: Kustomization\nresources:\n  - deployment.yaml\n";
        std::fs::write(folder.join("kustomization.yaml"), hand).unwrap();
        let Err(error) = render_all_into(&theirs) else {
            panic!("a hand-written folder is refused")
        };
        let error = format!("{error:#}");
        assert!(error.contains("acme-shop-stage"), "{error}");
        assert!(error.contains("nothing was written"), "{error}");
        assert_eq!(
            std::fs::read_to_string(folder.join("kustomization.yaml")).unwrap(),
            hand
        );
        assert!(
            !theirs.join("apps/acme-shop-dev").exists(),
            "nothing written"
        );
        assert!(!theirs.join("argocd").exists(), "nothing written");
        let _ = std::fs::remove_dir_all(&theirs);

        // A hand-written Application with no folder beside it is refused too.
        let app_only = std::env::temp_dir().join(format!("ever-one-apps-{}", ulid::Ulid::new()));
        std::fs::create_dir_all(app_only.join("argocd/applications")).unwrap();
        std::fs::write(
            app_only.join("argocd/applications/acme-shop-prod.json"),
            "{}\n",
        )
        .unwrap();
        let Err(error) = render_all_into(&app_only) else {
            panic!("a hand-written Application is refused")
        };
        let error = format!("{error:#}");
        assert!(error.contains("acme-shop-prod"), "{error}");
        let _ = std::fs::remove_dir_all(&app_only);
    }

    /// Acme Shop's production into (or, with `check`, against) `out`, at `digests`.
    fn production(out: &Path, digests: &[&str], check: bool) -> anyhow::Result<super::Outcome> {
        command(Action::Render {
            manifest: repo("examples/apps/acme-shop.app.json"),
            env: vec!["prod".into()],
            out: out.to_path_buf(),
            check,
            digest: digests.iter().map(|d| format!("server={d}")).collect(),
            gitops_repo: Some(ever_one_plugin_apps::render::Repo::EXAMPLE_URL.into()),
            gitops_write_back_secret: None,
        })
    }

    fn refusal(result: anyhow::Result<super::Outcome>) -> String {
        match result {
            Ok(done) => panic!("not refused: {}{}", done.stdout, done.stderr),
            Err(error) => format!("{error:#}"),
        }
    }

    /// Production is pinned: refused without a digest, then kept at the one it was given, with no
    /// Image Updater annotation in its Application, until a release gives another.
    #[test]
    fn production_is_rendered_at_the_digest_its_folder_has() {
        let out = std::env::temp_dir().join(format!("ever-one-apps-{}", ulid::Ulid::new()));
        let (first, second) = (
            format!("sha256:{}", "a".repeat(64)),
            format!("sha256:{}", "b".repeat(64)),
        );
        let error = refusal(production(&out, &[], false));
        assert!(error.contains("`server`"), "{error}");
        assert!(error.contains("--digest"), "{error}");
        assert!(!out.exists(), "nothing written");

        let read = |path: &str| std::fs::read_to_string(out.join(path)).unwrap();
        let deploy = "apps/acme-shop-prod/deploy-server.json";
        let application = "argocd/applications/acme-shop-prod.json";
        for (digests, runs) in [
            (vec![first.as_str()], &first),
            (vec![], &first),
            (vec![second.as_str()], &second),
            (vec![], &second),
        ] {
            let done = production(&out, &digests, false).unwrap();
            assert_eq!(done.code, 0, "{}", done.stderr);
            assert!(
                read(deploy).contains(&format!("ghcr.io/ever-co/shop-server:prod@{runs}\"")),
                "{}",
                read(deploy)
            );
            assert!(!read(application).contains("argocd-image-updater"));
            assert_eq!(production(&out, &[], true).unwrap().code, 0);
        }
        // A release made by hand, in the Deployment alone, is what the render writes too.
        std::fs::write(out.join(deploy), read(deploy).replace(&second, &first)).unwrap();
        let same = production(&out, &[], true).unwrap();
        assert_eq!(same.code, 0, "{}", same.stderr);

        // An override file Argo CD applies over the Deployments: its digest is the one that runs.
        let source = out.join("apps/acme-shop-prod/.argocd-source-acme-shop-prod.yaml");
        let pin = format!("kustomize:\n  images:\n  - ghcr.io/ever-co/shop-server@{second}\n");
        std::fs::write(&source, &pin).unwrap();
        let stale = production(&out, &[], true).unwrap();
        assert_eq!(stale.code, EXIT_PROBLEMS);
        assert!(
            stale.stderr.contains("deploy-server.json"),
            "{}",
            stale.stderr
        );
        let error = refusal(production(&out, &[&first], false));
        assert!(
            error.contains(".argocd-source-acme-shop-prod.yaml"),
            "{error}"
        );
        assert_eq!(production(&out, &[], false).unwrap().code, 0);
        assert!(read(deploy).contains(&format!("shop-server@{second}\"")));
        assert_eq!(std::fs::read_to_string(&source).unwrap(), pin, "left alone");
        let _ = std::fs::remove_dir_all(&out);

        // A digest is production's.
        let error = refusal(command(Action::Render {
            manifest: repo("examples/apps/acme-shop.app.json"),
            env: vec!["dev".into(), "stage".into()],
            out: out.clone(),
            check: false,
            digest: vec![format!("server={first}")],
            gitops_repo: Some(ever_one_plugin_apps::render::Repo::EXAMPLE_URL.into()),
            gitops_write_back_secret: None,
        }));
        assert!(error.contains("--digest"), "{error}");
        assert!(!out.exists(), "nothing written");
    }

    #[test]
    fn validate_refuses_two_apps_that_claim_one_host() {
        let dir = std::env::temp_dir().join(format!("ever-one-apps-{}", ulid::Ulid::new()));
        std::fs::create_dir_all(&dir).unwrap();
        let text = std::fs::read_to_string(repo("examples/apps/acme-shop.app.json")).unwrap();
        let mut other: serde_json::Value = serde_json::from_str(&text).unwrap();
        other["id"] = serde_json::json!("acme-tips");
        for env in ["dev", "stage", "prod"] {
            other["database"]["name"][env] = serde_json::json!(format!("acme_tips_{env}"));
        }
        let other_path = dir.join("acme-tips.app.json");
        std::fs::write(&other_path, other.to_string()).unwrap();
        // Alone, it is a valid manifest.
        let alone = command(Action::Validate {
            manifests: vec![other_path.clone()],
        })
        .unwrap();
        assert_eq!(alone.code, 0, "{}", alone.stderr);
        let both = command(Action::Validate {
            manifests: vec![repo("examples/apps/acme-shop.app.json"), other_path],
        })
        .unwrap();
        assert_eq!(both.code, EXIT_PROBLEMS);
        assert!(
            both.stderr.contains(
                "/routes/0/host/prod: `shop.example.com` is already a host of app `acme-shop`"
            ),
            "{}",
            both.stderr
        );
        assert!(
            both.stderr
                .contains("/repo: `acme/shop` is already the repository of app `acme-shop`"),
            "{}",
            both.stderr
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}
