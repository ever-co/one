//! The scenarios of spec 024 decision 14. Each returns the first thing that went wrong, in words.

use ever_one_deploy_api::volume_target::{VolumeAccess, VolumeDriver, VolumeRef, VolumeState};
use ever_one_deploy_api::workload::{ImageRef, Mount, Workload, WorkloadVolume};
use ever_one_deploy_api::workload_target::{
    ExecInput, ExecOutput, ExecRequest, ExecSession, IdempotencyKey, LogLine, LogQuery,
    MetricsQuery, PlanAction, ProcessState, RunHandle, RunReason, RunRequest, RunState, RunStatus,
    Subject, TargetError, conformance,
};

use crate::Need;
use crate::run::{Run, brief, healthy, whole, workload};

/// Fails the scenario with a message unless the condition holds.
macro_rules! check {
    ($cond:expr, $($message:tt)+) => {
        if !$cond {
            return Err(format!($($message)+));
        }
    };
}

/// Deploy one process: nothing runs before, the plan creates it, it becomes ready with the right
/// image, and a second plan has nothing to do.
pub(crate) async fn deploy_one_process(run: &Run<'_>) -> Result<(), String> {
    let subject = run.subject("deploy");
    let images = run.images();
    let desired = healthy(&images.v1);

    let before = run.observe(&subject).await?;
    check!(
        before.is_absent(),
        "a fresh subject is not absent: {}",
        brief(&before)
    );

    let writes = run.writes().await;
    let plan = run.plan(&subject, &desired).await?;
    let line = plan
        .process("web")
        .ok_or("the plan has no line for `web`")?;
    check!(
        line.action == PlanAction::Create,
        "a new process is planned as {:?}",
        line.action
    );
    check!(
        plan.desired_hash == desired.hash(),
        "the plan names another workload"
    );
    check!(
        plan.is_based_on(&before),
        "the plan does not name the observation it was made from"
    );
    check!(
        run.writes().await == writes,
        "planning and observing changed the target"
    );

    run.apply(&plan, &run.key("apply")).await?;
    let now = run
        .wait_for(&subject, "the process becomes ready", |o| {
            o.converged(&desired)
        })
        .await?;
    let web = now.process("web").ok_or("`web` is not observed")?;
    check!(
        web.image_digest.as_deref() == Some(images.v1.digest.as_str()),
        "the process runs {:?}, not the image applied",
        web.image_digest
    );
    check!(
        web.state == ProcessState::Running,
        "a ready process is {:?}",
        web.state
    );
    check!(
        web.previous.is_none(),
        "a first deploy reports a previous definition"
    );
    check!(
        !plan.is_based_on(&now),
        "a plan made before the apply still counts as current"
    );

    let again = run.plan(&subject, &desired).await?;
    check!(
        again.is_noop(),
        "a converged workload still plans changes: {}",
        again.summary()
    );
    run.clean_up(&subject).await;
    Ok(())
}

/// `desired` without its `worker` process and without its volumes.
fn without_worker(desired: &Workload) -> Workload {
    let mut smaller = desired.clone();
    smaller.processes.retain(|p| p.name != "worker");
    smaller.volumes.clear();
    smaller
}

/// Deploy a whole workload: two processes, a route where the target carries HTTP and a volume
/// where it has volumes. Every part is planned, held and reported, a part the workload drops is
/// removed, and destroying it leaves none of them.
pub(crate) async fn deploy_a_whole_workload(run: &Run<'_>) -> Result<(), String> {
    let subject = run.subject("whole");
    let images = run.images();
    let desired = whole(run, &images.v1, "a");

    let plan = run.plan(&subject, &desired).await?;
    for change in plan.lines() {
        check!(
            change.action == PlanAction::Create,
            "`{}` of a new workload is planned as {:?}",
            change.name,
            change.action
        );
    }
    check!(
        plan.processes.len() == 2
            && plan.routes.len() == desired.routes.len()
            && plan.volumes.len() == desired.volumes.len(),
        "the plan does not have a line for every part: {}",
        plan.summary()
    );
    run.apply(&plan, &run.key("apply")).await?;
    let now = run
        .wait_for(&subject, "the whole workload converges", |o| {
            o.converged(&desired)
        })
        .await?;
    check!(
        now.routes.len() == desired.routes.len() && now.volumes.len() == desired.volumes.len(),
        "the target holds {} route(s) and {} volume(s), not the workload's {} and {}",
        now.routes.len(),
        now.volumes.len(),
        desired.routes.len(),
        desired.volumes.len()
    );
    let again = run.plan(&subject, &desired).await?;
    check!(
        again.is_noop(),
        "a converged workload still plans changes: {}",
        again.summary()
    );

    // Dropping the worker (and its volume) is planned as deletes and carried out.
    let smaller = without_worker(&desired);
    let shrink = run.plan(&subject, &smaller).await?;
    check!(
        shrink.process("worker").map(|c| c.action) == Some(PlanAction::Delete),
        "a process the workload no longer names is not planned as a delete"
    );
    check!(
        shrink.is_disruptive(),
        "stopping a process is not flagged as disruptive"
    );
    run.apply(&shrink, &run.key("apply")).await?;
    run.wait_for(&subject, "the smaller workload converges", |o| {
        o.converged(&smaller)
    })
    .await?;

    run.destroy(&subject, &run.key("destroy")).await?;
    let after = run
        .wait_for(&subject, "nothing of the workload is left", |o| {
            o.is_absent()
        })
        .await?;
    check!(after.is_absent(), "an orphan is left: {}", brief(&after));
    Ok(())
}

