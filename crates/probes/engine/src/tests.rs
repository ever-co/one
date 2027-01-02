//! The probe and refiners against the fixture engine (see [`crate::fixtures`]).

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use ever_one_discovery_api::inventory::{MAX_ATTRS_BYTES, key_of, rel};
use ever_one_discovery_api::{
    Host, Inventory, Item, Probe, ProbeReport, ProbeStatus, Refiner, State, kinds,
};
use serde_json::{Value, json};

use crate::api::FakeEngine;
use crate::containers::{container, fit, hidden, network, state, volume};
use crate::fixtures::{self, id};
use crate::routes::parse_rule;
use crate::{EngineProbe, LabelRoutes, Stacks, probes};

async fn scan(engine: FakeEngine) -> Result<Vec<Item>, ever_one_discovery_api::Skip> {
    EngineProbe::with_api(Arc::new(engine))
        .scan(&Host::at("."))
        .await
}

/// What the whole set reports for the fixture engine, refined.
async fn scanned() -> Vec<Item> {
    let mut items = scan(fixtures::engine()).await.unwrap();
    for refiner in probes().refiners() {
        refiner.refine(&mut items);
    }
    items
}

fn find<'a>(items: &'a [Item], key: &str) -> &'a Item {
    items
        .iter()
        .find(|item| item.key == key)
        .unwrap_or_else(|| panic!("{key} is missing"))
}

fn links(item: &Item, rel: &str) -> Vec<String> {
    item.linked(rel).map(str::to_owned).collect()
}

fn names(attrs: &BTreeMap<String, Value>) -> Vec<&str> {
    attrs.keys().map(String::as_str).collect()
}

#[test]
fn a_container_carries_every_configuration_fact() {
    let (summary, inspect) = fixtures::container("shop-db-1");
    let item = container(&summary, Some(&inspect)).unwrap();
    assert_eq!(item.key, "container:shop-db-1");
    assert_eq!(
        (item.kind.as_str(), item.name.as_str()),
        ("container", "shop-db-1")
    );
    assert_eq!(item.state, State::Running);
    assert!(!item.managed);
    assert_eq!(
        names(&item.attrs),
        vec![
            "command", "compose", "created", "env", "exposed", "health", "id", "image", "image_id",
            "labels", "mounts", "networks", "ports", "restart"
        ],
        "no user and no other labels: left out"
    );
    let attrs = &item.attrs;
    assert_eq!(attrs["id"], json!(id(3)));
    assert_eq!(attrs["image"], "postgres:16.4");
    assert_eq!(attrs["image_id"], json!(format!("sha256:{}", id(103))));
    assert_eq!(attrs["created"], "2026-10-02T17:41:09.123456789Z");
    assert_eq!(attrs["restart"], "unless-stopped");
    assert_eq!(
        attrs["ports"],
        json!([{"host_ip": "127.0.0.1", "host": 5432, "container": 5432, "proto": "tcp"}])
    );
    assert_eq!(attrs["exposed"], json!(["5432/tcp"]));
    assert_eq!(
        attrs["env"],
        json!([
            {"name": "PATH", "secret": false},
            {"name": "PGDATA", "secret": false},
            {"name": "POSTGRES_DB", "secret": false},
            {"name": "POSTGRES_PASSWORD", "secret": true},
            {"name": "POSTGRES_USER", "secret": false},
        ])
    );
    assert_eq!(
        attrs["mounts"],
        json!([{"type": "volume", "source": "shop_pgdata", "target": "/var/lib/postgresql/data", "rw": true}])
    );
    assert_eq!(attrs["networks"], json!(["shop_backend"]));
    assert_eq!(
        attrs["command"],
        "docker-entrypoint.sh postgres -c shared_buffers=256MB"
    );
    assert_eq!(attrs["health"], "healthy");
    assert_eq!(
        attrs["compose"],
        json!({
            "project": "shop", "service": "db", "working_dir": "/srv/shop",
            "config_files": ["/srv/shop/compose.yaml", "/srv/shop/compose.prod.yaml"]
        })
    );
    let labels = attrs["labels"].as_object().unwrap();
    assert_eq!(labels.len(), 9);
    assert!(
        labels
            .keys()
            .all(|key| key.starts_with("com.docker.compose."))
    );
    assert_eq!(labels["com.docker.compose.service"], "db");
    assert_eq!(
        links(&item, rel::MOUNTS),
        vec!["volume:shop_pgdata".to_owned()]
    );
    assert_eq!(
        links(&item, rel::JOINS),
        vec!["network:shop_backend".to_owned()]
    );
    // Measurements of the running container are not facts about it.
    let text = serde_json::to_string(&item).unwrap();
    for measurement in [
        "48213",
        "08:14:03",
        "Up 2 hours",
        "172.20.0.2",
        "pg_isready",
    ] {
        assert!(!text.contains(measurement), "{measurement} is not a fact");
    }
    assert!(
        inspect.to_string().contains("48213"),
        "the control: the pid was there"
    );
}

