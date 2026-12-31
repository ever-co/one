//! Run via scripts/test-app-stage-recovery.py. The durable fake target and
//! CLI-signed public fixture outlive each deliberately interrupted process.
use super::*;
use std::fs;
use std::io::Write as _;
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};

fn storage_error(_: std::io::Error) -> StageError {
    StageError {
        code: "fake_storage",
        what_exists: None,
        go_on: Continue::Never,
    }
}

struct Disk {
    stop: usize,
    calls: AtomicUsize,
}

impl Disk {
    fn boundary(&self) {
        if self.calls.fetch_add(1, Ordering::SeqCst) + 1 == self.stop {
            // End the test process without unwinding or running any destructor.
            std::process::exit(86);
        }
    }

    fn result(step: &Step<'_>) -> Facts {
        let target = step.release().scope().target;
        let effect = match (target, step.stage()) {
            ("edge", Stage::Migrated) => "provider-sql",
            ("node", Stage::Migrated) => "one-shot-process",
            ("cluster", Stage::Migrated) => "job",
            ("edge", Stage::Uploaded) => "version-zero-traffic",
            ("node", Stage::Uploaded) => "private-socket",
            ("cluster", Stage::Uploaded) => "internal-service",
            (_, Stage::Verified) => "health-ok-probe-ok-anonymous-denied",
            (_, Stage::Live) => "switched",
            _ => step.stage().name(),
        };
        Facts {
            key: step.key().to_owned(),
            digest: sha256(&format!("{effect}/{}", step.key())),
        }
    }
    fn contents(facts: &Facts) -> String {
        format!("{} {}", facts.key, facts.digest)
    }
}

#[async_trait]
impl StageHost for Disk {
    async fn done(&self, step: &Step<'_>) -> Result<Option<Facts>, StageError> {
        self.boundary();
        let path = Path::new(step.stage().name());
        let reply = if path.try_exists().map_err(storage_error)? {
            let facts = Self::result(step);
            assert_eq!(
                fs::read_to_string(path).map_err(storage_error)?,
                Self::contents(&facts)
            );
            Some(facts)
        } else {
            None
        };
        self.boundary();
        Ok(reply)
    }
    async fn run(&self, step: &Step<'_>) -> Result<Facts, StageError> {
        self.boundary();
        for other in Stage::ALL {
            assert_eq!(Path::new(other.name()).exists(), other < step.stage());
        }
        let facts = Self::result(step);
        // The live file is the fake target's single traffic switch. Any
        // repeated action fails even if the same key would be idempotent.
        let mut file = fs::File::create_new(step.stage().name()).map_err(storage_error)?;
        file.write_all(Self::contents(&facts).as_bytes())
            .map_err(storage_error)?;
        file.sync_all().map_err(storage_error)?;
        self.boundary();
        Ok(facts)
    }
}

#[tokio::test]
#[ignore = "scripts/test-app-stage-recovery.py controls abrupt exits in disposable directories"]
async fn driver() -> Result<()> {
    let Ok(index) = std::env::var("ONE_TEST_STAGE_STOP") else {
        return Ok(());
    };
    let target = std::env::var("ONE_TEST_STAGE_TARGET")?;
    assert!(matches!(target.as_str(), "node" | "cluster" | "edge"));
    let source = crate::Source::parse("https://github.com/acme/notes")?;
    let package = crate::verify(
        &source,
        Some("v1.0.0"),
        &fs::read("../release.json")?,
        &fs::read_to_string("../publisher.pem")?,
    )?;
    let placement = sha256(&target);
    let release = Release::new(scope(&target, &placement), &package)?;
    let host = Disk {
        stop: index.parse()?,
        calls: AtomicUsize::new(0),
    };
    for _ in Stage::ALL {
        match advance(&host, &release).await {
            Advance::Applied(_, _) => {}
            Advance::Stopped(stage, err) => anyhow::bail!("unexpected stop {stage:?} {err:?}"),
            Advance::Live(_) => {
                if !Path::new("../boundaries").exists() {
                    fs::write(
                        "../boundaries",
                        host.calls.load(Ordering::SeqCst).to_string(),
                    )?;
                }
                return Ok(());
            }
        }
    }
    anyhow::bail!("no switch")
}