/// Update the image: the plan replaces the process and the new image runs.
pub(crate) async fn update_the_image(run: &Run<'_>) -> Result<(), String> {
    let subject = run.subject("image");
    let images = run.images();
    run.converge(&subject, &healthy(&images.v1)).await?;

    let next = healthy(&images.v2);
    let plan = run.plan(&subject, &next).await?;
    let line = plan
        .process("web")
        .ok_or("the plan has no line for `web`")?;
    check!(
        line.action == PlanAction::Replace,
        "a new image is planned as {:?}, not a replace",
        line.action
    );
    check!(
        plan.is_disruptive(),
        "replacing a process is not flagged as disruptive"
    );
    run.apply(&plan, &run.key("apply")).await?;
    let now = run
        .wait_for(&subject, "the new image becomes ready", |o| {
            o.converged(&next)
        })
        .await?;
    check!(
        now.process("web").and_then(|p| p.image_digest.as_deref())
            == Some(images.v2.digest.as_str()),
        "the old image still runs: {}",
        brief(&now)
    );
    run.clean_up(&subject).await;
    Ok(())
}

/// Reads a session to its end: everything written to standard output, and the exit code.
async fn drain(session: &mut ExecSession) -> (Vec<u8>, Option<i32>) {
    let mut out = Vec::new();
    let mut code = None;
    while let Some(frame) = session.next().await {
        match frame {
            ExecOutput::Stdout(bytes) => out.extend(bytes),
            ExecOutput::Stderr(_) => {}
            ExecOutput::Exit(c) => {
                code = Some(c);
                break;
            }
        }
    }
    (out, code)
}

/// Runs `command` in `web` and returns what it wrote to standard output, and its exit code.
async fn exec_output(
    run: &Run<'_>,
    subject: &Subject,
    command: &[&str],
) -> Result<(Vec<u8>, Option<i32>), String> {
    let mut session = run
        .retry("exec", || {
            run.adapter().exec(
                run.cx(),
                run.target(),
                subject,
                ExecRequest::command("web", command),
            )
        })
        .await?;
    Ok(drain(&mut session).await)
}

/// Update configuration only: the image stays, the definition changes, and the process really
/// runs with the new configuration.
pub(crate) async fn update_configuration_only(run: &Run<'_>) -> Result<(), String> {
    let subject = run.subject("config");
    let images = run.images();
    run.converge(
        &subject,
        &workload(&images.v1, 1, conformance::HEALTHY, "before"),
    )
    .await?;

    let next = workload(&images.v1, 1, conformance::HEALTHY, "after");
    let plan = run.plan(&subject, &next).await?;
    let line = plan
        .process("web")
        .ok_or("the plan has no line for `web`")?;
    check!(
        matches!(line.action, PlanAction::Replace | PlanAction::UpdateInPlace),
        "changed configuration is planned as {:?}",
        line.action
    );
    run.apply(&plan, &run.key("apply")).await?;
    let now = run
        .wait_for(&subject, "the new configuration becomes ready", |o| {
            o.converged(&next)
        })
        .await?;
    let web = now.process("web").ok_or("`web` is not observed")?;
    check!(
        web.image_digest.as_deref() == Some(images.v1.digest.as_str()),
        "a configuration change moved the image"
    );
    check!(
        web.spec_hash == next.process_hashes().remove("web"),
        "the observed definition is not the one applied"
    );
    // The hash alone could be a label: where the target has `exec`, ask the process itself.
    if run.capabilities().exec {
        let (out, code) =
            exec_output(run, &subject, &["printenv", conformance::SETTING_ENV]).await?;
        check!(
            String::from_utf8_lossy(&out).trim() == "after" && code == Some(0),
            "the process still runs with the old configuration: {:?}",
            String::from_utf8_lossy(&out)
        );
    }
    run.clean_up(&subject).await;
    Ok(())
}

/// Scale up and down: replicas change in place, without a replace or a restart.
pub(crate) async fn scale_up_and_down(run: &Run<'_>) -> Result<(), String> {
    let subject = run.subject("scale");
    let images = run.images();
    let one = workload(&images.v1, 1, conformance::HEALTHY, "a");
    let settled = run.converge(&subject, &one).await?;
    let restarts = settled.process("web").map(|p| p.restarts);

    let max = run.capabilities().max_replicas.unwrap_or(u32::MAX);
    if max < 2 {
        // A target that runs one replica at most refuses more, in the plan.
        let observed = run.observe(&subject).await?;
        let two = workload(&images.v1, 2, conformance::HEALTHY, "a");
        let refusal = run
            .refusal("planning more replicas than the target runs", || {
                run.adapter().plan(run.cx(), run.target(), &two, &observed)
            })
            .await?;
        check!(
            matches!(refusal, TargetError::Invalid(_)),
            "the target claims at most {max} replica(s) but answered {refusal:?} to a plan for 2"
        );
        run.clean_up(&subject).await;
        return Ok(());
    }

    let many = max.min(3);
    let up = workload(&images.v1, many, conformance::HEALTHY, "a");
    let plan = run.plan(&subject, &up).await?;
    let line = plan
        .process("web")
        .ok_or("the plan has no line for `web`")?;
    check!(
        line.action == PlanAction::UpdateInPlace,
        "scaling up is planned as {:?}, not in place",
        line.action
    );
    run.apply(&plan, &run.key("apply")).await?;
    let now = run
        .wait_for(&subject, "every replica becomes ready", |o| {
            o.converged(&up)
        })
        .await?;
    check!(
        now.process("web").map(|p| p.ready_replicas) == Some(many),
        "not {many} ready replicas: {}",
        brief(&now)
    );
    check!(
        now.process("web").map(|p| p.restarts) == restarts,
        "scaling up restarted the process"
    );

    let now = run.converge(&subject, &one).await?;
    check!(
        now.process("web")
            .map(|p| (p.desired_replicas, p.ready_replicas))
            == Some((1, 1)),
        "scaling down did not end at one replica: {}",
        brief(&now)
    );
    run.clean_up(&subject).await;
    Ok(())
}