#[test]
fn labels_are_kept_by_prefix_listed_by_name_otherwise_and_lose_credentials() {
    let (summary, inspect) = fixtures::container("shop-web-1");
    let item = container(&summary, Some(&inspect)).unwrap();
    assert_eq!(item.attrs["user"], "node");
    assert_eq!(item.attrs["restart"], "unless-stopped");
    assert_eq!(
        item.attrs["label_names"],
        json!(["com.example.team", "maintainer"])
    );
    let labels = item.attrs["labels"].as_object().unwrap();
    assert_eq!(
        labels["traefik.http.routers.shop.rule"],
        "(Host(`shop.example.com`) || Host(`www.shop.example.com`)) && PathPrefix(`/store`)"
    );
    assert_eq!(
        labels["traefik.http.middlewares.shop-auth.basicauth.users"],
        "***"
    );
    assert_eq!(labels["traefik.http.routers.shop.tls.certresolver"], "***");
    assert_eq!(
        labels["org.opencontainers.image.source"],
        "https://***@github.com/acme/shop-web"
    );
    assert_eq!(labels["org.opencontainers.image.version"], "1.4.2");
    assert!(!labels.contains_key("maintainer"));
    // The env keeps names; a URL variable is a secret by its name.
    let env: Vec<&str> = item.attrs["env"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|v| v["secret"] == true)
        .map(|v| v["name"].as_str().unwrap())
        .collect();
    assert_eq!(env, vec!["DATABASE_URL", "SESSION_SECRET"]);
    assert_eq!(
        links(&item, rel::JOINS),
        vec![
            "network:proxy".to_owned(),
            "network:shop_default".to_owned()
        ]
    );
}

#[test]
fn a_proxy_option_hides_its_value_by_its_own_name_not_by_the_name_a_person_chose() {
    for key in [
        "traefik.http.middlewares.x.basicauth.users",
        "traefik.http.middlewares.x.headers.customrequestheaders.X-Api-Key",
        "traefik.http.middlewares.x.forwardauth.address",
        "traefik.http.routers.x.tls.certresolver",
        "caddy.basicauth./secret/*.Bob",
        "caddy.tls.dns",
        "caddy_1.tls.dns",
    ] {
        assert!(hidden(key), "{key}");
    }
    for key in [
        // Routers named after what they serve: the name is not an option.
        "traefik.http.routers.auth.rule",
        "traefik.http.routers.keycloak.entrypoints",
        "traefik.http.services.passbolt.loadbalancer.server.port",
        "traefik.enable",
        "caddy",
        "caddy_0",
        "caddy.reverse_proxy",
        "com.docker.compose.project",
        "org.opencontainers.image.authors",
    ] {
        assert!(!hidden(key), "{key}");
    }
}

#[tokio::test]
async fn no_secret_value_reaches_an_item_and_every_name_does() {
    let engine = fixtures::engine();
    // The control for the fixture: every secret is really planted in what the engine answers.
    let mut planted = String::new();
    for path in ["/containers/json?all=1", "/volumes", "/networks"] {
        planted.push_str(
            &crate::api::EngineApi::get(&engine, path)
                .await
                .unwrap()
                .to_string(),
        );
    }
    for n in 1..=6 {
        let path = format!("/containers/{}/json", id(n));
        planted.push_str(
            &crate::api::EngineApi::get(&engine, &path)
                .await
                .unwrap()
                .to_string(),
        );
    }
    for secret in fixtures::SECRETS {
        assert!(planted.contains(secret), "{secret} is planted");
    }

    let items = scanned().await;
    let text = serde_json::to_string(&items).unwrap();
    for secret in fixtures::SECRETS {
        assert!(!text.contains(secret), "{secret} leaked");
    }
    // The known-good control: the names of what was removed are there.
    for name in [
        "POSTGRES_PASSWORD",
        "DATABASE_URL",
        "REDIS_URL",
        "SESSION_SECRET",
        "--api-token",
        "--requirepass",
        "traefik.http.middlewares.shop-auth.basicauth.users",
        "github.com/acme/shop-web",
    ] {
        assert!(text.contains(name), "{name} is kept");
    }
    let worker = find(&items, "container:shop-worker-1");
    assert_eq!(
        worker.attrs["command"],
        "sh -c exec node worker.js --api-token *** --queue default"
    );
    let flaky = find(&items, "container:flaky-cron");
    assert_eq!(
        flaky.attrs["command"],
        "sh -c redis-server --requirepass ***"
    );
}

#[test]
fn the_engine_states_map_to_item_states() {
    for (status, expected) in [
        ("running", State::Running),
        ("exited", State::Stopped),
        ("created", State::Stopped),
        ("paused", State::Stopped),
        ("restarting", State::Failed),
        ("dead", State::Failed),
        ("removing", State::Unknown),
        ("", State::Unknown),
    ] {
        assert_eq!(state(status), expected, "{status}");
    }
    let (summary, inspect) = fixtures::container("flaky-cron");
    let flaky = container(&summary, Some(&inspect)).unwrap();
    assert_eq!(flaky.state, State::Failed);
    assert_eq!(flaky.attrs["restart"], "always");
    assert_eq!(flaky.attrs["networks"], json!(["host"]));
    assert!(
        flaky.links.is_empty(),
        "nothing links to the host's network"
    );
}

