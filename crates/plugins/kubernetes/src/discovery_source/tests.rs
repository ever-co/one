//! The cluster source on recorded API objects: the mapping as pure functions, then a whole scan
//! over the recording stand-in API server.

use ever_one_discovery_api::inventory::{Item, ProbeReport, ProbeStatus, State, key_of, rel};
use ever_one_discovery_api::{
    DiscoverySource as _, Inventory, ItemKinds, Refiner as _, ScanRequest, SourceError, Verb,
};
use ever_one_k8s_apply::Client;
use ever_one_k8s_apply::testing::{FakeApiServer, Recorded};
use reqwest::{Method, StatusCode};
use serde_json::{Value, json};

use super::map::{self, CLAIM, JOB, RELEASE, ROUTE, WORKLOAD};
use super::{Place, scan_cluster, status};

/// The value of an environment variable in a pod template: it must appear in no item.
const ENV_SENTINEL: &str = "env-sentinel-5c1d9e";
/// What a Helm release record's data holds: it must appear in no item.
const DATA_SENTINEL: &str = "H4sIAAAAAAAC-release-sentinel-0b7e";

fn deployment() -> Value {
    json!({
        "metadata": {
            "namespace": "shop", "name": "web", "uid": "uid-web",
            "labels": { "app.kubernetes.io/name": "web", "helm.sh/chart": "shop-1.4.2",
                        "app.kubernetes.io/managed-by": "Helm", "team": "payments" },
            "annotations": { "meta.helm.sh/release-name": "shop",
                             "meta.helm.sh/release-namespace": "shop" }
        },
        "spec": {
            "replicas": 3,
            "template": {
                "metadata": { "labels": { "app": "web", "tier": "front" } },
                "spec": {
                    "containers": [
                        { "name": "app", "image": "ghcr.io/acme/shop-web:1.4.2",
                          "env": [{ "name": "DATABASE_PASSWORD", "value": ENV_SENTINEL }] },
                        { "name": "proxy", "image": "nginx:1.27" }
                    ],
                    "volumes": [{ "name": "uploads", "persistentVolumeClaim": { "claimName": "uploads" } },
                                { "name": "creds", "secret": { "secretName": "shop-creds" } }]
                }
            }
        },
        "status": { "readyReplicas": 2 }
    })
}

fn database_set() -> Value {
    json!({
        "metadata": { "namespace": "shop", "name": "pg", "labels": { "app.kubernetes.io/name": "pg" } },
        "spec": {
            "replicas": 1,
            "template": {
                "metadata": { "labels": { "app": "pg" } },
                "spec": { "containers": [{ "name": "postgres", "image": "postgres:16.4-alpine" }] }
            },
            "volumeClaimTemplates": [{ "metadata": { "name": "data" } }]
        },
        "status": { "readyReplicas": 1 }
    })
}

fn release_record(revision: u32, status: &str) -> Value {
    json!({
        "metadata": {
            "namespace": "shop", "name": format!("sh.helm.release.v1.shop.v{revision}"),
            "labels": { "owner": "helm", "name": "shop", "status": status,
                        "version": revision.to_string() }
        },
        "type": "helm.sh/release.v1",
        "data": { "release": DATA_SENTINEL }
    })
}

fn web_service() -> Value {
    json!({ "metadata": { "namespace": "shop", "name": "web" },
            "spec": { "selector": { "app": "web" }, "type": "ClusterIP" } })
}

fn ingress() -> Value {
    json!({
        "metadata": { "namespace": "shop", "name": "web" },
        "spec": {
            "ingressClassName": "nginx",
            "tls": [{ "hosts": ["shop.example.com"], "secretName": "shop-tls" }],
            "rules": [{ "host": "shop.example.com", "http": { "paths": [
                { "path": "/", "pathType": "Prefix",
                  "backend": { "service": { "name": "web", "port": { "number": 80 } } } },
                { "path": "/old", "pathType": "Prefix",
                  "backend": { "service": { "name": "nowhere", "port": { "number": 80 } } } }
            ] } }]
        }
    })
}

fn http_route() -> Value {
    json!({
        "metadata": { "namespace": "shop", "name": "api" },
        "spec": {
            "parentRefs": [{ "name": "public", "namespace": "edge" }],
            "hostnames": ["api.example.com"],
            "rules": [{ "matches": [{ "path": { "type": "PathPrefix", "value": "/v1" } }],
                        "backendRefs": [{ "name": "web", "port": 8080 }] }]
        }
    })
}

fn cron_job() -> Value {
    json!({
        "metadata": { "namespace": "shop", "name": "nightly" },
        "spec": { "schedule": "0 3 * * *", "suspend": true, "timeZone": "Europe/Madrid",
                  "jobTemplate": { "spec": { "template": { "spec": {
                      "containers": [{ "name": "dump", "image": "postgres:16.4",
                                       "args": ["--password", ENV_SENTINEL] }] } } } } }
    })
}

fn claim(name: &str) -> Value {
    json!({
        "metadata": { "namespace": "shop", "name": name },
        "spec": { "storageClassName": "standard", "accessModes": ["ReadWriteOnce"],
                  "resources": { "requests": { "storage": "10Gi" } }, "volumeName": format!("pv-{name}") },
        "status": { "phase": "Bound" }
    })
}

fn by_key<'a>(items: &'a [Item], key: &str) -> &'a Item {
    items.iter().find(|i| i.key == key).unwrap_or_else(|| {
        panic!(
            "{key} in {:?}",
            items.iter().map(|i| &i.key).collect::<Vec<_>>()
        )
    })
}

fn linked(item: &Item, rel: &str) -> Vec<String> {
    item.linked(rel).map(str::to_owned).collect()
}

#[test]
fn a_deployment_with_two_containers_is_one_workload_with_both_images_and_no_values() {
    let w = map::workload("Deployment", &deployment()).unwrap();
    let item = &w.item;
    assert_eq!(item.key, "k8s.workload:shop/Deployment/web");
    assert_eq!(item.kind, WORKLOAD);
    assert_eq!(item.probe, map::P_WORKLOADS);
    assert_eq!(
        item.attrs["images"],
        json!(["ghcr.io/acme/shop-web:1.4.2", "nginx:1.27"])
    );
    assert_eq!(item.attrs["containers"], json!(["app", "proxy"]));
    assert_eq!(item.attrs["kind"], "Deployment");
    assert_eq!(item.attrs["replicas"], 3);
    // Labels: the allow-listed ones with their values, the others by name.
    assert_eq!(item.attrs["labels"]["helm.sh/chart"], "shop-1.4.2");
    assert_eq!(item.attrs["labels"]["app.kubernetes.io/name"], "web");
    assert_eq!(item.attrs["label_names"], json!(["team"]));
    // Its release, its claims; a mounted Secret is not a claim.
    assert_eq!(item.attrs["release"], "shop/shop");
    assert_eq!(linked(item, rel::PART_OF), ["k8s.release:shop/shop"]);
    assert_eq!(linked(item, rel::MOUNTS), ["k8s.claim:shop/uploads"]);
    // Two of three replicas ready: running, and the note says so with the counts.
    assert_eq!(item.state, State::Running);
    let degraded = item.notes.iter().find(|n| n.code == map::DEGRADED).unwrap();
    assert_eq!(degraded.data["ready"], 2);
    assert_eq!(degraded.data["desired"], 3);
    assert!(!item.managed);
    // No value of the pod template: neither the variable's value nor its name, nor the Secret.
    let text = serde_json::to_string(item).unwrap();
    for absent in [ENV_SENTINEL, "DATABASE_PASSWORD", "shop-creds", "payments"] {
        assert!(!text.contains(absent), "{absent} in {text}");
    }
    // The control: the same object's allow-listed facts are there.
    assert!(text.contains("shop-web"));
    assert_eq!(w.pod_labels["app"], "web");

    // Readiness: none ready is failed, none asked for is stopped, all ready has no note.
    let mut none = deployment();
    none["status"]["readyReplicas"] = json!(0);
    assert_eq!(
        map::workload("Deployment", &none).unwrap().item.state,
        State::Failed
    );
    let mut zero = deployment();
    zero["spec"]["replicas"] = json!(0);
    assert_eq!(
        map::workload("Deployment", &zero).unwrap().item.state,
        State::Stopped
    );
    let mut all = deployment();
    all["status"]["readyReplicas"] = json!(3);
    let all = map::workload("Deployment", &all).unwrap().item;
    assert_eq!(all.state, State::Running);
    assert_eq!(all.notes, Vec::<ever_one_discovery_api::Note>::new());
    // One's own labels make it managed (nothing to adopt).
    let mut ours = deployment();
    ours["metadata"]["labels"]["one.ever.co/resource"] = json!("res_1");
    assert!(map::workload("Deployment", &ours).unwrap().item.managed);
    // An object without a namespace or a name is not an item.
    assert!(map::workload("Deployment", &json!({ "metadata": { "name": "x" } })).is_none());
}

