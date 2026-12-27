//! A build, from its job to its outcome: checkout, Dockerfile, `buildctl`, read-back. A
//! `buildpacks` build's lifecycle pushes the image itself; its report names the digest read back
//! ([`crate::buildpacks`]).
//!
//! [`Tools`] runs `git` and `buildctl` ([`Processes`] in the container; a script in tests), and a
//! [`Sink`] takes each event as it happens. The outcome is the last event; a failure names the
//! source's fault (checkout, build, push) or the step's (`builder`).

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use async_trait::async_trait;
use ever_one_build_api::{
    BuildEvent, BuildJob, BuiltImage, Checkout, FailureReason, LogStream, Outcome, PruneReport,
    PruneScope, Sensitive, Strategy,
};
use ever_one_image_registry_api::Digest;
use serde_json::Value;

use crate::dockerfile::{self, NoDockerfile};
use crate::invocation::{self, Output, Paths};
use crate::progress::Progress;
use crate::registry::{self, Reader};
use crate::scan;
use crate::source::{self, GitRun};

/// The output stream a tool's line came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Stream {
    /// Standard output.
    Stdout,
    /// Standard error.
    Stderr,
}

/// What the step runs.
#[async_trait]
pub trait Tools: Send + Sync {
    /// Runs `git`.
    ///
    /// # Errors
    /// Its last lines of standard error, or why it could not start.
    async fn git(&self, run: &GitRun) -> Result<(), String>;

    /// Runs `buildctl` with `args`, `env` added to its environment, handing each line it prints
    /// to `line` as it comes; whether it succeeded.
    ///
    /// # Errors
    /// Why it could not start.
    async fn buildctl(
        &self,
        args: &[String],
        env: &[(String, Sensitive)],
        line: &mut (dyn for<'a> FnMut(Stream, &'a str) + Send),
    ) -> Result<bool, String>;
}

/// Where the events go.
pub trait Sink: Send {
    /// One event.
    fn emit(&mut self, event: BuildEvent);
}

impl Sink for Vec<BuildEvent> {
    fn emit(&mut self, event: BuildEvent) {
        self.push(event);
    }
}

/// Where the step works.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Place {
    /// A folder of its own: the checkout, a written Dockerfile, `buildctl`'s answer.
    pub work: PathBuf,
    /// A folder for credentials (a tmpfs in the client container).
    pub secrets: PathBuf,
    /// `BuildKit`'s address (`unix:///run/buildkit/buildkitd.sock`).
    pub buildkit: String,
    /// Where a local-mode build writes its image tarball (a folder the agent mounts on disk).
    pub out: PathBuf,
}

/// Builds `job`; its outcome (also emitted, last).
pub async fn build(
    job: &BuildJob,
    place: &Place,
    tools: &dyn Tools,
    sink: &mut dyn Sink,
) -> Outcome {
    let outcome = match steps(job, place, tools, sink).await {
        Ok(images) => Outcome::Succeeded { images },
        Err((reason, message)) => Outcome::Failed { reason, message },
    };
    // The credentials go with the build, whatever happened.
    let _ = std::fs::remove_dir_all(place.secrets.join("docker"));
    let _ = std::fs::remove_file(place.secrets.join("git-key"));
    sink.emit(BuildEvent::Finished {
        outcome: outcome.clone(),
    });
    outcome
}

type Failed = (FailureReason, String);

fn say(sink: &mut dyn Sink, stream: LogStream, line: &str) {
    sink.emit(BuildEvent::Log {
        stream,
        line: ever_one_build_api::node::cut(line),
    });
}

