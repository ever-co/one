//! Rollback retention after more than one full window of staged releases.

use ever_one_resources_api::slots::{
    KeepScope, NewRelease, ReleaseSource, ReleaseTarget, SpecRelease,
};

use super::{Method, StatusCode, app, create_app, json, owner, run_job};

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn retention_keeps_live_apps_and_their_packages_after_failed_stages() {
    let Some(app) = app().await else { return };
    let tag = ulid::Ulid::new().to_string().to_lowercase()[20..].to_owned();
    let (mut alice, _) = owner(&app, &tag).await;
    let slug = create_app(&mut alice, &tag).await;
    let (status, web) = alice
        .call(
            Method::POST,
            "/v1/resources",
            Some(json!({
                "project": slug, "environment": "development", "kind": "app", "name": "web",
                "spec": {"image": "ghcr.io/acme/shop:1.4"}
            })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{web}");
    let web = web["id"].as_str().unwrap().to_owned();
    let releases = app
        .assembled
        .composition
        .host
        .resources_for(ever_one_plugin_api::PluginId::new("resources"))
        .get::<ever_one_resources_api::Releases>()
        .unwrap();

    let digest = |i: usize| format!("sha256:{i:064x}");
    let package = |i: usize| format!("ghcr.io/acme/shop-app@{}", digest(i + 1000));
    let cut = |i: usize, pin: String| NewRelease {
        target: ReleaseTarget::Resource(web.clone()),
        workload: serde_json::from_value(json!({"processes": [{"name": "web",
            "image": {"registry": "ghcr.io", "repository": "acme/shop", "digest": digest(i)}
        }]}))
        .unwrap(),
        config_hash: digest(i),
        source: ReleaseSource {
            package: Some(pin),
            deployment_id: Some(format!("deploy-{i}")),
            ..ReleaseSource::default()
        },
        reason: None,
        created_by: None,
    };
    for bad in [
        "ghcr.io/acme/shop-app:latest",
        "host/../app",
        "https://ghcr.io/acme/app",
        "user:pass@ghcr.io/acme/app",
        "host:0/repo",
        "host/",
    ] {
        assert!(
            releases
                .create(cut(0, format!("{bad}@{}", digest(1))))
                .await
                .is_err()
        );
    }
    let mut ids = Vec::new();
    for i in 0..65 {
        let id = releases.create(cut(i, package(i))).await.unwrap().id;
        if i < 12 {
            releases.set_current(&id).await.unwrap();
            releases.set_current(&id).await.unwrap();
        }
        ids.push(id);
        if i == 11 {
            // Moving back refreshes two older releases in the ten distinct live slots.
            releases.set_current(&ids[2]).await.unwrap();
            releases.set_current(&ids[0]).await.unwrap();
        }
    }

    let replay = |pin: Option<String>| SpecRelease {
        resource_id: web.clone(),
        deployment_id: Some("deploy-0".into()),
        source: ReleaseSource {
            package: pin,
            deployment_id: Some("deploy-0".into()),
            ..ReleaseSource::default()
        },
        ..SpecRelease::default()
    };
    assert_eq!(
        releases
            .create_from_spec(replay(Some(package(0))))
            .await
            .unwrap()
            .id,
        ids[0]
    );
    assert!(
        releases
            .create_from_spec(replay(Some(package(1))))
            .await
            .is_err()
    );
    assert!(releases.create_from_spec(replay(None)).await.is_err());
    let workspace: String =
        sqlx::query_scalar("SELECT workspace_id FROM p_resources.resources WHERE id=$1")
            .bind(&web)
            .fetch_one(app.inspect())
            .await
            .unwrap();
    let retained = |i: usize| matches!(i, 0 | 2 | 4..=11 | 15..=64);
    let expected: Vec<_> = (0..65)
        .rev()
        .filter(|&i| retained(i))
        .map(|i| ids[i].as_str())
        .collect();
    for prune in [false, true] {
        if prune {
            run_job(&app, "resources.releases_prune").await;
            assert!(releases.set_current(&ids[3]).await.is_err());
        }
        let refs = releases
            .keep_set(KeepScope::Resource(web.clone()))
            .await
            .unwrap();
        assert_eq!(refs.len(), 120);
        let workspace_refs = releases
            .keep_set(KeepScope::Workspace(workspace.parse().unwrap()))
            .await
            .unwrap();
        assert_eq!(refs, workspace_refs);
        for i in 0..65 {
            assert_eq!(refs.contains(&package(i)), retained(i));
            assert_eq!(
                refs.contains(&format!("ghcr.io/acme/shop@{}", digest(i))),
                retained(i)
            );
        }
        let (status, list) = alice
            .call(Method::GET, &format!("/v1/resources/{web}/releases"), None)
            .await;
        assert_eq!(status, StatusCode::OK, "{list}");
        let got: Vec<_> = list
            .as_array()
            .unwrap()
            .iter()
            .map(|r| r["id"].as_str().unwrap())
            .collect();
        assert_eq!(got, expected);
    }
    let count: i64 =
        sqlx::query_scalar("SELECT count(*) FROM p_resources.releases WHERE resource_id=$1")
            .bind(&web)
            .fetch_one(app.inspect())
            .await
            .unwrap();
    assert_eq!(count, 60);
    releases.set_current(&ids[2]).await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ordinary_operations_cannot_replay_or_recompile_a_private_bundle() {
    use ever_one_resources_api::slots::{PrivateActivation, PrivateAppBundle};
    let Some(app) = app().await else { return };
    let tag = ulid::Ulid::new().to_string().to_lowercase()[20..].to_owned();
    let (mut alice, workspace) = owner(&app, &tag).await;
    let slug = create_app(&mut alice, &tag).await;
    let (status, target) = alice
        .call(
            Method::POST,
            "/v1/compute/targets",
            Some(json!({"kind":"fake","name":"private-app"})),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{target}");
    let (status, r) = alice
        .call(
            Method::POST,
            "/v1/resources",
            Some(json!({
                "project":slug,"environment":"development","kind":"app","name":"web",
                "spec":{"image":"ghcr.io/acme/app:1.0"},"placement":{"target":target["id"]}
            })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{r}");
    let id = r["id"].as_str().unwrap();
    let releases = app
        .assembled
        .composition
        .host
        .resources_for(ever_one_plugin_api::PluginId::new("resources"))
        .get::<ever_one_resources_api::Releases>()
        .unwrap();
    let hash = |n: usize| format!("sha256:{n:064x}");
    let package = format!("ghcr.io/acme/app@{}", hash(1));
    let signature = format!("ghcr.io/acme/app@{}", hash(2));
    let bundle = PrivateAppBundle {
        signature: signature.clone(),
        attachment: hash(3),
        publisher: hash(4),
        document: hash(5),
    };
    let image = json!({"registry":"ghcr.io","repository":"acme/web","digest":hash(6)});
    let cut = |bundle: PrivateAppBundle| NewRelease {
        target: ReleaseTarget::Resource(id.into()),
        workload: serde_json::from_value(json!({
            "processes":[{"name":"web","image":image}]
        }))
        .unwrap(),
        config_hash: hash(7),
        source: ReleaseSource {
            package: Some(package.clone()),
            private_app: Some(bundle),
            deployment_id: Some("deploy-private".into()),
            ..ReleaseSource::default()
        },
        reason: None,
        created_by: None,
    };
    assert!(releases.create(cut(bundle.clone())).await.is_err());
    let owner_slot = releases;
    let releases = app
        .assembled
        .composition
        .host
        .resources_for(ever_one_plugin_api::PluginId::new("deployments"))
        .get::<ever_one_resources_api::Releases>()
        .unwrap();
    for bad in [
        PrivateAppBundle {
            signature: format!("ghcr.io/other/app@{}", hash(2)),
            ..bundle.clone()
        },
        PrivateAppBundle {
            signature: package.clone(),
            ..bundle.clone()
        },
        PrivateAppBundle {
            attachment: "not a digest".into(),
            ..bundle.clone()
        },
    ] {
        assert!(releases.create(cut(bad)).await.is_err());
    }
    let mut missing = cut(bundle.clone());
    missing.source.package = None;
    assert!(releases.create(missing).await.is_err());
    let mut ordinary = cut(bundle.clone());
    ordinary.source.private_app = None;
    ordinary.source.deployment_id = Some("deploy-other".into());
    let old = releases.create(ordinary).await.unwrap();
    let (left, right) = tokio::join!(
        releases.create(cut(bundle.clone())),
        releases.create(cut(bundle.clone()))
    );
    let release = left.unwrap();
    assert_eq!(release.id, right.unwrap().id);
    let mut changed = cut(bundle.clone());
    changed.config_hash = hash(8);
    assert!(releases.create(changed).await.is_err());
    let mut generic = cut(bundle.clone());
    generic.source.private_app = None;
    assert!(releases.create(generic).await.is_err());
    let mut replacement = bundle;
    replacement.signature = format!("ghcr.io/acme/app@{}", hash(9));
    assert!(releases.create(cut(replacement)).await.is_err());
    let refs = releases
        .keep_set(KeepScope::Resource(id.into()))
        .await
        .unwrap();
    assert!(refs.contains(&package) && refs.contains(&signature));
    assert!(
        releases
            .create_from_spec(SpecRelease {
                resource_id: id.into(),
                deployment_id: Some("deploy-private".into()),
                source: ReleaseSource {
                    package: Some(package),
                    ..ReleaseSource::default()
                },
                ..SpecRelease::default()
            })
            .await
            .is_err()
    );

    let prefix = format!("/v1/deployments/resources/{id}");
    let rollout = "/v1/deployments/rollouts";
    for (path, input) in [
        (
            rollout.to_owned(),
            json!({"resource":id,"release":release.id}),
        ),
        (
            format!("{prefix}/promote"),
            json!({"to_environment":"production","release":release.id}),
        ),
        (format!("{prefix}/rollback"), json!({"to":release.id})),
        (
            format!("{prefix}/rollback"),
            json!({"to":release.id,"keep_config":true}),
        ),
    ] {
        let (status, reply) = alice.call(Method::POST, &path, Some(input)).await;
        assert_eq!(status, StatusCode::CONFLICT, "{path} {reply}");
        assert!(reply.to_string().contains("private-app"), "{path} {reply}");
    }
    let activation = PrivateActivation {
        workspace: workspace.parse().unwrap(),
        generation: r["generation"].as_i64().unwrap(),
        resource: id,
        deployment: "deploy-private",
        release: &release.id,
    };
    assert!(owner_slot.activate_private(activation).await.is_err());
    for stale in [
        PrivateActivation {
            release: &old.id,
            ..activation
        },
        PrivateActivation {
            resource: "res_other",
            ..activation
        },
        PrivateActivation {
            workspace: ever_one_core::WorkspaceId::new(),
            ..activation
        },
        PrivateActivation {
            generation: activation.generation + 1,
            ..activation
        },
        PrivateActivation {
            deployment: "deploy-other",
            ..activation
        },
    ] {
        assert!(releases.activate_private(stale).await.is_err());
    }
    assert!(releases.set_current(&release.id).await.is_err());
    releases.activate_private(activation).await.unwrap();
    releases.activate_private(activation).await.unwrap();
    assert!(releases.set_current(&old.id).await.is_err());
    for (path, body) in [
        (format!("{prefix}/restart"), None),
        (format!("{prefix}/start"), None),
        (format!("{prefix}/stop"), None),
        (rollout.to_owned(), Some(json!({"resource":id}))),
        (
            "/v1/actions/deployments.deploy".to_owned(),
            Some(json!({"input":{"resource":id}})),
        ),
    ] {
        let (status, reply) = alice.call(Method::POST, &path, body).await;
        assert_eq!(status, StatusCode::CONFLICT, "{path} {reply}");
        assert!(reply.to_string().contains("private-app"), "{path} {reply}");
    }
    let count: i64 =
        sqlx::query_scalar("SELECT count(*) FROM p_deployments.deployments WHERE resource_id=$1")
            .bind(id)
            .fetch_one(app.inspect())
            .await
            .unwrap();
    assert_eq!(count, 0);
}
