//! The job the unit tests start from.

use std::collections::BTreeMap;

use ever_one_build_api::{
    Attest, BuildJob, CacheSpec, Checkout, GitAuth, ImageOutput, Limits, SecretsMode, Strategy,
    Trust,
};
use ever_one_core::WorkspaceId;
use ever_one_image_registry_api::{GrantSecret, Platform, RegistryGrant, RepoScope};
use time::{Duration, OffsetDateTime};

/// A two-platform Dockerfile build of `acme/shop/web` with a registry cache.
pub(crate) fn job() -> BuildJob {
    BuildJob {
        build_id: "bld_01JC0000000000000000000001".into(),
        workspace: WorkspaceId::new(),
        strategy: Strategy::Dockerfile,
        checkout: Checkout::Git {
            url: "https://git.example.com/acme/shop.git".into(),
            commit: "0123456789abcdef0123456789abcdef01234567".into(),
            depth: Some(1),
            submodules: false,
            lfs: false,
            auth: GitAuth::None,
        },
        root_dir: "apps/web".into(),
        context: "apps/web".into(),
        dockerfile: Some("apps/web/Dockerfile".into()),
        dockerfile_inline: None,
        detect: None,
        buildpacks: None,
        target: None,
        args: BTreeMap::new(),
        secrets: BTreeMap::new(),
        secrets_mode: SecretsMode::Mount,
        platforms: vec![Platform::linux("amd64"), Platform::linux("arm64")],
        cache: CacheSpec {
            import: vec!["registry.example.com/acme/shop/web/cache:ref-main".into()],
            export: Some("registry.example.com/acme/shop/web/cache:ref-main".into()),
        },
        outputs: vec![ImageOutput {
            repository: "acme/shop/web".into(),
            tags: vec!["sha-0123456789ab".into(), "bld-01j".into()],
            grant: RegistryGrant {
                registry: "registry.example.com".into(),
                username: "bld".into(),
                secret: GrantSecret::Token("push-secret".into()),
                scopes: vec![
                    RepoScope::push("acme/shop/web"),
                    RepoScope::push("acme/shop/web/cache"),
                ],
                expires_at: OffsetDateTime::now_utc() + Duration::minutes(5),
            },
        }],
        local: None,
        attest: Attest::default(),
        limits: Limits::default(),
        trust: Trust::Trusted,
        no_cache: false,
        debug: false,
        registry_cas: std::collections::BTreeMap::new(),
    }
}

/// The job the tests start from is one every builder takes (its cache within its grant), so what
/// they prove about the arguments holds for a job that runs. With a grant that opened no cache,
/// every builder would refuse it.
#[test]
fn the_test_job_validates() {
    assert_eq!(job().validate(), Ok(()));
}