/// Applies `failing` (a process whose probe never passes) and watches it until the target says
/// "not ready". No observation on the way may call it ready: a target that reports a process
/// ready before its probe passed fails here.
async fn never_ready(run: &Run<'_>, subject: &Subject, failing: &Workload) -> Result<(), String> {
    let plan = run.plan(subject, failing).await?;
    run.apply(&plan, &run.key("apply")).await?;
    let hash = failing.process_hashes().remove("web");
    for _ in 0..run.patience().attempts {
        let now = run.observe(subject).await?;
        let web = now.process("web").ok_or("`web` vanished")?;
        if web.spec_hash == hash {
            check!(
                web.ready_replicas == 0
                    && web.state != ProcessState::Running
                    && !now.converged(failing),
                "a process whose probe fails is reported ready: {}",
                brief(&now)
            );
            check!(
                web.condition("ready").is_none_or(|c| !c.status),
                "the `ready` condition holds for a process that is not ready"
            );
            if web.state == ProcessState::NotReady {
                // It stays that way: a few more observations, a pause apart.
                for _ in 0..5 {
                    tokio::time::sleep(run.patience().pause).await;
                    let later = run.observe(subject).await?;
                    let web = later.process("web").ok_or("`web` vanished")?;
                    check!(
                        web.ready_replicas == 0 && !later.converged(failing),
                        "a process whose probe fails became ready: {}",
                        brief(&later)
                    );
                }
                return Ok(());
            }
        }
        tokio::time::sleep(run.patience().pause).await;
    }
    Err("the failing probe never showed as not ready".to_owned())
}

/// A failing health check is "not ready", never "running". The control is the same workload,
/// healthy, on the same target.
pub(crate) async fn failing_health_check_is_not_ready(run: &Run<'_>) -> Result<(), String> {
    let images = run.images();
    let control = run.subject("probeok");
    run.converge(&control, &healthy(&images.v1)).await?;

    let subject = run.subject("probe");
    let failing = workload(&images.v1, 1, conformance::PROBE_FAILS, "a");
    never_ready(run, &subject, &failing).await?;
    run.clean_up(&subject).await;
    run.clean_up(&control).await;
    Ok(())
}

/// A crash loop is "degraded", with restarts counted and the last exit kept.
pub(crate) async fn crash_loop_is_degraded(run: &Run<'_>) -> Result<(), String> {
    let subject = run.subject("crash");
    let images = run.images();
    let crashing = workload(&images.v1, 1, conformance::CRASH_LOOP, "a");
    let plan = run.plan(&subject, &crashing).await?;
    run.apply(&plan, &run.key("apply")).await?;
    let now = run
        .wait_for(&subject, "the crash loop shows as degraded", |o| {
            o.process("web")
                .is_some_and(|p| p.state == ProcessState::Degraded)
        })
        .await?;
    let web = now.process("web").ok_or("`web` is not observed")?;
    check!(web.restarts >= 1, "a crash loop with no restart counted");
    check!(
        web.last_exit.as_ref().is_some_and(|e| e.code != 0),
        "a crash loop without a failing last exit: {:?}",
        web.last_exit
    );
    check!(
        web.ready_replicas == 0,
        "a crashing process has ready replicas"
    );
    check!(
        now.degraded().len() == 1,
        "the workload does not list its degraded process"
    );
    check!(
        !now.converged(&crashing),
        "a crash loop counts as converged"
    );
    run.clean_up(&subject).await;
    Ok(())
}

/// Roll back, twice over: from a release that converged, and from a rollout that never became
/// ready. While the failed rollout hangs, the previous release keeps serving.
pub(crate) async fn rollback_to_the_previous_release(run: &Run<'_>) -> Result<(), String> {
    let subject = run.subject("rollback");
    let images = run.images();
    let first = healthy(&images.v1);
    let second = healthy(&images.v2);
    run.converge(&subject, &first).await?;
    run.converge(&subject, &second).await?;
    let now = run.converge(&subject, &first).await?;
    let web = now.process("web").ok_or("`web` is not observed")?;
    check!(
        web.image_digest.as_deref() == Some(images.v1.digest.as_str()),
        "after the rollback the process runs {:?}",
        web.image_digest
    );
    check!(
        web.spec_hash == first.process_hashes().remove("web"),
        "after the rollback the definition is not the first release's"
    );

    // A release that never becomes ready: the rollout is health-gated, so the first release
    // keeps serving, and the target says so.
    let broken = workload(&images.v2, 1, conformance::PROBE_FAILS, "a");
    never_ready(run, &subject, &broken).await?;
    let stuck = run.observe(&subject).await?;
    let web = stuck.process("web").ok_or("`web` is not observed")?;
    let previous = web
        .previous
        .as_ref()
        .ok_or("a replace in progress does not report the definition it replaces")?;
    check!(
        previous.image_digest.as_deref() == Some(images.v1.digest.as_str())
            && previous.spec_hash == first.process_hashes().remove("web"),
        "the previous definition reported is not the first release's"
    );
    check!(
        previous.ready_replicas >= 1 && web.is_serving(),
        "the previous release stopped serving before the new one was ready"
    );

    // Leaving the failed rollout: the first release again, converged, nothing left of the other.
    let back = run.converge(&subject, &first).await?;
    let web = back.process("web").ok_or("`web` is not observed")?;
    check!(
        web.image_digest.as_deref() == Some(images.v1.digest.as_str()) && web.previous.is_none(),
        "leaving a failed rollout did not end at the first release: {}",
        brief(&back)
    );
    run.clean_up(&subject).await;
    Ok(())
}

async fn read_logs(
    run: &Run<'_>,
    subject: &Subject,
    query: &LogQuery,
) -> Result<Vec<LogLine>, String> {
    run.retry("logs", || async {
        run.adapter()
            .logs(run.cx(), run.target(), subject, query.clone())
            .await?
            .collect()
            .await
    })
    .await
}

