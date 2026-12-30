//! The handles handed to an external adapter while a real worker is suspended.

use super::*;
use crate::{
    Flow, LEASE, OnConflict, Program, SignalSpec, Spec, StartOptions, StepCx, StepResult, Stop,
    harness::ProgramHarness,
};
use async_trait::async_trait;
use std::time::Duration;
use tokio::sync::{mpsc, oneshot};

type Call = (StepLease, oneshot::Sender<()>);
struct Publisher(mpsc::Sender<Call>);

#[async_trait]
impl Program for Publisher {
    type State = ();
    const KIND: &'static str = "tests.publisher";

    fn spec(&self) -> Spec {
        const SIGNALS: &[SignalSpec] = &[SignalSpec::new(CANCEL, "tests:write")];
        Spec {
            group: Some("resource-lifecycle"),
            signals: SIGNALS,
            ..Spec::DEFAULT
        }
    }

    async fn step(&self, cx: &mut StepCx<'_>, (): &mut ()) -> StepResult {
        let (send, receive) = oneshot::channel();
        self.0.send((cx.lease(), send)).await.expect("observer");
        receive.await.expect("release");
        if cx.label() == "start" {
            return Ok(Flow::next("publish"));
        }
        Flow::done(&())
    }
}

async fn next(calls: &mut mpsc::Receiver<Call>) -> Call {
    tokio::time::timeout(Duration::from_secs(8), calls.recv())
        .await
        .expect("step reached")
        .expect("running worker")
}

struct Parent;

#[async_trait]
impl Program for Parent {
    type State = ();
    const KIND: &'static str = "tests.parent";

    fn spec(&self) -> Spec {
        const SIGNALS: &[SignalSpec] = &[SignalSpec::new(CANCEL, "tests:write")];
        Spec {
            group: Some("resource-deploy"),
            signals: SIGNALS,
            ..Spec::DEFAULT
        }
    }

    async fn step(&self, cx: &mut StepCx<'_>, (): &mut ()) -> StepResult {
        cx.start_child::<Publisher>(Some("res_1"), &(), crate::ChildOptions::default())
            .await?;
        Ok(Flow::WaitChildren)
    }
}

#[tokio::test]
async fn the_parked_parent_and_the_active_child_must_both_allow_the_action() {
    let Some(h) = ProgramHarness::new().await.unwrap() else {
        return;
    };
    let (send, mut calls) = mpsc::channel(1);
    h.register(Parent).unwrap();
    h.register(Publisher(send)).unwrap();
    let workspace = WorkspaceId::new();
    let parent = h
        .start_with::<Parent>(
            Some("res_1"),
            &(),
            StartOptions {
                workspace: Some(workspace),
                ..StartOptions::default()
            },
        )
        .await
        .unwrap()
        .id;
    let engine = h.worker("worker");
    assert_eq!(
        engine.run_program(&parent).await.unwrap(),
        Some(Stop::Parked)
    );
    let task = tokio::spawn(async move { engine.run_due(1).await.unwrap() });
    let (child, resume) = next(&mut calls).await;
    let s = scope(&child.id, workspace);
    let p = LeaseScope {
        program: parent.as_str(),
        kind: Parent::KIND,
        group: "resource-deploy",
        ..s
    };
    assert!(!child.current(s).await.unwrap());
    assert!(child.current_child(s, p).await.unwrap());
    for wrong in [
        LeaseScope {
            program: "another",
            ..p
        },
        LeaseScope {
            kind: "tests.other",
            ..p
        },
        LeaseScope {
            label: "publish",
            ..p
        },
        LeaseScope {
            workspace: WorkspaceId::new(),
            ..p
        },
        LeaseScope {
            subject: "res_2",
            ..p
        },
        LeaseScope {
            group: "other",
            ..p
        },
    ] {
        assert!(!child.current_child(s, wrong).await.unwrap());
    }
    h.signal(&parent, CANCEL).await.unwrap();
    assert!(!child.current_child(s, p).await.unwrap());
    resume.send(()).unwrap();
    let (second, finish) = next(&mut calls).await;
    assert!(
        !second
            .current_child(
                LeaseScope {
                    label: "publish",
                    ..s
                },
                p
            )
            .await
            .unwrap()
    );
    finish.send(()).unwrap();
    assert_eq!(task.await.unwrap(), 1);
}

struct Run {
    h: ProgramHarness,
    id: ProgramId,
    workspace: WorkspaceId,
    calls: mpsc::Receiver<Call>,
}

