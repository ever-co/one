#![allow(clippy::unwrap_used, reason = "Assertions over local fixtures")]

mod deploy;
mod fixture;
mod invocation;
mod ledger;

use ever_one_edge_cloud_api::{EdgeUse, Operation, Phase, ProviderError as Error};
use time::OffsetDateTime;

use fixture::{Case, Fixture, VERSION, package, parts, plan};

#[tokio::test]
async fn signed_static_and_worker_releases_are_bound_to_the_approved_attachment() {
    use ever_one_app_release::{Source, seal, verify};
    use ever_one_crypto::ecdsa;
    let url = "https://github.com/acme/paper";
    let source = Source::parse(url).unwrap();
    let (key, pem) = ecdsa::generate_p256().unwrap();
    for worker in [false, true] {
        let w = package(
            worker,
            if worker {
                b"export default {}"
            } else {
                b"ready"
            },
        );
        let mut bytes = seal(&w, url, "v1.0.0", None, &key).unwrap();
        let release = verify(&source, Some("v1.0.0"), &bytes, &pem).unwrap();
        let mut p = plan(&w);
        p.release = release.envelope_digest().to_owned();
        p.publisher = release.publisher_digest().to_owned();
        let f = Fixture::new(&p, Case::Ok).await;

        bytes.push(b'\n');
        let changed = verify(&source, None, &bytes, &pem).unwrap();
        assert!(changed.edge_package(&p).is_err());
        for case in 0..3 {
            let mut other = p.clone();
            let field = match case {
                0 => &mut other.publisher,
                1 => &mut other.package,
                _ => &mut other.document,
            };
            *field = other.rollback.clone();
            assert!(release.edge_package(&other).is_err());
        }
        assert_eq!(f.world.log.lock().unwrap().borrowed, 0);
        let package = release.edge_package(&p).unwrap();
        let session = f.session(&p, EdgeUse::Write("run")).await.unwrap();
        let uploaded = session.code_upload(package).await.unwrap();
        assert_eq!(uploaded.version, VERSION);
        let log = f.world.log.lock().unwrap();
        assert_eq!(log.posts.len(), if worker { 1 } else { 4 });
        assert!(log.posts.last().unwrap().1.contains(&p.hash().unwrap()));
    }
}

#[tokio::test]
async fn disconnected_accounts_and_incomplete_rollback_plans_never_contact_the_provider() {
    let w = package(false, b"ready");
    let mut p = plan(&w);
    let f = Fixture::new(&p, Case::Off).await;
    assert_eq!(f.upload(&p, &w).await, Err(Error::Unavailable));
    p.rollback.clear();
    assert!(matches!(f.upload(&p, &w).await, Err(Error::Refused(_))));
    let log = f.world.log.lock().unwrap();
    assert_eq!((log.borrowed, log.reads, log.posts.len()), (0, 0, 0));
}

#[tokio::test]
async fn read_only_preflight_and_missing_permissions_cannot_write() {
    let w = package(false, b"ready");
    let p = plan(&w);
    let f = Fixture::new(&p, Case::Ok).await;
    f.session(&p, EdgeUse::Read)
        .await
        .unwrap()
        .preflight(parts(&w))
        .await
        .unwrap();
    let session = f.session(&p, EdgeUse::Read).await.unwrap();
    assert!(matches!(
        session.code_upload(parts(&w)).await,
        Err(Error::Refused(_))
    ));
    assert!(f.session(&p, EdgeUse::Write("unknown")).await.is_err());
    let log = f.world.log.lock().unwrap();
    assert_eq!((log.borrowed, log.reads, log.posts.len()), (2, 6, 0));
}

#[tokio::test]
async fn static_assets_use_each_requested_bucket_and_the_completion_token() {
    let w = package(false, b"ready");
    let p = plan(&w);
    let f = Fixture::new(&p, Case::Ok).await;
    assert_eq!(f.upload(&p, &w).await.unwrap(), VERSION);
    let log = f.world.log.lock().unwrap();
    assert_eq!(log.borrowed, 1);
    assert_eq!(log.posts.len(), 4);
    assert!(log.posts[1].1.contains("cmVhZHk="));
    assert!(log.posts[1].1.contains("text/html"));
    assert!(log.posts[2].1.contains("text/css"));
    let (path, body) = &log.posts[3];
    assert_eq!(path, "scripts/paper/versions");
    assert!(body.contains("fixture-complete"));
    assert!(!body.contains("fixture-upload"));
    assert!(body.contains("404-page"));
    assert!(!body.contains("main_module"));
    assert!(body.contains(&p.hash().unwrap()));
    assert_eq!(log.phases.last(), Some(&Phase::Verified(VERSION.into())));
    assert_eq!(
        log.phases
            .iter()
            .filter(|phase| matches!(phase, Phase::After(_)))
            .count(),
        4
    );
}

#[tokio::test]
async fn an_existing_asset_set_skips_the_bucket_uploads() {
    let w = package(false, b"ready");
    let p = plan(&w);
    let f = Fixture::new(&p, Case::Cached).await;
    f.upload(&p, &w).await.unwrap();
    assert_eq!(f.world.log.lock().unwrap().posts.len(), 2);
}