/// Logs: a read is bounded by its limit, a read that resumes after a cursor continues with the
/// next line (no repeat, no gap), and `tail` starts from the end.
pub(crate) async fn logs_stream_is_bounded_and_resumes(run: &Run<'_>) -> Result<(), String> {
    let subject = run.subject("logs");
    let images = run.images();
    run.converge(&subject, &healthy(&images.v1)).await?;

    let everything = LogQuery {
        process: Some("web".into()),
        ..LogQuery::default()
    };
    // A started process has written its first lines; give a real target a moment to ship them.
    let mut all = Vec::new();
    for _ in 0..run.patience().attempts {
        all = read_logs(run, &subject, &everything).await?;
        if all.len() >= 2 {
            break;
        }
        tokio::time::sleep(run.patience().pause).await;
    }
    check!(
        all.len() >= 2,
        "a started process has {} log line(s), not two or more",
        all.len()
    );
    let mut cursors: Vec<&str> = all.iter().map(|l| l.cursor.as_str()).collect();
    cursors.sort_unstable();
    cursors.dedup();
    check!(cursors.len() == all.len(), "two log lines share a cursor");
    check!(
        all.iter().all(|l| l.process == "web"),
        "a line of another process was returned"
    );

    let first = read_logs(
        run,
        &subject,
        &LogQuery {
            limit: Some(1),
            ..everything.clone()
        },
    )
    .await?;
    check!(
        first.len() == 1,
        "a read limited to one line returned {}",
        first.len()
    );
    check!(
        first[0] == all[0],
        "a limited read does not start at the first line"
    );

    let rest = read_logs(
        run,
        &subject,
        &LogQuery {
            after: Some(first[0].cursor.clone()),
            ..everything.clone()
        },
    )
    .await?;
    check!(
        !rest.is_empty(),
        "resuming after the first line returned nothing"
    );
    check!(rest[0] == all[1], "resuming skipped or repeated a line");
    check!(
        rest.iter().all(|l| l.cursor != first[0].cursor),
        "resuming repeated the line it resumed after"
    );

    let tail = read_logs(
        run,
        &subject,
        &LogQuery {
            tail: Some(1),
            ..everything.clone()
        },
    )
    .await?;
    check!(
        tail.len() == 1 && !all[..all.len() - 1].contains(&tail[0]),
        "a tail of one line is not the last line"
    );
    run.clean_up(&subject).await;
    Ok(())
}

/// Exec: a command's output and exit code come back, and input reaches the command.
pub(crate) async fn exec_round_trip(run: &Run<'_>) -> Result<(), String> {
    let subject = run.subject("exec");
    let images = run.images();
    run.converge(&subject, &healthy(&images.v1)).await?;

    let token = format!("conformance-{}", subject.resource);
    let (out, code) = exec_output(run, &subject, &["echo", &token]).await?;
    check!(
        String::from_utf8_lossy(&out).contains(&token),
        "`echo` did not return its argument: {:?}",
        String::from_utf8_lossy(&out)
    );
    check!(code == Some(0), "`echo` ended with {code:?}");

    let mut session = run
        .retry("exec", || {
            run.adapter().exec(
                run.cx(),
                run.target(),
                &subject,
                ExecRequest::command("web", &["cat"]),
            )
        })
        .await?;
    session
        .send(ExecInput::Stdin(b"ping\n".to_vec()))
        .await
        .map_err(|e| format!("sending input: {e}"))?;
    session
        .send(ExecInput::Close)
        .await
        .map_err(|e| format!("closing input: {e}"))?;
    let (out, code) = drain(&mut session).await;
    check!(
        out == b"ping\n",
        "`cat` returned {:?}",
        String::from_utf8_lossy(&out)
    );
    check!(code == Some(0), "`cat` ended with {code:?}");

    // A process that does not run cannot be entered: a permanent refusal, not a session.
    let nowhere = run.subject("execnone");
    let refusal = run
        .refusal("exec into a workload that does not exist", || {
            run.adapter().exec(
                run.cx(),
                run.target(),
                &nowhere,
                ExecRequest::command("web", &["echo", "x"]),
            )
        })
        .await?;
    check!(
        matches!(refusal, TargetError::Invalid(_)),
        "exec into a workload that does not exist answered {refusal:?}, not `Invalid`"
    );
    run.clean_up(&subject).await;
    Ok(())
}

/// Metrics: a running process has CPU and memory measurements.
pub(crate) async fn metrics_are_present(run: &Run<'_>) -> Result<(), String> {
    let subject = run.subject("metrics");
    let images = run.images();
    run.converge(&subject, &healthy(&images.v1)).await?;

    let query = MetricsQuery {
        process: Some("web".into()),
        ..MetricsQuery::default()
    };
    let mut missing = String::new();
    for _ in 0..run.patience().attempts {
        let metrics = run
            .retry("metrics", || {
                run.adapter()
                    .metrics(run.cx(), run.target(), &subject, query.clone())
            })
            .await?;
        missing.clear();
        for name in [conformance::METRIC_CPU, conformance::METRIC_MEMORY] {
            let has = metrics
                .series
                .iter()
                .any(|s| s.name == name && s.process == "web" && !s.points.is_empty());
            if !has {
                name.clone_into(&mut missing);
            }
        }
        if missing.is_empty() {
            run.clean_up(&subject).await;
            return Ok(());
        }
        tokio::time::sleep(run.patience().pause).await;
    }
    Err(format!("a running process has no `{missing}` measurement"))
}