#[test]
fn a_statefulset_running_a_database_image_is_a_database_with_its_claims() {
    let set = map::workload("StatefulSet", &database_set()).unwrap();
    let role = set.item.role.clone().unwrap();
    assert_eq!(role.class, "database");
    assert_eq!(role.product.as_deref(), Some("postgres"));
    assert_eq!(role.version.as_deref(), Some("16.4"));
    // The control: an application image is an application.
    let web = map::workload("Deployment", &deployment()).unwrap();
    let web_role = web.item.role.clone().unwrap();
    assert_ne!(web_role.class, "database");

    let claims = vec![
        map::claim(&claim("data-pg-0")).unwrap(),
        map::claim(&claim("data-other-0")).unwrap(),
    ];
    let mut items = map::assemble(
        vec![set, web],
        Vec::new(),
        Vec::new(),
        &[],
        &map::ServicesRead::Cluster,
        Vec::new(),
        claims,
    );
    ever_one_probe_roles::notes::Notes::new().refine(&mut items);
    let pg = by_key(&items, "k8s.workload:shop/StatefulSet/pg");
    assert_eq!(
        linked(pg, rel::MOUNTS),
        ["k8s.claim:shop/data-pg-0"],
        "a template's claims, not another set's"
    );
    let database = by_key(&items, "database:postgres/k8s.workload:shop/StatefulSet/pg");
    assert_eq!(database.kind, "database");
    assert_eq!(database.attrs["engine"], "postgres");
    assert_eq!(database.attrs["port"], 5432);
    assert_eq!(
        database.attrs["exposure"], "private",
        "no Service: inside the cluster"
    );
    assert_eq!(database.attrs["runs_as"], WORKLOAD);
    assert_eq!(
        database.probe,
        map::P_WORKLOADS,
        "it ages with its workload"
    );
    assert_eq!(
        linked(database, rel::OWNED_BY),
        ["k8s.workload:shop/StatefulSet/pg"]
    );
    assert!(
        database.notes.iter().any(|n| n.code == "backup.unknown"),
        "the node side's notes refiner runs over cluster items too"
    );
    // Exactly one database: the web workload runs none.
    assert_eq!(items.iter().filter(|i| i.kind == "database").count(), 1);
}

/// Spec 080: a cluster database's exposure is the widest of the Services that select it, and
/// `port.public` stays unless that verdict proves it unreachable (`unknown` keeps it).
/// A Service named `name` for the database set's pods (`app: pg`): its `type`, and whatever else
/// `extra` puts in its spec; `ingress` gives a load balancer an address.
fn pg_service(name: &str, kind: &str, extra: &Value, ingress: bool) -> Value {
    let mut spec = json!({ "selector": { "app": "pg" }, "type": kind });
    if let (Some(spec), Some(extra)) = (spec.as_object_mut(), extra.as_object()) {
        for (key, value) in extra {
            spec.insert(key.clone(), value.clone());
        }
    }
    let mut object = json!({ "metadata": { "namespace": "shop", "name": name }, "spec": spec });
    if ingress {
        object["status"] = json!({ "loadBalancer": { "ingress": [{ "ip": "198.51.100.7" }] } });
    }
    object
}

/// The database set's item, with the Services `services` read as `read` and the pod spec
/// changed by `pod` (merged into it), noted.
fn pg_database(services: &[Value], read: &map::ServicesRead, pod: &Value) -> Item {
    let mut set = database_set();
    if let (Some(spec), Some(pod)) = (
        set.pointer_mut("/spec/template/spec")
            .and_then(Value::as_object_mut),
        pod.as_object(),
    ) {
        for (key, value) in pod {
            spec.insert(key.clone(), value.clone());
        }
    }
    let set = map::workload("StatefulSet", &set).unwrap();
    let services: Vec<map::Service> = services.iter().filter_map(map::service).collect();
    let mut items = map::assemble(
        vec![set],
        Vec::new(),
        Vec::new(),
        &services,
        read,
        Vec::new(),
        Vec::new(),
    );
    ever_one_probe_roles::notes::Notes::new().refine(&mut items);
    by_key(&items, "database:postgres/k8s.workload:shop/StatefulSet/pg").clone()
}

/// The database set's verdict and its `port.public` note's (none when it has none), as
/// [`pg_database`] builds it.
fn pg_verdict(
    services: &[Value],
    read: &map::ServicesRead,
    pod: &Value,
) -> (String, Option<String>) {
    let database = pg_database(services, read, pod);
    let public = database.notes.iter().find(|n| n.code == "port.public");
    (
        database.attrs["exposure"].as_str().unwrap_or("").to_owned(),
        public.map(|n| n.data["exposure"].as_str().unwrap_or("").to_owned()),
    )
}

/// One row of the verdict table: what it shows, the Services, where they were read, the pod
/// spec's extra fields, and the verdict with the one its `port.public` carries (`None`: no note).
type Row<'a> = (
    &'a str,
    Vec<Value>,
    &'a map::ServicesRead,
    &'a Value,
    (&'a str, Option<String>),
);

