//! Routes on a cluster (spec 028 / H07 decision 15): a workload's routes as Gateway API
//! `HTTPRoute`s attached to the cluster's Gateway, or as `Ingress`es of its ingress class.
//!
//! **A feature the controller cannot express is refused at plan, by name, never dropped.** The
//! matrix today:
//!
//! | Feature | Gateway API | Ingress (nginx) | Ingress (other) |
//! |---|---|---|---|
//! | hosts, path prefix | yes | yes | yes |
//! | server-sent events | yes (no buffering by default) | yes (buffering off, long timeouts) | yes |
//! | body limit | refused | yes (`proxy-body-size`) | refused |
//! | basic or platform sign-in | refused | refused | refused |
//!
//! TLS follows the cluster's mode ([`crate::tls`]); a host that would get no certificate is
//! refused like any other inexpressible feature.
//!
//! Each route object carries `one.ever.co/route` and the route's definition hash
//! (`one.ever.co/part-hash`), which is what an observation reports back.

use ever_one_deploy_api::workload::{Route, RouteAuth, Workload, canonical_json, sha256};
use serde_json::{Value, json};

use crate::names::{self, annotation, label};
use crate::standard::{Context, process_object_name};
use crate::tls;

/// How a cluster publishes routes.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum RouteApi {
    /// Gateway API: routes attach to this Gateway (`namespace`, `name`).
    Gateway {
        /// The Gateway's namespace.
        namespace: String,
        /// The Gateway's name.
        name: String,
    },
    /// Ingress, of this class (the cluster's default class when `None`).
    Ingress {
        /// The ingress class.
        class: Option<String>,
        /// The controller is ingress-nginx (its annotations express SSE and body limits).
        nginx: bool,
    },
    /// The cluster publishes no routes.
    #[default]
    None,
}

/// A route's definition hash: what the target reports it holds (the contract's part hash).
#[must_use]
pub fn route_hash(route: &Route) -> String {
    sha256(&canonical_json(
        &serde_json::to_value(route).unwrap_or(Value::Null),
    ))
}

fn route_object_name(route: &Route, cx: &Context) -> String {
    names::child_name(&cx.resource_name(), &format!("route-{}", route.name))
}

fn refusals(route: &Route, cx: &Context, api: &RouteApi, gated: bool) -> Vec<String> {
    let mut out = Vec::new();
    let at = format!("routes/{}", route.name);
    match api {
        RouteApi::None => out.push(format!(
            "{at}: the cluster publishes no routes (no gateway or ingress class)"
        )),
        RouteApi::Gateway { .. } if route.body_limit.is_some() => {
            out.push(format!(
                "{at}: a body limit is not expressible on the Gateway API"
            ));
        }
        RouteApi::Ingress { nginx: false, .. } if route.body_limit.is_some() => {
            out.push(format!(
                "{at}: a body limit needs ingress-nginx on this cluster"
            ));
        }
        _ => {}
    }
    if matches!(api, RouteApi::Ingress { .. })
        && let Err(no_certificate) = tls::ingress_tls(
            &route.name,
            &route_object_name(route, cx),
            &route.hosts,
            &cx.tls,
        )
    {
        out.push(no_certificate);
    }
    match route.auth {
        RouteAuth::None if !gated => {}
        RouteAuth::App if gated => {}
        RouteAuth::App => out.push(format!(
            "{at}: who may open it is in an app gateway's policy (`auth: app`), and no app gateway \
             runs in this cluster"
        )),
        _ => out.push(format!(
            "{at}: signing in before a route is not expressible on clusters yet"
        )),
    }
    for option in cluster_less_options(route) {
        out.push(format!(
            "{at}: `{option}` on a route is not expressible on clusters yet"
        ));
    }
    out
}

/// The options of `route` (spec H06 decision 4) a cluster's routes do not carry yet: each one
/// set is refused, never dropped.
fn cluster_less_options(route: &Route) -> Vec<&'static str> {
    let set = [
        ("strip_prefix", route.strip_prefix),
        ("add_prefix", route.add_prefix.is_some()),
        (
            "protocol",
            route.protocol != ever_one_deploy_api::workload::RouteProtocol::Http,
        ),
        ("websocket", !route.websocket),
        ("timeouts", route.timeouts.is_some()),
        ("compression", route.compression.is_some()),
        ("headers", !route.headers.is_empty()),
        ("redirects", !route.redirects.is_empty()),
        ("ip_allow", !route.ip_allow.is_empty()),
        ("public_paths", !route.public_paths.is_empty()),
        ("rate_limit", route.rate_limit.is_some()),
        ("error_pages", !route.error_pages.is_empty()),
    ];
    set.into_iter()
        .filter_map(|(name, on)| on.then_some(name))
        .collect()
}