/// Destroy leaves nothing: an observation finds no orphan (processes, routes, volumes), another
/// workload on the same target is untouched, destroying again is a success, and a destroy key
/// that was used destroys nothing later.
pub(crate) async fn destroy_leaves_nothing(run: &Run<'_>) -> Result<(), String> {
    let images = run.images();
    let desired = whole(run, &images.v1, "a");
    let doomed = run.subject("doomed");
    let kept = run.subject("kept");
    run.converge(&doomed, &desired).await?;
    run.converge(&kept, &desired).await?;

    let key = run.key("destroy");
    run.destroy(&doomed, &key).await?;
    let after = run
        .wait_for(&doomed, "nothing of the workload is left", |o| {
            o.is_absent()
        })
        .await?;
    check!(after.is_absent(), "an orphan is left: {}", brief(&after));
    let other = run.observe(&kept).await?;
    check!(
        other.converged(&desired),
        "destroying one workload touched another: {}",
        brief(&other)
    );

    // Gone is gone: a second destroy, with the same key or a new one, is a success.
    run.destroy(&doomed, &key).await?;
    run.destroy(&doomed, &run.key("destroy")).await?;
    let refusal = run
        .refusal("exporting a destroyed workload", || {
            run.adapter().export(run.cx(), run.target(), &doomed)
        })
        .await?;
    check!(
        matches!(refusal, TargetError::Invalid(_)),
        "exporting a destroyed workload answered {refusal:?}, not `Invalid`"
    );

    // The workload is created again; a late duplicate of the first destroy must not remove it.
    run.converge(&doomed, &desired).await?;
    run.destroy(&doomed, &key).await?;
    for _ in 0..3 {
        tokio::time::sleep(run.patience().pause).await;
        let now = run.observe(&doomed).await?;
        check!(
            now.converged(&desired),
            "a destroy key used before removed a workload created since: {}",
            brief(&now)
        );
    }
    run.clean_up(&doomed).await;
    run.clean_up(&kept).await;
    Ok(())
}

/// Export: the artefacts carry the workload, and it reads back as the one applied.
pub(crate) async fn export_reimports(run: &Run<'_>) -> Result<(), String> {
    let subject = run.subject("export");
    let images = run.images();
    let desired = whole(run, &images.v1, "exported");
    run.converge(&subject, &desired).await?;

    let export = run
        .retry("export", || {
            run.adapter().export(run.cx(), run.target(), &subject)
        })
        .await?;
    check!(!export.artifacts.is_empty(), "an export without artefacts");
    for artifact in &export.artifacts {
        check!(
            !artifact.name.is_empty() && !artifact.media_type.is_empty(),
            "an artefact without a name or a media type"
        );
    }
    let back = export
        .workload()
        .ok_or("the export has no workload artefact that reads back")?;
    check!(
        back.hash() == desired.hash(),
        "the exported workload is not the one applied"
    );
    // What was exported applies again as it is: a plan against the running workload is empty.
    let plan = run.plan(&subject, &back).await?;
    check!(
        plan.is_noop(),
        "re-importing the export plans changes: {}",
        plan.summary()
    );
    run.clean_up(&subject).await;
    Ok(())
}

/// Idempotency: one key, one effect. A key the target has seen answers `replayed` and changes
/// nothing, whether it carries the same plan or another, right away or after other keys.
pub(crate) async fn apply_is_idempotent_by_key(run: &Run<'_>) -> Result<(), String> {
    let subject = run.subject("idem");
    let images = run.images();
    let first = whole(run, &images.v1, "a");
    let key = run.key("once");
    let plan = run.plan(&subject, &first).await?;
    run.apply(&plan, &key).await?;
    let settled = run
        .wait_for(&subject, "the workload converges", |o| o.converged(&first))
        .await?;
    let restarts = settled.process("web").map(|p| p.restarts);
    let writes = run.writes().await;

    let again = run.apply(&plan, &key).await?;
    check!(
        again.replayed,
        "the same key applied again was not answered as a replay"
    );

    // Another plan under the same key is still that key: nothing happens.
    let second = whole(run, &images.v2, "a");
    let other = run.plan(&subject, &second).await?;
    let replay = run.apply(&other, &key).await?;
    check!(
        replay.replayed,
        "a used key carrying another plan was applied"
    );
    for _ in 0..5 {
        let now = run.observe(&subject).await?;
        check!(
            now.converged(&first),
            "a replayed key changed what runs: {}",
            brief(&now)
        );
        check!(
            now.process("web").map(|p| p.restarts) == restarts,
            "a replayed key restarted the process"
        );
    }
    check!(
        run.writes().await == writes,
        "a replayed key changed the target"
    );

    // Control: a new key does apply the other plan.
    run.apply(&other, &run.key("twice")).await?;
    run.wait_for(&subject, "the second plan converges", |o| {
        o.converged(&second)
    })
    .await?;

    // A late duplicate of the first key, after another key was applied, must not bring the
    // first release back.
    let late = run.apply(&plan, &key).await?;
    check!(
        late.replayed,
        "an old key was applied again after a newer one"
    );
    for _ in 0..3 {
        tokio::time::sleep(run.patience().pause).await;
        let now = run.observe(&subject).await?;
        check!(
            now.converged(&second),
            "a late duplicate of an old key rolled the workload back: {}",
            brief(&now)
        );
    }
    run.clean_up(&subject).await;
    Ok(())
}

