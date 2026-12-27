//! Builds' supply chain end to end (spec 032 / H11): every recorded build is signed with the
//! workspace's key and carries its SBOM in brief, and the signature verifies with the published key
//! outside One (A-H11-13); a swapped image, a signature copied beside it, or a payload rewritten to
//! name it is refused; a registry without the referrers API keeps the signature under the
//! `sha256-<hex>.sig` tag; an image without an SBOM is not recorded.

use std::time::Duration;

use axum::http::{Method, StatusCode};
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use ever_one_build_api::{ImageVerifiers, Verification, VerifyPolicy};
use ever_one_core::WorkspaceId;
use ever_one_image_registry_api::artifact::signature;
use ever_one_image_registry_api::{
    Artifact, Capabilities, Digest, ImageRegistry, Reference, RegistryGrant,
};
use ever_one_plugin_registry_fake::FakeRegistry;
use serde_json::{Value, json};

use super::App;
use super::builds::{app, drive_until, ended, resource, setup, start, tag};

const TTL: Duration = Duration::from_mins(5);

fn verifiers(app: &App) -> ImageVerifiers {
    app.assembled
        .composition
        .host
        .resources_for(ever_one_plugin_api::PluginId::new("builds"))
        .get::<ImageVerifiers>()
        .expect("the verifier slot")
}

async fn verify(app: &App, ws: WorkspaceId, image: &Reference, required: bool) -> Verification {
    verifiers(app)
        .verify(
            ws,
            image,
            &VerifyPolicy {
                require_signed: required,
            },
        )
        .await
        .expect("a verification")
}

/// The one published key of the workspace: `(kid, PEM)`.
async fn published(alice: &mut super::Client, ws: WorkspaceId) -> (String, String) {
    let (status, keys) = alice
        .call(Method::GET, &format!("/v1/registry/keys/{ws}"), None)
        .await;
    assert_eq!(status, StatusCode::OK, "{keys}");
    let keys = keys["keys"].as_array().unwrap();
    assert_eq!(keys.len(), 1, "{keys:?}");
    assert_eq!(keys[0]["algorithm"], "ecdsa-p256-sha256");
    (
        keys[0]["kid"].as_str().unwrap().to_owned(),
        keys[0]["public_key_pem"].as_str().unwrap().to_owned(),
    )
}

/// Whether one of the artifact's signatures names `digest` and verifies with `pem`, checked
/// here with nothing of the registry plugin's.
fn verifies(artifact: &Artifact, digest: &Digest, pem: &str) -> bool {
    signature::signatures(artifact)
        .iter()
        .any(|(payload, sig)| {
            signature::signed_digest(payload) == Some(digest.to_string())
                && STANDARD
                    .decode(sig)
                    .is_ok_and(|sig| ever_one_crypto::ecdsa::verify_p256(pem, payload, &sig))
        })
}

async fn pull(registry: &FakeRegistry, repository: &str) -> RegistryGrant {
    registry.pull_grant(repository, TTL).await.unwrap()
}