fn metadata(route: &Route, cx: &Context) -> Value {
    let mut labels = serde_json::Map::new();
    labels.insert(label::MANAGED_BY.into(), json!(names::MANAGED_BY));
    for (k, v) in cx.selector() {
        labels.insert(k, Value::String(v));
    }
    labels.insert(label::ROUTE.into(), json!(names::label_value(&route.name)));
    if let Some(release) = &cx.release {
        labels.insert(label::RELEASE.into(), json!(names::label_value(release)));
    }
    json!({
        "name": route_object_name(route, cx),
        "namespace": cx.namespace,
        "labels": labels,
        "annotations": { annotation::PART_HASH: route_hash(route) },
    })
}

fn port_number(workload: &Workload, route: &Route) -> Option<u16> {
    workload
        .processes
        .iter()
        .find(|p| p.name == route.process)?
        .ports
        .iter()
        .find(|p| p.name == route.port)
        .map(|p| p.port)
}

fn http_route(workload: &Workload, route: &Route, cx: &Context, ns: &str, gateway: &str) -> Value {
    let mut spec = json!({
        "parentRefs": [{ "namespace": ns, "name": gateway }],
        "rules": [{
            "matches": [{ "path": { "type": "PathPrefix", "value": route.path } }],
            "backendRefs": [{
                "name": process_object_name(cx, &route.process),
                "port": port_number(workload, route).unwrap_or(80),
            }],
        }],
    });
    if !route.hosts.is_empty() {
        spec["hostnames"] = json!(route.hosts);
    }
    json!({
        "apiVersion": "gateway.networking.k8s.io/v1",
        "kind": "HTTPRoute",
        "metadata": metadata(route, cx),
        "spec": spec,
    })
}

fn ingress(route: &Route, cx: &Context, class: Option<&str>, nginx: bool) -> Value {
    let backend = json!({ "service": {
        "name": process_object_name(cx, &route.process),
        "port": { "name": route.port },
    } });
    let path = json!({ "path": route.path, "pathType": "Prefix", "backend": backend });
    let rules: Vec<Value> = if route.hosts.is_empty() {
        vec![json!({ "http": { "paths": [path] } })]
    } else {
        route
            .hosts
            .iter()
            .map(|h| json!({ "host": h, "http": { "paths": [path.clone()] } }))
            .collect()
    };
    let mut metadata = metadata(route, cx);
    if nginx {
        if route.sse {
            for (k, v) in [
                ("nginx.ingress.kubernetes.io/proxy-buffering", "off"),
                ("nginx.ingress.kubernetes.io/proxy-read-timeout", "3600"),
                ("nginx.ingress.kubernetes.io/proxy-send-timeout", "3600"),
            ] {
                metadata["annotations"][k] = json!(v);
            }
        }
        if let Some(limit) = route.body_limit {
            metadata["annotations"]["nginx.ingress.kubernetes.io/proxy-body-size"] =
                json!(limit.to_string());
        }
    }
    let mut spec = json!({ "rules": rules });
    if let Some(class) = class {
        spec["ingressClassName"] = json!(class);
    }
    // Refused at plan when it fails (see `refusals`).
    if let Ok(certificate) = tls::ingress_tls(
        &route.name,
        &route_object_name(route, cx),
        &route.hosts,
        &cx.tls,
    ) {
        if let Some((key, issuer)) = certificate.annotation {
            metadata["annotations"][key] = json!(issuer);
        }
        if let Some(tls) = certificate.spec {
            spec["tls"] = tls;
        }
    }
    json!({
        "apiVersion": "networking.k8s.io/v1",
        "kind": "Ingress",
        "metadata": metadata,
        "spec": spec,
    })
}

/// The route objects of `workload`.
///
/// # Errors
/// Every feature the cluster's controller cannot express, by route.
pub fn render(
    workload: &Workload,
    cx: &Context,
    api: &RouteApi,
) -> Result<Vec<Value>, Vec<String>> {
    let refused: Vec<String> = workload
        .routes
        .iter()
        .flat_map(|r| refusals(r, cx, api, false))
        .collect();
    if !refused.is_empty() {
        return Err(refused);
    }
    Ok(workload
        .routes
        .iter()
        .filter_map(|route| match api {
            RouteApi::Gateway { namespace, name } => {
                Some(http_route(workload, route, cx, namespace, name))
            }
            RouteApi::Ingress { class, nginx } => {
                Some(ingress(route, cx, class.as_deref(), *nginx))
            }
            RouteApi::None => None,
        })
        .collect())
}

