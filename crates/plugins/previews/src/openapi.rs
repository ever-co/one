//! The plugin's `OpenAPI` fragment (spec 033 decision 24): one operation per route of
//! `/v1/previews`, described by the action it runs.

use std::sync::Arc;

use ever_one_plugin_api::Action;
use serde_json::{Map, Value, json};

/// A route relative to `/v1/previews`: method, path, the action it runs, and the input field its
/// `{id}` fills.
pub(crate) const ROUTES: &[(&str, &str, &str, Option<&str>)] = &[
    ("get", "", "previews.list", None),
    ("post", "", "previews.create", None),
    ("get", "/settings", "previews.settings_get", None),
    ("put", "/settings", "previews.settings_set", None),
    ("get", "/{id}", "previews.get", Some("preview")),
    ("post", "/{id}/destroy", "previews.destroy", Some("preview")),
    ("post", "/{id}/approve", "previews.approve", Some("preview")),
    ("post", "/{id}/extend", "previews.extend", Some("preview")),
    ("post", "/{id}/wake", "previews.wake", Some("preview")),
];

/// The answers every operation may give.
fn responses() -> Value {
    json!({
        "200": { "description": "Done." },
        "202": { "description": "Accepted: its program runs in the background." },
        "400": { "description": "Invalid input (`invalid_input`)." },
        "403": { "description": "Missing permission, here or on this object." },
        "404": { "description": "Not found, or not in your workspace." },
        "409": { "description": "The preview is not in a state that allows this." }
    })
}

/// The fragment, from `actions` (described without a running plugin).
pub(crate) fn openapi(actions: &[Arc<dyn Action>]) -> Option<utoipa::openapi::OpenApi> {
    let mut paths = Map::new();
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
        let mut operation = json!({
            "operationId": name,
            "tags": ["previews"],
            "summary": action.description(),
            "description": format!("Action `{name}`; needs `{}`.", action.permission()),
            "parameters": params,
            "responses": responses()
        });
        if *method != "get" {
            operation["requestBody"] = json!({
                "required": false,
                "content": { "application/json": { "schema": schema } }
            });
        }
        let entry = paths
            .entry(format!("/v1/previews{path}"))
            .or_insert_with(|| Value::Object(Map::new()));
        entry[*method] = operation;
    }
    serde_json::from_value(json!({
        "openapi": "3.1.0",
        "info": { "title": "previews", "version": "0.1.0" },
        "paths": paths
    }))
    .ok()
}

#[cfg(test)]
mod tests {
    use super::{ROUTES, openapi};

    #[test]
    fn every_route_is_described_by_its_action() {
        let actions = crate::actions::all(None);
        for (_, _, name, _) in ROUTES {
            assert!(
                actions.iter().any(|a| a.name() == *name),
                "no action `{name}`"
            );
        }
        for action in &actions {
            assert!(
                ROUTES.iter().any(|(_, _, n, _)| *n == action.name()),
                "{} has no route",
                action.name()
            );
        }
        let doc = serde_json::to_value(openapi(&actions).unwrap()).unwrap();
        assert!(
            doc["paths"]["/v1/previews/{id}/wake"]["post"].is_object(),
            "{doc}"
        );
        assert!(
            doc["paths"]["/v1/previews/settings"]["put"].is_object(),
            "{doc}"
        );
    }
}