async fn steps(
    job: &BuildJob,
    place: &Place,
    tools: &dyn Tools,
    sink: &mut dyn Sink,
) -> Result<Vec<BuiltImage>, Failed> {
    let builder =
        |what: &str, e: &dyn std::fmt::Display| (FailureReason::Builder, format!("{what}: {e}"));
    std::fs::create_dir_all(&place.work).map_err(|e| builder("the work folder", &e))?;
    std::fs::create_dir_all(&place.secrets).map_err(|e| builder("the secrets folder", &e))?;
    let src = place.work.join("src");
    checkout(job, place, &src, tools, sink).await?;
    let chosen = dockerfile::choose(job, &src, &place.work.join("dockerfile"))
        .await
        .map_err(|e| match e {
            NoDockerfile::Source(why) => (FailureReason::Build, why),
            NoDockerfile::Step(why) => (FailureReason::Builder, why),
        })?;
    if let Some(found) = &chosen.detected {
        say(sink, LogStream::Stdout, &format!("detected: {found}"));
    }
    let (config, skipped) = registry::docker_config(job);
    for repository in skipped {
        say(
            sink,
            LogStream::Stderr,
            &format!("{repository}: pushed with the first grant for its registry"),
        );
    }
    let docker = place.secrets.join("docker");
    std::fs::create_dir_all(&docker).map_err(|e| builder("the registry credentials", &e))?;
    write_secret(&docker.join("config.json"), &config.to_string())
        .map_err(|e| builder("the registry credentials", &e))?;
    let metadata = place.work.join("metadata.json");
    let _ = std::fs::remove_file(&metadata);
    // Decision 16: the registries' certificate authorities, for `buildctl`'s logins to them.
    let mut cas = BTreeMap::new();
    for (host, pem) in &job.registry_cas {
        let file = place
            .work
            .join("cas")
            .join(format!("{}.pem", host.replace(':', "_")));
        if let Some(dir) = file.parent() {
            std::fs::create_dir_all(dir).map_err(|e| builder("a certificate authority", &e))?;
        }
        std::fs::write(&file, pem).map_err(|e| builder("a certificate authority", &e))?;
        cas.insert(host.clone(), file);
    }
    let paths = Paths {
        context: chosen.context,
        dockerfile_dir: chosen.dir,
        filename: chosen.filename,
        metadata: metadata.clone(),
        cas,
        local_tar: local_tar(job, place)?,
    };
    let login = (
        "DOCKER_CONFIG".to_owned(),
        Sensitive::new(docker.display().to_string()),
    );
    let mut progress = Progress::new(job.debug);
    if job.strategy == Strategy::Buildpacks {
        return buildpacks(job, place, &paths, &docker, tools, sink).await;
    }
    if !job.secrets.is_empty() {
        // Decision 15: built into a folder first and checked for the secrets' values; only a
        // clean image is pushed (the push builds it again from the cache the check just filled,
        // never fresh: `Output::PushChecked`).
        let oci = place.work.join("oci");
        let _ = std::fs::remove_dir_all(&oci);
        let mut first = invocation::build(job, &place.buildkit, &paths, Output::Check(&oci))
            .map_err(|why| (FailureReason::Builder, why))?;
        first.env.push(login.clone());
        solve(&first, tools, &mut progress, sink).await?;
        say(
            sink,
            LogStream::Stdout,
            "checking the image for the build's secrets",
        );
        let found = scan::scan(&oci, &job.secrets);
        let _ = std::fs::remove_dir_all(&oci);
        match found {
            Ok(None) => {}
            Ok(Some(leak)) => return Err((FailureReason::SecretLeak, leak.message())),
            Err(why) => {
                return Err((
                    FailureReason::Builder,
                    format!("the image could not be checked for secrets: {why}"),
                ));
            }
        }
    }
    let output = if job.secrets.is_empty() {
        Output::Push
    } else {
        Output::PushChecked
    };
    let mut run = invocation::build(job, &place.buildkit, &paths, output)
        .map_err(|why| (FailureReason::Builder, why))?;
    run.env.push(login);
    solve(&run, tools, &mut progress, sink).await?;
    let digest = pushed_digest(&metadata).map_err(|why| (FailureReason::Builder, why))?;
    if let Some(local) = &job.local {
        return local_images(job, local, &metadata);
    }
    Ok(read_back(job, &digest, sink).await)
}