fn image_of(build: &Value) -> Reference {
    build["images"][""].as_str().unwrap().parse().unwrap()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn every_build_is_signed_and_a_swapped_image_is_refused() {
    let Some(app) = app().await else { return };
    let (mut alice, ws, slug, con) = setup(&app, &tag()).await;
    let web = resource(
        &app,
        &mut alice,
        &slug,
        &con,
        "web",
        json!({ "platforms": ["linux/amd64"] }),
    )
    .await;
    let (status, keys) = alice
        .call(Method::GET, &format!("/v1/registry/keys/{ws}"), None)
        .await;
    assert_eq!(status, StatusCode::OK, "{keys}");
    assert_eq!(
        keys["keys"],
        json!([]),
        "no key before the first signed build"
    );

    let (id, program) = start(&mut alice, &web).await;
    let done = drive_until(&app, &mut alice, &id, &program, ended).await;
    assert_eq!(done["status"], "succeeded", "{done}");
    let image = image_of(&done);
    let digest = image.digest().unwrap().clone();
    let repository = image.repository().to_owned();
    let signature_ref = done["signature_ref"].as_str().expect("a signature");
    assert!(
        signature_ref.starts_with(&format!("registry.builds.test/{repository}@sha256:")),
        "{signature_ref}"
    );
    // And its SBOM in brief (the fake builder's three packages).
    assert_eq!(
        done["sbom_summary"],
        json!({ "format": "spdx-json", "packages": 3,
                "licences": { "GPL-2.0-only": 1, "MIT": 1, "unknown": 1 } }),
        "{done}"
    );

    // The signature is a referrer of the image and verifies with the published key.
    let (kid, pem) = published(&mut alice, ws).await;
    let registry = ever_one_plugin_registry_fake::shared().registry("registry.builds.test");
    let grant = pull(&registry, &repository).await;
    let referrers = registry
        .referrers(&grant, &repository, &digest)
        .await
        .unwrap();
    assert_eq!(referrers.len(), 1, "{referrers:?}");
    assert_eq!(referrers[0].artifact_type, signature::ARTIFACT_TYPE);
    assert!(signature_ref.ends_with(&referrers[0].digest.to_string()));
    let sig = registry
        .fetch_artifact(&grant, &repository, &referrers[0].digest)
        .await
        .unwrap();
    assert!(verifies(&sig, &digest, &pem));
    assert_eq!(
        verify(&app, ws, &image, true).await,
        Verification::Verified { kid: kid.clone() }
    );
    // The digest is recorded as One's, with its build and signature.
    let recorded: (Option<String>, Option<String>) = sqlx::query_as(
        "SELECT build_id, signature_ref FROM p_registry.images WHERE repository = $1 AND digest = $2",
    )
    .bind(&repository)
    .bind(digest.to_string())
    .fetch_one(app.inspect())
    .await
    .unwrap();
    assert_eq!(recorded, (Some(id.clone()), Some(signature_ref.to_owned())));

    // A swapped image: nothing signed it.
    let push = registry.push_grant(&repository, TTL).await.unwrap();
    let swapped = registry
        .push(&push, &repository, "swapped", &[], &tag())
        .unwrap();
    let swapped_image = image.pinned(swapped.clone());
    let refused = verify(&app, ws, &swapped_image, true).await;
    assert!(
        matches!(&refused, Verification::Refused { reason } if reason.contains("trusted signers")),
        "{refused:?}"
    );
    assert_eq!(
        verify(&app, ws, &swapped_image, false).await,
        Verification::Unsigned
    );
    // The genuine signature copied beside it: its payload names the first digest.
    registry
        .push_artifact(
            &push,
            &repository,
            &signature::artifact(&swapped, sig.layers.clone()),
            None,
        )
        .await
        .unwrap();
    assert!(matches!(
        verify(&app, ws, &swapped_image, true).await,
        Verification::Refused { .. }
    ));
    // The payload rewritten to name the swapped image, the signature kept: it no longer verifies.
    let (_, kept) = signature::signatures(&sig)[0];
    registry
        .push_artifact(
            &push,
            &repository,
            &signature::artifact(
                &swapped,
                vec![signature::layer(
                    signature::payload(&format!("registry.builds.test/{repository}"), &swapped),
                    kept,
                )],
            ),
            None,
        )
        .await
        .unwrap();
    assert!(matches!(
        verify(&app, ws, &swapped_image, true).await,
        Verification::Refused { .. }
    ));
    // The genuine image still verifies.
    assert_eq!(
        verify(&app, ws, &image, true).await,
        Verification::Verified { kid: kid.clone() }
    );

    // A second build of the same inputs reuses the first, signature included, and signs nothing.
    let (again, program) = start(&mut alice, &web).await;
    let second = drive_until(&app, &mut alice, &again, &program, ended).await;
    assert_eq!(second["status"], "succeeded", "{second}");
    assert_eq!(second["reused_from"], id.as_str(), "{second}");
    assert_eq!(second["signature_ref"], signature_ref, "{second}");
    assert_eq!(second["sbom_summary"], done["sbom_summary"], "{second}");
    assert_eq!(
        registry
            .referrers(&grant, &repository, &digest)
            .await
            .unwrap()
            .len(),
        1
    );
    let _ = published(&mut alice, ws).await;

    // Another workspace sees none of the keys.
    let (mut mallory, _, _, _) = setup(&app, &tag()).await;
    let (status, _) = mallory
        .call(Method::GET, &format!("/v1/registry/keys/{ws}"), None)
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn without_referrers_the_signature_is_kept_under_its_tag() {
    let Some(app) = app().await else { return };
    let (mut alice, ws, slug, con) = setup(&app, &tag()).await;
    let host = format!("registry.flat-{}.test", tag());
    let registry = ever_one_plugin_registry_fake::shared().registry_with(
        &host,
        Capabilities {
            delete: true,
            referrers: false,
            token_auth: true,
            webhooks: false,
            tag_listing: true,
            scoped_grants: true,
        },
    );
    let (status, reg) = alice
        .call(
            Method::POST,
            "/v1/registry/registries",
            Some(
                json!({ "name": "Flat", "provider": "fake", "flavour": "generic",
                         "endpoint": host, "namespace": "flat", "default_push": true }),
            ),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{reg}");
    let web = resource(
        &app,
        &mut alice,
        &slug,
        &con,
        "web",
        json!({ "platforms": ["linux/amd64"] }),
    )
    .await;
    let (id, program) = start(&mut alice, &web).await;
    let done = drive_until(&app, &mut alice, &id, &program, ended).await;
    assert_eq!(done["status"], "succeeded", "{done}");
    let image = image_of(&done);
    assert_eq!(image.registry(), host);
    let digest = image.digest().unwrap().clone();
    let repository = image.repository().to_owned();

    let (kid, pem) = published(&mut alice, ws).await;
    let grant = pull(&registry, &repository).await;
    let tagged = Reference::by_tag(&host, &repository, &signature::tag(&digest)).unwrap();
    let at = registry.resolve(&grant, &tagged).await.unwrap().digest;
    assert!(
        done["signature_ref"]
            .as_str()
            .unwrap()
            .ends_with(&at.to_string()),
        "{done}"
    );
    let sig = registry
        .fetch_artifact(&grant, &repository, &at)
        .await
        .unwrap();
    assert!(verifies(&sig, &digest, &pem));
    assert_eq!(
        verify(&app, ws, &image, true).await,
        Verification::Verified { kid }
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_image_without_an_sbom_is_not_recorded() {
    let Some(app) = app().await else { return };
    let (mut alice, _, slug, con) = setup(&app, &tag()).await;
    let web = resource(
        &app,
        &mut alice,
        &slug,
        &con,
        "web",
        json!({ "platforms": ["linux/amd64"],
                "build_args": { "EVER_FAKE_NO_SBOM": "1" } }),
    )
    .await;
    let (id, program) = start(&mut alice, &web).await;
    let done = drive_until(&app, &mut alice, &id, &program, ended).await;
    assert_eq!(done["status"], "failed", "{done}");
    assert!(
        done["error"]
            .as_str()
            .unwrap()
            .starts_with("attest: the builder attached no SBOM"),
        "{done}"
    );
    assert_eq!(done["signature_ref"], Value::Null, "{done}");
}

fn push_targets(app: &App) -> ever_one_image_registry_api::PushTargets {
    app.assembled
        .composition
        .host
        .resources_for(ever_one_plugin_api::PluginId::new("builds"))
        .get::<ever_one_image_registry_api::PushTargets>()
        .expect("the push target slot")
}

/// Pushes `n` images into `repository` of `registry` (row `registry_id`), recorded as One's and
/// pushed `days` days ago, the first the newest: their digests.
async fn aged_images(
    app: &App,
    registry: &FakeRegistry,
    registry_id: &str,
    ws: WorkspaceId,
    repository: &str,
    n: usize,
    days: i32,
) -> Vec<Digest> {
    sqlx::query(
        "INSERT INTO p_registry.repositories (registry_id, name, workspace_id, resource_id)
         VALUES ($1, $2, $3, 'res_gc')",
    )
    .bind(registry_id)
    .bind(repository)
    .bind(ws.to_string())
    .execute(app.inspect())
    .await
    .unwrap();
    let grant = registry.push_grant(repository, TTL).await.unwrap();
    let mut digests = Vec::new();
    for i in 0..n {
        let digest = registry
            .push(
                &grant,
                repository,
                &format!("v{i}"),
                &[],
                &format!("{}-{i}", tag()),
            )
            .unwrap();
        sqlx::query(
            "INSERT INTO p_registry.images (registry_id, repository, digest, pushed_at)
             VALUES ($1, $2, $3, now() - make_interval(days => $4, mins => $5))",
        )
        .bind(registry_id)
        .bind(repository)
        .bind(digest.to_string())
        .bind(days)
        .bind(i32::try_from(i).unwrap())
        .execute(app.inspect())
        .await
        .unwrap();
        digests.push(digest);
    }
    digests
}

fn deletes(registry: &FakeRegistry, repository: &str) -> Vec<Digest> {
    registry
        .writes()
        .into_iter()
        .filter_map(|w| match w {
            ever_one_plugin_registry_fake::Write::Delete {
                repository: r,
                digest,
            } if r == repository => Some(digest),
            _ => None,
        })
        .collect()
}

async fn gc(app: &App, ws: WorkspaceId) {
    let outcome = app
        .jobs
        .handler("registry.gc")
        .unwrap()
        .run(json!({ "workspace": ws.to_string() }))
        .await;
    assert!(
        matches!(outcome, ever_one_plugin_api::JobOutcome::Done),
        "{outcome:?}"
    );
}

/// A-H11-12: retention keeps what a release names, the 10 newest of a repository and anything
/// younger than 7 days, deletes the rest (with its signature) where it may, and never touches a
/// registry without `allow_delete`; a deleted image is not reused.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn retention_deletes_only_what_nothing_keeps() {
    use ever_one_deploy_api::workload::Workload;
    use ever_one_resources_api::slots::{NewRelease, ReleaseSource, ReleaseTarget};

    let Some(app) = app().await else { return };
    let (mut alice, ws, slug, con) = setup(&app, &tag()).await;
    let host = format!("registry.gc-{}.test", tag());
    let pruned = ever_one_plugin_registry_fake::shared().registry(&host);
    let (status, reg) = alice
        .call(
            Method::POST,
            "/v1/registry/registries",
            Some(
                json!({ "name": "Pruned", "provider": "fake", "flavour": "generic",
                         "endpoint": host, "allow_delete": true }),
            ),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{reg}");
    let pruned_id = reg["id"].as_str().unwrap().to_owned();
    let main_id: String = sqlx::query_scalar(
        "SELECT id FROM p_registry.registries WHERE workspace_id = $1 AND name = 'Main'",
    )
    .bind(ws.to_string())
    .fetch_one(app.inspect())
    .await
    .unwrap();
    let main = ever_one_plugin_registry_fake::shared().registry("registry.builds.test");
    let lower = ws.to_string().to_lowercase();
    let old = format!("gc/{lower}/old");
    let young = format!("gc/{lower}/young");
    let theirs = format!("acme/{lower}/theirs");
    let olds = aged_images(&app, &pruned, &pruned_id, ws, &old, 12, 8).await;
    let youngs = aged_images(&app, &pruned, &pruned_id, ws, &young, 12, 2).await;
    let main_olds = aged_images(&app, &main, &main_id, ws, &theirs, 12, 8).await;
    // The eleventh is signed: its signature goes with it.
    let push = pruned.push_grant(&old, TTL).await.unwrap();
    let sig = pruned
        .push_artifact(
            &push,
            &old,
            &signature::artifact(&olds[10], Vec::new()),
            None,
        )
        .await
        .unwrap();
    sqlx::query(
        "UPDATE p_registry.images SET signature_ref = $1 WHERE repository = $2 AND digest = $3",
    )
    .bind(format!("{host}/{old}@{sig}"))
    .bind(&old)
    .bind(olds[10].to_string())
    .execute(app.inspect())
    .await
    .unwrap();
    // A release keeps the twelfth.
    let web = resource(
        &app,
        &mut alice,
        &slug,
        &con,
        "web",
        json!({ "platforms": ["linux/amd64"] }),
    )
    .await;
    let releases = app
        .assembled
        .composition
        .host
        .resources_for(ever_one_plugin_api::PluginId::new("resources"))
        .get::<ever_one_resources_api::Releases>()
        .unwrap();
    let workload: Workload = serde_json::from_value(json!({ "processes": [{ "name": "web",
        "image": { "registry": host, "repository": old, "digest": olds[11].to_string() } }] }))
    .unwrap();
    releases
        .create(NewRelease {
            target: ReleaseTarget::Resource(web.clone()),
            workload,
            config_hash: "sha256:00".into(),
            source: ReleaseSource::default(),
            reason: Some("test".into()),
            created_by: None,
        })
        .await
        .unwrap();

    gc(&app, ws).await;
    // Only the eleventh old image, with its signature first; the young, the newest ten, the
    // released one and everything in a registry without `allow_delete` stay.
    assert_eq!(deletes(&pruned, &old), [sig.clone(), olds[10].clone()]);
    assert_eq!(deletes(&pruned, &young), Vec::<Digest>::new());
    assert_eq!(deletes(&main, &theirs), Vec::<Digest>::new());
    let marked: Vec<String> = sqlx::query_scalar(
        "SELECT digest FROM p_registry.images
          WHERE registry_id = ANY($1) AND deleted_at IS NOT NULL ORDER BY digest",
    )
    .bind([pruned_id.clone(), main_id.clone()])
    .fetch_all(app.inspect())
    .await
    .unwrap();
    assert_eq!(marked, [olds[10].to_string()]);
    let targets = push_targets(&app);
    assert!(
        !targets
            .retained(ws, &[format!("{host}/{old}@{}", olds[10])])
            .await
            .unwrap()
    );
    assert!(
        targets
            .retained(
                ws,
                &[
                    format!("{host}/{old}@{}", olds[11]),
                    format!("{host}/{young}@{}", youngs[11]),
                    format!("registry.builds.test/{theirs}@{}", main_olds[11]),
                ]
            )
            .await
            .unwrap()
    );
    // A second run deletes nothing more.
    gc(&app, ws).await;
    assert_eq!(deletes(&pruned, &old).len(), 2);

    // A build whose image retention deleted is not reused.
    let (first, program) = start(&mut alice, &web).await;
    let built = drive_until(&app, &mut alice, &first, &program, ended).await;
    assert_eq!(built["status"], "succeeded", "{built}");
    sqlx::query("UPDATE p_registry.images SET deleted_at = now() WHERE build_id = $1")
        .bind(&first)
        .execute(app.inspect())
        .await
        .unwrap();
    let (second, program) = start(&mut alice, &web).await;
    let rebuilt = drive_until(&app, &mut alice, &second, &program, ended).await;
    assert_eq!(rebuilt["status"], "succeeded", "{rebuilt}");
    assert_eq!(rebuilt["reused_from"], Value::Null, "{rebuilt}");
}

/// Decision 30's mirroring: an image is copied by digest into the resource's repository of the
/// registry its builds push to, tagged `mirror-<digest>` and recorded as One's; a source not
/// pinned by digest is refused.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_mirror_copies_an_image_by_digest_into_the_resources_repository() {
    let Some(app) = app().await else { return };
    let (mut alice, ws, slug, con) = setup(&app, &tag()).await;
    let host = format!("registry.upstream-{}.test", tag());
    let upstream = ever_one_plugin_registry_fake::shared().registry(&host);
    let (status, reg) = alice
        .call(
            Method::POST,
            "/v1/registry/registries",
            Some(
                json!({ "name": "Upstream", "provider": "fake", "flavour": "generic",
                         "endpoint": host }),
            ),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{reg}");
    let grant = upstream.push_grant("vendor/db", TTL).await.unwrap();
    let digest = upstream
        .push(&grant, "vendor/db", "16", &[], &tag())
        .unwrap();
    let web = resource(
        &app,
        &mut alice,
        &slug,
        &con,
        "web",
        json!({ "platforms": ["linux/amd64"] }),
    )
    .await;
    let targets = push_targets(&app);
    let source = Reference::by_digest(&host, "vendor/db", digest.clone()).unwrap();
    let mirrored = targets.mirror(ws, &web, "web", &source).await.unwrap();
    let repository = format!("acme/{}/web", ws.to_string().to_lowercase());
    assert_eq!(
        mirrored.to_string(),
        format!("registry.builds.test/{repository}@{digest}")
    );
    let main = ever_one_plugin_registry_fake::shared().registry("registry.builds.test");
    let tagged = Reference::by_tag(
        "registry.builds.test",
        &repository,
        &format!("mirror-{}", digest.short(12)),
    )
    .unwrap();
    assert_eq!(
        main.resolve(&pull(&main, &repository).await, &tagged)
            .await
            .unwrap()
            .digest,
        digest
    );
    let recorded: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM p_registry.images i JOIN p_registry.registries r ON r.id = i.registry_id
          WHERE r.workspace_id = $1 AND r.name = 'Main' AND i.repository = $2 AND i.digest = $3",
    )
    .bind(ws.to_string())
    .bind(&repository)
    .bind(digest.to_string())
    .fetch_one(app.inspect())
    .await
    .unwrap();
    assert_eq!(recorded, 1);
    let unpinned = Reference::by_tag(&host, "vendor/db", "16").unwrap();
    assert!(targets.mirror(ws, &web, "web", &unpinned).await.is_err());
}