/// A cluster
/// database's verdict follows the Services that select it and its pods' own ports; `private`,
/// `restricted` and `local` only where that is proven, so only they drop `port.public`. A read
/// that is not whole counts the Services it saw, from `unknown`. One row per branch.
#[test]
#[allow(clippy::too_many_lines, reason = "one row per branch of the verdict")]
fn a_databases_exposure_follows_its_services_and_only_proof_drops_port_public() {
    let none = json!({});
    let narrow = json!({ "loadBalancerSourceRanges": ["203.0.113.0/24", "2001:db8::/32"] });
    let narrow_no_node_ports = json!({
        "loadBalancerSourceRanges": ["203.0.113.0/24"],
        "allocateLoadBalancerNodePorts": false
    });
    let ranges = |list: Value| json!({ "loadBalancerSourceRanges": list, "allocateLoadBalancerNodePorts": false });
    let named_node_port = |node_port: u64| {
        json!({
            "loadBalancerSourceRanges": ["203.0.113.0/24"],
            "allocateLoadBalancerNodePorts": false,
            "ports": [{ "port": 5432, "nodePort": node_port }]
        })
    };
    let external = |ips: Value| json!({ "externalIPs": ips });
    let headless = json!({ "clusterIP": "None" });
    let whole = map::ServicesRead::Cluster;
    let not_read = map::ServicesRead::Not;
    let only = |ns: &str| map::ServicesRead::Namespaces([ns.to_owned()].into());
    let (other, shop) = (only("other"), only("shop"));
    let host_network = json!({ "hostNetwork": true });
    let host_port = json!({ "containers": [{ "name": "postgres", "image": "postgres:16.4-alpine",
                                             "ports": [{ "containerPort": 5432, "hostPort": 5432 }] }] });
    let gone: Option<String> = None;
    let kept = |e: &str| Some(e.to_owned());
    let rows: Vec<Row<'_>> = vec![
        (
            "a ClusterIP",
            vec![pg_service("pg", "ClusterIP", &none, false)],
            &whole,
            &none,
            ("private", gone.clone()),
        ),
        (
            "no Service at all",
            vec![],
            &whole,
            &none,
            ("private", gone.clone()),
        ),
        (
            "narrow ranges and no node ports",
            vec![pg_service(
                "pg",
                "LoadBalancer",
                &narrow_no_node_ports,
                true,
            )],
            &whole,
            &none,
            ("restricted", gone.clone()),
        ),
        (
            "narrow ranges, no node ports, no address yet",
            vec![pg_service(
                "pg",
                "LoadBalancer",
                &narrow_no_node_ports,
                false,
            )],
            &whole,
            &none,
            ("restricted", gone.clone()),
        ),
        // A node port named by hand, or left from before the flag was turned off,
        // stays open on every node; ranges do not filter it. A `nodePort` of 0 is none.
        (
            "narrow ranges, node ports off, one named",
            vec![pg_service(
                "pg",
                "LoadBalancer",
                &named_node_port(30_432),
                true,
            )],
            &whole,
            &none,
            ("unknown", kept("unknown")),
        ),
        (
            "narrow ranges, node ports off, a nodePort of 0",
            vec![pg_service("pg", "LoadBalancer", &named_node_port(0), true)],
            &whole,
            &none,
            ("restricted", gone.clone()),
        ),
        (
            "narrow ranges with node ports",
            vec![pg_service("pg", "LoadBalancer", &narrow, true)],
            &whole,
            &none,
            ("unknown", kept("unknown")),
        ),
        (
            "a range of 0.0.0.0/0",
            vec![pg_service(
                "pg",
                "LoadBalancer",
                &ranges(json!(["0.0.0.0/0"])),
                true,
            )],
            &whole,
            &none,
            ("public", kept("public")),
        ),
        (
            "a range of ::/0",
            vec![pg_service(
                "pg",
                "LoadBalancer",
                &ranges(json!(["::/0"])),
                true,
            )],
            &whole,
            &none,
            ("public", kept("public")),
        ),
        (
            "an empty range",
            vec![pg_service("pg", "LoadBalancer", &ranges(json!([""])), true)],
            &whole,
            &none,
            ("public", kept("public")),
        ),
        (
            "a range that is no range",
            vec![pg_service(
                "pg",
                "LoadBalancer",
                &ranges(json!(["203.0.113.0"])),
                true,
            )],
            &whole,
            &none,
            ("public", kept("public")),
        ),
        (
            "a narrow range beside 0.0.0.0/0",
            vec![pg_service(
                "pg",
                "LoadBalancer",
                &ranges(json!(["203.0.113.0/24", "0.0.0.0/0"])),
                true,
            )],
            &whole,
            &none,
            ("public", kept("public")),
        ),
        (
            "everyone's range, no address yet",
            vec![pg_service(
                "pg",
                "LoadBalancer",
                &ranges(json!(["0.0.0.0/0"])),
                false,
            )],
            &whole,
            &none,
            ("unknown", kept("unknown")),
        ),
        (
            "a load balancer with an address",
            vec![pg_service("pg", "LoadBalancer", &none, true)],
            &whole,
            &none,
            ("public", kept("public")),
        ),
        (
            "a load balancer waiting for one",
            vec![pg_service("pg", "LoadBalancer", &none, false)],
            &whole,
            &none,
            ("unknown", kept("unknown")),
        ),
        (
            "a node port",
            vec![pg_service("pg", "NodePort", &none, false)],
            &whole,
            &none,
            ("unknown", kept("unknown")),
        ),
        (
            "the widest of two",
            vec![
                pg_service("pg", "ClusterIP", &none, false),
                pg_service("pg-lb", "LoadBalancer", &none, true),
            ],
            &whole,
            &none,
            ("public", kept("public")),
        ),
        (
            "a public external IP",
            vec![pg_service(
                "pg",
                "ClusterIP",
                &external(json!(["203.0.113.5"])),
                false,
            )],
            &whole,
            &none,
            ("public", kept("public")),
        ),
        (
            "a private external IP",
            vec![pg_service(
                "pg",
                "ClusterIP",
                &external(json!(["10.0.0.5"])),
                false,
            )],
            &whole,
            &none,
            ("private", gone.clone()),
        ),
        (
            "a shared external IP",
            vec![pg_service(
                "pg",
                "ClusterIP",
                &external(json!(["100.64.0.9"])),
                false,
            )],
            &whole,
            &none,
            ("private", gone.clone()),
        ),
        (
            "an external IP that is no address",
            vec![pg_service(
                "pg",
                "ClusterIP",
                &external(json!(["not-an-ip"])),
                false,
            )],
            &whole,
            &none,
            ("unknown", kept("unknown")),
        ),
        (
            "the host's network",
            vec![pg_service("pg", "ClusterIP", &none, false)],
            &whole,
            &host_network,
            ("unknown", kept("unknown")),
        ),
        (
            "a host port",
            vec![pg_service("pg", "ClusterIP", &none, false)],
            &whole,
            &host_port,
            ("unknown", kept("unknown")),
        ),
        // Not read: unknown for want of a read, so no `port.public` (develop gave none); the
        // info note says why (checked below).
        (
            "Services not read",
            vec![],
            &not_read,
            &none,
            ("unknown", gone.clone()),
        ),
        (
            "Services read in another namespace only",
            vec![pg_service("pg", "ClusterIP", &none, false)],
            &other,
            &none,
            ("unknown", gone.clone()),
        ),
        (
            "Services not read, on the host's network (S1, S4)",
            vec![],
            &not_read,
            &host_network,
            ("unknown", kept("unknown")),
        ),
        (
            "Services read in its namespace",
            vec![pg_service("pg", "ClusterIP", &none, false)],
            &shop,
            &none,
            ("private", gone.clone()),
        ),
        // A read that is not whole (cut, a namespace forbidden, or not the
        // database's) still holds what it saw: a seen Service that makes it reachable gives
        // what it proves, with `port.public`; one that does not leaves it `unknown` for want
        // of a read.
        (
            "Services not read whole, a public load balancer seen",
            vec![pg_service("pg", "LoadBalancer", &none, true)],
            &not_read,
            &none,
            ("public", kept("public")),
        ),
        (
            "Services read in another namespace, a public load balancer seen",
            vec![pg_service("pg", "LoadBalancer", &none, true)],
            &other,
            &none,
            ("public", kept("public")),
        ),
        (
            "Services not read whole, a node port seen",
            vec![pg_service("pg", "NodePort", &none, false)],
            &not_read,
            &none,
            ("unknown", kept("unknown")),
        ),
        (
            "Services read in another namespace, a node port seen",
            vec![pg_service("pg", "NodePort", &none, false)],
            &other,
            &none,
            ("unknown", kept("unknown")),
        ),
        (
            "Services not read whole, a ClusterIP seen",
            vec![pg_service("pg", "ClusterIP", &none, false)],
            &not_read,
            &none,
            ("unknown", gone.clone()),
        ),
        (
            "Services not read whole, a narrow load balancer seen",
            vec![pg_service(
                "pg",
                "LoadBalancer",
                &narrow_no_node_ports,
                true,
            )],
            &not_read,
            &none,
            ("unknown", gone.clone()),
        ),
        // A stateful set's usual headless Service beside a public load balancer,
        // under a read that is not whole: what the load balancer proves.
        (
            "Services not read whole, a headless ClusterIP and a public load balancer",
            vec![
                pg_service("pg", "ClusterIP", &headless, false),
                pg_service("pg-lb", "LoadBalancer", &none, true),
            ],
            &not_read,
            &none,
            ("public", kept("public")),
        ),
    ];
    for (what, services, read, pod, want) in rows {
        let (exposure, public) = pg_verdict(&services, read, pod);
        assert_eq!((exposure.as_str(), public), (want.0, want.1), "{what}");
    }
    // The info note goes exactly where the Services were not read whole, no Service seen makes
    // the database reachable, and nothing else is known.
    let unread = |services: &[Value], read: &map::ServicesRead, pod: &Value| {
        pg_database(services, read, pod)
            .notes
            .iter()
            .filter(|n| n.code == ever_one_discovery_api::exposure::UNREAD)
            .map(|n| n.level)
            .collect::<Vec<_>>()
    };
    let info = vec![ever_one_discovery_api::inventory::Level::Info];
    assert_eq!(unread(&[], &not_read, &none), info, "not read");
    assert_eq!(unread(&[], &other, &none), info, "another namespace");
    assert!(
        unread(&[], &not_read, &host_network).is_empty(),
        "a known reason"
    );
    assert!(unread(&[], &whole, &none).is_empty(), "read whole");
    assert!(
        unread(&[], &shop, &none).is_empty(),
        "read in its namespace"
    );
    let lb = [pg_service("pg", "LoadBalancer", &none, true)];
    let node_port = [pg_service("pg", "NodePort", &none, false)];
    let cluster_ip = [pg_service("pg", "ClusterIP", &none, false)];
    let narrow_lb = [pg_service(
        "pg",
        "LoadBalancer",
        &narrow_no_node_ports,
        true,
    )];
    // One Service seen that makes it reachable is enough, whatever else is seen.
    let headless_and_lb = [
        pg_service("pg", "ClusterIP", &headless, false),
        pg_service("pg-lb", "LoadBalancer", &none, true),
    ];
    for read in [&not_read, &other] {
        assert!(
            unread(&lb, read, &none).is_empty(),
            "a public load balancer seen"
        );
        assert!(
            unread(&headless_and_lb, read, &none).is_empty(),
            "a headless ClusterIP and a public load balancer seen"
        );
        assert!(
            unread(&node_port, read, &none).is_empty(),
            "a node port seen"
        );
        assert_eq!(unread(&cluster_ip, read, &none), info, "a ClusterIP seen");
        assert_eq!(unread(&narrow_lb, read, &none), info, "a narrow one seen");
    }
}

/// A scan reads the Services for the databases'
/// verdicts whatever the routes are, so a cluster with no route still sees a public load
/// balancer, with its `port.public` as before. A Services list it could not read (forbidden,
/// failed) leaves every database `unknown`, never `private`, with no `port.public` (develop gave
/// none) but the info note `exposure.unread`, and the place carries one line saying why: the
/// probe `k8s.workloads.services`.
#[tokio::test]
#[allow(
    clippy::too_many_lines,
    reason = "one scan per way the Services read can end"
)]
async fn a_scan_judges_a_database_by_the_services_it_read_whatever_the_routes() {
    use ever_one_discovery_api::exposure::UNREAD;
    use ever_one_discovery_api::inventory::Level;
    let lb = pg_service("pg", "LoadBalancer", &json!({}), true);
    let no_routes = move |services: Option<StatusCode>| {
        let lb = lb.clone();
        move |call: &Recorded| {
            let list =
                |items: Value| Some((StatusCode::OK, json!({ "items": items, "metadata": {} })));
            match call.path.as_str() {
                "/apis/apps/v1/statefulsets" => list(json!([database_set()])),
                "/api/v1/services" => match services {
                    None => list(json!([lb.clone()])),
                    Some(status) => {
                        Some((status, json!({ "kind": "Status", "code": status.as_u16() })))
                    }
                },
                _ => list(json!([])),
            }
        }
    };
    // The verdict, its `port.public` (level and verdict), and whether it carries the info note.
    let database = |inventory: &Inventory| {
        let db = inventory
            .item("database:postgres/k8s.workload:shop/StatefulSet/pg")
            .unwrap()
            .clone();
        let public = db.notes.iter().find(|n| n.code == "port.public").map(|n| {
            (
                n.level,
                n.data["exposure"].as_str().unwrap_or("").to_owned(),
            )
        });
        let unread = db
            .notes
            .iter()
            .any(|n| n.code == UNREAD && n.level == Level::Info);
        (
            db.attrs["exposure"].as_str().unwrap_or("").to_owned(),
            public,
            unread,
        )
    };
    // The place's line for the Services, when it carries one.
    let line = |inventory: &Inventory| {
        inventory
            .probes
            .iter()
            .find(|p| p.id == "k8s.workloads.services")
            .map(|p| (p.status, p.note.clone().unwrap_or_default()))
    };
    let fake = FakeApiServer::new();
    let client = client_of(&fake).await;
    for request in [
        ScanRequest::default(),
        ScanRequest {
            probes: vec![map::P_WORKLOADS.into()],
            ..ScanRequest::default()
        },
    ] {
        // No route anywhere: the load balancer is read all the same, and noted as before.
        fake.answer_with(no_routes(None));
        let scanned = scan_cluster(&client, &Place::default(), &request).await;
        assert_eq!(
            database(&scanned.inventory),
            (
                "public".to_owned(),
                Some((Level::Critical, "public".to_owned())),
                false
            )
        );
        assert_eq!(line(&scanned.inventory), None, "read whole: no line");
        assert!(
            fake.take().iter().any(|c| c.path == "/api/v1/services"),
            "the Services are read with no route"
        );
        // Forbidden, or failed: nothing proves the database private, and nothing is seen that
        // would make it reachable, so the info note stands in for `port.public`.
        for (status, said, why) in [
            (
                StatusCode::FORBIDDEN,
                ProbeStatus::Skipped,
                "the credential may not list services",
            ),
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                ProbeStatus::Failed,
                "500",
            ),
        ] {
            fake.answer_with(no_routes(Some(status)));
            let scanned = scan_cluster(&client, &Place::default(), &request).await;
            assert_eq!(
                database(&scanned.inventory),
                ("unknown".to_owned(), None, true),
                "{status}"
            );
            let (probe, note) = line(&scanned.inventory).unwrap();
            assert_eq!(probe, said, "{status}");
            assert!(note.contains(why), "{status}: {note}");
            assert!(
                note.contains("whether the databases are reachable from outside is not known"),
                "{note}"
            );
        }
    }
    // The control: Services read whole and none selects it, so it is private and not noted.
    fake.answer_with(|call: &Recorded| {
        let list = |items: Value| Some((StatusCode::OK, json!({ "items": items, "metadata": {} })));
        match call.path.as_str() {
            "/apis/apps/v1/statefulsets" => list(json!([database_set()])),
            _ => list(json!([])),
        }
    });
    let scanned = scan_cluster(&client, &Place::default(), &ScanRequest::default()).await;
    assert_eq!(
        database(&scanned.inventory),
        ("private".to_owned(), None, false)
    );
    assert_eq!(line(&scanned.inventory), None);
}

