//! The plugin's `OpenAPI` fragment (spec 031 / H10 decision 26, A-H10-12): one operation per route
//! of `/v1/deployments` that an action backs, described by that action's schema, and the deploy
//! hook URL on the root router.

use std::sync::Arc;

use ever_one_plugin_api::Action;
use serde_json::{Map, Value, json};

/// A route relative to `/v1/deployments`: method, path, the action it runs, and the input field
/// its `{id}` fills.
pub(crate) const ROUTES: &[(&str, &str, &str, Option<&str>)] = &[
    ("get", "", "deployments.list", None),
    ("get", "/{id}", "deployments.get", Some("deployment")),
    (
        "post",
        "/{id}/cancel",
        "deployments.cancel",
        Some("deployment"),
    ),
    (
        "post",
        "/{id}/approve",
        "deployments.approve",
        Some("deployment"),
    ),
    (
        "post",
        "/{id}/reject",
        "deployments.reject",
        Some("deployment"),
    ),
    (
        "get",
        "/resources/{id}",
        "deployments.list",
        Some("resource"),
    ),
    (
        "post",
        "/resources/{id}",
        "deployments.deploy",
        Some("resource"),
    ),
    (
        "post",
        "/resources/{id}/bundle",
        "deployments.bundle",
        Some("resource"),
    ),
    (
        "post",
        "/resources/{id}/bundle/review",
        "deployments.bundle_review",
        Some("resource"),
    ),
    (
        "post",
        "/resources/{id}/rollback",
        "deployments.rollback",
        Some("resource"),
    ),
    (
        "post",
        "/resources/{id}/promote",
        "deployments.promote",
        Some("resource"),
    ),
    (
        "post",
        "/resources/{id}/restart",
        "deployments.restart",
        Some("resource"),
    ),
    (
        "post",
        "/resources/{id}/stop",
        "deployments.stop",
        Some("resource"),
    ),
    (
        "post",
        "/resources/{id}/start",
        "deployments.start",
        Some("resource"),
    ),
    (
        "post",
        "/resources/{id}/release-lock",
        "deployments.release_lock",
        Some("resource"),
    ),
    (
        "post",
        "/environments/{id}/deploy",
        "deployments.deploy_environment",
        Some("environment"),
    ),
    (
        "get",
        "/releases/{id}/diff",
        "deployments.diff",
        Some("release"),
    ),
    ("get", "/deploy-hooks", "deployments.hooks_list", None),
    ("post", "/deploy-hooks", "deployments.hooks_create", None),
    (
        "delete",
        "/deploy-hooks/{id}",
        "deployments.hooks_revoke",
        Some("hook"),
    ),
    (
        "post",
        "/deploy-hooks/{id}/rotate",
        "deployments.hooks_rotate",
        Some("hook"),
    ),
    ("post", "/rollouts", "deployments.rollouts.start", None),
];

/// The answers every operation may give.
fn responses() -> Value {
    json!({
        "200": { "description": "Done." },
        "202": { "description": "Accepted: the deployment and its program; it runs in the background." },
        "400": { "description": "Invalid input (`invalid_input`)." },
        "403": { "description": "Missing permission, here or on this object." },
        "404": { "description": "Not found, or not in your workspace." },
        "409": { "description": "The deployment or resource is not in a state that allows this." },
        "429": { "description": "Too many requests (retryable)." }
    })
}