#[tokio::test]
async fn a_worker_upload_uses_the_built_entry_and_keeps_all_traffic_on_the_old_version() {
    let w = package(
        true,
        b"export default { fetch() { return new Response('hello') } }",
    );
    let p = plan(&w);
    let f = Fixture::new(&p, Case::Ok).await;
    assert_eq!(f.upload(&p, &w).await.unwrap(), VERSION);
    let log = f.world.log.lock().unwrap();
    assert_eq!(log.posts.len(), 1);
    let (path, body) = &log.posts[0];
    assert_eq!(path, "scripts/paper/versions");
    for expected in [
        "application/javascript+module",
        "export default",
        "nodejs_compat",
        "2025-04-01",
        "\"main_module\":\"index.js\"",
    ] {
        assert!(body.contains(expected), "{expected}");
    }
    assert_eq!(log.reads, 13);
}

#[tokio::test]
async fn a_worker_can_bind_only_its_own_assets() {
    let w = fixture::build(true, true, b"export default {}");
    let p = plan(&w);
    let f = Fixture::new(&p, Case::WithAssets).await;
    assert_eq!(f.upload(&p, &w).await.unwrap(), VERSION);
    let log = f.world.log.lock().unwrap();
    let (path, body) = &log.posts[3];
    assert_eq!(path, "scripts/paper/versions");
    assert!(body.contains("ASSETS"));
    assert!(body.contains("single-page-application"));
    assert!(!body.contains("nodejs_compat"));
}

#[tokio::test]
async fn stale_or_unproven_deployments_make_no_writes() {
    let w = package(false, b"hello");
    let p = plan(&w);
    for case in [
        Case::Public,
        Case::Preview,
        Case::UnknownVisibility,
        Case::Domain,
        Case::NoBinding,
        Case::LiveSecret,
        Case::Stale,
        Case::WrongAccount,
        Case::ShortLease,
        Case::Expired,
        Case::Missing,
    ] {
        let f = Fixture::new(&p, case).await;
        assert!(f.upload(&p, &w).await.is_err());
        assert!(f.world.log.lock().unwrap().posts.is_empty());
    }
}

#[tokio::test]
async fn changing_any_approved_input_requires_fresh_approval_before_lending() {
    let w = package(false, b"hello");
    let mut p = plan(&w);
    let f = Fixture::new(&p, Case::Ok).await;
    p.ledger += 1;
    assert!(f.upload(&p, &w).await.is_err());
    p.ledger -= 1;
    p.report = p.package.clone();
    assert!(f.upload(&p, &w).await.is_err());
    assert_eq!(f.world.log.lock().unwrap().borrowed, 0);
}

#[tokio::test]
async fn unsafe_or_changed_packages_never_reach_the_cloud() {
    for case in 0..5 {
        let mut w = package(
            true,
            if case == 0 {
                b"@@EVER:EXAMPLE@@"
            } else {
                b"export default {}"
            },
        );
        let mut p = plan(&w);
        match case {
            1 => w.blobs.values_mut().next().unwrap().push(0),
            2 => p.script = "../not-an-app".into(),
            3 => p.max_code_bytes = 1,
            4 => w.manifest.push(0),
            _ => {}
        }
        let f = Fixture::new(&p, Case::Ok).await;
        assert!(f.upload(&p, &w).await.is_err());
        let log = f.world.log.lock().unwrap();
        assert_eq!((log.reads, log.posts.len()), (0, 0));
    }
}

#[tokio::test]
async fn invalid_asset_replies_and_lost_leases_stop_before_a_version() {
    let w = package(false, b"ready");
    let p = plan(&w);
    for (case, expected) in [
        (Case::BadHashes, 1),
        (Case::LostLease, 1),
        (Case::BadBatch, 3),
    ] {
        let f = Fixture::new(&p, case).await;
        assert!(f.upload(&p, &w).await.is_err());
        assert_eq!(f.world.log.lock().unwrap().posts.len(), expected);
    }
}

#[tokio::test]
async fn lost_reply_or_a_changed_private_path_cannot_finish_or_repeat_an_upload() {
    let w = package(true, b"export default {}");
    let p = plan(&w);
    for case in [Case::LostReply, Case::UnexpectedBinding, Case::PublicAfter] {
        let f = Fixture::new(&p, case).await;
        assert!(f.upload(&p, &w).await.is_err());
        assert!(f.upload(&p, &w).await.is_err());
        let log = f.world.log.lock().unwrap();
        assert_eq!(log.posts.len(), 1);
        assert!(log.phases.contains(&Phase::After(Operation::Version)));
        assert!(!log.phases.iter().any(|p| matches!(p, Phase::Verified(_))));
    }
}

#[tokio::test]
async fn errors_redact_provider_text_refuse_redirects_and_block_the_whole_account() {
    let w = package(false, b"ready");
    let p = plan(&w);
    for case in [
        Case::Denied,
        Case::Redirect,
        Case::InvalidResponse,
        Case::Unavailable,
        Case::RateLimit,
    ] {
        let f = Fixture::new(&p, case).await;
        let start = OffsetDateTime::now_utc().unix_timestamp();
        let err = f.upload(&p, &w).await.unwrap_err();
        assert!(!format!("{err:?}").contains("fixture-account"));
        let log = f.world.log.lock().unwrap();
        assert_eq!((log.reads, log.posts.len()), (1, 0));
        if case == Case::RateLimit {
            assert!(log.blocked >= start + 73);
            assert_eq!(err, Error::RateLimited(log.blocked));
        }
    }
}