/// A Services read that is not whole still counts what it
/// saw. The credential reads Services namespace by namespace and `billing` is forbidden, so no
/// namespace is read whole; `shop` holds the database's Service. A public load balancer there
/// keeps the database `public` with its critical `port.public`, a node port `unknown` with
/// it, and a `ClusterIP` leaves it `unknown` for want of a read, with the info note. The place's
/// line is the namespaced read's, `k8s.workloads.services.namespaced`.
#[tokio::test]
async fn a_services_read_cut_short_counts_the_services_it_saw() {
    use ever_one_discovery_api::exposure::UNREAD;
    use ever_one_discovery_api::inventory::Level;
    let none = json!({});
    let place = Place {
        precreated: vec!["shop".into(), "billing".into()],
        groups: Vec::new(),
    };
    let fake = FakeApiServer::new();
    let client = client_of(&fake).await;
    let critical = |verdict: &str| Some((Level::Critical, verdict.to_owned()));
    for (service, exposure, public, unread) in [
        (
            pg_service("pg", "LoadBalancer", &none, true),
            "public",
            critical("public"),
            false,
        ),
        (
            pg_service("pg", "NodePort", &none, false),
            "unknown",
            critical("unknown"),
            false,
        ),
        (
            pg_service("pg", "ClusterIP", &none, false),
            "unknown",
            None,
            true,
        ),
    ] {
        let kind = service["spec"]["type"].as_str().unwrap_or("").to_owned();
        fake.answer_with(move |call: &Recorded| {
            let list =
                |items: Value| Some((StatusCode::OK, json!({ "items": items, "metadata": {} })));
            match call.path.as_str() {
                "/apis/apps/v1/statefulsets" => list(json!([database_set()])),
                "/api/v1/namespaces/shop/services" => list(json!([service.clone()])),
                "/api/v1/services" | "/api/v1/namespaces/billing/services" => {
                    Some((StatusCode::FORBIDDEN, json!({ "kind": "Status" })))
                }
                _ => list(json!([])),
            }
        });
        let scanned = scan_cluster(&client, &place, &ScanRequest::default()).await;
        let db = scanned
            .inventory
            .item("database:postgres/k8s.workload:shop/StatefulSet/pg")
            .unwrap()
            .clone();
        let noted = db.notes.iter().find(|n| n.code == "port.public").map(|n| {
            (
                n.level,
                n.data["exposure"].as_str().unwrap_or("").to_owned(),
            )
        });
        assert_eq!(
            (
                db.attrs["exposure"].as_str().unwrap_or(""),
                noted,
                db.notes.iter().any(|n| n.code == UNREAD),
            ),
            (exposure, public, unread),
            "{kind}"
        );
        let line = report(&scanned.inventory, "k8s.workloads.services.namespaced");
        assert_eq!(line.status, ProbeStatus::Failed, "{kind}");
        let said = line.note.clone().unwrap_or_default();
        assert!(said.contains("read in 1 of 2 namespaces"), "{said}");
        assert!(
            said.contains("whether the databases are reachable from outside is not known"),
            "{said}"
        );
    }
}

/// A namespace whose Services list fails this time keeps what the
/// others listed. `shop` holds the database's public load balancer and `billing` answers 500:
/// the database stays `public` with its critical `port.public`, the namespaced line fails with
/// the reason, and the routes are left as they were, as after a failed list.
#[tokio::test]
async fn a_namespace_whose_services_fail_keeps_what_the_others_listed() {
    use ever_one_discovery_api::exposure::UNREAD;
    use ever_one_discovery_api::inventory::Level;
    let place = Place {
        precreated: vec!["shop".into(), "billing".into()],
        groups: Vec::new(),
    };
    let fake = FakeApiServer::new();
    let base = cluster(&["/api/v1/services"]);
    fake.answer_with(move |call: &Recorded| match call.path.as_str() {
        "/api/v1/namespaces/shop/services" => Some((
            StatusCode::OK,
            json!({ "items": [
                pg_service("pg", "LoadBalancer", &json!({}), true),
                web_service()
            ], "metadata": {} }),
        )),
        "/api/v1/namespaces/billing/services" => Some((
            StatusCode::INTERNAL_SERVER_ERROR,
            json!({ "kind": "Status" }),
        )),
        _ => base(call),
    });
    let client = client_of(&fake).await;
    let scanned = scan_cluster(&client, &place, &ScanRequest::default()).await;
    let db = scanned
        .inventory
        .item("database:postgres/k8s.workload:shop/StatefulSet/pg")
        .unwrap()
        .clone();
    let noted = db.notes.iter().find(|n| n.code == "port.public").map(|n| {
        (
            n.level,
            n.data["exposure"].as_str().unwrap_or("").to_owned(),
        )
    });
    assert_eq!(
        (
            db.attrs["exposure"].as_str().unwrap_or(""),
            noted,
            db.notes.iter().any(|n| n.code == UNREAD),
        ),
        (
            "public",
            Some((Level::Critical, "public".to_owned())),
            false
        )
    );
    let line = report(&scanned.inventory, "k8s.workloads.services.namespaced");
    assert_eq!(line.status, ProbeStatus::Failed);
    let said = line.note.clone().unwrap_or_default();
    assert!(said.contains("read in 1 of 2 namespaces"), "{said}");
    assert!(
        said.contains("the API server answered 500 listing services"),
        "{said}"
    );
    let routes = report(&scanned.inventory, "k8s.routes.ingresses");
    assert_eq!(routes.status, ProbeStatus::Failed, "{routes:?}");
    assert!(
        routes
            .note
            .as_deref()
            .is_some_and(|note| note.contains("left as they were")),
        "{routes:?}"
    );
    assert!(
        scanned.inventory.items.iter().all(|i| i.kind != ROUTE),
        "no route without its links this time"
    );
}

/// Only the Services keep a partial list. A namespace whose
/// Deployments list fails this time, or that the budget runs out before, makes the whole
/// collection that failure: `shop`'s Deployment is not reported, so the probe
/// has not looked at the place, and the next good scan's first look at `billing`'s is quiet
/// rather than a `found` for each. The stand-in never gives the slow answer.
#[tokio::test]
async fn a_namespace_that_fails_fails_every_collection_but_the_services_whole() {
    for slow in [false, true] {
        let place = Place {
            precreated: vec!["shop".into(), "billing".into()],
            groups: Vec::new(),
        };
        let fake = FakeApiServer::new();
        let base = cluster(&["/apis/apps/v1/deployments", "/api/v1/services"]);
        fake.answer_with(move |call: &Recorded| match call.path.as_str() {
            "/apis/apps/v1/namespaces/shop/deployments" => Some((
                StatusCode::OK,
                json!({ "items": [deployment()], "metadata": {} }),
            )),
            "/api/v1/namespaces/shop/services" => Some((
                StatusCode::OK,
                json!({ "items": [web_service()], "metadata": {} }),
            )),
            "/apis/apps/v1/namespaces/billing/deployments"
            | "/api/v1/namespaces/billing/services" => Some((
                StatusCode::INTERNAL_SERVER_ERROR,
                json!({ "kind": "Status" }),
            )),
            _ => base(call),
        });
        if slow {
            fake.hold("/apis/apps/v1/namespaces/billing/deployments");
        }
        let client = client_of(&fake).await;
        let request = ScanRequest {
            probes: vec![map::P_WORKLOADS.into()],
            // Only the slow scan is to run out of time.
            budget_ms: slow.then_some(2_000),
            ..ScanRequest::default()
        };
        let scanned = scan_cluster(&client, &place, &request).await;
        let line = report(&scanned.inventory, "k8s.workloads.deployments");
        let (status, said) = if slow {
            (ProbeStatus::TimedOut, "the scan's time budget ran out")
        } else {
            (ProbeStatus::Failed, "the API server answered 500 listing")
        };
        assert_eq!(line.status, status, "{line:?}");
        assert!(
            line.note.as_deref().is_some_and(|note| note.contains(said)),
            "{line:?}"
        );
        assert!(
            scanned
                .inventory
                .probes
                .iter()
                .all(|p| p.id != "k8s.workloads.deployments.namespaced"),
            "{:?}",
            scanned.inventory.probes
        );
        assert!(
            scanned
                .inventory
                .item("k8s.workload:shop/Deployment/web")
                .is_none(),
            "no partial look (slow: {slow})"
        );
        if !slow {
            // The Services, read the same way, keep what `shop` listed.
            let line = report(&scanned.inventory, "k8s.workloads.services.namespaced");
            assert_eq!(line.status, ProbeStatus::Failed, "{line:?}");
            assert!(
                line.note
                    .as_deref()
                    .is_some_and(|note| note.contains("read in 1 of 2 namespaces")),
                "{line:?}"
            );
        }
    }
}