/// The private render has already checked the exact host and the sole root path.
/// Only this path may substitute the gateway, never a second app Service backend.
pub(crate) fn gated(
    workload: &Workload,
    route: &Route,
    cx: &Context,
    gateway_namespace: &str,
    listener: &str,
) -> Result<Value, Vec<String>> {
    let refused = refusals(route, cx, &cx.route_api, true);
    if !refused.is_empty() {
        return Err(refused);
    }
    let backend =
        json!({"name": super::app_gateway::FRONT, "port": super::app_gateway::FRONT_PORT});
    match &cx.route_api {
        RouteApi::Gateway { namespace, name } => {
            let mut object = http_route(workload, route, cx, namespace, name);
            object["spec"]["parentRefs"][0]["sectionName"] = json!(listener);
            object["spec"]["rules"][0]["backendRefs"] = json!([{
                "name": backend["name"], "port": backend["port"], "namespace": gateway_namespace
            }]);
            Ok(object)
        }
        RouteApi::Ingress {
            class: Some(class),
            nginx: true,
        } => {
            // Ingress can only reference a Service in its own namespace.
            let mut object = ingress(route, cx, Some(class), true);
            object["metadata"]["namespace"] = json!(gateway_namespace);
            object["metadata"]["annotations"]["nginx.ingress.kubernetes.io/ssl-redirect"] =
                json!("true");
            object["spec"]["rules"][0]["http"]["paths"][0]["backend"] = json!({"service": {
                "name": backend["name"], "port": { "number": backend["port"] }
            }});
            Ok(object)
        }
        _ => Err(vec![
            "private routes require a named HTTPS listener or TLS ingress-nginx class".into(),
        ]),
    }
}

#[cfg(test)]
mod tests {
    use ever_one_deploy_api::workload::Workload;
    use serde_json::json;

    use super::{RouteApi, render, route_hash};
    use crate::names::{annotation, label};
    use crate::standard::{Context, Owner};
    use crate::tls::Tls;

    fn cx() -> Context {
        Context::new(
            "shop-prod",
            Owner {
                workspace: "ws".into(),
                project: "prj".into(),
                environment: "env".into(),
                resource: "res_1".into(),
                instance: None,
            },
        )
    }