#[test]
fn a_stopped_container_reports_its_configured_ports_mounts_and_no_restart_policy() {
    let (summary, inspect) = fixtures::container("legacy-site");
    let item = container(&summary, Some(&inspect)).unwrap();
    assert_eq!(item.state, State::Stopped);
    assert_eq!(item.attrs["restart"], "no");
    assert_eq!(
        item.attrs["ports"],
        json!([{"host_ip": "0.0.0.0", "host": 8081, "container": 80, "proto": "tcp"}]),
        "configured bindings, without repeats"
    );
    assert_eq!(
        item.attrs["mounts"],
        json!([
            {"type": "tmpfs", "source": "", "target": "/run", "rw": true},
            {"type": "bind", "source": "/srv/legacy/html", "target": "/usr/share/nginx/html", "rw": false},
            {"type": "volume", "source": id(0xaa), "target": "/var/cache/nginx", "rw": true},
        ])
    );
    assert_eq!(
        item.attrs["command"],
        "/docker-entrypoint.sh nginx -g daemon off;"
    );
    assert!(!item.attrs.contains_key("labels") && !item.attrs.contains_key("compose"));
    assert_eq!(
        links(&item, rel::MOUNTS),
        vec![key_of(kinds::VOLUME, &id(0xaa))]
    );
}

#[test]
fn without_an_inspection_a_container_is_reported_from_the_list() {
    let (summary, _) = fixtures::container("shop-web-1");
    let item = container(&summary, None).unwrap();
    assert_eq!(item.key, "container:shop-web-1");
    assert_eq!(item.state, State::Running);
    for kept in [
        "id", "image", "image_id", "exposed", "networks", "compose", "labels",
    ] {
        assert!(item.attrs.contains_key(kept), "{kept}");
    }
    for absent in ["created", "restart", "env", "user", "health"] {
        assert!(!item.attrs.contains_key(absent), "{absent}");
    }
    assert_eq!(item.attrs["exposed"], json!(["8080/tcp"]));
    assert_eq!(item.attrs["command"], "docker-entrypoint.sh");
    // Published ports of the list's shape.
    let listed = json!({
        "Id": id(9), "Names": ["/web", "/other/web-alias"], "State": "exited",
        "Ports": [
            {"IP": "0.0.0.0", "PrivatePort": 80, "PublicPort": 8080, "Type": "tcp"},
            {"IP": "::", "PrivatePort": 80, "PublicPort": 8080, "Type": "tcp"},
            {"PrivatePort": 443, "Type": "tcp"}
        ]
    });
    let item = container(&listed, None).unwrap();
    assert_eq!(item.name, "web");
    assert_eq!(
        item.attrs["ports"],
        json!([
            {"host_ip": "0.0.0.0", "host": 8080, "container": 80, "proto": "tcp"},
            {"host_ip": "::", "host": 8080, "container": 80, "proto": "tcp"},
        ])
    );
    assert_eq!(item.attrs["exposed"], json!(["80/tcp", "443/tcp"]));
    // Neither a name nor an id: nothing to report.
    assert!(container(&json!({"State": "running"}), None).is_none());
    assert_eq!(
        container(&json!({"Id": id(9)}), None).unwrap().name,
        id(9)[..12].to_owned()
    );
}

#[test]
fn a_container_is_managed_by_its_label_and_long_values_are_bounded() {
    let (summary, inspect) = fixtures::container("ever-api");
    assert!(container(&summary, Some(&inspect)).unwrap().managed);

    let long = "x".repeat(2_000);
    let inspect = json!({
        "Id": id(7), "Name": "/big", "State": {"Status": "running"},
        "Config": {
            "Cmd": ["run", long],
            "Labels": {"traefik.http.routers.big.rule": format!("Host(`{long}`)"), "ever.managed": "false"}
        }
    });
    let item = container(&json!({}), Some(&inspect)).unwrap();
    assert!(!item.managed);
    assert_eq!(item.attrs["command"].as_str().unwrap().chars().count(), 500);
    assert_eq!(
        item.attrs["labels"]["traefik.http.routers.big.rule"]
            .as_str()
            .unwrap()
            .chars()
            .count(),
        500
    );
}

#[test]
fn facts_too_heavy_for_an_inventory_are_trimmed_the_same_way_every_time() {
    let env: Vec<String> = (0..200)
        .map(|n| format!("{}_{n:03}=v", "LONG_VARIABLE_NAME".repeat(10)))
        .collect();
    let labels: serde_json::Map<String, Value> = (0..150)
        .map(|n| {
            (
                format!("traefik.http.routers.r{n}.rule"),
                json!("y".repeat(400)),
            )
        })
        .collect();
    let inspect = json!({
        "Id": id(8), "Name": "/heavy", "State": {"Status": "running"},
        "Config": {"Env": env, "Labels": labels, "Image": "heavy:1"}
    });
    let item = container(&json!({}), Some(&inspect)).unwrap();
    let weight = serde_json::to_vec(&item.attrs).unwrap().len();
    assert!(weight <= MAX_ATTRS_BYTES, "{weight}");
    assert_eq!(item.attrs["trimmed"], true);
    assert_eq!(item.attrs["image"], "heavy:1", "light facts stay");
    assert_eq!(container(&json!({}), Some(&inspect)).unwrap(), item);
    let inventory = Inventory::assemble(0, 0, vec![], vec![item]);
    assert!(inventory.validate().is_ok());

    let mut light = BTreeMap::new();
    light.insert("image".to_owned(), json!("a"));
    fit(&mut light);
    assert!(!light.contains_key("trimmed"), "what fits is left alone");
}