/// A Services read that read no namespace, one failing and the other
/// forbidden, is that failure: the line `k8s.workloads.services` fails with the reason, and the
/// routes are left as they were (were it "forbidden", the routes would lose their links and each
/// would tell a change).
#[tokio::test]
async fn a_services_read_that_read_no_namespace_is_its_failure() {
    let place = Place {
        precreated: vec!["shop".into(), "billing".into()],
        groups: Vec::new(),
    };
    let fake = FakeApiServer::new();
    let base = cluster(&["/api/v1/services", "/api/v1/namespaces/billing/services"]);
    fake.answer_with(move |call: &Recorded| match call.path.as_str() {
        "/api/v1/namespaces/shop/services" => Some((
            StatusCode::INTERNAL_SERVER_ERROR,
            json!({ "kind": "Status" }),
        )),
        _ => base(call),
    });
    let client = client_of(&fake).await;
    let scanned = scan_cluster(&client, &place, &ScanRequest::default()).await;
    let line = report(&scanned.inventory, "k8s.workloads.services");
    assert_eq!(line.status, ProbeStatus::Failed, "{line:?}");
    assert!(
        line.note
            .as_deref()
            .is_some_and(|note| note.contains("the API server answered 500 listing services")),
        "{line:?}"
    );
    let routes = report(&scanned.inventory, "k8s.routes.ingresses");
    assert_eq!(routes.status, ProbeStatus::Failed, "{routes:?}");
    assert!(
        routes
            .note
            .as_deref()
            .is_some_and(|note| note.contains("left as they were")),
        "{routes:?}"
    );
    assert!(
        scanned.inventory.items.iter().all(|i| i.kind != ROUTE),
        "no route without its links this time"
    );
}

/// A Services read whose budget runs out after `shop` keeps
/// what `shop` listed (its public load balancer keeps the database `public`), and its line ends
/// `TimedOut` saying so; when `billing` failed before the budget ran out at `audit`, the line
/// fails and says both. The stand-in never gives the last namespace's answer.
#[tokio::test]
async fn a_services_read_out_of_time_keeps_what_it_listed_and_says_why() {
    // Two seconds, and once more a minute when that fails: a machine that stood still for two
    // seconds before `shop` was listed had no time left to list it.
    let short = tokio::task::LocalSet::new();
    let first = short
        .run_until(async { tokio::task::spawn_local(a_services_read_of(2_000)).await })
        .await;
    if first.is_err() {
        a_services_read_of(60_000).await;
    }
}

/// The test above, with a scan's budget of `budget_ms`.
async fn a_services_read_of(budget_ms: u64) {
    use ever_one_discovery_api::inventory::Level;
    for (namespaces, status, said) in [
        (
            vec!["shop", "billing"],
            ProbeStatus::TimedOut,
            vec![
                "read in 1 of 2 namespaces",
                "the scan's time budget ran out",
            ],
        ),
        (
            vec!["shop", "billing", "audit"],
            ProbeStatus::Failed,
            vec![
                "read in 1 of 3 namespaces",
                "the API server answered 500 listing services",
                "the scan's time budget ran out",
            ],
        ),
    ] {
        let place = Place {
            precreated: namespaces.iter().map(|n| (*n).to_owned()).collect(),
            groups: Vec::new(),
        };
        let last = format!(
            "/api/v1/namespaces/{}/services",
            namespaces.last().copied().unwrap_or_default()
        );
        let fake = FakeApiServer::new();
        let base = cluster(&["/api/v1/services"]);
        fake.hold(last);
        fake.answer_with(move |call: &Recorded| match call.path.as_str() {
            "/api/v1/namespaces/shop/services" => Some((
                StatusCode::OK,
                json!({ "items": [pg_service("pg", "LoadBalancer", &json!({}), true)],
                        "metadata": {} }),
            )),
            "/api/v1/namespaces/billing/services" => Some((
                StatusCode::INTERNAL_SERVER_ERROR,
                json!({ "kind": "Status" }),
            )),
            _ => base(call),
        });
        let client = client_of(&fake).await;
        let request = ScanRequest {
            probes: vec![map::P_WORKLOADS.into()],
            budget_ms: Some(budget_ms),
            ..ScanRequest::default()
        };
        let scanned = scan_cluster(&client, &place, &request).await;
        let db = scanned
            .inventory
            .item("database:postgres/k8s.workload:shop/StatefulSet/pg")
            .unwrap()
            .clone();
        let noted = db.notes.iter().find(|n| n.code == "port.public").map(|n| {
            (
                n.level,
                n.data["exposure"].as_str().unwrap_or("").to_owned(),
            )
        });
        assert_eq!(
            (db.attrs["exposure"].as_str().unwrap_or(""), noted),
            ("public", Some((Level::Critical, "public".to_owned()))),
            "{namespaces:?}"
        );
        let line = report(&scanned.inventory, "k8s.workloads.services.namespaced");
        assert_eq!(line.status, status, "{namespaces:?}: {line:?}");
        let note = line.note.clone().unwrap_or_default();
        for words in said {
            assert!(note.contains(words), "{namespaces:?}: {note}");
        }
    }
}

#[test]
fn a_release_comes_from_its_records_labels_and_never_from_their_data() {
    let records = vec![
        release_record(1, "superseded"),
        release_record(2, "deployed"),
    ];
    let releases = map::releases(&records);
    assert_eq!(releases.len(), 1, "one release, at its newest revision");
    let release = &releases[0];
    assert_eq!(release.key, "k8s.release:shop/shop");
    assert_eq!(release.kind, RELEASE);
    assert_eq!(release.attrs["revision"], 2);
    assert_eq!(release.attrs["status"], "deployed");
    assert_eq!(release.state, State::Running);
    // A record that is not Helm's is not a release.
    let mut other = release_record(3, "deployed");
    other["metadata"]["labels"]["owner"] = json!("someone");
    assert_eq!(map::releases(&[other]).len(), 0);

    // The chart comes from its workloads' label; the data never appears anywhere.
    let web = map::workload("Deployment", &deployment()).unwrap();
    let items = map::assemble(
        vec![web],
        releases,
        Vec::new(),
        &[],
        &map::ServicesRead::Cluster,
        Vec::new(),
        Vec::new(),
    );
    let text = serde_json::to_string(&items).unwrap();
    assert!(
        !text.contains(DATA_SENTINEL),
        "a record's data reached an item"
    );
    // The control: the release's name and chart are there.
    assert!(text.contains("k8s.release:shop/shop"));
    assert_eq!(
        by_key(&items, "k8s.release:shop/shop").attrs["chart"],
        "shop-1.4.2"
    );
}

#[test]
fn routes_go_to_the_workloads_behind_their_services() {
    let web = map::workload("Deployment", &deployment()).unwrap();
    let pg = map::workload("StatefulSet", &database_set()).unwrap();
    let services = vec![map::service(&web_service()).unwrap()];
    let routes = vec![
        map::ingress(&ingress()).unwrap(),
        map::http_route(&http_route()).unwrap(),
    ];
    let items = map::assemble(
        vec![web, pg],
        Vec::new(),
        routes,
        &services,
        &map::ServicesRead::Cluster,
        Vec::new(),
        Vec::new(),
    );
    let ing = by_key(&items, "k8s.route:shop/ingress/web");
    assert_eq!(ing.kind, ROUTE);
    assert_eq!(ing.attrs["api"], "ingress");
    assert_eq!(ing.attrs["class"], "nginx");
    assert_eq!(ing.attrs["hosts"], json!(["shop.example.com"]));
    assert_eq!(ing.attrs["tls"], json!(["shop.example.com"]));
    assert_eq!(ing.attrs["paths"][0]["service"], "web");
    assert_eq!(ing.attrs["paths"][0]["port"], 80);
    // The Service selects the web pods, not the database's; a backend with no Service links to
    // nothing.
    assert_eq!(
        linked(ing, rel::ROUTES_TO),
        ["k8s.workload:shop/Deployment/web"]
    );
    assert!(
        !serde_json::to_string(ing).unwrap().contains("shop-tls"),
        "no TLS Secret name"
    );
    let api = by_key(&items, "k8s.route:shop/httproute/api");
    assert_eq!(api.attrs["api"], "gateway");
    assert_eq!(api.attrs["parents"], json!(["edge/public"]));
    assert_eq!(
        api.attrs["paths"],
        json!([{ "path": "/v1", "service": "web", "port": 8080 }])
    );
    assert_eq!(
        linked(api, rel::ROUTES_TO),
        ["k8s.workload:shop/Deployment/web"]
    );
    // The control: a Service whose selector matches nothing links nothing.
    let web = map::workload("Deployment", &deployment()).unwrap();
    let mut other = web_service();
    other["spec"]["selector"] = json!({ "app": "elsewhere" });
    let items = map::assemble(
        vec![web],
        Vec::new(),
        vec![map::ingress(&ingress()).unwrap()],
        &[map::service(&other).unwrap()],
        &map::ServicesRead::Cluster,
        Vec::new(),
        Vec::new(),
    );
    assert_eq!(
        linked(by_key(&items, "k8s.route:shop/ingress/web"), rel::ROUTES_TO),
        Vec::<String>::new()
    );
}

