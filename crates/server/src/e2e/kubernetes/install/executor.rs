//! Fetch exactly the job's leased archive. The optional guest executor builds
//! from those files. The prebuilt control checks every file before substitution.

use ever_one_build_api::{
    Assignment, BuildEvent, BuildExecutor, BuildExecutors, BuildHandle, BuildJob, BuilderInfo,
    Checkout, EventPage, ExecutorError, Outcome, Strategy,
};
use ever_one_build_step::source;
use ever_one_core::WorkspaceId;
use ever_one_image_registry_api::Digest;
use std::{
    fs,
    path::{Path, PathBuf},
    sync::Arc,
};

mod guest;

pub(in crate::e2e) fn attach(app: &super::App, origin: &str, root: &Path) {
    let resources = app.assembled.composition.host.resources();
    let executors = resources.get::<BuildExecutors>().unwrap();
    let inner = executors.get("fake").unwrap();
    executors.register(Arc::new(VerifiedCheckout {
        inner,
        root: root.into(),
        prefix: format!("{origin}/"),
        image: std::env::var("ONE_TEST_IMAGE")
            .ok()
            .map(|s| s.parse().unwrap()),
        guest: std::env::var_os("ONE_TEST_GUEST_BUILD").map(PathBuf::from),
    }));
}

struct VerifiedCheckout {
    inner: Arc<dyn BuildExecutor>,
    root: PathBuf,
    prefix: String,
    image: Option<Digest>,
    guest: Option<PathBuf>,
}

fn replace_image(outcome: &mut Outcome, digest: &Digest) {
    if let Outcome::Succeeded { images } = outcome {
        assert_eq!(images.len(), 1);
        images[0].digest = digest.clone();
    }
}

#[async_trait::async_trait]
impl BuildExecutor for VerifiedCheckout {
    fn kind(&self) -> &str {
        self.inner.kind()
    }

    async fn builders(&self, workspace: WorkspaceId) -> Result<Vec<BuilderInfo>, ExecutorError> {
        self.inner.builders(workspace).await
    }

    async fn start(
        &self,
        job: BuildJob,
        on: &Assignment,
        key: &str,
    ) -> Result<BuildHandle, ExecutorError> {
        assert_eq!(job.strategy, Strategy::Static);
        let Checkout::Upload { url, sha256 } = &job.checkout else {
            panic!("expected uploaded source");
        };
        assert!(url.expose().starts_with(&self.prefix));
        let archive = self.root.join("source.tar.zst");
        let checkout = self.root.join("checkout");
        source::download(url.expose(), sha256, &archive)
            .await
            .map_err(|_| ExecutorError::Invalid("failed to obtain the verified archive".into()))?;
        source::unpack(&archive, &checkout).unwrap();
        let public = checkout.join("public");
        assert_eq!(fs::read_dir(&public).unwrap().count(), 3);
        for file in ["index.html", "health.json", "ever-app.css"] {
            let bytes = fs::read(public.join(file)).unwrap();
            assert_eq!(
                bytes,
                fs::read(self.root.join("paper/public").join(file)).unwrap()
            );
            if self.image.is_some() {
                assert_eq!(
                    bytes,
                    fs::read(self.root.join("image-files").join(file)).unwrap()
                );
            }
        }
        eprintln!("Verified the signed upload through the build-step checkout.");
        if let Some(dir) = &self.guest {
            assert!(self.image.is_none());
            return guest::start(dir, &job, on, &checkout).await;
        }
        self.inner.start(job, on, key).await
    }

    async fn events(&self, build: &BuildHandle, after: u64) -> Result<EventPage, ExecutorError> {
        if let Some(dir) = &self.guest {
            return guest::events(dir, build, after);
        }
        let mut page = self.inner.events(build, after).await?;
        if let Some(image) = &self.image {
            for event in &mut page.events {
                match &mut event.event {
                    BuildEvent::Pushed { digest, .. } => *digest = image.clone(),
                    BuildEvent::Finished { outcome } => replace_image(outcome, image),
                    _ => {}
                }
            }
            if let Some(outcome) = &mut page.finished {
                replace_image(outcome, image);
            }
        }
        Ok(page)
    }

    async fn cancel(&self, build: &BuildHandle) -> Result<(), ExecutorError> {
        if self.guest.is_some() {
            return Err(ExecutorError::Unsupported(
                "cancel the disposable guest".into(),
            ));
        }
        self.inner.cancel(build).await
    }
}
