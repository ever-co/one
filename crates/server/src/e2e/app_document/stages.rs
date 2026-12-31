//! Exercise the deployment slot and the App document plugin's own role on
//! the assembled server. Only the external target is a test double.
use super::{WorkspaceId, app};
use async_trait::async_trait;
use ever_one_app_release::{
    Source,
    private::testing::{document, signed_container},
    stages::{
        Advance, Continue, Facts, Release, Scope, Stage, StageError, StageHost, Step,
        advance_recorded,
    },
    verify,
};
use ever_one_crypto::ecdsa::generate_p256;
use ever_one_deploy_api::{
    pipeline::stages::{AppStages, Operation},
    workload::sha256,
};
use ever_one_plugin_api::PluginId;
use std::collections::BTreeMap;
use std::sync::Mutex;

#[derive(Default)]
struct Target {
    facts: Mutex<BTreeMap<Stage, Facts>>,
    calls: Mutex<Vec<Stage>>,
    settings: bool,
}

#[async_trait]
impl StageHost for Target {
    async fn done(&self, step: &Step<'_>) -> Result<Option<Facts>, StageError> {
        if step.stage() == Stage::Uploaded && !self.settings {
            return Err(StageError {
                code: "waits_for_settings",
                what_exists: None,
                go_on: Continue::Settings,
            });
        }
        Ok(self.facts.lock().unwrap().get(&step.stage()).cloned())
    }

    async fn run(&self, step: &Step<'_>) -> Result<Facts, StageError> {
        let facts = Facts {
            key: step.key().into(),
            digest: sha256(step.key()),
        };
        self.calls.lock().unwrap().push(step.stage());
        assert!(
            self.facts
                .lock()
                .unwrap()
                .insert(step.stage(), facts.clone())
                .is_none()
        );
        Ok(facts)
    }
}