#[test]
fn a_cron_job_and_a_claim_say_their_configuration() {
    let job = map::cron_job(&cron_job()).unwrap();
    assert_eq!(job.key, "k8s.job:shop/nightly");
    assert_eq!(job.kind, JOB);
    assert_eq!(job.attrs["schedule"], "0 3 * * *");
    assert_eq!(job.attrs["suspend"], true);
    assert_eq!(job.attrs["time_zone"], "Europe/Madrid");
    assert_eq!(job.attrs["images"], json!(["postgres:16.4"]));
    assert_eq!(job.state, State::Stopped, "suspended");
    assert!(!serde_json::to_string(&job).unwrap().contains(ENV_SENTINEL));

    let pvc = map::claim(&claim("uploads")).unwrap();
    assert_eq!(pvc.key, "k8s.claim:shop/uploads");
    assert_eq!(pvc.kind, CLAIM);
    assert_eq!(pvc.attrs["storage_class"], "standard");
    assert_eq!(pvc.attrs["size"], "10Gi");
    assert_eq!(pvc.attrs["access_modes"], json!(["ReadWriteOnce"]));
    assert_eq!(pvc.attrs["volume"], "pv-uploads");
    assert_eq!(pvc.attrs["phase"], "Bound");
}

#[test]
fn every_kind_is_registered_once_and_only_status_is_offered() {
    let kinds = ItemKinds::new();
    super::register_kinds(&kinds);
    for spec in super::KINDS {
        assert_eq!(kinds.get(spec.id), Some(*spec));
        assert!(spec.adoptable || spec.verbs.is_empty(), "{}", spec.id);
    }
    let source = super::ClusterSource(std::sync::Arc::default());
    for kind in [WORKLOAD, RELEASE, ROUTE, JOB, "database"] {
        assert_eq!(source.verbs(kind), vec![Verb::Status], "{kind}");
        assert_eq!(source.verbs_note(kind), Some(super::VERBS_NOTE));
    }
    // The control: a kind of another source gets nothing from this one.
    assert_eq!(
        source.verbs("container"),
        Vec::<ever_one_discovery_api::Verb>::new()
    );
    assert_eq!(source.verbs_note("container"), None);
}

/// A cluster that answers every list a scan makes; `refuse` lists are answered 403.
fn cluster(
    refuse: &'static [&'static str],
) -> impl Fn(&Recorded) -> Option<(StatusCode, Value)> + Send + Sync + 'static {
    move |call: &Recorded| {
        let list = |items: Value| Some((StatusCode::OK, json!({ "items": items, "metadata": {} })));
        if refuse.iter().any(|r| call.path == *r) {
            return Some((
                StatusCode::FORBIDDEN,
                json!({ "kind": "Status", "code": 403 }),
            ));
        }
        match call.path.as_str() {
            "/apis/apps/v1/deployments" => list(json!([deployment()])),
            "/apis/apps/v1/statefulsets" => list(json!([database_set()])),
            "/api/v1/secrets" => list(json!([
                release_record(1, "superseded"),
                release_record(2, "deployed")
            ])),
            "/apis/networking.k8s.io/v1/ingresses" => list(json!([ingress()])),
            "/apis/gateway.networking.k8s.io/v1/httproutes" => list(json!([http_route()])),
            "/api/v1/services" => list(json!([web_service()])),
            "/apis/batch/v1/cronjobs" => list(json!([cron_job()])),
            "/api/v1/persistentvolumeclaims" => list(json!([claim("uploads"), claim("data-pg-0")])),
            _ => list(json!([])),
        }
    }
}

async fn client_of(fake: &FakeApiServer) -> Client {
    Client::new(reqwest::Client::new(), fake.serve().await, "t")
}

fn report<'a>(inventory: &'a Inventory, id: &str) -> &'a ProbeReport {
    inventory
        .probes
        .iter()
        .find(|p| p.id == id)
        .unwrap_or_else(|| panic!("no report {id} in {:?}", inventory.probes))
}

/// The platform's rule (spec 080 decision 17, `discovery::compare`): a key the scan did not
/// carry ages only when the inventory is whole and the probe that reported it ran `ok`.
fn may_age(item: &Item, next: &Inventory) -> bool {
    !next.truncated
        && next
            .probes
            .iter()
            .any(|p| p.id == item.probe && p.status == ProbeStatus::Ok)
}

/// The items of `before` that `after` does not carry and that it would age.
fn aged(before: &Inventory, after: &Inventory) -> Vec<String> {
    before
        .items
        .iter()
        .filter(|i| after.item(&i.key).is_none() && may_age(i, after))
        .map(|i| i.key.clone())
        .collect()
}

#[tokio::test]
async fn a_scan_reads_every_collection_with_list_calls_only_and_links_what_it_found() {
    let fake = FakeApiServer::new();
    fake.answer_with(cluster(&[]));
    let client = client_of(&fake).await;
    let scanned = scan_cluster(&client, &Place::default(), &ScanRequest::default()).await;
    assert!(!scanned.unreachable);
    let inventory = scanned.inventory.validate().unwrap();
    let statuses: Vec<(&str, ProbeStatus, u32)> = inventory
        .probes
        .iter()
        .map(|p| (p.id.as_str(), p.status, p.items))
        .collect();
    assert_eq!(
        statuses,
        [
            ("k8s.workloads.deployments", ProbeStatus::Ok, 1),
            ("k8s.workloads.statefulsets", ProbeStatus::Ok, 1),
            ("k8s.workloads.daemonsets", ProbeStatus::Ok, 0),
            ("k8s.releases.secrets", ProbeStatus::Ok, 1),
            ("k8s.routes.ingresses", ProbeStatus::Ok, 1),
            ("k8s.routes.httproutes", ProbeStatus::Ok, 1),
            ("k8s.jobs.cronjobs", ProbeStatus::Ok, 1),
            ("k8s.claims.persistentvolumeclaims", ProbeStatus::Ok, 2),
        ]
    );
    assert!(!inventory.truncated);
    let kinds: std::collections::BTreeSet<&str> =
        inventory.items.iter().map(|i| i.kind.as_str()).collect();
    assert_eq!(
        kinds.into_iter().collect::<Vec<_>>(),
        ["database", CLAIM, JOB, RELEASE, ROUTE, WORKLOAD]
    );
    let web = inventory.item("k8s.workload:shop/Deployment/web").unwrap();
    assert_eq!(web.probe, "k8s.workloads.deployments");
    assert_eq!(linked(web, rel::PART_OF), ["k8s.release:shop/shop"]);
    assert_eq!(linked(web, rel::MOUNTS), ["k8s.claim:shop/uploads"]);
    let database = inventory
        .item("database:postgres/k8s.workload:shop/StatefulSet/pg")
        .unwrap();
    assert_eq!(
        database.probe, "k8s.workloads.statefulsets",
        "a database ages with the list that saw its workload"
    );
    let route = inventory.item("k8s.route:shop/ingress/web").unwrap();
    assert_eq!(
        linked(route, rel::ROUTES_TO),
        ["k8s.workload:shop/Deployment/web"]
    );
    let text = serde_json::to_string(&inventory).unwrap();
    for absent in [DATA_SENTINEL, ENV_SENTINEL] {
        assert!(!text.contains(absent), "{absent} reached the inventory");
    }

    // Read only: every call a GET of a list; the Secrets read is Helm's records, metadata only.
    let calls = fake.take();
    assert!(calls.iter().all(|c| c.method == Method::GET), "{calls:?}");
    assert!(
        calls
            .iter()
            .all(|c| c.query.as_deref().unwrap_or("").starts_with("limit="))
    );
    assert!(
        !calls
            .iter()
            .any(|c| c.query.as_deref().unwrap_or("").contains("watch"))
    );
    let secrets: Vec<&Recorded> = calls
        .iter()
        .filter(|c| c.path.contains("secrets"))
        .collect();
    assert_eq!(secrets.len(), 1);
    assert_eq!(
        secrets[0].query.as_deref(),
        Some("limit=500&labelSelector=owner%3Dhelm")
    );
    assert_eq!(
        secrets[0].accept.as_deref(),
        Some(ever_one_k8s_apply::METADATA_LIST_ACCEPT)
    );
    assert!(
        !calls
            .iter()
            .any(|c| c.path.contains("configmaps") || c.path.ends_with("/pods")),
        "no ConfigMap, no pod is read"
    );
}

#[test]
fn a_metadata_only_reader_keeps_no_data_whatever_the_server_sent() {
    let kept = super::kept(&super::RELEASE_RECORDS, vec![release_record(2, "deployed")]);
    let text = serde_json::to_string(&kept).unwrap();
    assert!(!text.contains(DATA_SENTINEL), "{text}");
    assert!(!text.contains("helm.sh/release.v1"), "not even the type");
    // Controls: the labels stay, and a reader of whole objects keeps them whole.
    assert_eq!(kept[0]["metadata"]["labels"]["name"], "shop");
    let whole = super::kept(&super::DEPLOYMENTS, vec![deployment()]);
    assert_eq!(whole[0]["spec"]["replicas"], 3);
}