/// Unreachable means paused, not failed: calls answer `Unreachable`, the workload keeps running,
/// and the same apply succeeds once the target is back.
pub(crate) async fn unreachable_is_paused_not_failed(run: &Run<'_>) -> Result<(), String> {
    let subject = run.subject("cutoff");
    let images = run.images();
    let first = healthy(&images.v1);
    let settled = run.converge(&subject, &first).await?;
    let restarts = settled.process("web").map(|p| p.restarts);
    let next = healthy(&images.v2);
    let plan = run.plan(&subject, &next).await?;
    let key = run.key("apply");

    run.set_reachable(false).await?;
    let refused = run
        .adapter()
        .apply(run.cx(), run.target(), &plan, key.clone())
        .await;
    let observed = run
        .adapter()
        .observe(run.cx(), run.target(), &subject)
        .await;
    // Whatever the checks say, the target is connected again before the scenario ends.
    run.set_reachable(true).await?;
    check!(
        matches!(refused, Err(TargetError::Unreachable(_))),
        "an apply to a target that is cut off answered {refused:?}, not `Unreachable`"
    );
    check!(
        matches!(observed, Err(TargetError::Unreachable(_))),
        "observing a target that is cut off did not answer `Unreachable`"
    );

    let back = run.observe(&subject).await?;
    check!(
        back.converged(&first),
        "the workload did not keep running while the target was cut off: {}",
        brief(&back)
    );
    check!(
        back.process("web").map(|p| p.restarts) == restarts,
        "the workload restarted while the target was cut off"
    );

    // The apply that had to wait goes through with the same key.
    run.apply(&plan, &key).await?;
    run.wait_for(&subject, "the waiting apply converges", |o| {
        o.converged(&next)
    })
    .await?;
    run.clean_up(&subject).await;
    Ok(())
}

/// A target that does not claim `jobs_one_off` answers `Unsupported` to a run (the verbs of later
/// specs follow the same rule as the base ones: what a target cannot do, it says twice).
pub(crate) async fn runs_need_the_jobs_capability(run: &Run<'_>) -> Result<(), String> {
    if run.capabilities().jobs_one_off {
        // The target runs commands: `one_off_runs_end_with_their_exit_code` judges how.
        return Ok(());
    }
    let subject = run.subject("run");
    let answer = run
        .adapter()
        .run(
            run.cx(),
            run.target(),
            &subject,
            RunRequest::new(vec!["true".to_owned()]),
            run.key("run"),
        )
        .await;
    check!(
        matches!(answer, Err(TargetError::Unsupported(_))),
        "the capabilities do not claim `jobs`, but `run` answered {answer:?}"
    );
    Ok(())
}

/// Where `handle` stands once it ended (or the patience ran out).
async fn ended(run: &Run<'_>, subject: &Subject, handle: &RunHandle) -> Result<RunStatus, String> {
    let patience = run.patience();
    let mut last = RunStatus::default();
    for _ in 0..patience.attempts {
        last = run
            .retry("run_status", || {
                run.adapter()
                    .run_status(run.cx(), run.target(), subject, handle)
            })
            .await?;
        if last.state.ended() {
            return Ok(last);
        }
        tokio::time::sleep(patience.pause).await;
    }
    Err(format!("the run never ended: {last:?}"))
}

/// Starts `request` in `subject` with `key`, retrying what may pass.
async fn start_run(
    run: &Run<'_>,
    subject: &Subject,
    request: RunRequest,
    key: &IdempotencyKey,
) -> Result<RunHandle, String> {
    run.retry("run", || {
        run.adapter().run(
            run.cx(),
            run.target(),
            subject,
            request.clone(),
            key.clone(),
        )
    })
    .await
}

/// One-off runs (spec 040, A-H19-8 on the contract): a run of `web`'s image ends with its
/// command's exit code; a start with the same key is the same run; a request with no command is
/// refused before anything starts; a run is stopped by a cancel, and a second cancel changes
/// nothing.
pub(crate) async fn one_off_runs_end_with_their_exit_code(run: &Run<'_>) -> Result<(), String> {
    let subject = run.subject("runs");
    let images = run.images();
    run.converge(&subject, &healthy(&images.v1)).await?;

    // A run that succeeds: its exit code, and its output in the tail when the target keeps one.
    let token = format!("conformance-{}", subject.resource);
    // The harness makes a new key on each call: the repeat below reuses this one.
    let ok_key = run.key("run-ok");
    let ok = start_run(
        run,
        &subject,
        RunRequest::new(vec!["echo".into(), token.clone()]).in_process("web"),
        &ok_key,
    )
    .await?;
    let status = ended(run, &subject, &ok).await?;
    check!(
        status.state == RunState::Succeeded && status.exit_code == Some(0),
        "`echo` ended {status:?}"
    );
    if let Some(tail) = &status.tail {
        check!(tail.contains(&token), "the tail {tail:?} lacks the output");
    }
    // The same key again: the same run, not a second one.
    let again = start_run(
        run,
        &subject,
        RunRequest::new(vec!["echo".into(), token.clone()]).in_process("web"),
        &ok_key,
    )
    .await?;
    check!(
        again.run_key == ok.run_key,
        "the same key started {again:?}, not {ok:?}"
    );

    // A run that fails: its own code.
    let failing = start_run(
        run,
        &subject,
        RunRequest::new(vec!["sh".into(), "-c".into(), "exit 3".into()]).in_process("web"),
        &run.key("run-fail"),
    )
    .await?;
    let status = ended(run, &subject, &failing).await?;
    check!(
        status.state == RunState::Failed && status.exit_code == Some(3),
        "`exit 3` ended {status:?}"
    );

    // A request that cannot run is refused, permanently.
    let refusal = run
        .refusal("a run with no command", || {
            run.adapter().run(
                run.cx(),
                run.target(),
                &subject,
                RunRequest::new(Vec::new()).in_process("web"),
                run.key("run-empty"),
            )
        })
        .await?;
    check!(
        matches!(refusal, TargetError::Invalid(_)),
        "a run with no command answered {refusal:?}, not `Invalid`"
    );

    // A long run is stopped by a cancel.
    let long = start_run(
        run,
        &subject,
        RunRequest::new(vec!["sleep".into(), "600".into()]).in_process("web"),
        &run.key("run-long"),
    )
    .await?;
    for key in ["run-cancel", "run-cancel"] {
        run.retry("run_cancel", || {
            run.adapter()
                .run_cancel(run.cx(), run.target(), &subject, &long, run.key(key))
        })
        .await?;
    }
    let status = ended(run, &subject, &long).await?;
    check!(
        status.state == RunState::Canceled,
        "a canceled `sleep` ended {status:?}"
    );
    // An ended run stays as it ended.
    run.retry("run_cancel", || {
        run.adapter().run_cancel(
            run.cx(),
            run.target(),
            &subject,
            &failing,
            run.key("run-cancel-ended"),
        )
    })
    .await?;
    let status = ended(run, &subject, &failing).await?;
    check!(
        status.state == RunState::Failed,
        "a cancel changed an ended run to {status:?}"
    );

    run.clean_up(&subject).await;
    Ok(())
}