/// A `buildpacks` build: one `buildctl` run handing the lifecycle the registry credentials (the
/// `config.json` in `docker`) and the certificate authorities' bundle; the digest its lifecycle
/// reports, read back, with the SBOM summary of the files its buildpacks wrote.
async fn buildpacks(
    job: &BuildJob,
    place: &Place,
    paths: &Paths,
    docker: &Path,
    tools: &dyn Tools,
    sink: &mut dyn Sink,
) -> Result<Vec<BuiltImage>, Failed> {
    let builder =
        |what: &str, e: &dyn std::fmt::Display| (FailureReason::Builder, format!("{what}: {e}"));
    let bundle = match crate::buildpacks::ca_bundle(&job.registry_cas) {
        Some(pem) => {
            let file = place.work.join("cas").join("registries.pem");
            if let Some(dir) = file.parent() {
                std::fs::create_dir_all(dir).map_err(|e| builder("a certificate authority", &e))?;
            }
            std::fs::write(&file, pem).map_err(|e| builder("a certificate authority", &e))?;
            Some(file)
        }
        None => None,
    };
    let out = place.work.join("cnb");
    let _ = std::fs::remove_dir_all(&out);
    let mut run = invocation::buildpacks(
        job,
        &place.buildkit,
        paths,
        &out,
        &docker.join("config.json"),
        bundle.as_deref(),
    );
    run.env.push((
        "DOCKER_CONFIG".to_owned(),
        Sensitive::new(docker.display().to_string()),
    ));
    solve(&run, tools, &mut Progress::new(job.debug), sink).await?;
    let digest = crate::buildpacks::digest(&out).map_err(|why| (FailureReason::Builder, why))?;
    let summary = job
        .attest
        .sbom
        .then(|| crate::buildpacks::sbom(&out))
        .flatten();
    let _ = std::fs::remove_dir_all(&out);
    let mut images = read_back(job, &digest, sink).await;
    for image in &mut images {
        image.sbom.clone_from(&summary);
    }
    Ok(images)
}

/// One `buildctl` run, its progress as events; the first failed step's failure.
async fn solve(
    run: &invocation::Invocation,
    tools: &dyn Tools,
    progress: &mut Progress,
    sink: &mut dyn Sink,
) -> Result<(), Failed> {
    let ok = {
        let mut on_line = |stream: Stream, line: &str| {
            let events = match stream {
                Stream::Stderr => progress.line(line),
                Stream::Stdout => vec![BuildEvent::Log {
                    stream: LogStream::Stdout,
                    line: ever_one_build_api::node::cut(line),
                }],
            };
            for event in events {
                sink.emit(event);
            }
        };
        tools.buildctl(&run.args, &run.env, &mut on_line).await
    };
    for event in progress.finish() {
        sink.emit(event);
    }
    match ok {
        Err(why) => Err((FailureReason::Builder, format!("buildctl: {why}"))),
        Ok(false) => Err(progress.failure().map_or_else(
            || {
                (
                    FailureReason::Build,
                    "the build failed: its log says why".to_owned(),
                )
            },
            |f| (f.reason(), f.message()),
        )),
        Ok(true) => Ok(()),
    }
}

/// What each output holds, read back from its registry with its grant: the platform images (a
/// `pushed` event each, then the index's) and the SBOM summary. A registry that cannot be read
/// leaves the platforms the job asked for and no summary, and says why in the log.
async fn read_back(job: &BuildJob, digest: &Digest, sink: &mut dyn Sink) -> Vec<BuiltImage> {
    let mut images = Vec::new();
    for output in &job.outputs {
        let ca = job
            .registry_cas
            .get(&output.grant.registry)
            .map(String::as_str);
        let pushed = match Reader::new(&output.grant, ca) {
            Ok(mut reader) => reader.pushed(&output.repository, digest).await,
            Err(e) => Err(e),
        };
        let pushed = pushed.unwrap_or_else(|why| {
            say(
                sink,
                LogStream::Stderr,
                &format!(
                    "{}: the pushed image could not be read back: {why}",
                    output.repository
                ),
            );
            registry::Pushed::default()
        });
        for (platform, child) in &pushed.platforms {
            sink.emit(BuildEvent::Pushed {
                repository: output.repository.clone(),
                digest: child.clone(),
                platform: Some(platform.clone()),
            });
        }
        sink.emit(BuildEvent::Pushed {
            repository: output.repository.clone(),
            digest: digest.clone(),
            platform: None,
        });
        let platforms = if pushed.platforms.is_empty() {
            job.platforms.clone()
        } else {
            pushed.platforms.iter().map(|(p, _)| p.clone()).collect()
        };
        images.push(BuiltImage {
            repository: output.repository.clone(),
            digest: digest.clone(),
            platforms,
            tags: output.tags.clone(),
            sbom: if job.attest.sbom { pushed.sbom } else { None },
        });
    }
    images
}

