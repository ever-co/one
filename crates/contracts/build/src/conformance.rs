//! `build-executor-conformance` (spec 032 / H11 decision 6, A-H11-2): the scenarios every
//! executor passes, against `builder-fake` first, then `builder-node` (the node sandbox, Docker
//! and Podman hosts) and `builder-kubernetes` (`kube-sandbox`).
//!
//! A provider crate implements [`ScriptedBuilder`]: the executor under test, and jobs of three
//! kinds it can run there (a quick build, a slow one, one whose build step fails). Then it expands
//! [`build_executor_conformance!`](crate::build_executor_conformance) in its tests; a factory that
//! answers `None` (no sandbox) skips them with a notice (R144).

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use tokio::time::Instant;

use crate::{
    Assignment, BuildEvent, BuildExecutor, BuildHandle, BuildJob, ExecutorError, Outcome, Sequenced,
};

/// What a scenario failed with.
pub type Verdict = Result<(), String>;

/// The jobs a scenario asks for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JobKind {
    /// Builds in seconds and pushes one image per output.
    Quick,
    /// Runs long enough (≥ 20 s) that a cancel lands while it builds.
    Slow,
    /// A build step fails.
    Failing,
}

/// An executor a scenario can drive.
#[async_trait]
pub trait ScriptedBuilder: Send + Sync {
    /// The executor under test.
    fn executor(&self) -> Arc<dyn BuildExecutor>;

    /// Where builds go (a builder target of the sandbox).
    fn assignment(&self) -> Assignment;

    /// A fresh job of `kind` (a new build id each call), pushing where the sandbox's registry is.
    async fn job(&self, kind: JobKind) -> Result<BuildJob, String>;

    /// The longest a quick job may take here (a fake answers in milliseconds, a sandbox in
    /// minutes).
    fn patience(&self) -> Duration;
}

fn fail(executor: &dyn BuildExecutor, step: &str, why: impl std::fmt::Display) -> String {
    format!("[{}] {step}: {why}", executor.kind())
}