/// [`cluster`] with a `DaemonSet` called `agent` too.
fn cluster_with_agent(
    refuse: &'static [&'static str],
) -> impl Fn(&Recorded) -> Option<(StatusCode, Value)> + Send + Sync + 'static {
    let base = cluster(refuse);
    move |call: &Recorded| {
        if call.path == "/apis/apps/v1/daemonsets" && !refuse.contains(&call.path.as_str()) {
            let mut agent = deployment();
            agent["metadata"]["name"] = json!("agent");
            agent["status"] = json!({ "desiredNumberScheduled": 2, "numberReady": 2 });
            return Some((StatusCode::OK, json!({ "items": [agent], "metadata": {} })));
        }
        base(call)
    }
}

#[tokio::test]
async fn a_grant_that_goes_away_ages_nothing_it_used_to_show() {
    let fake = FakeApiServer::new();
    fake.answer_with(cluster_with_agent(&[]));
    let client = client_of(&fake).await;
    let full = scan_cluster(&client, &Place::default(), &ScanRequest::default())
        .await
        .inventory;
    assert_eq!(
        full.item("k8s.workload:shop/DaemonSet/agent")
            .unwrap()
            .probe,
        "k8s.workloads.daemonsets"
    );
    // Now the credential may no longer list daemon sets, nor cron jobs, while it still lists
    // deployments and stateful sets.
    fake.answer_with(cluster_with_agent(&[
        "/apis/apps/v1/daemonsets",
        "/apis/batch/v1/cronjobs",
    ]));
    let less = scan_cluster(&client, &Place::default(), &ScanRequest::default())
        .await
        .inventory;
    assert_eq!(
        report(&less, "k8s.workloads.daemonsets").status,
        ProbeStatus::Skipped
    );
    assert!(less.item("k8s.workload:shop/DaemonSet/agent").is_none());
    assert_eq!(
        report(&less, "k8s.jobs.cronjobs").status,
        ProbeStatus::Skipped
    );
    assert!(
        report(&less, "k8s.jobs.cronjobs")
            .note
            .as_deref()
            .unwrap()
            .contains("may not list cronjobs.batch")
    );
    assert!(less.item("k8s.job:shop/nightly").is_none());
    assert!(
        aged(&full, &less).is_empty(),
        "a list that could not be made ages nothing: {:?}",
        aged(&full, &less)
    );
    // The other collections still stand, and still age what really went (the control).
    assert_eq!(
        report(&less, "k8s.workloads.deployments").status,
        ProbeStatus::Ok
    );
    let base = cluster_with_agent(&[]);
    fake.answer_with(move |call: &Recorded| {
        if call.path == "/apis/apps/v1/deployments" {
            return Some((StatusCode::OK, json!({ "items": [], "metadata": {} })));
        }
        base(call)
    });
    let deleted = scan_cluster(&client, &Place::default(), &ScanRequest::default())
        .await
        .inventory;
    assert_eq!(aged(&full, &deleted), ["k8s.workload:shop/Deployment/web"]);
}

#[tokio::test]
async fn a_list_forbidden_cluster_wide_is_its_own_probe_in_the_prepared_namespaces() {
    let fake = FakeApiServer::new();
    let billing = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(true));
    let open = billing.clone();
    fake.answer_with(move |call: &Recorded| {
        let list = |items: Value| Some((StatusCode::OK, json!({ "items": items, "metadata": {} })));
        let mut other = deployment();
        other["metadata"]["namespace"] = json!("billing");
        other["metadata"]["name"] = json!("ledger");
        match call.path.as_str() {
            "/apis/apps/v1/namespaces/shop/deployments" => list(json!([deployment()])),
            "/apis/apps/v1/namespaces/billing/deployments"
                if open.load(std::sync::atomic::Ordering::SeqCst) =>
            {
                list(json!([other]))
            }
            "/apis/apps/v1/namespaces/shop/statefulsets"
            | "/apis/apps/v1/namespaces/billing/statefulsets"
            | "/apis/apps/v1/namespaces/shop/daemonsets"
            | "/apis/apps/v1/namespaces/billing/daemonsets" => list(json!([])),
            // Every cluster-wide list, and what the credential may not read, is refused.
            _ => Some((StatusCode::FORBIDDEN, json!({ "kind": "Status" }))),
        }
    });
    let client = client_of(&fake).await;
    let place = Place {
        precreated: vec!["shop".into(), "billing".into()],
        groups: Vec::new(),
    };
    let request = ScanRequest {
        probes: vec![map::P_WORKLOADS.into(), map::P_JOBS.into()],
        ..ScanRequest::default()
    };
    let both = scan_cluster(&client, &place, &request).await.inventory;
    assert_eq!(both.probes.len(), 5, "only the families asked for run");
    // The workloads read the Services for their databases' verdicts: none
    // is readable, so the place says so in their own line.
    assert_eq!(
        report(&both, "k8s.workloads.services").status,
        ProbeStatus::Skipped
    );
    let deployments = report(&both, "k8s.workloads.deployments.namespaced");
    assert_eq!(deployments.status, ProbeStatus::Ok);
    assert!(
        deployments
            .note
            .as_deref()
            .unwrap()
            .contains("read in 2 of 2 namespaces")
    );
    let web = both.item("k8s.workload:shop/Deployment/web").unwrap();
    assert_eq!(web.probe, "k8s.workloads.deployments.namespaced");
    assert!(
        both.item("k8s.workload:billing/Deployment/ledger")
            .is_some()
    );
    // Nothing readable anywhere: skipped.
    assert_eq!(
        report(&both, "k8s.jobs.cronjobs").status,
        ProbeStatus::Skipped
    );

    // The grant in `billing` goes: the namespaced probe fails, so `ledger` does not age.
    billing.store(false, std::sync::atomic::Ordering::SeqCst);
    let less = scan_cluster(&client, &place, &request).await.inventory;
    let deployments = report(&less, "k8s.workloads.deployments.namespaced");
    assert_eq!(deployments.status, ProbeStatus::Failed);
    assert!(
        deployments
            .note
            .as_deref()
            .unwrap()
            .contains("read in 1 of 2 namespaces")
    );
    assert!(
        less.item("k8s.workload:billing/Deployment/ledger")
            .is_none()
    );
    assert!(aged(&both, &less).is_empty(), "{:?}", aged(&both, &less));

    // What was seen cluster-wide never ages from a read of a few namespaces.
    let wide = {
        let mut inventory = both.clone();
        for item in &mut inventory.items {
            item.probe = "k8s.workloads.deployments".into();
        }
        inventory
    };
    assert_eq!(aged(&wide, &less), Vec::<String>::new());
}

#[tokio::test]
async fn the_managed_namespaces_are_found_by_their_label_and_a_failed_lookup_is_a_failure() {
    let fake = FakeApiServer::new();
    fake.answer_with(|call: &Recorded| {
        let list = |items: Value| Some((StatusCode::OK, json!({ "items": items, "metadata": {} })));
        match call.path.as_str() {
            "/api/v1/namespaces" => list(json!([{ "metadata": { "name": "one-shop-prod" } },
                                               { "metadata": { "name": "../bad" } }])),
            "/apis/apps/v1/namespaces/one-shop-prod/deployments" => list(json!([deployment()])),
            p if p.starts_with("/apis/apps/v1/namespaces/one-shop-prod/") => list(json!([])),
            _ => Some((StatusCode::FORBIDDEN, json!({ "kind": "Status" }))),
        }
    });
    let client = client_of(&fake).await;
    let request = ScanRequest {
        probes: vec![map::P_WORKLOADS.into()],
        ..ScanRequest::default()
    };
    let scanned = scan_cluster(&client, &Place::default(), &request).await;
    let calls = fake.take();
    let lookups: Vec<&Recorded> = calls
        .iter()
        .filter(|c| c.path == "/api/v1/namespaces")
        .collect();
    assert_eq!(lookups.len(), 1, "looked up once, then kept");
    assert_eq!(
        lookups[0].query.as_deref(),
        Some(format!("limit=500&{}", super::MANAGED_NAMESPACES).as_str())
    );
    assert!(
        !calls.iter().any(|c| c.path.contains("..")),
        "a namespace name never becomes another path"
    );
    assert_eq!(
        report(&scanned.inventory, "k8s.workloads.deployments.namespaced").status,
        ProbeStatus::Ok
    );

    // A lookup that fails is the collections' failure, not "may not list", and is asked again.
    fake.answer_with(|call: &Recorded| match call.path.as_str() {
        "/api/v1/namespaces" => Some((StatusCode::SERVICE_UNAVAILABLE, json!({}))),
        _ => Some((StatusCode::FORBIDDEN, json!({ "kind": "Status" }))),
    });
    let scanned = scan_cluster(&client, &Place::default(), &request).await;
    // The Services the workloads read for their databases' verdicts too.
    for collection in ["deployments", "statefulsets", "daemonsets", "services"] {
        let r = report(&scanned.inventory, &format!("k8s.workloads.{collection}"));
        assert_eq!(r.status, ProbeStatus::Failed, "{r:?}");
        assert!(
            r.note
                .as_deref()
                .unwrap()
                .contains("503 listing namespaces")
        );
    }
    let lookups = fake
        .take()
        .iter()
        .filter(|c| c.path == "/api/v1/namespaces")
        .count();
    assert_eq!(lookups, 4, "a failed lookup is not kept");
}