/// A workload mounting the named volume `volume_id` at `/data` and a tmpfs at `/scratch` in `web`
/// (spec 034 / H13).
fn with_volumes(image: &ImageRef, setting: &str, volume_id: &str) -> Workload {
    let mut desired = workload(image, 1, conformance::HEALTHY, setting);
    if let Some(web) = desired.processes.first_mut() {
        web.mounts = vec![
            Mount::new("data", "/data"),
            Mount::new("scratch", "/scratch"),
        ];
    }
    let mut data = WorkloadVolume::named("data", None, Some(64));
    data.volume_id = Some(volume_id.to_owned());
    desired.volumes.push(data);
    if let Ok(scratch) = serde_json::from_value(
        serde_json::json!({ "name": "scratch", "kind": "tmpfs", "size_mib": 8 }),
    ) {
        desired.volumes.push(scratch);
    }
    desired
}

/// A-H13-2: a named volume's data outlives a redeploy and a destroy of its consumer, and a new
/// consumer finds it; the consumer's tmpfs is gone after the redeploy (control). Only the volume
/// verb `delete` removes the data, and then a new consumer starts empty.
pub(crate) async fn named_volumes_outlive_their_consumers(run: &Run<'_>) -> Result<(), String> {
    let Some(volumes) = run.volumes() else {
        return Err(
            "the capabilities claim `volumes`, but the harness gives no volume adapter".to_owned(),
        );
    };
    let images = run.images();
    let first = run.subject("vol-a");
    let volume_id = format!("{}-data", first.resource);
    let marker = format!("marker {volume_id}").into_bytes();
    let v1 = with_volumes(&images.v1, "a", &volume_id);
    run.converge(&first, &v1).await?;
    for path in ["/data/marker", "/scratch/marker"] {
        run.write_file(&first, "web", path, &marker).await?;
    }
    check!(
        run.read_file(&first, "web", "/data/marker").await?.as_ref() == Some(&marker),
        "a file written to the named volume does not read back"
    );

    // A redeploy replaces the container: the volume keeps its file, the tmpfs does not.
    let v2 = with_volumes(&images.v1, "b", &volume_id);
    run.converge(&first, &v2).await?;
    check!(
        run.read_file(&first, "web", "/data/marker").await?.as_ref() == Some(&marker),
        "the named volume lost its file in a redeploy"
    );
    check!(
        run.read_file(&first, "web", "/scratch/marker")
            .await?
            .is_none(),
        "the tmpfs kept its file across a redeploy (control)"
    );

    // Destroying the consumer keeps the data; a new consumer finds it.
    run.destroy(&first, &run.key("destroy")).await?;
    let volume = VolumeRef {
        id: volume_id.clone(),
        replica: None,
        external_name: VolumeRef::engine_name(&volume_id, None),
        driver: volumes
            .capabilities(run.target())
            .drivers
            .first()
            .copied()
            .unwrap_or(VolumeDriver::Fake),
        class: None,
        node: None,
        namespace: None,
        size_gib: 1,
        access: VolumeAccess::Node,
        encrypted: false,
        key_version: 0,
    };
    let held = run
        .retry("inspect", || {
            volumes.inspect(run.cx(), run.target(), &volume)
        })
        .await
        .map_err(|e| format!("the volume is gone after its consumer was destroyed: {e}"))?;
    check!(
        held.state != VolumeState::Deleted,
        "the volume is gone after its consumer was destroyed: {held:?}"
    );
    let second = run.subject("vol-b");
    run.converge(&second, &v1).await?;
    check!(
        run.read_file(&second, "web", "/data/marker")
            .await?
            .as_ref()
            == Some(&marker),
        "a new consumer of the volume does not find its file"
    );
    run.destroy(&second, &run.key("destroy")).await?;

    // Only `delete` removes the data.
    let key = run.key("delete");
    run.retry("delete", || {
        volumes.delete(run.cx(), run.target(), &volume, key.clone())
    })
    .await?;
    let gone = run
        .refusal("inspect after delete", || {
            volumes.inspect(run.cx(), run.target(), &volume)
        })
        .await?;
    check!(
        matches!(gone, TargetError::Invalid(_)),
        "a deleted volume answers {gone:?}"
    );
    let third = run.subject("vol-c");
    run.converge(&third, &v1).await?;
    let fresh = run.read_file(&third, "web", "/data/marker").await?;
    run.clean_up(&third).await;
    check!(fresh.is_none(), "a deleted volume's file is back");
    Ok(())
}

