//! Provider acceptance cases for the shared order and reconciliation rules.
use super::*;
use crate::private::testing::{container, document};
use ever_one_deploy_api::workload::sha256;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Mutex;

mod restart;

fn scope<'a>(target: &'a str, placement: &'a str) -> Scope<'a> {
    Scope {
        workspace: WorkspaceId::from_ulid(42_u128.into()),
        resource: "res_notes",
        environment: "env_development",
        target,
        release: "rel_test",
        placement,
    }
}

fn proof(step: &Step<'_>) -> Facts {
    Facts {
        key: step.key().to_owned(),
        digest: sha256(&format!("observed/{}", step.key())),
    }
}

#[derive(Default)]
struct Target {
    records: Mutex<BTreeMap<Stage, Facts>>,
    calls: Mutex<Vec<Stage>>,
    stop: Option<(Stage, Continue)>,
    changed: bool,
    invisible: bool,
    lost: bool,
}

impl Target {
    fn writes(&self) -> Vec<Stage> {
        self.calls
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }
}

#[async_trait]
impl StageHost for Target {
    async fn done(&self, step: &Step<'_>) -> Result<Option<Facts>, StageError> {
        if let Some((stage, go_on)) = self.stop
            && stage == step.stage()
        {
            return Err(StageError {
                code: "paused",
                what_exists: None,
                go_on,
            });
        }
        let mut found = self
            .records
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(&step.stage())
            .cloned();
        if self.changed
            && let Some(facts) = found.as_mut()
        {
            facts.digest = sha256("changed");
        }
        Ok(if self.invisible { None } else { found })
    }

    async fn run(&self, step: &Step<'_>) -> Result<Facts, StageError> {
        self.calls
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push(step.stage());
        let evidence = proof(step);
        assert!(
            self.records
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .insert(step.stage(), evidence.clone())
                .is_none()
        );
        if self.lost {
            return Err(StageError {
                code: "lost_reply",
                what_exists: None,
                go_on: Continue::Retry,
            });
        }
        Ok(evidence)
    }
}

#[tokio::test]
async fn one_stage_per_turn_and_no_repeat_after_a_lost_reply() -> Result<()> {
    let package = container(&document(8080, "/ready"))?;
    let placement = sha256("west");
    let release = Release::new(scope("node", &placement), &package)?;
    let mut host = Target {
        lost: true,
        ..Target::default()
    };
    assert!(matches!(
        advance(&host, &release).await,
        Advance::Stopped(
            Stage::Built,
            StageError {
                code: "lost_reply",
                ..
            }
        )
    ));
    host.lost = false;
    for stage in Stage::ALL.into_iter().skip(1) {
        let result = advance(&host, &release).await;
        assert_eq!(host.writes().last(), Some(&stage));
        let facts = proof(&release.step(stage));
        assert_eq!(
            result,
            if stage == Stage::Live {
                Advance::Live(facts)
            } else {
                Advance::Applied(stage, facts)
            }
        );
    }
    assert!(matches!(advance(&host, &release).await, Advance::Live(_)));
    assert_eq!(host.writes(), Stage::ALL);
    Ok(())
}

#[tokio::test]
async fn waiting_for_a_person_settings_or_proof_never_calls_the_next_stage() -> Result<()> {
    let package = container(&document(8080, "/ready"))?;
    let placement = sha256("west");
    let release = Release::new(scope("cluster", &placement), &package)?;
    for (stage, go_on) in [
        (Stage::Checked, Continue::Never),
        (Stage::Approved, Continue::Person),
        (Stage::Uploaded, Continue::Settings),
        (Stage::Verified, Continue::Retry),
        (Stage::Live, Continue::Retry),
    ] {
        let host = Target {
            stop: Some((stage, go_on)),
            ..Target::default()
        };
        let mut before = vec![];
        for prior in Stage::ALL.into_iter().take_while(|s| *s < stage) {
            assert!(matches!(advance(&host,&release).await,Advance::Applied(s,_) if s==prior));
            before.push(prior);
        }
        for _ in 0..2 {
            assert_eq!(
                advance(&host, &release).await,
                Advance::Stopped(
                    stage,
                    StageError {
                        code: "paused",
                        what_exists: None,
                        go_on
                    }
                )
            );
            assert_eq!(host.writes(), before);
        }
    }
    Ok(())
}

#[tokio::test]
async fn readback_conflict_absence_and_other_release_are_never_success() -> Result<()> {
    let package = container(&document(8080, "/ready"))?;
    let placement = sha256("west");
    let release = Release::new(scope("edge", &placement), &package)?;
    for invisible in [true, false] {
        let host = Target {
            invisible,
            changed: !invisible,
            ..Target::default()
        };
        let Advance::Stopped(Stage::Built, error) = advance(&host, &release).await else {
            anyhow::bail!("missing stop")
        };
        assert_eq!(
            error.go_on,
            if invisible {
                Continue::Retry
            } else {
                Continue::Never
            }
        );
        assert!(error.what_exists.is_some());
        assert_eq!(host.writes(), [Stage::Built]);
    }
    let host = Target::default();
    let other = container(&document(9090, "/health"))?;
    let second = Release::new(scope("edge", &placement), &other)?;
    host.records
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .insert(Stage::Built, proof(&second.step(Stage::Built)));
    assert!(matches!(
        advance(&host, &release).await,
        Advance::Stopped(
            Stage::Built,
            StageError {
                code: "stage_evidence_mismatch",
                ..
            }
        )
    ));
    assert!(host.writes().is_empty());
    Ok(())
}

#[test]
fn operation_keys_survive_reconstruction_but_never_cross_scopes() -> Result<()> {
    let package = container(&document(8080, "/ready"))?;
    let placement = sha256("west");
    let initial = scope("node", &placement);
    let mut all = BTreeSet::new();
    for scope in [
        initial,
        Scope {
            workspace: WorkspaceId::new(),
            ..initial
        },
        Scope {
            resource: "res_other",
            ..initial
        },
        Scope {
            environment: "env_other",
            ..initial
        },
        Scope {
            target: "cluster",
            ..initial
        },
        Scope {
            release: "rel_other",
            ..initial
        },
        Scope {
            placement: &sha256("east"),
            ..initial
        },
    ] {
        let release = Release::new(scope, &package)?;
        let replay = Release::new(scope, &package)?;
        for stage in Stage::ALL {
            assert_eq!(serde_json::to_value(stage)?, stage.name());
            let step = release.step(stage);
            assert_eq!(step.key(), replay.step(stage).key());
            assert!(all.insert(step.key().to_owned()));
        }
    }
    assert!(
        Release::new(
            Scope {
                placement: "",
                ..initial
            },
            &package
        )
        .is_err()
    );
    Ok(())
}