impl Run {
    async fn new() -> Option<Self> {
        let h = ProgramHarness::new().await.unwrap()?;
        let (send, calls) = mpsc::channel(1);
        h.register(Publisher(send)).unwrap();
        let workspace = WorkspaceId::new();
        let id = h
            .start_with::<Publisher>(
                Some("res_1"),
                &(),
                StartOptions {
                    workspace: Some(workspace),
                    ..StartOptions::default()
                },
            )
            .await
            .unwrap()
            .id;
        Some(Self {
            h,
            id,
            workspace,
            calls,
        })
    }

    fn drive(&self, name: &str) -> tokio::task::JoinHandle<Stop> {
        let engine = self.h.worker(name);
        let id = self.id.clone();
        tokio::spawn(async move { engine.run_program(&id).await.unwrap().unwrap() })
    }
}

fn scope(id: &ProgramId, workspace: WorkspaceId) -> LeaseScope<'_> {
    LeaseScope {
        program: id.as_str(),
        kind: Publisher::KIND,
        label: "start",
        workspace,
        subject: "res_1",
        group: "resource-lifecycle",
    }
}

#[tokio::test]
async fn only_the_current_root_step_for_the_exact_resource_can_publish() {
    let Some(mut run) = Run::new().await else {
        return;
    };
    let task = run.drive("worker");
    let (lease, resume) = next(&mut run.calls).await;
    let s = scope(&run.id, run.workspace);
    assert!(lease.current(s).await.unwrap());
    for wrong in [
        LeaseScope {
            program: "another",
            ..s
        },
        LeaseScope {
            kind: "tests.other",
            ..s
        },
        LeaseScope {
            label: "publish",
            ..s
        },
        LeaseScope {
            workspace: WorkspaceId::new(),
            ..s
        },
        LeaseScope {
            subject: "res_2",
            ..s
        },
        LeaseScope {
            group: "other",
            ..s
        },
    ] {
        assert!(!lease.current(wrong).await.unwrap());
    }
    resume.send(()).unwrap();
    let (second, finish) = next(&mut run.calls).await;
    let publish = LeaseScope {
        label: "publish",
        ..s
    };
    assert!(!lease.current(s).await.unwrap());
    assert!(!lease.current(publish).await.unwrap());
    assert!(second.current(publish).await.unwrap());
    finish.send(()).unwrap();
    assert_eq!(task.await.unwrap(), Stop::Ended);
    assert!(!second.current(publish).await.unwrap());
}

#[tokio::test]
async fn an_expired_owner_stays_fenced_when_the_same_step_is_reclaimed() {
    let Some(mut run) = Run::new().await else {
        return;
    };
    let first = run.drive("worker");
    let (old, release) = next(&mut run.calls).await;
    let s = scope(&run.id, run.workspace);
    assert!(old.current(s).await.unwrap());
    run.h.advance(LEASE);
    assert!(!old.current(s).await.unwrap());
    run.h.advance(Duration::from_secs(1));
    let successor = run.drive("worker");
    let (new, resume) = next(&mut run.calls).await;
    assert!(!old.current(s).await.unwrap());
    assert!(new.current(s).await.unwrap());
    release.send(()).unwrap();
    assert_eq!(first.await.unwrap(), Stop::Lost);
    assert!(new.current(s).await.unwrap());
    resume.send(()).unwrap();
    let (_, finish) = next(&mut run.calls).await;
    finish.send(()).unwrap();
    assert_eq!(successor.await.unwrap(), Stop::Ended);
}

#[tokio::test]
async fn pending_cancel_or_supersede_fences_the_step_before_it_returns() {
    for cancel in [true, false] {
        let Some(mut run) = Run::new().await else {
            return;
        };
        let task = run.drive("worker");
        let (lease, resume) = next(&mut run.calls).await;
        let s = scope(&run.id, run.workspace);
        assert!(lease.current(s).await.unwrap());
        if cancel {
            run.h.signal(&run.id, CANCEL).await.unwrap();
        } else {
            let other = run
                .h
                .start_with::<Publisher>(
                    Some(s.subject),
                    &(),
                    StartOptions {
                        workspace: Some(s.workspace),
                        on_conflict: Some(OnConflict::Supersede),
                        ..StartOptions::default()
                    },
                )
                .await
                .unwrap();
            assert_eq!(other.superseded.as_ref(), Some(&run.id));
        }
        assert!(!lease.current(s).await.unwrap());
        resume.send(()).unwrap();
        assert_eq!(task.await.unwrap(), Stop::Ended);
    }
}
