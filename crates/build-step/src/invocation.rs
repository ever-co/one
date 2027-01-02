//! The `buildctl build` command line of a job (decisions 7, 10, 15, 17, 32).
//!
//! Secrets never appear in it: each is `--secret id=<NAME>,env=<variable>`, and the value is in
//! the environment of the `buildctl` process alone ([`Invocation::env`]), never the container's.
//! A `buildpacks` build is its own line ([`buildpacks`]): the lifecycle pushes, so `buildctl`
//! only hands it the registry credentials and writes the last stage to a folder.

use std::fmt;
use std::path::PathBuf;

use ever_one_build_api::{BuildJob, Sensitive, Trust};

/// The variables `buildctl` reads the secrets from: `EVER_BUILD_SECRET_0`, `_1`, ….
pub const SECRET_ENV_PREFIX: &str = "EVER_BUILD_SECRET_";

/// Where the step put what `buildctl` reads and writes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Paths {
    /// The build context.
    pub context: PathBuf,
    /// The directory that holds the Dockerfile.
    pub dockerfile_dir: PathBuf,
    /// The Dockerfile's name in it.
    pub filename: String,
    /// Where `buildctl` writes what the image exporter answered (`--metadata-file`).
    pub metadata: PathBuf,
    /// The registries' certificate authorities, as files, by registry host (decision 16).
    pub cas: std::collections::BTreeMap<String, PathBuf>,
    /// Local mode (decision 29): the image tarball the build writes instead of a push.
    pub local_tar: Option<PathBuf>,
}

/// One `buildctl` run.
#[derive(Clone, PartialEq, Eq)]
pub struct Invocation {
    /// The arguments, after the program's name.
    pub args: Vec<String>,
    /// Variables only the `buildctl` process gets: the secrets' values.
    pub env: Vec<(String, Sensitive)>,
}

impl fmt::Debug for Invocation {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let names: Vec<&str> = self.env.iter().map(|(name, _)| name.as_str()).collect();
        f.debug_struct("Invocation")
            .field("args", &self.args)
            .field("env", &names)
            .finish()
    }
}

/// Where a build's image goes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Output<'a> {
    /// Pushed to every output's tags, with its attestations, exporting the cache.
    Push,
    /// Into an OCI layout in this folder, for the check before the push (decision 15): no
    /// attestation, no cache export, nothing pushed.
    Check(&'a std::path::Path),
    /// [`Output::Push`] after a [`Output::Check`]: the image checked, from the cache the check
    /// filled. A `no_cache` build is fresh in the check and never built again here, so the image
    /// pushed is the one checked.
    PushChecked,
}

/// Local mode's output (decision 29): a tarball of `reference` the agent loads into its engine,
/// labelled as One's; nothing pushed.
fn local_output(
    args: &mut Vec<String>,
    reference: &str,
    tar: &std::path::Path,
    metadata: &std::path::Path,
) {
    args.push(format!(
        "type=docker,\"name={reference}\",dest={}",
        tar.display()
    ));
    args.push("--opt".into());
    args.push("label:ever.managed=true".into());
    args.push("--metadata-file".into());
    args.push(metadata.display().to_string());
}