#[test]
fn anonymous_volumes_nobody_mounts_and_the_engines_own_networks_are_left_out() {
    let mounted: BTreeSet<String> = [key_of(kinds::VOLUME, &id(0xaa))].into();
    let raw = |name: &str| json!({"Name": name, "Driver": "local", "Mountpoint": format!("/v/{name}"), "Labels": null});
    assert!(
        volume(&raw(&id(0xbb)), &mounted).is_none(),
        "anonymous, unmounted"
    );
    let anonymous = volume(&raw(&id(0xaa)), &mounted).unwrap();
    assert_eq!(anonymous.key, key_of(kinds::VOLUME, &id(0xaa)));
    let named = volume(&raw("backups"), &BTreeSet::new()).unwrap();
    assert_eq!(names(&named.attrs), vec!["driver", "mountpoint"]);
    let compose = volume(
        &json!({"Name": "shop_pgdata", "Driver": "local", "Labels": {"com.docker.compose.project": "shop", "ever.managed": "true"}}),
        &BTreeSet::new(),
    )
    .unwrap();
    assert_eq!(compose.attrs["compose_project"], "shop");
    assert!(compose.managed);
    assert!(volume(&json!({"Driver": "local"}), &BTreeSet::new()).is_none());

    for builtin in ["bridge", "host", "none"] {
        assert!(
            network(&json!({"Name": builtin, "Driver": "bridge"})).is_none(),
            "{builtin}"
        );
    }
    let proxy = network(&json!({
        "Name": "proxy", "Driver": "bridge", "Scope": "local", "Internal": true,
        "IPAM": {"Config": [{"Subnet": "fd00:30::/64"}, {"Subnet": "172.30.0.0/24"}]}
    }))
    .unwrap();
    assert_eq!(proxy.key, "network:proxy");
    assert_eq!(proxy.attrs["driver"], "bridge");
    assert_eq!(proxy.attrs["scope"], "local");
    assert_eq!(
        proxy.attrs["subnets"],
        json!(["172.30.0.0/24", "fd00:30::/64"])
    );
    assert_eq!(proxy.attrs["internal"], true);
    assert_eq!(
        network(&json!({"Name": "x"})).unwrap().attrs["internal"],
        false
    );
}

/// A container of the Compose project `project`, as the probe reports it.
fn member(name: &str, project: &str, service: &str, state: State, managed: bool) -> Item {
    let mut item = Item::new(kinds::CONTAINER, name, name)
        .in_state(state)
        .attr("compose", json!({"project": project, "service": service, "working_dir": format!("/srv/{project}")}));
    item.managed = managed;
    item
}

#[tokio::test]
async fn a_compose_project_is_one_stack_its_containers_are_part_of() {
    let items = scanned().await;
    let stack = find(&items, "stack:shop");
    assert_eq!(
        (stack.kind.as_str(), stack.name.as_str()),
        ("stack", "shop")
    );
    assert_eq!(stack.state, State::Running);
    // Aged by the probe its containers came from; the refiner is named apart.
    assert_eq!(stack.probe, "engine");
    assert_eq!(stack.refined_by, "stacks");
    assert_eq!(stack.attrs["services"], json!(["db", "web", "worker"]));
    assert_eq!(stack.attrs["working_dir"], "/srv/shop");
    assert_eq!(
        stack.attrs["config_files"],
        json!(["/srv/shop/compose.yaml", "/srv/shop/compose.prod.yaml"])
    );
    assert_eq!(stack.attrs["containers"], 3);
    assert!(!stack.attrs.contains_key("degraded") && !stack.managed);
    for name in ["shop-web-1", "shop-worker-1", "shop-db-1"] {
        let container = find(&items, &format!("container:{name}"));
        assert_eq!(
            links(container, rel::PART_OF),
            vec!["stack:shop".to_owned()]
        );
    }
    assert_eq!(
        links(find(&items, "container:legacy-site"), rel::PART_OF),
        Vec::<String>::new()
    );
    assert_eq!(
        items
            .iter()
            .filter(|item| item.kind == kinds::STACK)
            .count(),
        1
    );
}

#[test]
fn a_stack_runs_fails_stops_or_runs_degraded_by_its_members() {
    let cases = [
        (vec![State::Running, State::Running], State::Running, false),
        (vec![State::Running, State::Stopped], State::Running, true),
        (vec![State::Running, State::Unknown], State::Running, true),
        (vec![State::Stopped, State::Stopped], State::Stopped, false),
        (vec![State::Running, State::Failed], State::Failed, false),
        (vec![State::Stopped, State::Failed], State::Failed, false),
    ];
    for (states, expected, degraded) in cases {
        let mut items: Vec<Item> = states
            .iter()
            .enumerate()
            .map(|(n, state)| member(&format!("app-{n}"), "app", &format!("s{n}"), *state, true))
            .collect();
        Stacks.refine(&mut items);
        let stack = find(&items, "stack:app");
        assert_eq!(stack.state, expected, "{states:?}");
        assert_eq!(
            stack.attrs.get("degraded") == Some(&json!(true)),
            degraded,
            "{states:?}"
        );
        assert!(stack.managed, "every member is managed");
    }
    let mut items = vec![
        member("a-1", "a", "web", State::Running, true),
        member("a-2", "a", "web", State::Running, false),
        member("b-1", "b", "web", State::Running, false),
        Item::new(kinds::CONTAINER, "loose", "loose"),
    ];
    Stacks.refine(&mut items);
    assert!(
        !find(&items, "stack:a").managed,
        "one member is not managed"
    );
    assert_eq!(find(&items, "stack:a").attrs["services"], json!(["web"]));
    assert_eq!(find(&items, "stack:a").attrs["containers"], 2);
    assert!(items.iter().any(|item| item.key == "stack:b"));
    assert_eq!(
        items.len(),
        6,
        "two stacks, nothing for the loose container"
    );
}