async fn checkout(
    job: &BuildJob,
    place: &Place,
    src: &Path,
    tools: &dyn Tools,
    sink: &mut dyn Sink,
) -> Result<(), Failed> {
    let failed = |why: String| (FailureReason::Checkout, why);
    let _ = std::fs::remove_dir_all(src);
    match &job.checkout {
        Checkout::Git { url, commit, .. } => {
            let short: String = commit.chars().take(12).collect();
            say(
                sink,
                LogStream::Stdout,
                &format!("checking out {} at {short}", without_credentials(url)),
            );
            let (runs, files) =
                source::git_plan(&job.checkout, src, &place.secrets).map_err(failed)?;
            for file in &files {
                write_secret(&file.path, &file.text)
                    .map_err(|e| (FailureReason::Builder, format!("the Git key: {e}")))?;
            }
            let mut previous_failed = false;
            for run in &runs {
                if run.only_if_failed && !previous_failed {
                    continue;
                }
                match tools.git(run).await {
                    Ok(()) => previous_failed = false,
                    Err(_) if run.may_fail => previous_failed = true,
                    Err(why) => {
                        const VERBS: [&str; 6] =
                            ["init", "remote", "fetch", "checkout", "submodule", "lfs"];
                        let verb = run
                            .args
                            .iter()
                            .find(|a| VERBS.contains(&a.as_str()))
                            .map_or("", String::as_str);
                        return Err(failed(format!("git {verb}: {why}")));
                    }
                }
            }
            Ok(())
        }
        Checkout::Upload { url, sha256 } => {
            say(sink, LogStream::Stdout, "fetching the upload");
            let archive = place.work.join("upload.tar.zst");
            source::download(url.expose(), sha256, &archive)
                .await
                .map_err(failed)?;
            let unpacked = source::unpack(&archive, src).map_err(failed);
            let _ = std::fs::remove_file(&archive);
            unpacked
        }
    }
}

/// `url` without a user or password in it.
fn without_credentials(url: &str) -> String {
    match url.split_once("://") {
        Some((scheme, rest)) => {
            let (host, path) = rest.split_once('/').unwrap_or((rest, ""));
            let host = host.rsplit_once('@').map_or(host, |(_, h)| h);
            format!("{scheme}://{host}/{path}")
        }
        None => url.rsplit_once('@').map_or(url, |(_, h)| h).to_owned(),
    }
}

/// The digest the image exporter pushed, from `buildctl`'s metadata file.
/// Where a local-mode build writes its tarball (its folder made); `None` for a build that pushes.
fn local_tar(job: &BuildJob, place: &Place) -> Result<Option<PathBuf>, Failed> {
    if job.local.is_none() {
        return Ok(None);
    }
    std::fs::create_dir_all(&place.out)
        .map_err(|e| (FailureReason::Builder, format!("the output folder: {e}")))?;
    Ok(Some(place.out.join(crate::IMAGE_TAR)))
}

/// A local-mode build's image (decision 29): a tarball for the agent to load, nothing to read
/// back; its digest is the configuration's until the engine names it.
fn local_images(
    job: &BuildJob,
    local: &ever_one_build_api::LocalOutput,
    metadata: &Path,
) -> Result<Vec<BuiltImage>, Failed> {
    let digest = local_digest(metadata).map_err(|why| (FailureReason::Builder, why))?;
    Ok(vec![BuiltImage {
        // As a pushed image's: without its registry (`ever.local`).
        repository: local
            .name
            .strip_prefix(&format!("{}/", ever_one_build_api::LOCAL_REGISTRY))
            .unwrap_or(&local.name)
            .to_owned(),
        digest,
        platforms: job.platforms.clone(),
        tags: vec![job.build_id.clone()],
        sbom: None,
    }])
}

/// A local-mode build's image: its configuration's digest, which the classic engine store names
/// it by (the agent asks the engine after loading, whatever its store).
fn local_digest(metadata: &Path) -> Result<Digest, String> {
    let text =
        std::fs::read_to_string(metadata).map_err(|e| format!("buildctl left no metadata: {e}"))?;
    let value: Value =
        serde_json::from_str(&text).map_err(|e| format!("buildctl's metadata: {e}"))?;
    ["containerimage.config.digest", "containerimage.digest"]
        .iter()
        .find_map(|k| value.get(*k).and_then(Value::as_str))
        .ok_or_else(|| "buildctl's metadata names no image".to_owned())?
        .parse::<Digest>()
        .map_err(|e| format!("buildctl's metadata: {e}"))
}

