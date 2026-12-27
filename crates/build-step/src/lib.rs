//! `ever-one-build-step` — `ever-one build-step`, what runs in a build's client container on a
//! server (spec 032 / H11 decision 5).
//!
//! The node's agent starts the client (`ever-build-<id>`, image `ever-one-builder`) with the
//! job's file mounted read-only (`EVER_BUILD_JOB`), `BuildKit`'s socket (`BUILDKIT_HOST`) and a tmpfs
//! for credentials (`/run/ever/secrets`). The client never sees the container engine's socket.
//! It prints each event as one JSON line on its standard output, the outcome last:
//!
//! - [`source`]: the checkout (Git with the credential minted for it, or an upload fetched by
//!   its presigned URL and checked against its SHA-256);
//! - [`dockerfile`]: the repository's Dockerfile, the one One wrote, or the detector's
//!   (strategies `detect` and `static`, with the resource's commands);
//! - [`invocation`]: the `buildctl build` command line (build arguments, secrets by `env=`,
//!   platforms, target, cache import and export, SBOM and provenance, the push);
//! - [`progress`]: `--progress rawjson` → steps, output lines and the first failure;
//! - [`rewrite`]: `secrets_mode: rewrite`, every `RUN` mounting every secret;
//! - [`scan`]: the check of a build with secrets before its push (decision 15);
//! - [`registry`]: the client's registry credentials, and the pushed index read back with the
//!   build's grant (platforms, the SBOM attestation's summary);
//! - [`run`]: the build from job to outcome, and `prune`.
//!
//! `ever-one build-step prune <scope>` frees `BuildKit`'s cache and prints `{"freed_bytes":N}`.

#![cfg_attr(
    test,
    allow(
        clippy::unwrap_used,
        clippy::expect_used,
        clippy::panic,
        reason = "assertions in tests are the point"
    )
)]

pub mod buildpacks;
pub mod dockerfile;
pub mod invocation;
pub mod progress;
pub mod registry;
pub mod rewrite;
pub mod run;
pub mod scan;
pub mod source;

#[cfg(test)]
mod test_job;

use std::io::Write as _;
use std::path::PathBuf;

use ever_one_build_api::{BuildEvent, BuildJob, PruneScope};

/// The variable naming the job's file.
pub const ENV_JOB: &str = "EVER_BUILD_JOB";
/// The variable naming `BuildKit`'s address.
pub const ENV_BUILDKIT: &str = "BUILDKIT_HOST";
/// The credentials folder the agent mounts as a tmpfs.
pub const SECRETS_DIR: &str = "/run/ever/secrets";
/// The variable naming the folder a local-mode build writes its image tarball to.
pub const ENV_OUT: &str = "EVER_BUILD_OUT";
/// The image tarball's name there (the agent loads it into the engine).
pub const IMAGE_TAR: &str = "image.tar";
/// `BuildKit`'s address when [`ENV_BUILDKIT`] is not set.
pub const DEFAULT_BUILDKIT: &str = "unix:///run/buildkit/buildkitd.sock";

/// Events as JSON lines on the standard output.
#[derive(Debug, Default)]
pub struct JsonLines;

impl run::Sink for JsonLines {
    fn emit(&mut self, event: BuildEvent) {
        if let Ok(line) = serde_json::to_string(&event) {
            let mut out = std::io::stdout().lock();
            let _ = writeln!(out, "{line}");
            let _ = out.flush();
        }
    }
}

/// `ever-one build-step [prune <scope>]`; the exit code: 0 once the outcome is printed (a failed
/// build included), 2 when there is no job to run.
pub async fn command(args: &[String]) -> i32 {
    let buildkit = std::env::var(ENV_BUILDKIT).unwrap_or_else(|_| DEFAULT_BUILDKIT.to_owned());
    if args.first().map(String::as_str) == Some("prune") {
        return prune(args.get(1).map(String::as_str), &buildkit).await;
    }
    let mut sink = JsonLines;
    let job = match read_job() {
        Ok(job) => job,
        Err(why) => {
            let _ = writeln!(std::io::stderr(), "build-step: {why}");
            return 2;
        }
    };
    let work = std::env::temp_dir().join(format!("ever-build-{}", job.build_id));
    let secrets = if PathBuf::from(SECRETS_DIR).is_dir() {
        PathBuf::from(SECRETS_DIR)
    } else {
        work.join("secrets")
    };
    let out = std::env::var(ENV_OUT).map_or_else(|_| work.join("out"), PathBuf::from);
    let place = run::Place {
        work,
        secrets,
        buildkit,
        out,
    };
    run::build(&job, &place, &run::Processes, &mut sink).await;
    let _ = std::fs::remove_dir_all(&place.work);
    0
}

fn read_job() -> Result<BuildJob, String> {
    let path = std::env::var(ENV_JOB).map_err(|_| format!("{ENV_JOB} names no job file"))?;
    let text = std::fs::read(&path).map_err(|e| format!("the job file: {e}"))?;
    let job: BuildJob = serde_json::from_slice(&text).map_err(|e| format!("the job file: {e}"))?;
    job.validate().map_err(|e| format!("the job: {e}"))?;
    Ok(job)
}

async fn prune(scope: Option<&str>, buildkit: &str) -> i32 {
    let Some(Ok(scope)) = scope.map(serde_json::from_str::<PruneScope>) else {
        let _ = writeln!(
            std::io::stderr(),
            "build-step prune: the scope is one JSON argument"
        );
        return 2;
    };
    match run::prune(&scope, buildkit, &run::Processes).await {
        Ok(report) => {
            let line = serde_json::to_string(&report).unwrap_or_default();
            let _ = writeln!(std::io::stdout(), "{line}");
            0
        }
        Err(why) => {
            let _ = writeln!(std::io::stderr(), "build-step prune: {why}");
            1
        }
    }
}