#[test]
fn refiners_are_idempotent() {
    let mut items = vec![
        member("a-1", "a", "web", State::Running, false).attr(
            "labels",
            json!({"caddy": "a.example.com", "caddy.reverse_proxy": "{{upstreams 80}}"}),
        ),
        member("a-2", "a", "db", State::Stopped, false),
    ];
    Stacks.refine(&mut items);
    LabelRoutes.refine(&mut items);
    let once = items.clone();
    Stacks.refine(&mut items);
    LabelRoutes.refine(&mut items);
    assert_eq!(items, once);
    assert_eq!(items.len(), 4);
}

#[tokio::test]
async fn router_labels_declare_a_site_with_its_names_paths_tls_and_upstream() {
    let items = scanned().await;
    let site = find(&items, "site:labels/shop-web-1/shop");
    assert_eq!(site.kind, kinds::SITE);
    assert_eq!(site.name, "shop.example.com");
    assert_eq!(site.state, State::Running);
    assert_eq!(site.probe, "engine");
    assert_eq!(site.refined_by, "routes.labels");
    assert_eq!(site.attrs["proxy"], "labels");
    assert_eq!(site.attrs["grammar"], "router");
    assert_eq!(
        site.attrs["names"],
        json!(["shop.example.com", "www.shop.example.com"])
    );
    assert_eq!(site.attrs["paths"], json!(["/store"]));
    assert_eq!(site.attrs["tls"], true);
    assert_eq!(site.attrs["upstreams"], json!(["shop-web-1:8080"]));
    assert_eq!(site.attrs["entrypoints"], json!(["websecure"]));
    assert_eq!(
        links(site, rel::ROUTES_TO),
        vec!["container:shop-web-1".to_owned()]
    );
    assert_eq!(
        links(find(&items, "container:shop-web-1"), rel::SERVED_BY),
        vec!["site:labels/shop-web-1/shop".to_owned()]
    );
}

#[tokio::test]
async fn caddy_labels_declare_one_site_per_label() {
    let items = scanned().await;
    let api = find(&items, "site:labels/ever-api/caddy");
    assert_eq!(api.name, "api.example.com");
    assert_eq!(api.attrs["grammar"], "caddy");
    assert_eq!(
        api.attrs["names"],
        json!(["api.example.com", "www.api.example.com"])
    );
    assert_eq!(api.attrs["tls"], true);
    assert_eq!(api.attrs["upstreams"], json!(["ever-api:3000"]));
    assert!(api.managed, "declared on a managed container");
    assert!(!api.attrs.contains_key("paths") && !api.attrs.contains_key("entrypoints"));
    let status = find(&items, "site:labels/ever-api/caddy_1");
    assert_eq!(status.attrs["names"], json!(["status.example.com"]));
    assert_eq!(status.attrs["tls"], false, "http:// is served without TLS");
    assert_eq!(status.attrs["upstreams"], json!(["status:9000"]));
    assert_eq!(
        links(find(&items, "container:ever-api"), rel::SERVED_BY),
        vec![
            "site:labels/ever-api/caddy".to_owned(),
            "site:labels/ever-api/caddy_1".to_owned()
        ]
    );
    assert_eq!(
        items.iter().filter(|item| item.kind == kinds::SITE).count(),
        3
    );
}

/// The sites `labels` declare on a container named `app` that exposes `exposed`.
fn routes_of(labels: &Value, exposed: &[&str]) -> Vec<Item> {
    let mut items = vec![
        Item::new(kinds::CONTAINER, "app", "app")
            .in_state(State::Stopped)
            .attr("labels", labels.clone())
            .attr("exposed", json!(exposed)),
    ];
    LabelRoutes.refine(&mut items);
    items.retain(|item| item.kind == kinds::SITE);
    items
}

fn upstreams(sites: &[Item]) -> Vec<Value> {
    sites
        .iter()
        .map(|site| site.attrs.get("upstreams").cloned().unwrap_or(Value::Null))
        .collect()
}

#[test]
fn a_routers_port_comes_from_its_service_or_the_containers_only_port() {
    let rule = "Host(`app.example.com`)";
    // The only service declared, without the router naming it.
    let single = json!({
        "traefik.http.routers.app.rule": rule,
        "traefik.http.services.app-svc.loadbalancer.server.port": "3000",
    });
    assert_eq!(
        upstreams(&routes_of(&single, &["80/tcp", "3000/tcp"])),
        vec![json!(["app:3000"])]
    );
    // No service: the container's only exposed port.
    let bare = json!({"traefik.http.routers.app.rule": rule});
    assert_eq!(
        upstreams(&routes_of(&bare, &["5000/tcp"])),
        vec![json!(["app:5000"])]
    );
    // Two exposed ports and no service: the proxy could not choose either.
    assert_eq!(
        upstreams(&routes_of(&bare, &["5000/tcp", "6000/tcp"])),
        vec![Value::Null]
    );
    // A service of the proxy itself.
    let internal = json!({"traefik.http.routers.app.rule": rule, "traefik.http.routers.app.service": "api@internal"});
    assert_eq!(
        upstreams(&routes_of(&internal, &["5000/tcp"])),
        vec![Value::Null]
    );
    // Two services: the router that names one gets its port, the other gets none.
    let two = json!({
        "traefik.http.routers.a.rule": "Host(`a.example.com`)",
        "traefik.http.routers.a.service": "one@docker",
        "traefik.http.routers.b.rule": "Host(`b.example.com`)",
        "traefik.http.services.one.loadbalancer.server.port": "7001",
        "traefik.http.services.two.loadbalancer.server.port": "7002",
    });
    assert_eq!(
        upstreams(&routes_of(&two, &[])),
        vec![json!(["app:7001"]), Value::Null]
    );
    let sites = routes_of(&two, &[]);
    assert_eq!(
        sites[0].state,
        State::Stopped,
        "a site is in its container's state"
    );
    assert_eq!(sites[0].attrs["tls"], false);
    assert!(!sites[0].attrs.contains_key("paths"));
}

