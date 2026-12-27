//! Placement end to end (spec 024 / H03): a resource is placed only on a target its workspace may
//! use, that can run it, and that the workspace's placement policy allows.

use axum::http::{Method, StatusCode};
use serde_json::{Value, json};

use super::{App, Client, app, unique};

const DIGEST: &str = "sha256:1111111111111111111111111111111111111111111111111111111111111111";

fn tag() -> String {
    ulid::Ulid::new().to_string().to_lowercase()[20..].to_owned()
}

async fn team(client: &mut Client, name: &str) -> String {
    let (status, team) = client
        .call(Method::POST, "/v1/teams", Some(json!({ "name": name })))
        .await;
    assert_eq!(status, StatusCode::CREATED, "{team}");
    team["id"].as_str().unwrap().to_owned()
}

/// An app project (no repository) and its slug.
async fn app_project(client: &mut Client, name: &str) -> String {
    let (status, project) = client
        .call(
            Method::POST,
            "/v1/projects",
            Some(json!({ "name": name, "kind": "app" })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{project}");
    project["slug"].as_str().unwrap().to_owned()
}

/// A fake target with the given capabilities (`None`: everything the fake can do) and settings.
async fn target(
    client: &mut Client,
    name: &str,
    capabilities: Option<Value>,
    more: Value,
) -> String {
    let mut config = more;
    if let Some(capabilities) = capabilities {
        config["capabilities"] = capabilities;
    }
    let (status, target) = client
        .call(
            Method::POST,
            "/v1/compute/targets",
            Some(json!({ "kind": "fake", "name": name, "config": config })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{target}");
    target["id"].as_str().unwrap().to_owned()
}

/// Creates the resource `name` with `spec`, placed as `placement` says; the status and the body.
async fn place(
    client: &mut Client,
    project: &str,
    name: &str,
    spec: Value,
    placement: Value,
) -> (StatusCode, Value) {
    client
        .call(
            Method::POST,
            "/v1/resources",
            Some(json!({
                "project": project, "environment": "production", "kind": "app",
                "name": name, "spec": spec, "placement": placement,
            })),
        )
        .await
}

fn image() -> String {
    format!("registry.ever.test/shop@{DIGEST}")
}

/// A worker: one process, no port, no route, no volume. Any target can run it.
fn plain() -> Value {
    json!({ "image": image() })
}

/// A-H03-3: the capability matrix. Each workload is refused on a target that lacks what it needs,
/// with a problem naming the capability, and accepted on a target that has it (the control, for
/// every row).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_placement_needs_every_capability_the_workload_uses() {
    let Some(app) = app().await else { return };
    let mut alice = app.sign_in(&unique("pla")).await;
    team(&mut alice, &format!("Placement {}", tag())).await;
    let project = app_project(&mut alice, &format!("place-{}", tag())).await;

    let full = target(&mut alice, "full", None, json!({})).await;
    // A target that runs x86_64 only, carries TCP and HTTP (no UDP), has no volumes, no public
    // ingress, and runs two replicas at most.
    let narrow = target(
        &mut alice,
        "narrow",
        Some(json!({
            "arch": ["x86_64"], "protocols": { "tcp": true, "http": true }, "max_replicas": 2,
        })),
        json!({}),
    )
    .await;

    let udp = json!({ "image": image(), "processes": [{
        "name": "game", "ports": [{ "name": "play", "port": 7777, "protocol": "udp" }] }] });
    let volume = json!({ "image": image(),
        "processes": [{ "name": "db", "mounts": [{ "volume": "data", "path": "/data" }] }],
        "volumes": [{ "name": "data", "size_mib": 64 }] });
    let many = json!({ "image": image(), "processes": [{ "name": "web", "replicas": 3 }] });
    let public = json!({ "image": image(),
        "processes": [{ "name": "web", "ports": [{ "name": "http", "port": 8080, "expose": "public" }] }],
        "routes": [{ "name": "web", "process": "web", "port": "http" }] });

    let mut n = 0;
    let mut name = || {
        n += 1;
        format!("r{n}")
    };
    for (spec, constraints, capability) in [
        (udp, json!({}), "protocols.udp"),
        (volume, json!({}), "volumes"),
        (many, json!({}), "max_replicas"),
        (public, json!({}), "public_ingress"),
        (plain(), json!({ "arch": "arm64" }), "arch"),
    ] {
        let (status, refused) = place(
            &mut alice,
            &project,
            &name(),
            spec.clone(),
            json!({ "target": narrow, "constraints": constraints }),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{capability}: {refused}");
        let text = refused.to_string();
        assert!(
            text.contains("invalid-placement")
                && text.contains(&format!("capability `{capability}`")),
            "the refusal names `{capability}`: {refused}"
        );
        // The control: the same resource on a target that can run it.
        let (status, placed) = place(
            &mut alice,
            &project,
            &name(),
            spec,
            json!({ "target": full, "constraints": constraints }),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{capability}: {placed}");
        assert_eq!(placed["placement"]["target"], full.as_str());
    }
    // What the narrow target can run, it accepts.
    let (status, placed) = place(
        &mut alice,
        &project,
        &name(),
        plain(),
        json!({ "target": narrow, "constraints": { "arch": ["arm64", "x86_64"] } }),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{placed}");

    // Constraints the placement states are checked too, and a typo is not "no constraint".
    for (constraints, says) in [
        (json!({ "region": "mars-1" }), "regions"),
        (json!({ "labels": { "tier": "prod" } }), "label"),
        (json!({ "archs": "x86_64" }), "is not a constraint"),
    ] {
        let (status, refused) = place(
            &mut alice,
            &project,
            &name(),
            plain(),
            json!({ "target": full, "constraints": constraints }),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{refused}");
        assert!(refused.to_string().contains(says), "{says}: {refused}");
    }
    let (status, refused) = place(
        &mut alice,
        &project,
        &name(),
        plain(),
        json!({ "target": full, "pool": "eu" }),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{refused}");
    assert!(refused.to_string().contains("no pool"), "{refused}");
}

/// A-H03-4, A-H03-11: a resource is placed only on its own workspace's targets and on platform
/// targets offered to it; another workspace's target answers as one that does not exist. An
/// environment's default placement applies to a resource that names none, and is checked like any
/// other.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_placement_stays_inside_what_the_workspace_may_use() {
    let Some(app) = app().await else { return };
    let mut alice = app.sign_in(&unique("plb")).await;
    team(&mut alice, &format!("Alpha {}", tag())).await;
    let project = app_project(&mut alice, &format!("alpha-{}", tag())).await;
    let mine = target(&mut alice, "mine", None, json!({})).await;
    let mut bob = app.sign_in(&unique("plc")).await;
    team(&mut bob, &format!("Beta {}", tag())).await;
    let theirs = target(&mut bob, "theirs", None, json!({})).await;

    // The control: her own target.
    let (status, placed) = place(
        &mut alice,
        &project,
        "own",
        plain(),
        json!({ "target": mine }),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{placed}");
    // Another workspace's target, and a target that does not exist, answer alike.
    let (status, other) = place(
        &mut alice,
        &project,
        "other",
        plain(),
        json!({ "target": theirs }),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{other}");
    let (status, none) = place(
        &mut alice,
        &project,
        "none",
        plain(),
        json!({ "target": "tgt_00000000000000000000000000" }),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{none}");
    let wording = |body: &Value, id: &str| body.to_string().replace(id, "<id>");
    assert_eq!(
        wording(&other, &theirs),
        wording(&none, "tgt_00000000000000000000000000"),
        "a stranger's target is told apart from a missing one"
    );

    // An environment's default placement: applied to a resource that names none…
    let (status, envs) = alice
        .call(
            Method::GET,
            &format!("/v1/resources/environments?project={project}"),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{envs}");
    let production = envs
        .as_array()
        .unwrap()
        .iter()
        .find(|e| e["name"] == "production")
        .unwrap()["id"]
        .as_str()
        .unwrap()
        .to_owned();
    let env_path = format!("/v1/resources/environments/{production}");
    let (status, env) = alice
        .call(
            Method::PATCH,
            &env_path,
            Some(json!({ "default_placement": { "target": mine } })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{env}");
    let (status, defaulted) = alice
        .call(
            Method::POST,
            "/v1/resources",
            Some(
                json!({ "project": project, "environment": "production", "kind": "app",
                         "name": "defaulted", "spec": plain() }),
            ),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{defaulted}");
    assert_eq!(defaulted["placement"]["target"], mine.as_str());
    // …and refused when it names a target the workspace may not use.
    let (status, refused) = alice
        .call(
            Method::PATCH,
            &env_path,
            Some(json!({ "default_placement": { "target": theirs } })),
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{refused}");
    assert!(
        refused.to_string().contains("invalid-placement"),
        "{refused}"
    );
}

/// A-H03-9: a placement policy refuses a target kind, a region, an isolation level and a cost
/// outside it, each time naming the rule; a placement inside it passes; a new version applies to
/// the next placement only.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_placement_policy_is_versioned_and_names_its_rule() {
    let Some(app) = app().await else { return };
    let mut alice = app.sign_in(&unique("pol")).await;
    team(&mut alice, &format!("Policy {}", tag())).await;
    let project = app_project(&mut alice, &format!("policy-{}", tag())).await;
    let eu = target(
        &mut alice,
        "eu",
        Some(json!({ "arch": ["x86_64"], "regions": ["eu-central"] })),
        json!({}),
    )
    .await;
    let us = target(
        &mut alice,
        "us",
        Some(json!({ "arch": ["x86_64"], "regions": ["us-east"] })),
        json!({}),
    )
    .await;
    let (status, cluster) = alice
        .call(
            Method::POST,
            "/v1/compute/targets",
            Some(json!({ "kind": "kubernetes", "name": "cluster" })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{cluster}");
    let cluster = cluster["id"].as_str().unwrap().to_owned();
    let policies = "/v1/compute/placement-policies";

    // No policy: everything the other rules allow.
    let (status, none) = alice.call(Method::GET, policies, None).await;
    assert_eq!(status, StatusCode::OK, "{none}");
    assert_eq!(none["policy"], Value::Null);
    let (status, before) = place(
        &mut alice,
        &project,
        "before",
        plain(),
        json!({ "target": us }),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{before}");

    // Version 1: data stays in the EU.
    let (status, v1) = alice
        .call(
            Method::POST,
            policies,
            Some(json!({ "allowed_regions": ["eu-central"] })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{v1}");
    assert_eq!(v1["policy"]["version"], 1);
    let (status, refused) = place(
        &mut alice,
        &project,
        "abroad",
        plain(),
        json!({ "target": us }),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{refused}");
    assert!(
        refused
            .to_string()
            .contains("placement-policy v1: rule `allowed_regions`"),
        "{refused}"
    );
    // The control: a target inside the policy.
    let (status, inside) = place(
        &mut alice,
        &project,
        "home",
        plain(),
        json!({ "target": eu }),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{inside}");
    // The resource placed before the policy is untouched: a policy applies to the next placement.
    let (status, still) = alice
        .call(
            Method::GET,
            &format!("/v1/resources/{}", before["id"].as_str().unwrap()),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{still}");
    assert_eq!(still["placement"]["target"], us.as_str());

    // Version 2: only clusters. The region rule is gone with version 1.
    let (status, v2) = alice
        .call(
            Method::POST,
            policies,
            Some(json!({ "allowed_target_kinds": ["kubernetes"] })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{v2}");
    assert_eq!(v2["policy"]["version"], 2);
    assert_eq!(
        v2["versions"].as_array().unwrap().len(),
        2,
        "version 1 is kept"
    );
    let (status, refused) = place(
        &mut alice,
        &project,
        "fake",
        plain(),
        json!({ "target": eu }),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{refused}");
    assert!(
        refused
            .to_string()
            .contains("placement-policy v2: rule `allowed_target_kinds`"),
        "{refused}"
    );
    let (status, on_cluster) = place(
        &mut alice,
        &project,
        "clustered",
        plain(),
        json!({ "target": cluster }),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{on_cluster}");

    // Version 3: a cost ceiling. A target that states a higher cost is refused; one that states
    // none passes.
    let costly = target(&mut alice, "costly", None, json!({})).await;
    sqlx::query("UPDATE p_compute.targets SET capacity = $2 WHERE id = $1")
        .bind(&costly)
        .bind(json!({ "hourly_cost_micro_usd": 900_000 }))
        .execute(app.inspect())
        .await
        .unwrap();
    let (status, v3) = alice
        .call(
            Method::POST,
            policies,
            Some(json!({ "max_hourly_cost_micro_usd": 500_000 })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{v3}");
    let (status, refused) = place(
        &mut alice,
        &project,
        "pricey",
        plain(),
        json!({ "target": costly }),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{refused}");
    assert!(
        refused
            .to_string()
            .contains("placement-policy v3: rule `max_hourly_cost`"),
        "{refused}"
    );
    let (status, cheap) = place(
        &mut alice,
        &project,
        "cheap",
        plain(),
        json!({ "target": eu }),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{cheap}");

    // What a policy cannot say is refused.
    for bad in [
        json!({ "allowed_target_kinds": ["mainframe"] }),
        json!({ "min_isolation": "airtight" }),
        json!({ "max_hourly_cost_micro_usd": -1 }),
        json!({ "allowed_zones": ["a"] }),
    ] {
        let (status, body) = alice.call(Method::POST, policies, Some(bad.clone())).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{bad}: {body}");
    }
    // An empty policy allows everything again, and the history keeps every version.
    let (status, open) = alice.call(Method::POST, policies, Some(json!({}))).await;
    assert_eq!(status, StatusCode::CREATED, "{open}");
    assert_eq!(open["policy"]["version"], 4);
    let (status, free) = place(
        &mut alice,
        &project,
        "free",
        plain(),
        json!({ "target": costly }),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{free}");
    // The same action over `/v1/actions`.
    let (status, shown) = alice
        .call(
            Method::POST,
            "/v1/actions/compute.placement_policies.get",
            Some(json!({ "input": {} })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{shown}");
    assert_eq!(shown["versions"].as_array().unwrap().len(), 4);
}

/// A-H03-9, A-H03-11: the isolation rule applies to platform targets, by the level their offer
/// states; the workspace's own targets are its own capacity.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_placement_policy_holds_platform_targets_to_an_isolation_level() {
    let Some(app) = app().await else { return };
    let mut sam = super::targets::staff(&app).await;
    let mut alice = app.sign_in(&unique("iso")).await;
    let ws = team(&mut alice, &format!("Isolated {}", tag())).await;
    let project = app_project(&mut alice, &format!("iso-{}", tag())).await;
    let own = target(&mut alice, "own", None, json!({})).await;

    let offer = |name: String, level: &'static str| json!({ "name": name, "level": level });
    let mut platform = Vec::new();
    for o in [
        offer(format!("soft-{}", tag()), "trusted"),
        offer(format!("hard-{}", tag()), "sandboxed"),
    ] {
        let (status, created) = sam
            .call(
                Method::POST,
                "/v1/compute/targets",
                Some(json!({ "kind": "fake", "name": o["name"], "scope": "platform" })),
            )
            .await;
        assert_eq!(status, StatusCode::CREATED, "{created}");
        let id = created["id"].as_str().unwrap().to_owned();
        // Not offered yet: it cannot be placed on.
        let (status, hidden) = place(
            &mut alice,
            &project,
            &format!("h{}", platform.len()),
            plain(),
            json!({ "target": id }),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{hidden}");
        let (status, body) = sam
            .call(
                Method::POST,
                &format!("/v1/compute/targets/{id}/offers"),
                Some(json!({ "workspace": ws, "isolation_level": o["level"] })),
            )
            .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        platform.push(id);
    }
    let (status, v1) = alice
        .call(
            Method::POST,
            "/v1/compute/placement-policies",
            Some(json!({ "min_isolation": "hardened" })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{v1}");

    let (status, refused) = place(
        &mut alice,
        &project,
        "soft",
        plain(),
        json!({ "target": platform[0] }),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{refused}");
    assert!(
        refused
            .to_string()
            .contains("placement-policy v1: rule `min_isolation`"),
        "{refused}"
    );
    // The controls: a platform target offered above the level, and the workspace's own target.
    let (status, hard) = place(
        &mut alice,
        &project,
        "hard",
        plain(),
        json!({ "target": platform[1] }),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{hard}");
    let (status, mine) = place(
        &mut alice,
        &project,
        "mine",
        plain(),
        json!({ "target": own }),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{mine}");
}

/// Spec 026 / H05 decisions 10a, 11 and 11a (A-H05-14): a process that needs privilege (a
/// privileged container, host devices, a capability outside the allow-list) is refused on a
/// target that does not allow it, and placed with an audit row where it does; GPUs need the
/// `gpu` capability; an allow-listed capability needs nothing; options that are not valid are
/// refused before any target is asked.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn privileged_processes_and_gpus_need_a_target_that_allows_them() {
    let Some(app) = app().await else { return };
    let mut alice = app.sign_in(&unique("priv")).await;
    team(&mut alice, &format!("Privilege {}", tag())).await;
    let project = app_project(&mut alice, &format!("priv-{}", tag())).await;
    let caps = json!({ "arch": ["x86_64"], "protocols": { "tcp": true } });
    let strict = target(&mut alice, "strict", Some(caps.clone()), json!({})).await;
    let mut wide = caps;
    wide["privileged_allowed"] = json!(true);
    wide["gpu"] = json!(true);
    let open = target(&mut alice, "open", Some(wide), json!({})).await;
    let web = |more: Value| {
        let mut process = json!({ "name": "web" });
        for (k, v) in more.as_object().unwrap() {
            process[k] = v.clone();
        }
        json!({ "image": image(), "processes": [process] })
    };

    let mut n = 0;
    let mut name = || {
        n += 1;
        format!("p{n}")
    };
    for (spec, capability) in [
        (
            web(json!({ "runtime": { "privileged": true } })),
            "privileged_allowed",
        ),
        (
            web(json!({ "runtime": { "devices": ["/dev/fuse"] } })),
            "privileged_allowed",
        ),
        (
            web(json!({ "runtime": { "cap_add": ["SYS_ADMIN"] } })),
            "privileged_allowed",
        ),
        (web(json!({ "gpu": "all" })), "gpu"),
    ] {
        let (status, refused) = place(
            &mut alice,
            &project,
            &name(),
            spec.clone(),
            json!({ "target": strict }),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{capability}: {refused}");
        assert!(
            refused
                .to_string()
                .contains(&format!("capability `{capability}`")),
            "the refusal names `{capability}`: {refused}"
        );
        let (status, placed) = place(
            &mut alice,
            &project,
            &name(),
            spec,
            json!({ "target": open }),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{capability}: {placed}");
    }
    // An allow-listed capability and the other typed options need no privilege.
    let (status, placed) = place(
        &mut alice,
        &project,
        &name(),
        web(json!({ "runtime": {
            "cap_add": ["NET_BIND_SERVICE"], "shm_mib": 64, "init": true, "read_only_root": true,
            "tmpfs": [{ "path": "/scratch", "size_mib": 16 }],
            "ulimits": { "nofile": { "soft": 1024, "hard": 4096 } },
        } })),
        json!({ "target": strict }),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{placed}");
    // Every privileged placement left an audit row naming the target.
    let rows: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM one_audit WHERE action = 'compute.placement_privileged' AND target = $1",
    )
    .bind(format!("target:{open}"))
    .fetch_one(app.inspect())
    .await
    .unwrap();
    assert!(rows >= 3, "{rows} audit rows for 3 privileged placements");
    // A host-wide kernel parameter is not an option at all.
    let (status, refused) = place(
        &mut alice,
        &project,
        &name(),
        web(json!({ "runtime": { "sysctls": { "vm.swappiness": "10" } } })),
        json!({ "target": open }),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{refused}");
    assert!(refused.to_string().contains("vm.swappiness"), "{refused}");
}

/// Spec 034 / H13 A-H13-8: a bind volume is refused on a target that does not allow host paths, for
/// a member who does not hold `volumes:bind`, and at a deny-listed path before any target is asked,
/// whether the image is named by digest or by tag; an allowed path placed by an owner writes an
/// audit row naming it (the control). The member places the same app without the bind volume
/// (control).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn bind_volumes_need_the_capability_the_right_and_an_allowed_path() {
    let Some(app) = app().await else { return };
    let mut alice = app.sign_in(&unique("bind")).await;
    team(&mut alice, &format!("Bind {}", tag())).await;
    let project = app_project(&mut alice, &format!("bind-{}", tag())).await;
    let caps = json!({ "arch": ["x86_64"], "protocols": { "tcp": true } });
    let strict = target(&mut alice, "no-binds", Some(caps.clone()), json!({})).await;
    // As a workspace's own server claims: local volumes and host paths.
    let mut wide = caps;
    wide["bind_mounts"] = json!(true);
    wide["volumes"] = json!("local");
    let open = target(&mut alice, "binds", Some(wide), json!({})).await;
    let host = |path: &str| {
        json!({
            "image": image(),
            "volumes": [{ "name": "host", "kind": "bind", "host_path": path }],
            "processes": [{ "name": "web", "mounts": [{ "volume": "host", "path": "/data" }] }],
        })
    };
    let allowed = format!("/srv/shop-{}", tag());

    let (status, refused) = place(
        &mut alice,
        &project,
        "b-strict",
        host(&allowed),
        json!({ "target": strict }),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{refused}");
    assert!(refused.to_string().contains("bind_mounts"), "{refused}");

    for (i, denied) in ["/etc", "/var/lib/docker/volumes", "/", "/srv/../etc"]
        .into_iter()
        .enumerate()
    {
        let (status, refused) = place(
            &mut alice,
            &project,
            &format!("b-denied-{i}"),
            host(denied),
            json!({ "target": open }),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{denied}: {refused}");
        let text = refused.to_string();
        assert!(
            text.contains("may not be bind-mounted") || text.contains("`..`"),
            "{denied}: {refused}"
        );
    }

    // A member holds no `volumes:bind` unless granted: refused, naming the right.
    let mut bob = super::join(&app, &mut alice, &unique("bind-member"), "member").await;
    let (status, refused) = place(
        &mut bob,
        &project,
        "b-member",
        host(&allowed),
        json!({ "target": open }),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{refused}");
    assert!(refused.to_string().contains("volumes:bind"), "{refused}");
    // An image named by tag resolves only at release time; the host path is checked all the same,
    // for the right and for the deny list.
    let tagged = |path: &str| {
        let mut spec = host(path);
        spec["image"] = json!("registry.ever.test/shop:1");
        spec
    };
    let (status, refused) = place(
        &mut bob,
        &project,
        "b-member-tag",
        tagged(&allowed),
        json!({ "target": open }),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{refused}");
    assert!(refused.to_string().contains("volumes:bind"), "{refused}");
    let (status, refused) = place(
        &mut alice,
        &project,
        "b-denied-tag",
        tagged("/proc/1"),
        json!({ "target": open }),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{refused}");
    assert!(
        refused.to_string().contains("may not be bind-mounted"),
        "{refused}"
    );
    let (status, placed) = place(
        &mut bob,
        &project,
        "b-member-plain",
        plain(),
        json!({ "target": open }),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::CREATED,
        "the member places otherwise: {placed}"
    );

    // The owner holds it: placed, with an audit row naming the path.
    let (status, placed) = place(
        &mut alice,
        &project,
        "b-owner",
        host(&allowed),
        json!({ "target": open }),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{placed}");
    let rows: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM one_audit \
         WHERE action = 'volumes.bind_mounted' AND target = $1 AND data->'host_paths' ? $2",
    )
    .bind(format!("target:{open}"))
    .bind(&allowed)
    .fetch_one(app.inspect())
    .await
    .unwrap();
    assert!(rows >= 1, "an audit row names the host path");
    // So does the owner's app named by tag (control for the member's refusal above).
    let (status, placed) = place(
        &mut alice,
        &project,
        "b-owner-tag",
        tagged(&allowed),
        json!({ "target": open }),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{placed}");
}

/// Spec 034 / H13 decision 4, A-H13-11: a consumer of a `volume` resource runs on
/// the target the volume is placed on. Placing it on another target is refused, naming the rule
/// and both targets; on the volume's own target it is placed (the control). A release checks it
/// again (`volume_refs`' unit tests).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_volumes_consumer_runs_where_the_volume_lives() {
    let Some(app) = app().await else { return };
    let mut alice = app.sign_in(&unique("locality")).await;
    team(&mut alice, &format!("Locality {}", tag())).await;
    let project = app_project(&mut alice, &format!("local-{}", tag())).await;
    let caps = json!({ "arch": ["x86_64"], "protocols": { "tcp": true }, "volumes": "local" });
    let here = target(&mut alice, "here", Some(caps.clone()), json!({})).await;
    let there = target(&mut alice, "there", Some(caps), json!({})).await;
    let (status, volume) = alice
        .call(
            Method::POST,
            "/v1/resources",
            Some(json!({
                "project": project, "environment": "production", "kind": "volume",
                "name": "pgdata", "spec": { "size_mib": 1024 }, "placement": { "target": here },
            })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{volume}");
    let consumer = json!({
        "image": image(),
        "volumes": [{ "name": "data", "resource": "pgdata" }],
        "processes": [{ "name": "web", "mounts": [{ "volume": "data", "path": "/data" }] }],
    });

    let (status, refused) = place(
        &mut alice,
        &project,
        "api-there",
        consumer.clone(),
        json!({ "target": there }),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{refused}");
    let text = refused.to_string();
    assert!(
        text.contains("a consumer runs where its volume lives")
            && text.contains(&here)
            && text.contains(&there),
        "{refused}"
    );

    let (status, placed) = place(
        &mut alice,
        &project,
        "api-here",
        consumer,
        json!({ "target": here }),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{placed}");
}

#[allow(dead_code, reason = "kept for symmetry with the other e2e modules")]
fn _app(_: &App) {}