#[tokio::test]
async fn more_namespaces_than_are_read_cut_the_inventory_and_say_so() {
    let fake = FakeApiServer::new();
    fake.answer_with(|call: &Recorded| {
        if call.path.starts_with("/apis/apps/v1/namespaces/") {
            return Some((StatusCode::OK, json!({ "items": [], "metadata": {} })));
        }
        Some((StatusCode::FORBIDDEN, json!({ "kind": "Status" })))
    });
    let client = client_of(&fake).await;
    let request = ScanRequest {
        probes: vec!["k8s.workloads.deployments".into()],
        ..ScanRequest::default()
    };
    let few = Place {
        precreated: (0..3).map(|i| format!("ns-{i}")).collect(),
        groups: Vec::new(),
    };
    let scanned = scan_cluster(&client, &few, &request).await;
    assert!(!scanned.inventory.truncated, "the control");
    let many = Place {
        precreated: (0..=super::MAX_NAMESPACES)
            .map(|i| format!("ns-{i}"))
            .collect(),
        groups: Vec::new(),
    };
    let scanned = scan_cluster(&client, &many, &request).await;
    assert!(scanned.inventory.truncated, "nothing ages on a cut read");
    let r = report(&scanned.inventory, "k8s.workloads.deployments.namespaced");
    assert!(
        r.note.as_deref().unwrap().contains("only the first 50"),
        "{r:?}"
    );

    // The label lookup cut short (more managed namespaces than are read) says the same.
    fake.answer_with(|call: &Recorded| match call.path.as_str() {
        "/api/v1/namespaces" => Some((
            StatusCode::OK,
            json!({ "items": (0..60).map(|i| json!({ "metadata": { "name": format!("ns-{i}") } }))
                                    .collect::<Vec<_>>(), "metadata": {} }),
        )),
        p if p.starts_with("/apis/apps/v1/namespaces/") => {
            Some((StatusCode::OK, json!({ "items": [], "metadata": {} })))
        }
        _ => Some((StatusCode::FORBIDDEN, json!({ "kind": "Status" }))),
    });
    let scanned = scan_cluster(&client, &Place::default(), &request).await;
    assert!(scanned.inventory.truncated);
}

#[tokio::test]
async fn a_success_that_is_not_a_list_fails_its_probe_rather_than_emptying_it() {
    let fake = FakeApiServer::new();
    fake.answer_with(|call: &Recorded| {
        if call.path == "/apis/apps/v1/deployments" {
            return Some((StatusCode::OK, json!({ "sign-in": "please" })));
        }
        cluster(&[])(call)
    });
    let client = client_of(&fake).await;
    let request = ScanRequest {
        probes: vec![map::P_WORKLOADS.into()],
        ..ScanRequest::default()
    };
    let scanned = scan_cluster(&client, &Place::default(), &request).await;
    let r = report(&scanned.inventory, "k8s.workloads.deployments");
    assert_eq!(r.status, ProbeStatus::Failed, "{r:?}");
    assert!(r.note.as_deref().unwrap().contains("is not a list"));
    // The control: the other collections read as usual.
    assert_eq!(
        report(&scanned.inventory, "k8s.workloads.statefulsets").status,
        ProbeStatus::Ok
    );
}

#[tokio::test]
async fn services_that_fail_leave_the_routes_as_they_were_and_forbidden_ones_unlink_them() {
    let fake = FakeApiServer::new();
    fake.answer_with(|call: &Recorded| {
        if call.path == "/api/v1/services" {
            return Some((StatusCode::INTERNAL_SERVER_ERROR, json!({})));
        }
        cluster(&[])(call)
    });
    let client = client_of(&fake).await;
    let request = ScanRequest {
        probes: vec![map::P_WORKLOADS.into(), map::P_ROUTES.into()],
        ..ScanRequest::default()
    };
    let scanned = scan_cluster(&client, &Place::default(), &request).await;
    let r = report(&scanned.inventory, "k8s.routes.ingresses");
    assert_eq!(r.status, ProbeStatus::Failed);
    assert!(r.note.as_deref().unwrap().contains("left as they were"));
    assert!(
        scanned.inventory.items.iter().all(|i| i.kind != ROUTE),
        "no route without its links this time"
    );
    // Forbidden every time: the routes are there, without links, the same each scan.
    fake.answer_with(cluster(&["/api/v1/services"]));
    let scanned = scan_cluster(&client, &Place::default(), &request).await;
    let r = report(&scanned.inventory, "k8s.routes.ingresses");
    assert_eq!(r.status, ProbeStatus::Ok);
    assert!(r.note.as_deref().unwrap().contains("services not readable"));
    let route = scanned
        .inventory
        .item("k8s.route:shop/ingress/web")
        .unwrap();
    assert_eq!(linked(route, rel::ROUTES_TO), Vec::<String>::new());
}

#[tokio::test]
async fn an_unreachable_api_server_fails_every_probe_and_says_so() {
    // A port nothing listens on.
    let client = Client::new(reqwest::Client::new(), "http://127.0.0.1:9", "t");
    let scanned = scan_cluster(&client, &Place::default(), &ScanRequest::default()).await;
    assert!(scanned.unreachable);
    assert!(
        scanned
            .inventory
            .probes
            .iter()
            .all(|p| p.status == ProbeStatus::Failed)
    );
}

#[tokio::test]
async fn status_reads_the_object_again_and_nothing_else() {
    let fake = FakeApiServer::new();
    fake.answer_with(|call: &Recorded| match call.path.as_str() {
        "/apis/apps/v1/namespaces/shop/deployments/web" => Some((StatusCode::OK, deployment())),
        "/apis/apps/v1/namespaces/shop/statefulsets/pg" => Some((StatusCode::OK, database_set())),
        _ => Some((StatusCode::NOT_FOUND, json!({ "kind": "Status" }))),
    });
    let client = client_of(&fake).await;
    let web = status(&client, "k8s.workload:shop/Deployment/web")
        .await
        .unwrap();
    assert_eq!(web["state"], "running");
    assert_eq!(web["notes"][0]["code"], map::DEGRADED);
    let db = status(
        &client,
        "database:postgres/k8s.workload:shop/StatefulSet/pg",
    )
    .await
    .unwrap();
    assert_eq!(
        db["state"], "running",
        "a database's state is its workload's"
    );
    let gone = status(&client, "k8s.job:shop/nightly").await.unwrap();
    assert_eq!(gone["state"], "gone");
    assert!(status(&client, "container:web").await.is_err());
    for crafted in [
        "k8s.workload:../Deployment/web",
        "k8s.workload:shop/Deployment/..",
        "k8s.workload:shop/Deployment/a/b",
        "k8s.job:shop/x?watch=1",
    ] {
        assert!(
            status(&client, crafted).await.is_err(),
            "{crafted}: a key never becomes another path"
        );
    }
    assert!(fake.take().iter().all(|c| c.method == Method::GET));
}

#[tokio::test]
async fn status_finds_an_item_whose_key_was_shortened_to_fit() {
    let namespace = "n".repeat(63);
    let name = format!("w{}", "x".repeat(250));
    let mut object = deployment();
    object["metadata"]["namespace"] = json!(namespace);
    object["metadata"]["name"] = json!(name);
    let key = key_of(WORKLOAD, &format!("{namespace}/Deployment/{name}"));
    assert_eq!(key.len(), ever_one_discovery_api::inventory::MAX_KEY);
    assert!(super::shortened(&key), "the precondition");
    let fake = FakeApiServer::new();
    let collection = format!("/apis/apps/v1/namespaces/{namespace}/deployments");
    let listed = collection.clone();
    let pg_name = format!("p{}", "x".repeat(250));
    let mut pg = object.clone();
    pg["metadata"]["name"] = json!(pg_name);
    pg["spec"]["template"]["spec"]["containers"] =
        json!([{ "name": "pg", "image": "postgres:16.4" }]);
    let database = key_of(
        "database",
        &format!(
            "postgres/{}",
            key_of(WORKLOAD, &format!("{namespace}/Deployment/{pg_name}"))
        ),
    );
    fake.answer_with(move |call: &Recorded| {
        (call.path == listed).then(|| {
            (
                StatusCode::OK,
                json!({ "items": [object.clone(), pg.clone()], "metadata": {} }),
            )
        })
    });
    let client = client_of(&fake).await;
    let found = status(&client, &key).await.unwrap();
    assert_eq!(found["state"], "running", "{found}");
    // The control: an unknown shortened key is gone, not another object.
    let other = format!("{}~0000000000000000", &key[..key.len() - 17]);
    assert_eq!(status(&client, &other).await.unwrap()["state"], "gone");
    // A database whose own key was shortened resolves through its workload.
    let db = status(&client, &database).await.unwrap();
    assert_eq!(db["attrs"]["images"], json!(["postgres:16.4"]), "{db}");
    let calls = fake.take();
    assert!(
        calls.iter().all(|c| c.path == collection),
        "listed, never read by a cut name"
    );
}

#[tokio::test]
async fn status_gives_up_when_the_api_server_never_answers() {
    // A server that accepts the connection and never answers.
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let held = tokio::spawn(async move {
        let mut open = Vec::new();
        while let Ok((socket, _)) = listener.accept().await {
            open.push(socket);
        }
    });
    let client = Client::new(reqwest::Client::new(), format!("http://{address}"), "t");
    let started = std::time::Instant::now();
    let answer = super::status_within(
        &client,
        "k8s.workload:shop/Deployment/web",
        std::time::Duration::from_millis(300),
    )
    .await;
    assert!(
        matches!(&answer, Err(SourceError::Offline(why)) if why.contains("in time")),
        "{answer:?}"
    );
    // The client has no limit of its own.
    assert!(started.elapsed() < std::time::Duration::from_mins(1));
    held.abort();
}