/// `buildctl --addr <addr> build …` for `job`.
///
/// # Errors
/// An output without a tag, in words.
#[allow(
    clippy::too_many_lines,
    reason = "one `buildctl` line, its options in the order the build reads them"
)]
pub fn build(
    job: &BuildJob,
    addr: &str,
    paths: &Paths,
    output: Output<'_>,
) -> Result<Invocation, String> {
    let local = job.local.as_ref().zip(paths.local_tar.as_ref());
    let push = matches!(output, Output::Push | Output::PushChecked) && local.is_none();
    let mut args: Vec<String> = [
        "--addr",
        addr,
        "build",
        "--progress",
        "rawjson",
        "--frontend",
        "dockerfile.v0",
    ]
    .map(str::to_owned)
    .to_vec();
    let mut opt = |flag: &str, value: String| {
        args.push(flag.to_owned());
        args.push(value);
    };
    opt("--local", format!("context={}", paths.context.display()));
    opt(
        "--local",
        format!("dockerfile={}", paths.dockerfile_dir.display()),
    );
    opt("--opt", format!("filename={}", paths.filename));
    if let Some(target) = &job.target {
        opt("--opt", format!("target={target}"));
    }
    let platforms: Vec<String> = job.platforms.iter().map(ToString::to_string).collect();
    opt("--opt", format!("platform={}", platforms.join(",")));
    for (name, value) in &job.args {
        opt("--opt", format!("build-arg:{name}={value}"));
    }
    let mut env = Vec::new();
    for (i, (name, value)) in job.secrets.iter().enumerate() {
        let variable = format!("{SECRET_ENV_PREFIX}{i}");
        opt("--secret", format!("id={name},env={variable}"));
        env.push((variable, value.clone()));
    }
    if push && job.attest.sbom {
        opt("--opt", "attest:sbom=".into());
    }
    if push && job.attest.provenance {
        opt("--opt", "attest:provenance=mode=max".into());
    }
    // The logins `buildctl` makes to registries with certificate authorities of their own.
    for (host, file) in &paths.cas {
        args.push("--registry-auth-tlscontext".into());
        args.push(format!("host={host},ca={}", file.display()));
    }
    if job.no_cache {
        // After the check, its own fresh build is the cache: the push reads that and nothing else.
        if output != Output::PushChecked {
            args.push("--no-cache".into());
        }
    } else {
        for reference in &job.cache.import {
            args.push("--import-cache".into());
            args.push(format!("type=registry,ref={reference}"));
        }
        if push
            && job.trust == Trust::Trusted
            && let Some(reference) = &job.cache.export
        {
            args.push("--export-cache".into());
            args.push(format!(
                "type=registry,ref={reference},mode=max,image-manifest=true,oci-mediatypes=true"
            ));
        }
    }
    let mut names = Vec::new();
    for output in &job.outputs {
        if output.tags.is_empty() {
            return Err(format!(
                "`{}` has no tag: an image is pushed under its build's tags",
                output.repository
            ));
        }
        for tag in &output.tags {
            names.push(format!(
                "{}/{}:{tag}",
                output.grant.registry, output.repository
            ));
        }
    }
    args.push("--output".into());
    if let Output::Check(dest) = output {
        args.push(format!("type=oci,dest={},tar=false", dest.display()));
        return Ok(Invocation { args, env });
    }
    if let Some((local, tar)) = local {
        local_output(
            &mut args,
            &local.reference(&job.build_id),
            tar,
            &paths.metadata,
        );
        return Ok(Invocation { args, env });
    }
    // The names hold commas, so the field is quoted (the flag is read as CSV).
    args.push(format!(
        "type=image,\"name={}\",push=true,oci-mediatypes=true",
        names.join(",")
    ));
    args.push("--metadata-file".into());
    args.push(paths.metadata.display().to_string());
    Ok(Invocation { args, env })
}

/// `buildctl --addr <addr> build …` for a `buildpacks` job (decision 10): the registry
/// credentials (`registry_config`, a `config.json`) and the certificate authorities' bundle
/// (`cas`) as secret files the lifecycle's step mounts; no attestation, no `BuildKit` cache (the
/// lifecycle keeps its own) and no image output: the last stage, the lifecycle's report and SBOM,
/// goes to the folder `out`.
#[must_use]
pub fn buildpacks(
    job: &BuildJob,
    addr: &str,
    paths: &Paths,
    out: &std::path::Path,
    registry_config: &std::path::Path,
    cas: Option<&std::path::Path>,
) -> Invocation {
    let mut args: Vec<String> = [
        "--addr",
        addr,
        "build",
        "--progress",
        "rawjson",
        "--frontend",
        "dockerfile.v0",
    ]
    .map(str::to_owned)
    .to_vec();
    let mut opt = |flag: &str, value: String| {
        args.push(flag.to_owned());
        args.push(value);
    };
    opt("--local", format!("context={}", paths.context.display()));
    opt(
        "--local",
        format!("dockerfile={}", paths.dockerfile_dir.display()),
    );
    opt("--opt", format!("filename={}", paths.filename));
    let platforms: Vec<String> = job.platforms.iter().map(ToString::to_string).collect();
    opt("--opt", format!("platform={}", platforms.join(",")));
    for (name, value) in &job.args {
        opt("--opt", format!("build-arg:{name}={value}"));
    }
    opt(
        "--secret",
        format!(
            "id={},src={}",
            crate::buildpacks::REGISTRY_SECRET,
            registry_config.display()
        ),
    );
    if let Some(bundle) = cas {
        opt(
            "--secret",
            format!(
                "id={},src={}",
                crate::buildpacks::CAS_SECRET,
                bundle.display()
            ),
        );
    }
    for (host, file) in &paths.cas {
        opt(
            "--registry-auth-tlscontext",
            format!("host={host},ca={}", file.display()),
        );
    }
    if job.no_cache {
        args.push("--no-cache".into());
    }
    args.push("--output".into());
    args.push(format!("type=local,dest={}", out.display()));
    Invocation {
        args,
        env: Vec::new(),
    }
}