fn id(prefix: &str) -> String {
    format!("{prefix}_{}", ever_one_core::ordered_ulid())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ack_loss_recovery_rechecks_receipts_and_prior_authority() {
    let Some(app) = app().await else { return };
    let slot = |plugin| {
        app.assembled
            .composition
            .host
            .resources_for(PluginId::new(plugin))
            .get::<AppStages>()
            .unwrap()
    };
    assert!(slot("resources").journal().is_err());
    let journal = slot("deployments").journal().unwrap();
    let mut target = Target::default();
    let ws = WorkspaceId::new();
    let placement = sha256("placement");
    let scope = Scope {
        workspace: ws,
        resource: &id("res"),
        environment: &id("env"),
        release: &id("rel"),
        target: "tgt_test",
        placement: &placement,
    };
    let deployment = format!(
        "dpl_{}",
        ever_one_core::ordered_ulid().to_string().to_lowercase()
    );
    let (key, pem) = generate_p256().unwrap();
    let bytes = signed_container(&document(8080, "/ready"), &key).unwrap();
    let repo = Source::parse("https://github.com/acme/notes").unwrap();
    let open = || verify(&repo, None, &bytes, &pem).unwrap();
    let package = open();
    let release = Release::new(scope, &package).unwrap();

    // An interruption after the target accepted the write but before the
    // transaction could record it. No successful receipt to rely on.
    let simulated = Interrupted {
        real: journal.as_ref(),
    };
    assert!(matches!(
        advance_recorded(&target, &release, &deployment, &simulated).await,
        Advance::Stopped(
            Stage::Built,
            StageError {
                code: "stage_journal_failed",
                ..
            }
        )
    ));
    for stage in Stage::ALL.into_iter().skip(1).take(5) {
        let fresh = open();
        let same = Release::new(scope, &fresh).unwrap();
        assert!(
            matches!(advance_recorded(&target,&same,&deployment,journal.as_ref()).await,
           Advance::Applied(seen,_) if seen==stage)
        );
    }
    assert!(matches!(
        advance_recorded(&target, &release, &deployment, journal.as_ref()).await,
        Advance::Stopped(
            Stage::Uploaded,
            StageError {
                go_on: Continue::Settings,
                ..
            }
        )
    ));
    let waiting:(String,String)=sqlx::query_as(
        "SELECT state,detail->>'code' FROM p_app_document.stages WHERE deployment_id=$1 AND stage='uploaded'")
        .bind(&deployment).fetch_one(app.inspect()).await.unwrap();
    assert_eq!(waiting, ("waiting".into(), "waits_for_settings".into()));
    assert_eq!(target.calls.lock().unwrap().len(), 6);

    target.settings = true;
    for other in [
        Scope {
            workspace: WorkspaceId::new(),
            ..scope
        },
        Scope {
            target: "tgt_elsewhere",
            ..scope
        },
    ] {
        let changed = Release::new(other, &package).unwrap();
        assert!(matches!(
            advance_recorded(&target, &changed, &deployment, journal.as_ref()).await,
            Advance::Stopped(Stage::Built, _)
        ));
    }
    assert!(matches!(
        advance_recorded(&target, &release, &id("dpl"), journal.as_ref()).await,
        Advance::Stopped(Stage::Built, _)
    ));
    for stage in [Stage::Uploaded, Stage::Verified] {
        assert!(
            matches!(advance_recorded(&target,&release,&deployment,journal.as_ref()).await,Advance::Applied(s,_) if s==stage)
        );
    }
    for _ in 0..2 {
        assert!(matches!(
            advance_recorded(&target, &release, &deployment, journal.as_ref()).await,
            Advance::Live(_)
        ));
    }
    assert_eq!(target.calls.lock().unwrap().as_slice(), Stage::ALL);
    let count:i64=sqlx::query_scalar("SELECT count(*) FROM p_app_document.stages WHERE deployment_id=$1 AND state='done' AND observed IS NOT NULL AND ended_at IS NOT NULL")
        .bind(&deployment).fetch_one(app.inspect()).await.unwrap();
    assert_eq!(count, 9);
    target.facts.lock().unwrap().remove(&Stage::Approved);
    assert!(matches!(
        advance_recorded(&target, &release, &deployment, journal.as_ref()).await,
        Advance::Stopped(
            Stage::Approved,
            StageError {
                code: "stage_observation_changed",
                go_on: Continue::Never,
                ..
            }
        )
    ));
    assert_eq!(target.calls.lock().unwrap().as_slice(), Stage::ALL);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stale_attempts_cannot_replace_the_latest_observation() {
    let Some(app) = app().await else { return };
    let journal = app
        .assembled
        .composition
        .host
        .resources_for(PluginId::new("deployments"))
        .get::<AppStages>()
        .unwrap()
        .journal()
        .unwrap();
    let op = Operation {
        workspace: WorkspaceId::new(),
        environment: &id("env"),
        release: &id("rel"),
        resource: &id("res"),
        deployment: &id("dpl"),
        identity: &sha256("release"),
        stage: Stage::Built,
        key: &sha256("build"),
    };
    let next = Operation {
        stage: Stage::Checked,
        key: &sha256("check"),
        ..op
    };
    let one = Facts {
        key: op.key.to_string(),
        digest: sha256("one"),
    };
    let two = Facts {
        key: op.key.to_string(),
        digest: sha256("two"),
    };
    assert!(journal.begin(&next).await.is_err());
    let first = journal.begin(&op).await.unwrap();
    let second = journal.begin(&op).await.unwrap();
    assert!(second.generation > first.generation);
    assert!(journal.finish(&op, &first, Ok(&one)).await.is_err());
    assert!(journal.finish(&next, &second, Ok(&one)).await.is_err());
    let raw = StageError {
        code: "provider body",
        what_exists: None,
        go_on: Continue::Retry,
    };
    assert!(journal.finish(&op, &second, Err(&raw)).await.is_err());
    journal.finish(&op, &second, Ok(&two)).await.unwrap();
    assert!(journal.finish(&op, &second, Ok(&one)).await.is_err());
    let check = journal.begin(&op).await.unwrap();
    assert_eq!(check.observed.as_deref(), Some(two.digest.as_str()));
    assert!(journal.finish(&op, &check, Ok(&one)).await.is_err());
    journal.finish(&op, &check, Ok(&two)).await.unwrap();
    let check = journal.begin(&next).await.unwrap();
    let terminal = StageError {
        code: "invalid_package",
        what_exists: None,
        go_on: Continue::Never,
    };
    journal.finish(&next, &check, Err(&terminal)).await.unwrap();
    assert!(journal.begin(&next).await.is_err());
}

use ever_one_core::OneError;
use ever_one_deploy_api::pipeline::stages::{Attempt, StageJournal};

struct Interrupted<'a> {
    real: &'a dyn StageJournal,
}

#[async_trait]
impl StageJournal for Interrupted<'_> {
    async fn begin(&self, op: &Operation<'_>) -> Result<Attempt, OneError> {
        self.real.begin(op).await
    }
    async fn finish(
        &self,
        _: &Operation<'_>,
        _: &Attempt,
        _: Result<&Facts, &StageError>,
    ) -> Result<(), OneError> {
        Err(OneError::internal("interruption before acknowledgement"))
    }
}
