//! Single-build test executor. Only the approved static checkout, generated
//! recipe and image coordinates cross the guest boundary. In particular a
//! `BuildJob` contains credentials and must never be copied into the exchange.

use std::{fs, path::Path};

use ever_one_build_api::{
    Assignment, BuildEvent, BuildHandle, BuildJob, BuiltImage, EventPage, ExecutorError, Outcome,
    SbomSummary, Sequenced,
};
use ever_one_build_step::dockerfile;
use ever_one_image_registry_api::{Digest, Platform};
use serde::{Deserialize, Serialize};
use serde_json::Value;

#[derive(Debug, Serialize, Deserialize, Eq, PartialEq)]
struct Request {
    build: String,
    repository: String,
    tags: Vec<String>,
}

#[derive(Deserialize)]
struct Receipt {
    request: Request,
    digest: Digest,
    spdx: Value,
}

pub(super) async fn start(
    dir: &Path,
    job: &BuildJob,
    on: &Assignment,
    checkout: &Path,
) -> Result<BuildHandle, ExecutorError> {
    job.validate()?;
    assert_eq!(job.outputs.len(), 1);
    assert_eq!(job.platforms, [Platform::linux("amd64")]);
    assert!(job.secrets.is_empty());
    let request = Request {
        build: job.build_id.clone(),
        repository: job.outputs[0].repository.clone(),
        tags: job.outputs[0].tags.clone(),
    };
    let ready = dir.join("request.json");
    let bytes = serde_json::to_vec(&request).unwrap();
    if ready.is_file() {
        assert_eq!(fs::read(ready).unwrap(), bytes);
    } else {
        let chosen = dockerfile::choose(job, checkout, &dir.join("context"))
            .await
            .unwrap();
        assert_eq!(chosen.context, checkout);
        assert_eq!(chosen.dir, dir.join("context"));
        assert_eq!(chosen.filename, dockerfile::WRITTEN);
        let public = chosen.dir.join("public");
        fs::create_dir(&public).unwrap();
        for file in ["index.html", "health.json", "ever-app.css"] {
            fs::copy(checkout.join("public").join(file), public.join(file)).unwrap();
        }
        fs::write(dir.join("request.tmp"), bytes).unwrap();
        fs::rename(dir.join("request.tmp"), ready).unwrap();
        eprintln!("Sent the verified files and the actual static recipe to the guest.");
    }
    Ok(BuildHandle {
        executor: "fake".into(), // Replace only the enrolled test builder's slot.
        id: request.build,
        builder: on.builder.clone(),
    })
}

pub(super) fn events(
    dir: &Path,
    build: &BuildHandle,
    after: u64,
) -> Result<EventPage, ExecutorError> {
    let path = dir.join("receipt.json");
    if !path.is_file() {
        return Ok(EventPage {
            next: after,
            ..EventPage::default()
        });
    }
    let request: Request =
        serde_json::from_slice(&fs::read(dir.join("request.json")).unwrap()).unwrap();
    let receipt: Receipt = serde_json::from_slice(&fs::read(path).unwrap()).unwrap();
    complete(&request, &build.id, receipt, after)
}

fn complete(
    request: &Request,
    build: &str,
    receipt: Receipt,
    after: u64,
) -> Result<EventPage, ExecutorError> {
    if request.build != build || receipt.request != *request {
        return Err(ExecutorError::Failed(
            "guest receipt and build disagree".into(),
        ));
    }
    let sbom = SbomSummary::of_spdx(&receipt.spdx)
        .filter(|s| s.packages > 0)
        .ok_or_else(|| ExecutorError::Failed("missing guest inventory".into()))?;
    let image = BuiltImage {
        repository: request.repository.clone(),
        digest: receipt.digest.clone(),
        platforms: vec![Platform::linux("amd64")],
        tags: request.tags.clone(),
        sbom: Some(sbom),
    };
    let outcome = Outcome::Succeeded {
        images: vec![image],
    };
    let mut events = vec![
        Sequenced {
            seq: 1,
            event: BuildEvent::Pushed {
                repository: request.repository.clone(),
                digest: receipt.digest,
                platform: None,
            },
        },
        Sequenced {
            seq: 2,
            event: BuildEvent::Finished {
                outcome: outcome.clone(),
            },
        },
    ];
    events.retain(|entry| entry.seq > after);
    Ok(EventPage {
        events,
        next: after.max(2),
        finished: Some(outcome),
    })
}

#[test]
fn guest_receipts_are_bound_to_the_requested_build_tags_and_repository() {
    let request = || Request {
        build: "first".into(),
        repository: "test/paper".into(),
        tags: vec!["one".into()],
    };
    let receipt = || Receipt {
        request: request(),
        digest: format!("sha256:{}", "1".repeat(64)).parse().unwrap(),
        spdx: serde_json::json!({"spdxVersion":"SPDX-2.3","packages":[{"name":"paper"}]}),
    };
    let check = |receipt| complete(&request(), "first", receipt, 0);
    assert_eq!(check(receipt()).unwrap().events.len(), 2);
    assert!(
        complete(&request(), "first", receipt(), 2)
            .unwrap()
            .events
            .is_empty()
    );
    assert!(complete(&request(), "second", receipt(), 0).is_err());
    let mut wrong = receipt();
    wrong.request.repository = "test/other".into();
    assert!(check(wrong).is_err());
    let mut wrong = receipt();
    wrong.request.tags.clear();
    assert!(check(wrong).is_err());
    let mut wrong = receipt();
    wrong.spdx = Value::Null;
    assert!(check(wrong).is_err());
}