/// Reads `build`'s events until it finishes or `patience` runs out; every event, and the outcome.
///
/// # Errors
/// A read that fails, events out of order, or no end within `patience`.
pub async fn run_to_end(
    executor: &dyn BuildExecutor,
    build: &BuildHandle,
    patience: Duration,
) -> Result<(Vec<Sequenced>, Outcome), String> {
    let deadline = Instant::now() + patience;
    let mut all: Vec<Sequenced> = Vec::new();
    let mut cursor = 0;
    loop {
        let page = executor
            .events(build, cursor)
            .await
            .map_err(|e| fail(executor, "events", e))?;
        for e in &page.events {
            if e.seq <= cursor || all.last().is_some_and(|last| e.seq <= last.seq) {
                return Err(fail(
                    executor,
                    "events",
                    format!("sequence {} after {cursor}", e.seq),
                ));
            }
        }
        if page.next < cursor {
            return Err(fail(executor, "events", "the cursor went back"));
        }
        cursor = page.next;
        all.extend(page.events);
        if let Some(outcome) = page.finished {
            match all.last() {
                Some(Sequenced {
                    event: BuildEvent::Finished { outcome: last },
                    ..
                }) if *last == outcome => {}
                _ => {
                    return Err(fail(
                        executor,
                        "events",
                        "an ended build's last event is not its Finished",
                    ));
                }
            }
            return Ok((all, outcome));
        }
        if Instant::now() > deadline {
            return Err(fail(
                executor,
                "events",
                format!("no end within {patience:?}"),
            ));
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// A key no other build has: the time keeps runs apart, the count the builds of one run.
fn key() -> String {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    format!(
        "conformance-{}-{}",
        time::OffsetDateTime::now_utc().unix_timestamp_nanos(),
        NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    )
}

/// A quick build logs, pushes each output and ends `Succeeded` with one image per output, in
/// the outputs' repositories, holding the job's platforms.
///
/// # Errors
/// What the executor got wrong.
pub async fn builds_and_reports_images(host: &dyn ScriptedBuilder) -> Verdict {
    let x = host.executor();
    let job = host.job(JobKind::Quick).await?;
    let build = x
        .start(job.clone(), &host.assignment(), &key())
        .await
        .map_err(|e| fail(&*x, "start", e))?;
    if build.executor != x.kind() {
        return Err(fail(
            &*x,
            "start",
            format!("a handle of `{}`", build.executor),
        ));
    }
    let (events, outcome) = run_to_end(&*x, &build, host.patience()).await?;
    let Outcome::Succeeded { images } = outcome else {
        return Err(fail(&*x, "outcome", format!("{outcome:?}")));
    };
    if !events
        .iter()
        .any(|e| matches!(e.event, BuildEvent::Log { .. }))
    {
        return Err(fail(&*x, "events", "no log line"));
    }
    if images.len() != job.outputs.len() {
        return Err(fail(
            &*x,
            "outcome",
            format!("{} images for {} outputs", images.len(), job.outputs.len()),
        ));
    }
    for (image, output) in images.iter().zip(&job.outputs) {
        if image.repository != output.repository {
            return Err(fail(
                &*x,
                "outcome",
                format!("{} pushed, {} asked", image.repository, output.repository),
            ));
        }
        let mut want = job.platforms.clone();
        want.sort();
        let mut got = image.platforms.clone();
        got.sort();
        if got != want {
            return Err(fail(
                &*x,
                "platforms",
                format!("{got:?}, expected {want:?}"),
            ));
        }
        if image.tags.iter().any(|t| t == "latest") {
            return Err(fail(&*x, "tags", "`latest` written"));
        }
        let pushed = events.iter().any(|e| matches!(&e.event, BuildEvent::Pushed { repository, digest, platform: None } if *repository == output.repository && *digest == image.digest));
        if !pushed {
            return Err(fail(
                &*x,
                "events",
                format!("no Pushed event for {}@{}", output.repository, image.digest),
            ));
        }
    }
    Ok(())
}

/// Starting with a key twice answers the same handle and starts one build.
///
/// # Errors
/// What the executor got wrong.
pub async fn start_is_idempotent(host: &dyn ScriptedBuilder) -> Verdict {
    let x = host.executor();
    let job = host.job(JobKind::Quick).await?;
    let k = key();
    let first = x
        .start(job.clone(), &host.assignment(), &k)
        .await
        .map_err(|e| fail(&*x, "start", e))?;
    let again = x
        .start(job, &host.assignment(), &k)
        .await
        .map_err(|e| fail(&*x, "start again", e))?;
    if first != again {
        return Err(fail(
            &*x,
            "start again",
            format!("{again:?} is not {first:?}"),
        ));
    }
    run_to_end(&*x, &first, host.patience()).await.map(|_| ())
}

/// A cancel stops exactly the build it names, within 10 seconds; another build on the same
/// builder runs on (decision 21, A-H11-9). Cancelling it again changes nothing.
///
/// # Errors
/// What the executor got wrong.
pub async fn cancel_stops_only_that_build(host: &dyn ScriptedBuilder) -> Verdict {
    const WITHIN: Duration = Duration::from_secs(10);
    // The fastest of three counts: a machine that stood still once does not make a builder slow.
    let mut fastest = Duration::MAX;
    for _ in 0..3 {
        fastest = fastest.min(cancel_one_of_two(host).await?);
        if fastest <= WITHIN {
            return Ok(());
        }
    }
    Err(fail(
        &*host.executor(),
        "cancel",
        format!("took {fastest:?}"),
    ))
}

/// Starts two builds and cancels the first; how long it took to end.
async fn cancel_one_of_two(host: &dyn ScriptedBuilder) -> Result<Duration, String> {
    let x = host.executor();
    let doomed = x
        .start(host.job(JobKind::Slow).await?, &host.assignment(), &key())
        .await
        .map_err(|e| fail(&*x, "start the build to cancel", e))?;
    let survivor = x
        .start(host.job(JobKind::Quick).await?, &host.assignment(), &key())
        .await
        .map_err(|e| fail(&*x, "start the other build", e))?;
    tokio::time::sleep(Duration::from_millis(200)).await;
    let asked = Instant::now();
    x.cancel(&doomed)
        .await
        .map_err(|e| fail(&*x, "cancel", e))?;
    let (_, outcome) = run_to_end(&*x, &doomed, Duration::from_mins(1)).await?;
    let took = asked.elapsed();
    if outcome != Outcome::Canceled {
        return Err(fail(&*x, "the canceled build", format!("{outcome:?}")));
    }
    x.cancel(&doomed)
        .await
        .map_err(|e| fail(&*x, "cancel an ended build", e))?;
    let (_, other) = run_to_end(&*x, &survivor, host.patience()).await?;
    if !other.succeeded() {
        return Err(fail(&*x, "the other build", format!("{other:?}")));
    }
    Ok(took)
}

/// A build whose step fails ends `Failed` with reason `build` and a message.
///
/// # Errors
/// What the executor got wrong.
pub async fn reports_failures(host: &dyn ScriptedBuilder) -> Verdict {
    let x = host.executor();
    let build = x
        .start(
            host.job(JobKind::Failing).await?,
            &host.assignment(),
            &key(),
        )
        .await
        .map_err(|e| fail(&*x, "start", e))?;
    match run_to_end(&*x, &build, host.patience()).await?.1 {
        Outcome::Failed {
            reason: crate::FailureReason::Build,
            message,
        } if !message.is_empty() => Ok(()),
        other => Err(fail(&*x, "outcome", format!("{other:?}"))),
    }
}

/// Reading after a cursor answers only later events; reading after the end answers none.
///
/// # Errors
/// What the executor got wrong.
pub async fn events_resume_after_a_cursor(host: &dyn ScriptedBuilder) -> Verdict {
    let x = host.executor();
    let build = x
        .start(host.job(JobKind::Quick).await?, &host.assignment(), &key())
        .await
        .map_err(|e| fail(&*x, "start", e))?;
    let (all, _) = run_to_end(&*x, &build, host.patience()).await?;
    let Some(middle) = all.get(all.len() / 2).map(|e| e.seq) else {
        return Err(fail(&*x, "events", "none"));
    };
    let rest = x
        .events(&build, middle)
        .await
        .map_err(|e| fail(&*x, "events after a cursor", e))?;
    let expected: Vec<u64> = all
        .iter()
        .filter(|e| e.seq > middle)
        .map(|e| e.seq)
        .collect();
    let got: Vec<u64> = rest.events.iter().map(|e| e.seq).collect();
    if got != expected {
        return Err(fail(
            &*x,
            "events after a cursor",
            format!("{got:?}, expected {expected:?}"),
        ));
    }
    let last = all.last().map_or(0, |e| e.seq);
    let none = x
        .events(&build, last)
        .await
        .map_err(|e| fail(&*x, "events after the end", e))?;
    if !none.events.is_empty() || none.finished.is_none() {
        return Err(fail(&*x, "events after the end", format!("{none:?}")));
    }
    Ok(())
}

/// An unknown handle is `NotFound`; an invalid job is refused at start (`Invalid`).
///
/// # Errors
/// What the executor got wrong.
pub async fn refuses_unknown_and_invalid(host: &dyn ScriptedBuilder) -> Verdict {
    let x = host.executor();
    let unknown = BuildHandle {
        executor: x.kind().to_owned(),
        id: "never-started".into(),
        builder: None,
    };
    match x.events(&unknown, 0).await {
        Err(ExecutorError::NotFound(_)) => {}
        other => {
            return Err(fail(
                &*x,
                "events of an unknown build",
                format!("{other:?}"),
            ));
        }
    }
    let mut bad = host.job(JobKind::Quick).await?;
    if let Some(output) = bad.outputs.first_mut() {
        output.tags.push("latest".into());
    }
    match x.start(bad, &host.assignment(), &key()).await {
        Err(ExecutorError::Invalid(_)) => Ok(()),
        other => Err(fail(&*x, "start an invalid job", format!("{other:?}"))),
    }
}

/// Generates one `#[tokio::test]` per scenario, in a module `build_executor_conformance`.
///
/// `$factory` is an `async` expression answering `Option<impl ScriptedBuilder>`; `None` skips
/// (no sandbox) with a notice on stderr.
#[macro_export]
macro_rules! build_executor_conformance {
    ($factory:expr) => {
        mod build_executor_conformance {
            #[allow(unused_imports, reason = "the factory may name the parent's items")]
            use super::*;

            macro_rules! scenario {
                ($name:ident) => {
                    #[tokio::test]
                    async fn $name() {
                        let Some(host) = $factory.await else {
                            ::std::eprintln!(concat!(
                                "build-executor-conformance: no builder; skipping ",
                                stringify!($name)
                            ));
                            return;
                        };
                        if let Err(why) = $crate::conformance::$name(&host).await {
                            panic!("{why}");
                        }
                    }
                };
            }

            scenario!(builds_and_reports_images);
            scenario!(start_is_idempotent);
            scenario!(cancel_stops_only_that_build);
            scenario!(reports_failures);
            scenario!(events_resume_after_a_cursor);
            scenario!(refuses_unknown_and_invalid);
        }
    };
}