#[test]
fn a_disabled_container_declares_no_router() {
    let labels = json!({
        "traefik.enable": "false",
        "traefik.http.routers.app.rule": "Host(`app.example.com`)",
    });
    assert_eq!(
        routes_of(&labels, &["80/tcp"]),
        Vec::<ever_one_discovery_api::Item>::new()
    );
    let enabled = json!({"traefik.enable": "true", "traefik.http.routers.app.rule": "Host(`app.example.com`)", "traefik.http.routers.app.tls": "true"});
    let sites = routes_of(&enabled, &["80/tcp"]);
    assert_eq!(sites.len(), 1);
    assert_eq!(sites[0].attrs["tls"], true);
    // A router without a rule is not a route this refiner can read.
    assert_eq!(
        routes_of(&json!({"traefik.http.routers.app.entrypoints": "web"}), &[]),
        Vec::<ever_one_discovery_api::Item>::new()
    );
}

#[test]
fn caddy_addresses_and_upstreams_are_read_in_their_forms() {
    let labels = json!({
        "caddy_0": "example.com:8443/app, :8080",
        "caddy_0.reverse_proxy": "/api/* {{upstreams https}} backend:9000",
        "caddy_2": "plain.example.com:80",
        "caddy_x": "not.a.site.label",
    });
    let sites = routes_of(&labels, &[]);
    assert_eq!(sites.len(), 2);
    let zero = &sites[0];
    assert_eq!(zero.key, "site:labels/app/caddy_0");
    assert_eq!(zero.attrs["names"], json!(["example.com"]));
    assert_eq!(zero.attrs["paths"], json!(["/app"]));
    assert_eq!(zero.attrs["tls"], true);
    assert_eq!(zero.attrs["upstreams"], json!(["app:443", "backend:9000"]));
    let two = &sites[1];
    assert_eq!(two.attrs["tls"], false, "port 80 is plain HTTP");
    assert!(!two.attrs.contains_key("upstreams"));
}

#[test]
fn router_rules_are_read_matcher_by_matcher() {
    let rule = parse_rule("Host(`a.example.com`, `b.example.com`)");
    assert_eq!(rule.hosts, vec!["a.example.com", "b.example.com"]);
    let rule = parse_rule(
        r#"Host("x.example.com") || HostHeader(`y.example.com`) || Host(`x.example.com`)"#,
    );
    assert_eq!(rule.hosts, vec!["x.example.com", "y.example.com"]);
    let rule = parse_rule(
        "Host(`a.example.com`) && (PathPrefix(`/api`, `/v2`) || Path(`/health`)) && !PathPrefix(`/admin`)",
    );
    assert_eq!(rule.hosts, vec!["a.example.com"]);
    assert_eq!(rule.paths, vec!["/api", "/v2", "/health"]);
    let rule = parse_rule("HostRegexp(`{sub:[a-z]+}.example.com`) && Method(`GET`)");
    assert!(rule.hosts.is_empty() && rule.paths.is_empty());
    assert_eq!(parse_rule("Host(`unterminated").hosts, vec!["unterminated"]);
    assert_eq!(parse_rule("").hosts, Vec::<String>::new());
}