/// Runs inside a ready replica (spec 040 decision 16, the `jobs.exec` check): a run of `web` with
/// `mode: exec` ends with its command's exit code, as one in a container of its own does; with
/// `web` scaled to none, no replica is ready, and the run fails to start (or is refused) without
/// running anything.
pub(crate) async fn runs_inside_a_ready_replica(run: &Run<'_>) -> Result<(), String> {
    let subject = run.subject("exec-runs");
    let images = run.images();
    let workload = healthy(&images.v1);
    run.converge(&subject, &workload).await?;

    let token = format!("inside-{}", subject.resource);
    let ok = start_run(
        run,
        &subject,
        RunRequest::new(vec!["echo".into(), token.clone()])
            .in_process("web")
            .in_replica(),
        &run.key("exec-ok"),
    )
    .await?;
    let status = ended(run, &subject, &ok).await?;
    check!(
        status.state == RunState::Succeeded && status.exit_code == Some(0),
        "`echo` inside a replica ended {status:?}"
    );
    if let Some(tail) = &status.tail {
        check!(tail.contains(&token), "the tail {tail:?} lacks the output");
    }
    let failing = start_run(
        run,
        &subject,
        RunRequest::new(vec!["sh".into(), "-c".into(), "exit 3".into()])
            .in_process("web")
            .in_replica(),
        &run.key("exec-fail"),
    )
    .await?;
    let status = ended(run, &subject, &failing).await?;
    check!(
        status.state == RunState::Failed && status.exit_code == Some(3),
        "`exit 3` inside a replica ended {status:?}"
    );

    // No replica ready: the run does not start, in a replica or anywhere else.
    let mut none = workload.clone();
    for p in &mut none.processes {
        p.replicas = 0;
    }
    run.converge(&subject, &none).await?;
    let refused = run
        .adapter()
        .run(
            run.cx(),
            run.target(),
            &subject,
            RunRequest::new(vec!["echo".into(), "x".into()])
                .in_process("web")
                .in_replica(),
            run.key("exec-none"),
        )
        .await;
    let outcome = match refused {
        Err(TargetError::Invalid(_)) => Ok(()),
        Err(e) => Err(format!("with no replica ready, a run answered {e:?}")),
        Ok(handle) => {
            let status = ended(run, &subject, &handle).await?;
            if status.state == RunState::Failed
                && status.reason == Some(RunReason::StartError)
                && status.exit_code.is_none()
            {
                Ok(())
            } else {
                Err(format!("with no replica ready, a run ended {status:?}"))
            }
        }
    };
    run.clean_up(&subject).await;
    outcome
}

/// Host tasks (spec 040 decision 27): a run on the server itself as a host user ends with its
/// command's exit code, as any run does; one naming no user of a host is refused before anything
/// starts. A host task needs no workload.
pub(crate) async fn host_tasks_run_on_the_server(run: &Run<'_>) -> Result<(), String> {
    let subject = run.subject("host-tasks");
    let token = format!("host-{}", subject.resource);
    let ok = start_run(
        run,
        &subject,
        RunRequest::new(vec!["echo".into(), token.clone()]).on_host("root"),
        &run.key("host-ok"),
    )
    .await?;
    let status = ended(run, &subject, &ok).await?;
    check!(
        status.state == RunState::Succeeded && status.exit_code == Some(0),
        "`echo` on the host ended {status:?}"
    );
    if let Some(tail) = &status.tail {
        check!(tail.contains(&token), "the tail {tail:?} lacks the output");
    }
    let failing = start_run(
        run,
        &subject,
        RunRequest::new(vec!["sh".into(), "-c".into(), "exit 3".into()]).on_host("backup"),
        &run.key("host-fail"),
    )
    .await?;
    let status = ended(run, &subject, &failing).await?;
    check!(
        status.state == RunState::Failed && status.exit_code == Some(3),
        "`exit 3` on the host ended {status:?}"
    );
    let refusal = run
        .refusal("a host task as no user of a host", || {
            run.adapter().run(
                run.cx(),
                run.target(),
                &subject,
                RunRequest::new(vec!["id".into()]).on_host("Root"),
                run.key("host-bad-user"),
            )
        })
        .await?;
    check!(
        matches!(refusal, TargetError::Invalid(_)),
        "a bad host user answered {refusal:?}"
    );
    Ok(())
}

/// What a skipped scenario still checks: the verb of a capability the target does not claim
/// answers `Unsupported`.
pub(crate) async fn unsupported(run: &Run<'_>, need: Need) -> Result<(), String> {
    let subject = run.subject("unsupported");
    let refused = match need {
        Need::Logs => run
            .adapter()
            .logs(run.cx(), run.target(), &subject, LogQuery::default())
            .await
            .err(),
        Need::Exec => run
            .adapter()
            .exec(
                run.cx(),
                run.target(),
                &subject,
                ExecRequest::command("web", &["true"]),
            )
            .await
            .err(),
        Need::Metrics => run
            .adapter()
            .metrics(run.cx(), run.target(), &subject, MetricsQuery::default())
            .await
            .err(),
        Need::OneOffRuns => run
            .adapter()
            .run(
                run.cx(),
                run.target(),
                &subject,
                RunRequest::new(vec!["true".to_owned()]).in_process("web"),
                run.key("unsupported-run"),
            )
            .await
            .err(),
        Need::ExecMode => run
            .adapter()
            .run(
                run.cx(),
                run.target(),
                &subject,
                RunRequest::new(vec!["true".to_owned()])
                    .in_process("web")
                    .in_replica(),
                run.key("unsupported-exec-run"),
            )
            .await
            .err(),
        Need::HostTasks => run
            .adapter()
            .run(
                run.cx(),
                run.target(),
                &subject,
                RunRequest::new(vec!["true".to_owned()]).on_host("root"),
                run.key("unsupported-host-run"),
            )
            .await
            .err(),
        // A target without volumes has no volume verbs: an adapter that gives them anyway must
        // claim none of them.
        Need::Volumes => match run.volumes() {
            None => Some(TargetError::unsupported("volumes")),
            Some(volumes) => {
                let caps = volumes.capabilities(run.target());
                check!(
                    caps.drivers.is_empty() && caps.snapshots.is_empty() && !caps.restore,
                    "the capabilities do not claim `volumes`, but the volume adapter claims {caps:?}"
                );
                Some(TargetError::unsupported("volumes"))
            }
        },
    };
    check!(
        matches!(refused, Some(TargetError::Unsupported(_))),
        "the capabilities do not claim `{}`, but the verb answered {refused:?}",
        need.key()
    );
    Ok(())
}