fn pushed_digest(metadata: &Path) -> Result<Digest, String> {
    let text =
        std::fs::read_to_string(metadata).map_err(|e| format!("buildctl left no metadata: {e}"))?;
    let value: Value =
        serde_json::from_str(&text).map_err(|e| format!("buildctl's metadata: {e}"))?;
    value
        .get("containerimage.digest")
        .and_then(Value::as_str)
        .ok_or_else(|| "buildctl's metadata names no image digest".to_owned())?
        .parse::<Digest>()
        .map_err(|e| format!("buildctl's metadata: {e}"))
}

/// Writes a credential readable by this user only.
fn write_secret(path: &Path, text: &str) -> std::io::Result<()> {
    use std::io::Write as _;
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.mode(0o600);
    }
    let mut file = options.open(path)?;
    file.write_all(text.as_bytes())
}

/// Frees `BuildKit`'s cache for `scope` (decision 17): a workspace's is everything on the server (a
/// server builds for its own workspace only); a resource's is what no build uses (`BuildKit` does
/// not keep a resource's cache apart); the policy keeps 14 days and 20 GB.
///
/// # Errors
/// Why `buildctl` could not prune.
pub async fn prune(
    scope: &PruneScope,
    buildkit: &str,
    tools: &dyn Tools,
) -> Result<PruneReport, String> {
    let mut args = invocation::prune(buildkit, matches!(scope, PruneScope::Workspace { .. }));
    if matches!(scope, PruneScope::Policy) {
        args.extend(["--keep-duration", "336h", "--keep-storage", "20000"].map(str::to_owned));
    }
    let mut freed = 0_u64;
    let mut on_line = |stream: Stream, line: &str| {
        if stream == Stream::Stdout
            && let Ok(record) = serde_json::from_str::<Value>(line)
        {
            freed += record.get("size").and_then(Value::as_u64).unwrap_or(0);
        }
    };
    if tools.buildctl(&args, &[], &mut on_line).await? {
        Ok(PruneReport { freed_bytes: freed })
    } else {
        Err("buildctl prune failed".into())
    }
}

/// [`Tools`] as processes: `git` and `buildctl` from the `PATH`.
#[derive(Debug, Clone, Default)]
pub struct Processes;

#[async_trait]
impl Tools for Processes {
    async fn git(&self, run: &GitRun) -> Result<(), String> {
        let output = tokio::process::Command::new("git")
            .args(&run.args)
            .envs(run.env.iter().map(|(k, v)| (k.as_str(), v.as_str())))
            .stdin(std::process::Stdio::null())
            .kill_on_drop(true)
            .output()
            .await
            .map_err(|e| format!("git could not start: {e}"))?;
        if output.status.success() {
            return Ok(());
        }
        let stderr = String::from_utf8_lossy(&output.stderr);
        let last: Vec<&str> = stderr.lines().rev().take(5).collect();
        let last: Vec<&str> = last.into_iter().rev().collect();
        Err(ever_one_build_api::node::cut(&last.join(" / ")))
    }

    async fn buildctl(
        &self,
        args: &[String],
        env: &[(String, Sensitive)],
        line: &mut (dyn for<'a> FnMut(Stream, &'a str) + Send),
    ) -> Result<bool, String> {
        use tokio::io::AsyncBufReadExt as _;
        let mut child = tokio::process::Command::new("buildctl")
            .args(args)
            .envs(env.iter().map(|(k, v)| (k.as_str(), v.expose())))
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .map_err(|e| format!("could not start: {e}"))?;
        let (Some(stdout), Some(stderr)) = (child.stdout.take(), child.stderr.take()) else {
            return Err("its output could not be read".into());
        };
        let mut out = tokio::io::BufReader::new(stdout).lines();
        let mut err = tokio::io::BufReader::new(stderr).lines();
        let (mut out_open, mut err_open) = (true, true);
        while out_open || err_open {
            tokio::select! {
                next = out.next_line(), if out_open => match next {
                    Ok(Some(text)) => line(Stream::Stdout, &text),
                    _ => out_open = false,
                },
                next = err.next_line(), if err_open => match next {
                    Ok(Some(text)) => line(Stream::Stderr, &text),
                    _ => err_open = false,
                },
            }
        }
        let status = child.wait().await.map_err(|e| e.to_string())?;
        Ok(status.success())
    }
}

#[cfg(test)]
#[path = "run_tests.rs"]
mod tests;