#[tokio::test]
async fn a_scan_through_the_fake_engine_is_a_valid_inventory() {
    let set = probes();
    assert_eq!(set.ids(), vec!["engine"]);
    let refiners: Vec<&str> = set.refiners().iter().map(|r| r.id()).collect();
    assert_eq!(refiners, vec!["stacks", "routes.labels"]);

    let items = scanned().await;
    let report = ProbeReport {
        id: "engine".into(),
        version: 1,
        status: ProbeStatus::Ok,
        items: u32::try_from(items.len()).unwrap(),
        took_ms: 1,
        note: None,
    };
    let inventory = Inventory::assemble(1, 2, vec![report], items)
        .validate()
        .unwrap();
    let keys: Vec<&str> = inventory
        .items
        .iter()
        .map(|item| item.key.as_str())
        .collect();
    let anonymous = key_of(kinds::VOLUME, &id(0xaa));
    let mut expected = vec![
        "container:ever-api",
        "container:flaky-cron",
        "container:legacy-site",
        "container:shop-db-1",
        "container:shop-web-1",
        "container:shop-worker-1",
        "network:proxy",
        "network:shop_backend",
        "network:shop_default",
        "site:labels/ever-api/caddy",
        "site:labels/ever-api/caddy_1",
        "site:labels/shop-web-1/shop",
        "stack:shop",
        "volume:backups",
        "volume:ever-api-data",
        "volume:shop_pgdata",
        anonymous.as_str(),
    ];
    expected.sort_unstable();
    assert_eq!(keys, expected);
    for item in &inventory.items {
        assert_ne!(item.fingerprint, "");
        assert!(item.probe == "engine", "{}", item.key);
    }
    let db = inventory.item("container:shop-db-1").unwrap();
    let mut db_links: Vec<(&str, &str)> = db
        .links
        .iter()
        .map(|link| (link.rel.as_str(), link.to.as_str()))
        .collect();
    db_links.sort_unstable();
    assert_eq!(
        db_links,
        vec![
            ("joins", "network:shop_backend"),
            ("mounts", "volume:shop_pgdata"),
            ("part_of", "stack:shop"),
        ],
        "every link of the probe and the refiners points at an item"
    );
    assert!(inventory.item("volume:ever-api-data").unwrap().managed);
    assert_eq!(
        inventory.item("volume:shop_pgdata").unwrap().attrs["compose_project"],
        "shop"
    );
    assert_eq!(
        inventory.item("network:proxy").unwrap().attrs["subnets"],
        json!(["172.30.0.0/24", "fd00:30::/64"])
    );
    // The same engine scanned again: the same fingerprints.
    let again = Inventory::assemble(3, 4, vec![], scanned().await);
    for (one, two) in inventory.items.iter().zip(&again.items) {
        assert_eq!(one.fingerprint, two.fingerprint, "{}", one.key);
    }
}

#[tokio::test]
async fn the_probe_skips_a_host_without_an_answering_engine() {
    let no_socket = EngineProbe::new().scan(&Host::at(".")).await;
    assert!(no_socket.is_err(), "no socket");
    let missing = std::env::temp_dir().join("ever-one-no-engine-here.sock");
    let silent = EngineProbe::new()
        .scan(&Host::at(".").with_engine(missing))
        .await;
    assert!(silent.is_err(), "a socket nobody answers on");
    assert!(scan(FakeEngine::default()).await.is_err(), "no /version");
    let unlisted = fixtures::engine().without("/containers/json?all=1");
    assert!(scan(unlisted).await.is_err(), "no container list");
    assert_eq!(EngineProbe::new().id(), "engine");
}

/// No engine at this place (no socket set, or no such file) is skipped; an engine whose socket is
/// there but that does not answer, or does not list its containers, did not answer, so the scan
/// reports the probe failed and a restart never passes for "no containers here".
#[tokio::test]
async fn an_engine_that_is_there_but_does_not_answer_is_told_from_no_engine() {
    let unset = EngineProbe::new().scan(&Host::at(".")).await.unwrap_err();
    assert!(!unset.is_unanswered(), "{unset}");
    let missing = std::env::temp_dir().join(format!(
        "ever-one-engine-missing-{}.sock",
        std::process::id()
    ));
    let _ = std::fs::remove_file(&missing);
    let absent = EngineProbe::new()
        .scan(&Host::at(".").with_engine(&missing))
        .await
        .unwrap_err();
    assert!(!absent.is_unanswered(), "{absent}");
    // A socket file nobody answers on.
    let silent = std::env::temp_dir().join(format!(
        "ever-one-engine-silent-{}.sock",
        std::process::id()
    ));
    std::fs::write(&silent, b"").unwrap();
    let unanswered = EngineProbe::new()
        .scan(&Host::at(".").with_engine(&silent))
        .await
        .unwrap_err();
    std::fs::remove_file(&silent).unwrap();
    assert!(unanswered.is_unanswered(), "{unanswered}");
    let no_version = scan(FakeEngine::default()).await.unwrap_err();
    assert!(no_version.is_unanswered(), "{no_version}");
    let unlisted = scan(fixtures::engine().without("/containers/json?all=1"))
        .await
        .unwrap_err();
    assert!(unlisted.is_unanswered(), "{unlisted}");
}

/// An engine that owns its socket removes it while it restarts. A socket that was there at the
/// probe's last scan and is gone now did not answer (the scan reports the probe failed, so nothing
/// it found is taken as gone, and the agent scans again after its interval); gone at the next scan
/// too, it is no engine here (skipped), as a socket never there.
#[tokio::test]
async fn a_socket_gone_since_the_last_scan_did_not_answer_once() {
    let socket = std::env::temp_dir().join(format!(
        "ever-one-engine-restarting-{}.sock",
        std::process::id()
    ));
    let _ = std::fs::remove_file(&socket);
    let probe = EngineProbe::new();
    let host = Host::at(".").with_engine(&socket);
    // Never there: no engine here.
    let never = probe.scan(&host).await.unwrap_err();
    assert!(!never.is_unanswered(), "{never}");
    // There (a file nobody answers on): it did not answer.
    std::fs::write(&socket, b"").unwrap();
    let silent = probe.scan(&host).await.unwrap_err();
    assert!(silent.is_unanswered(), "{silent}");
    assert!(!silent.0.contains("gone"), "{silent}");
    // Gone since that scan: it did not answer, once, and the words say why.
    std::fs::remove_file(&socket).unwrap();
    let gone = probe.scan(&host).await.unwrap_err();
    assert!(gone.is_unanswered(), "{gone}");
    assert!(gone.0.contains("gone since the last scan"), "{gone}");
    // Still gone at the next scan: no engine here.
    let still = probe.scan(&host).await.unwrap_err();
    assert!(!still.is_unanswered(), "{still}");
    // A copy of the probe remembers the same. Probes built apart do not: the agent's two scanners
    // each build their own, so each remembers its own last scan.
    std::fs::write(&socket, b"").unwrap();
    let _ = probe.scan(&host).await;
    std::fs::remove_file(&socket).unwrap();
    let copy = probe.clone().scan(&host).await.unwrap_err();
    assert!(copy.is_unanswered(), "{copy}");
    // A probe that reads a given API does not look at the socket at all.
    let given = EngineProbe::with_api(Arc::new(fixtures::engine()));
    assert!(given.scan(&host).await.is_ok());
}