/// `buildctl --addr <addr> prune …` for a scope: everything (`all`), or what no build uses.
#[must_use]
pub fn prune(addr: &str, all: bool) -> Vec<String> {
    let mut args: Vec<String> = ["--addr", addr, "prune", "--format", "{{json .}}"]
        .map(str::to_owned)
        .to_vec();
    if all {
        args.push("--all".into());
    }
    args
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use ever_one_build_api::{SecretsMode, Sensitive, Trust};

    use super::{Output, Paths, build, buildpacks, prune};
    use crate::test_job::job;

    #[test]
    fn a_buildpacks_build_hands_over_its_credentials_as_files_and_writes_to_a_folder() {
        let mut job = job();
        job.strategy = ever_one_build_api::Strategy::Buildpacks;
        job.platforms.truncate(1);
        job.args.insert("BP_JVM_VERSION".into(), "21".into());
        let mut p = paths();
        p.cas.insert(
            "registry.example.com".into(),
            PathBuf::from("/work/cas/registry.example.com.pem"),
        );
        let run = buildpacks(
            &job,
            "unix:///run/buildkit/buildkitd.sock",
            &p,
            std::path::Path::new("/work/cnb"),
            std::path::Path::new("/run/ever/secrets/docker/config.json"),
            Some(std::path::Path::new("/work/cas/registries.pem")),
        );
        let pairs = pairs(&run.args);
        let has = |flag: &str, value: &str| pairs.contains(&(flag.to_owned(), value.to_owned()));
        assert!(has("--opt", "platform=linux/amd64"));
        assert!(has("--opt", "build-arg:BP_JVM_VERSION=21"));
        assert!(has(
            "--secret",
            "id=ever-registry,src=/run/ever/secrets/docker/config.json"
        ));
        assert!(has("--secret", "id=ever-cas,src=/work/cas/registries.pem"));
        assert!(has("--output", "type=local,dest=/work/cnb"));
        let line = run.args.join(" ");
        for absent in [
            "attest:",
            "--import-cache",
            "--export-cache",
            "push=true",
            "--metadata-file",
        ] {
            assert!(!line.contains(absent), "{absent} in {line}");
        }
        assert_eq!(run.env, [] as [(String, ever_one_build_api::Sensitive); 0]);
        job.no_cache = true;
        let fresh = buildpacks(
            &job,
            "unix:///x",
            &paths(),
            std::path::Path::new("/work/cnb"),
            std::path::Path::new("/c.json"),
            None,
        );
        assert!(fresh.args.contains(&"--no-cache".to_owned()));
        assert!(!fresh.args.join(" ").contains("ever-cas"));
    }

    fn paths() -> Paths {
        Paths {
            context: PathBuf::from("/work/src/apps/web"),
            dockerfile_dir: PathBuf::from("/work/src/apps/web"),
            filename: "Dockerfile".into(),
            metadata: PathBuf::from("/work/metadata.json"),
            cas: std::collections::BTreeMap::new(),
            local_tar: None,
        }
    }

    #[test]
    fn a_local_build_writes_a_tarball_named_by_its_build_and_pushes_nothing() {
        let mut job = job();
        job.outputs.clear();
        job.cache = ever_one_build_api::CacheSpec::default();
        job.platforms.truncate(1);
        job.local = Some(ever_one_build_api::LocalOutput {
            name: "ever.local/ws/shop/web".into(),
        });
        let mut p = paths();
        p.local_tar = Some(PathBuf::from("/run/ever/out/image.tar"));
        let run = build(&job, "unix:///b.sock", &p, Output::Push).unwrap();
        let line = run.args.join(" ");
        assert!(
            line.contains(&format!(
                "type=docker,\"name=ever.local/ws/shop/web:{}\",dest=/run/ever/out/image.tar",
                job.build_id
            )),
            "{line}"
        );
        assert!(line.contains("--opt label:ever.managed=true"));
        assert!(line.contains("--metadata-file /work/metadata.json"));
        for absent in ["push=true", "attest:", "--export-cache", "--import-cache"] {
            assert!(!line.contains(absent), "{absent} in {line}");
        }
    }

    fn pairs(args: &[String]) -> Vec<(String, String)> {
        args.windows(2)
            .filter(|w| w[0].starts_with("--") && !w[1].starts_with("--"))
            .map(|w| (w[0].clone(), w[1].clone()))
            .collect()
    }

    #[test]
    fn a_job_is_one_buildctl_line_and_its_secrets_stay_out_of_it() {
        let mut job = job();
        job.target = Some("runtime".into());
        job.args.insert("NODE_ENV".into(), "production".into());
        job.secrets
            .insert("NPM_TOKEN".into(), Sensitive::new("npm-secret-value"));
        let run = build(
            &job,
            "unix:///run/buildkit/buildkitd.sock",
            &paths(),
            Output::Push,
        )
        .unwrap();
        let line = run.args.join(" ");
        assert!(line.starts_with(
            "--addr unix:///run/buildkit/buildkitd.sock build --progress rawjson --frontend dockerfile.v0"
        ));
        let p = pairs(&run.args);
        for want in [
            ("--local", "context=/work/src/apps/web"),
            ("--local", "dockerfile=/work/src/apps/web"),
            ("--opt", "filename=Dockerfile"),
            ("--opt", "target=runtime"),
            ("--opt", "platform=linux/amd64,linux/arm64"),
            ("--opt", "build-arg:NODE_ENV=production"),
            ("--secret", "id=NPM_TOKEN,env=EVER_BUILD_SECRET_0"),
            ("--opt", "attest:sbom="),
            ("--opt", "attest:provenance=mode=max"),
            (
                "--import-cache",
                "type=registry,ref=registry.example.com/acme/shop/web/cache:ref-main",
            ),
            (
                "--export-cache",
                "type=registry,ref=registry.example.com/acme/shop/web/cache:ref-main,mode=max,image-manifest=true,oci-mediatypes=true",
            ),
            (
                "--output",
                "type=image,\"name=registry.example.com/acme/shop/web:sha-0123456789ab,registry.example.com/acme/shop/web:bld-01j\",push=true,oci-mediatypes=true",
            ),
            ("--metadata-file", "/work/metadata.json"),
        ] {
            assert!(
                p.contains(&(want.0.to_owned(), want.1.to_owned())),
                "{want:?} in {line}"
            );
        }
        assert!(!line.contains("npm-secret-value"));
        assert_eq!(run.env.len(), 1);
        assert_eq!(run.env[0].0, "EVER_BUILD_SECRET_0");
        assert_eq!(run.env[0].1.expose(), "npm-secret-value");
        assert!(!format!("{run:?}").contains("npm-secret-value"));
    }

    #[test]
    fn no_cache_and_untrusted_builds_leave_the_shared_cache_alone() {
        let mut fork = job();
        fork.trust = Trust::Untrusted;
        fork.cache.export = None;
        let line = build(&fork, "unix:///s", &paths(), Output::Push)
            .unwrap()
            .args
            .join(" ");
        assert!(line.contains("--import-cache"));
        assert!(!line.contains("--export-cache"));
        // Even with an export named, an untrusted build never writes it.
        fork.cache.export = Some("registry.example.com/acme/shop/web/cache:pr-7".into());
        let line = build(&fork, "unix:///s", &paths(), Output::Push)
            .unwrap()
            .args
            .join(" ");
        assert!(!line.contains("--export-cache"));
        let mut fresh = job();
        fresh.no_cache = true;
        let line = build(&fresh, "unix:///s", &paths(), Output::Push)
            .unwrap()
            .args
            .join(" ");
        assert!(line.contains("--no-cache"));
        assert!(!line.contains("-cache type="));
        let mut bare = job();
        bare.attest.sbom = false;
        bare.attest.provenance = false;
        assert!(
            !build(&bare, "unix:///s", &paths(), Output::Push)
                .unwrap()
                .args
                .join(" ")
                .contains("attest:")
        );
    }

    #[test]
    fn a_registry_with_its_own_certificate_authority_gets_it_for_the_login() {
        let mut p = paths();
        p.cas.insert(
            "registry.example.com:5000".into(),
            PathBuf::from("/work/cas/registry.example.com_5000.pem"),
        );
        let run = build(&job(), "unix:///s", &p, Output::Push).unwrap();
        assert!(pairs(&run.args).contains(&(
            "--registry-auth-tlscontext".to_owned(),
            "host=registry.example.com:5000,ca=/work/cas/registry.example.com_5000.pem".to_owned()
        )));
        assert!(
            !build(&job(), "unix:///s", &paths(), Output::Push)
                .unwrap()
                .args
                .contains(&"--registry-auth-tlscontext".to_owned())
        );
    }

    #[test]
    fn an_untagged_output_is_refused_in_words() {
        let mut untagged = job();
        untagged.outputs[0].tags.clear();
        assert!(
            build(&untagged, "unix:///s", &paths(), Output::Push)
                .unwrap_err()
                .contains("no tag")
        );
    }

    #[test]
    fn the_check_build_goes_to_a_folder_with_no_attestation_export_or_push() {
        let mut job = job();
        job.secrets
            .insert("NPM_TOKEN".into(), Sensitive::new("npm-secret-value"));
        let dest = PathBuf::from("/work/oci");
        let run = build(&job, "unix:///s", &paths(), Output::Check(&dest)).unwrap();
        let line = run.args.join(" ");
        assert!(
            line.ends_with("--output type=oci,dest=/work/oci,tar=false"),
            "{line}"
        );
        assert!(line.contains("--import-cache"));
        assert!(line.contains("--secret id=NPM_TOKEN,env=EVER_BUILD_SECRET_0"));
        for absent in ["attest:", "--export-cache", "push=true", "--metadata-file"] {
            assert!(!line.contains(absent), "{absent} in {line}");
        }
        // `rewrite` changes the Dockerfile, not the command line.
        job.secrets_mode = SecretsMode::Rewrite;
        assert!(build(&job, "unix:///s", &paths(), Output::Push).is_ok());
    }

    #[test]
    fn a_fresh_build_with_secrets_is_fresh_in_the_check_and_pushes_what_it_checked() {
        let mut job = job();
        job.no_cache = true;
        job.secrets
            .insert("NPM_TOKEN".into(), Sensitive::new("npm-secret-value"));
        let dest = PathBuf::from("/work/oci");
        let check = build(&job, "unix:///s", &paths(), Output::Check(&dest))
            .unwrap()
            .args
            .join(" ");
        assert!(check.contains("--no-cache"), "{check}");
        let push = build(&job, "unix:///s", &paths(), Output::PushChecked)
            .unwrap()
            .args
            .join(" ");
        for absent in ["--no-cache", "--import-cache", "--export-cache"] {
            assert!(!push.contains(absent), "{absent} in {push}");
        }
        assert!(
            push.contains("push=true") && push.contains("attest:sbom="),
            "{push}"
        );
    }

    #[test]
    fn prune_lists_what_it_freed_as_json() {
        assert_eq!(
            prune("unix:///s", true).join(" "),
            "--addr unix:///s prune --format {{json .}} --all"
        );
        assert!(!prune("unix:///s", false).contains(&"--all".to_owned()));
    }
}