/// The fragment, from `actions` (described without a running plugin).
pub(crate) fn openapi(actions: &[Arc<dyn Action>]) -> Option<utoipa::openapi::OpenApi> {
    let mut paths = Map::new();
    let mut used = std::collections::HashSet::new();
    for (method, path, name, id) in ROUTES {
        let Some(action) = actions.iter().find(|a| a.name() == *name) else {
            continue;
        };
        let mut schema = action.input_schema();
        let mut params = Vec::new();
        if let Some(field) = id {
            params.push(json!({ "name": "id", "in": "path", "required": true,
                                "description": format!("The input's `{field}`."),
                                "schema": { "type": "string" } }));
            if let Some(props) = schema.get_mut("properties").and_then(Value::as_object_mut) {
                props.remove(*field);
            }
            if let Some(required) = schema.get_mut("required").and_then(Value::as_array_mut) {
                required.retain(|r| r != field);
            }
        }
        if *method == "get"
            && let Some(props) = schema.get("properties").and_then(Value::as_object)
        {
            for (prop, def) in props {
                params
                    .push(json!({ "name": prop, "in": "query", "required": false, "schema": def }));
            }
        }
        // An action two routes run (a list, a project's or a resource's) keeps its name once.
        let operation_id = if used.insert(*name) {
            (*name).to_owned()
        } else {
            format!("{name}:{method}{path}")
        };
        let mut operation = json!({
            "operationId": operation_id,
            "tags": ["deployments"],
            "summary": action.description(),
            "description": format!("Action `{name}`; needs `{}`.", action.permission()),
            "parameters": params,
            "responses": responses()
        });
        if *method == "post" {
            operation["requestBody"] = json!({
                "required": false,
                "content": { "application/json": { "schema": schema } }
            });
        }
        let entry = paths
            .entry(format!("/v1/deployments{path}"))
            .or_insert_with(|| Value::Object(Map::new()));
        entry[*method] = operation;
    }
    paths.insert(
        "/v1/hooks/deploy/{hook}".into(),
        json!({ "post": {
            "operationId": "deployments.hook_called",
            "tags": ["deployments"],
            "summary": "Deploy through a deploy hook (decision 7).",
            "description": "The caller proves itself with `Authorization: Bearer odh_…`, or with `X-Ever-Timestamp` and `X-Ever-Signature-256: sha256=<HMAC-SHA256(secret, timestamp + \".\" + body)>` within five minutes. A token in the path or query is never read. The body takes the parameters the hook allows.",
            "parameters": [{ "name": "hook", "in": "path", "required": true, "schema": { "type": "string" } }],
            "requestBody": { "required": false, "content": { "application/json": { "schema": {
                "type": "object",
                "properties": {
                    "ref": { "type": "string" }, "commit": { "type": "string" },
                    "image": { "type": "string" }, "preview_ref": { "type": "string" },
                    "cancel_previous": { "type": "boolean" }
                },
                "additionalProperties": false
            } } } },
            "responses": {
                "202": { "description": "The deployments it started." },
                "400": { "description": "A parameter the hook does not allow, or an image of another repository." },
                "401": { "description": "No proof, or a wrong one." },
                "404": { "description": "No such hook, or it was revoked." },
                "429": { "description": "Too many calls to this hook, or too many failed proofs from this address." }
            }
        } }),
    );
    let doc = json!({
        "openapi": "3.1.0",
        "info": { "title": "deployments", "version": crate::MANIFEST.version },
        "paths": paths
    });
    serde_json::from_value(doc).ok()
}

#[cfg(test)]
mod tests {
    use super::ROUTES;

    #[test]
    fn every_action_has_a_route_and_every_route_an_action() {
        let actions = crate::described();
        for (_, path, name, _) in ROUTES {
            assert!(
                actions.iter().any(|a| a.name() == *name),
                "{path} runs {name}, which is not an action"
            );
        }
        for action in &actions {
            assert!(
                ROUTES.iter().any(|(_, _, n, _)| *n == action.name()),
                "{} has no route",
                action.name()
            );
        }
        let doc = super::openapi(&actions).expect("the fragment is valid");
        let json = serde_json::to_value(&doc).unwrap();
        let paths = json["paths"].as_object().unwrap();
        assert!(paths.contains_key("/v1/deployments/resources/{id}/rollback"));
        assert!(paths.contains_key("/v1/hooks/deploy/{hook}"));
        // The path's object is not asked for twice.
        let deploy = &json["paths"]["/v1/deployments/resources/{id}"]["post"];
        let body = &deploy["requestBody"]["content"]["application/json"]["schema"];
        assert!(body["properties"].get("resource").is_none(), "{body}");
        // Operation ids stay unique.
        let mut ids: Vec<String> = paths
            .values()
            .flat_map(|p| p.as_object().unwrap().values())
            .map(|o| o["operationId"].as_str().unwrap().to_owned())
            .collect();
        let n = ids.len();
        ids.sort();
        ids.dedup();
        assert_eq!(ids.len(), n);
    }
}