/// An engine API whose socket this process may not open.
struct Closed;

#[async_trait::async_trait]
impl crate::EngineApi for Closed {
    async fn get(&self, _path: &str) -> Option<Value> {
        None
    }

    async fn ask(&self, _path: &str) -> Result<Value, crate::NoAnswer> {
        Err(crate::NoAnswer::Denied)
    }
}

/// A socket this process may not open is said as such, not as "no engine answers", and a socket it
/// may not even look for (its directory is closed to it) is a permission problem too, not "no
/// engine here". Both fail: the engine may well be there.
#[tokio::test]
async fn a_socket_the_agent_may_not_open_is_said_as_such() {
    let closed = EngineProbe::with_api(Arc::new(Closed))
        .scan(&Host::at("."))
        .await
        .unwrap_err();
    assert!(closed.is_unanswered(), "{closed}");
    assert_eq!(
        closed.0, "the agent may not open the container engine socket",
        "{closed}"
    );
    // Control: an engine that answers nothing is still said as before.
    let silent = scan(FakeEngine::default()).await.unwrap_err();
    assert_eq!(silent.0, "no container engine answers on the socket");
    // Looking for the socket: a directory closed to this process is a permission problem.
    let socket = std::path::Path::new("/var/run/docker.sock");
    let refused = std::io::Error::from(std::io::ErrorKind::PermissionDenied);
    let looked = crate::containers::there(Err(refused), socket).unwrap_err();
    assert!(looked.is_unanswered(), "{looked}");
    assert_eq!(
        looked.0,
        format!("the agent may not open {}", socket.display())
    );
    // Control: no such file is still no engine here.
    let none = crate::containers::there(Ok(false), socket).unwrap_err();
    assert!(!none.is_unanswered(), "{none}");
    assert_eq!(none.0, "the host has no container engine socket");
    assert!(crate::containers::there(Ok(true), socket).is_ok());
}

#[tokio::test]
async fn what_the_engine_cannot_answer_is_left_out_not_invented() {
    let engine = fixtures::engine()
        .without("/volumes")
        .without("/networks")
        .without(&format!("/containers/{}/json", id(1)));
    let items = scan(engine).await.unwrap();
    assert_eq!(items.len(), 6, "the containers only");
    assert!(items.iter().all(|item| item.kind == kinds::CONTAINER));
    let web = find(&items, "container:shop-web-1");
    assert!(!web.attrs.contains_key("env"), "reported from the list");
    assert_eq!(web.attrs["image"], "ghcr.io/acme/shop-web:1.4.2");
}

/// The platform's own build containers (label `ever.build`) are its machinery, not what runs on the
/// host: left out, whether the list says so or only the inspection. The same container without the
/// label is reported.
#[tokio::test]
async fn the_platforms_build_containers_are_left_out() {
    use crate::EngineApi as _;

    let (summary, inspect) = fixtures::container("shop-web-1");
    let copy = |n: u8, name: &str, listed: bool, inspected: bool| {
        let (mut summary, mut inspect) = (summary.clone(), inspect.clone());
        summary["Id"] = json!(id(n));
        summary["Names"] = json!([format!("/{name}")]);
        inspect["Id"] = json!(id(n));
        inspect["Name"] = json!(format!("/{name}"));
        if listed {
            summary["Labels"][crate::BUILD_LABEL] = json!("01jbuild");
        }
        if inspected {
            inspect["Config"]["Labels"][crate::BUILD_LABEL] = json!("01jbuild");
        }
        (summary, inspect)
    };
    let engine = fixtures::engine();
    let before = scan(engine.clone()).await.unwrap();
    let mut list = engine.get("/containers/json?all=1").await.unwrap();
    let mut engine = engine;
    for (n, name, listed, inspected) in [
        (90, "ever-build-01jbuild", true, true),
        // An engine whose list carries no labels: the inspection says it.
        (91, "ever-buildkitd", false, true),
        // Known-good control: the same container without the label.
        (92, "not-a-build", false, false),
    ] {
        let (summary, inspect) = copy(n, name, listed, inspected);
        list.as_array_mut().unwrap().push(summary);
        engine = engine.with(&format!("/containers/{}/json", id(n)), inspect);
    }
    let items = scan(engine.with("/containers/json?all=1", list))
        .await
        .unwrap();
    let keys = |items: &[Item]| {
        items
            .iter()
            .map(|item| item.key.clone())
            .collect::<BTreeSet<_>>()
    };
    let mut expected = keys(&before);
    expected.insert("container:not-a-build".to_owned());
    assert_eq!(keys(&items), expected);
}