    #[allow(
        clippy::needless_pass_by_value,
        reason = "a test helper that reads like the JSON it takes"
    )]
    fn workload(route: serde_json::Value) -> Workload {
        serde_json::from_value(json!({
            "processes": [{ "name": "web",
                            "image": { "registry": "r", "repository": "x", "digest": format!("sha256:{}", "a".repeat(64)) },
                            "ports": [{ "name": "http", "port": 8080 }] }],
            "routes": [route],
        }))
        .unwrap()
    }

    #[test]
    fn a_route_is_an_ingress_or_an_http_route_with_its_hash() {
        let w = workload(
            json!({ "name": "web", "hosts": ["shop.acme.com"], "path": "/api",
                                  "process": "web", "port": "http", "sse": true }),
        );
        let nginx = RouteApi::Ingress {
            class: Some("nginx".into()),
            nginx: true,
        };
        let mut issued = cx();
        issued.tls = Tls::ClusterIssuer("letsencrypt".into());
        issued.release = Some("rel_1".into());
        let ingress = &render(&w, &issued, &nginx).unwrap()[0];
        assert_eq!(ingress["kind"], "Ingress");
        assert_eq!(ingress["metadata"]["labels"][label::RELEASE], "rel_1");
        assert_eq!(ingress["spec"]["ingressClassName"], "nginx");
        assert_eq!(ingress["spec"]["rules"][0]["host"], "shop.acme.com");
        assert_eq!(
            ingress["spec"]["rules"][0]["http"]["paths"][0]["path"],
            "/api"
        );
        assert_eq!(
            ingress["metadata"]["annotations"]["nginx.ingress.kubernetes.io/proxy-buffering"],
            "off"
        );
        assert_eq!(ingress["metadata"]["labels"][label::ROUTE], "web");
        assert_eq!(
            ingress["metadata"]["annotations"]["cert-manager.io/cluster-issuer"],
            "letsencrypt"
        );
        assert_eq!(
            ingress["spec"]["tls"][0],
            json!({ "hosts": ["shop.acme.com"], "secretName": format!("{}-tls", ingress["metadata"]["name"].as_str().unwrap()) })
        );
        // Without an issuer the host is refused with the fix; terminated upstream it is plain HTTP.
        let refused = render(&w, &cx(), &nginx).unwrap_err();
        assert!(
            refused[0].contains("no certificate can be had for shop.acme.com"),
            "{refused:?}"
        );
        let mut upstream = cx();
        upstream.tls = Tls::UpstreamTerminated;
        let plain = &render(&w, &upstream, &nginx).unwrap()[0];
        assert!(plain["spec"].get("tls").is_none());
        assert!(plain["metadata"]["labels"].get(label::RELEASE).is_none());
        assert_eq!(
            ingress["metadata"]["annotations"][annotation::PART_HASH],
            route_hash(&w.routes[0])
        );
        let gateway = RouteApi::Gateway {
            namespace: "edge".into(),
            name: "public".into(),
        };
        let route = &render(&w, &cx(), &gateway).unwrap()[0];
        assert_eq!(route["kind"], "HTTPRoute");
        assert_eq!(
            route["spec"]["parentRefs"][0],
            json!({ "namespace": "edge", "name": "public" })
        );
        assert_eq!(route["spec"]["hostnames"], json!(["shop.acme.com"]));
        assert_eq!(route["spec"]["rules"][0]["backendRefs"][0]["port"], 8080);
        // No host: every host the controller serves.
        let bare = workload(json!({ "name": "web", "process": "web", "port": "http" }));
        let any = &render(
            &bare,
            &cx(),
            &RouteApi::Ingress {
                class: None,
                nginx: false,
            },
        )
        .unwrap()[0];
        assert!(any["spec"]["rules"][0].get("host").is_none());
        assert!(any["spec"].get("ingressClassName").is_none());
    }

    /// A-H07-10, the refusal half: a feature the controller cannot express is refused by name;
    /// the same feature on a controller that can is accepted (the control).
    /// Spec H06 decision 4: a route option a cluster's routes do not carry is refused by name,
    /// never dropped; a route without options renders, its hash unmoved by the new fields.
    #[test]
    fn a_route_option_clusters_lack_is_refused_by_name() {
        let gateway = RouteApi::Gateway {
            namespace: "edge".into(),
            name: "public".into(),
        };
        let optioned = workload(json!({
            "name": "api", "process": "web", "port": "http",
            "redirects": [{ "from_path": "/old", "to": "/new" }],
            "ip_allow": ["10.0.0.0/8"], "websocket": false,
            "error_pages": { "502": "<p>down</p>" },
        }));
        let refused = render(&optioned, &cx(), &gateway).unwrap_err();
        assert_eq!(
            refused,
            [
                "routes/api: `websocket` on a route is not expressible on clusters yet",
                "routes/api: `redirects` on a route is not expressible on clusters yet",
                "routes/api: `ip_allow` on a route is not expressible on clusters yet",
                "routes/api: `error_pages` on a route is not expressible on clusters yet",
            ]
        );
        let plain = workload(json!({ "name": "api", "process": "web", "port": "http" }));
        assert!(render(&plain, &cx(), &gateway).is_ok());
        assert_eq!(
            route_hash(&plain.routes[0]),
            route_hash(
                &serde_json::from_value(json!({
                    "name": "api", "process": "web", "port": "http", "websocket": true,
                    "headers": {}, "redirects": [], "ip_allow": [],
                }))
                .unwrap()
            ),
            "defaults hash as absent"
        );
    }

    /// Spec 088 decision 70: who may open an app is in a gateway's policy. A cluster without a gateway
    /// refuses the route and says so: rendered, everybody could open it.
    #[test]
    fn an_app_behind_a_gateway_is_refused_without_one() {
        let gateway = RouteApi::Gateway {
            namespace: "edge".into(),
            name: "public".into(),
        };
        let route = |auth: &str| {
            workload(json!({ "name": "web", "process": "web", "port": "http", "auth": auth }))
        };
        assert!(render(&route("none"), &cx(), &gateway).is_ok());
        let refused = render(&route("app"), &cx(), &gateway).unwrap_err();
        assert!(
            refused.len() == 1 && refused[0].contains("no app gateway runs in this cluster"),
            "{refused:?}"
        );
    }

    #[test]
    fn an_inexpressible_feature_is_refused_by_name() {
        let limited = workload(
            json!({ "name": "upload", "process": "web", "port": "http", "body_limit": 1_048_576 }),
        );
        let gateway = RouteApi::Gateway {
            namespace: "edge".into(),
            name: "public".into(),
        };
        let refused = render(&limited, &cx(), &gateway).unwrap_err();
        assert_eq!(
            refused,
            ["routes/upload: a body limit is not expressible on the Gateway API"]
        );
        let plain = RouteApi::Ingress {
            class: None,
            nginx: false,
        };
        let other = render(&limited, &cx(), &plain).unwrap_err();
        assert!(other[0].contains("ingress-nginx"), "{other:?}");
        let able = RouteApi::Ingress {
            class: None,
            nginx: true,
        };
        let nginx = render(&limited, &cx(), &able).unwrap();
        assert_eq!(
            nginx[0]["metadata"]["annotations"]["nginx.ingress.kubernetes.io/proxy-body-size"],
            "1048576"
        );
        let signed =
            workload(json!({ "name": "admin", "process": "web", "port": "http", "auth": "basic" }));
        assert!(render(&signed, &cx(), &able).is_err());
        let open = workload(json!({ "name": "web", "process": "web", "port": "http" }));
        let none = render(&open, &cx(), &RouteApi::None).unwrap_err();
        assert!(none[0].contains("publishes no routes"));
    }
}
