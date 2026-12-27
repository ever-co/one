//! Fail-closed validation of a framework view (the framework's `parseRenderedView`, kit 0.3.0): the
//! **full** `NODE_KINDS` union (22 kinds), every node's shape checked, `iframe` and unknown kinds
//! rejected — a view that does not validate is never partially rendered (R72, R101).
//!
//! Validation also sanitises what must not reach a browser: masked key-value rows render as dots
//! whatever value was sent, and socket URLs (`console-mount`, `log-stream`) are dropped — those
//! surfaces are served by Ever One's own console and logs.

use serde_json::{Map, Value};

/// The kit version this platform renders (major.minor must match).
pub const KIT: &str = "0.3";
/// The 22 node kinds of kit 0.3.0.
pub const NODE_KINDS: [&str; 22] = [
    "heading",
    "text",
    "link",
    "field",
    "list",
    "card",
    "badge",
    "console-mount",
    "action",
    "section",
    "grid",
    "detail-list",
    "status-badge",
    "alert",
    "button-link",
    "console-v2-panel",
    "connection-panel",
    "nav",
    "table",
    "key-value",
    "log-stream",
    "metric",
];
/// How deep a view may nest.
const MAX_DEPTH: usize = 32;
/// How many nodes a view may hold.
const MAX_NODES: usize = 5000;
/// What a masked value always shows.
const MASK: &str = "••••••••";

struct Walker {
    issues: Vec<String>,
    nodes: usize,
}

/// A link the platform may render: an internal path, `https:`/`http:` or `mailto:` — never
/// `javascript:`, `data:` or any other scheme.
fn safe_href(href: &str) -> bool {
    let h = href.trim();
    if h.starts_with('/') {
        return !h.starts_with("//") && !h.contains('\\');
    }
    if h.starts_with('#') || h.starts_with('?') {
        return true;
    }
    let lower = h.to_ascii_lowercase();
    lower.starts_with("https://") || lower.starts_with("http://") || lower.starts_with("mailto:")
}

fn is_value(v: &Value) -> bool {
    matches!(
        v,
        Value::String(_) | Value::Number(_) | Value::Bool(_) | Value::Null
    )
}

impl Walker {
    fn issue(&mut self, path: &str, what: &str) {
        if self.issues.len() < 50 {
            self.issues.push(format!("{path}: {what}"));
        }
    }

    fn string(&mut self, n: &Map<String, Value>, key: &str, path: &str) {
        if !n.get(key).is_some_and(Value::is_string) {
            self.issue(path, &format!("`{key}` must be a string"));
        }
    }

    fn href(&mut self, n: &Map<String, Value>, key: &str, path: &str, required: bool) {
        match n.get(key) {
            Some(Value::String(h)) if safe_href(h) => {}
            None | Some(Value::Null) if !required => {}
            _ => self.issue(path, &format!("`{key}` must be a safe link")),
        }
    }

    fn opt_string(&mut self, n: &Map<String, Value>, key: &str, path: &str) {
        if n.get(key).is_some_and(|v| !v.is_string() && !v.is_null()) {
            self.issue(path, &format!("`{key}` must be a string when present"));
        }
    }

    fn one_of(&mut self, n: &Map<String, Value>, key: &str, allowed: &[&str], path: &str) {
        if !n
            .get(key)
            .and_then(Value::as_str)
            .is_some_and(|v| allowed.contains(&v))
        {
            self.issue(
                path,
                &format!("`{key}` must be one of {}", allowed.join("|")),
            );
        }
    }

    fn children(&mut self, n: &mut Map<String, Value>, key: &str, path: &str, depth: usize) {
        match n.get_mut(key) {
            Some(Value::Array(items)) => {
                for (i, item) in items.iter_mut().enumerate() {
                    self.node(item, &format!("{path}.{key}[{i}]"), depth + 1);
                }
            }
            _ => self.issue(path, &format!("`{key}` must be a list of nodes")),
        }
    }

    fn rows(&mut self, n: &Map<String, Value>, key: &str, path: &str) -> bool {
        if n.get(key).is_some_and(Value::is_array) {
            true
        } else {
            self.issue(path, &format!("`{key}` must be a list"));
            false
        }
    }

    #[allow(
        clippy::too_many_lines,
        reason = "one arm per node kind, read top to bottom"
    )]
    fn node(&mut self, node: &mut Value, path: &str, depth: usize) {
        self.nodes += 1;
        if depth > MAX_DEPTH {
            self.issue(path, "nested too deeply");
            return;
        }
        if self.nodes > MAX_NODES {
            if self.nodes == MAX_NODES + 1 {
                self.issue(path, "the view has too many nodes");
            }
            return;
        }
        let Some(n) = node.as_object_mut() else {
            self.issue(path, "a node must be an object");
            return;
        };
        let kind = n
            .get("kind")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        match kind.as_str() {
            "heading" => {
                if !n
                    .get("level")
                    .and_then(Value::as_u64)
                    .is_some_and(|l| (1..=3).contains(&l))
                {
                    self.issue(path, "`level` must be 1, 2 or 3");
                }
                self.string(n, "text", path);
            }
            "text" => self.string(n, "text", path),
            "link" => {
                self.href(n, "href", path, true);
                self.string(n, "label", path);
            }
            "field" => {
                self.string(n, "label", path);
                if !n.get("value").is_some_and(is_value) {
                    self.issue(path, "`value` must be a plain value");
                }
            }
            "list" => self.children(n, "items", path, depth),
            "card" => {
                self.string(n, "title", path);
                self.children(n, "body", path, depth);
            }
            "badge" => {
                self.one_of(n, "tone", &["ok", "warn", "error", "neutral"], path);
                self.string(n, "text", path);
            }
            "console-mount" => {
                self.string(n, "projectName", path);
                // Served by Ever One's console; the framework's socket never reaches a browser.
                n.insert("socketUrl".into(), Value::String(String::new()));
            }
            "action" => {
                self.string(n, "label", path);
                let internal = n.get("route").and_then(Value::as_str).is_some_and(|r| {
                    r.starts_with('/') && !r.starts_with("//") && !r.contains(':')
                });
                if !internal {
                    self.issue(path, "`route` must be an internal path");
                }
            }
            "section" => {
                self.opt_string(n, "title", path);
                self.opt_string(n, "description", path);
                self.children(n, "body", path, depth);
            }
            "grid" => {
                if !n
                    .get("columns")
                    .and_then(Value::as_u64)
                    .is_some_and(|c| (1..=3).contains(&c))
                {
                    self.issue(path, "`columns` must be 1, 2 or 3");
                }
                self.children(n, "items", path, depth);
            }
            "detail-list" => {
                if self.rows(n, "rows", path) {
                    for (i, row) in n["rows"].as_array().into_iter().flatten().enumerate() {
                        let ok = row.get("label").is_some_and(Value::is_string)
                            && row.get("value").is_some_and(is_value)
                            && row
                                .get("href")
                                .is_none_or(|h| h.is_null() || h.as_str().is_some_and(safe_href));
                        if !ok {
                            self.issue(&format!("{path}.rows[{i}]"), "bad detail row");
                        }
                    }
                }
            }
            "status-badge" => {
                self.one_of(
                    n,
                    "status",
                    &["active", "provisioning", "dangling", "archived"],
                    path,
                );
                self.string(n, "label", path);
            }
            "alert" => {
                self.one_of(n, "tone", &["info", "warn", "error"], path);
                self.string(n, "title", path);
                self.opt_string(n, "body", path);
            }
            "button-link" => {
                self.string(n, "label", path);
                self.href(n, "href", path, true);
                self.one_of(n, "variant", &["default", "outline", "ghost"], path);
                if n.get("external")
                    .is_some_and(|e| !e.is_boolean() && !e.is_null())
                {
                    self.issue(path, "`external` must be a boolean");
                }
            }
            "console-v2-panel" => {
                self.one_of(
                    n,
                    "panel",
                    &[
                        "plan",
                        "workers",
                        "profile-hooks",
                        "checkpoints",
                        "mcp",
                        "commands",
                    ],
                    path,
                );
            }
            "connection-panel" => {
                self.one_of(n, "scope", &["project", "workspace"], path);
                if !n.get("connection").is_some_and(Value::is_object) {
                    self.issue(path, "`connection` must be an object");
                }
                self.rows(n, "affordances", path);
            }
            "nav" => {
                if self.rows(n, "items", path) {
                    for (i, item) in n["items"].as_array().into_iter().flatten().enumerate() {
                        let ok = item
                            .get("href")
                            .and_then(Value::as_str)
                            .is_some_and(safe_href)
                            && item.get("label").is_some_and(Value::is_string)
                            && item.get("active").is_some_and(Value::is_boolean);
                        if !ok {
                            self.issue(&format!("{path}.items[{i}]"), "bad nav item");
                        }
                    }
                }
            }
            "table" => {
                if self.rows(n, "columns", path) {
                    for (i, c) in n["columns"].as_array().into_iter().flatten().enumerate() {
                        if !(c.get("key").is_some_and(Value::is_string)
                            && c.get("label").is_some_and(Value::is_string))
                        {
                            self.issue(&format!("{path}.columns[{i}]"), "bad column");
                        }
                    }
                }
                if self.rows(n, "rows", path) {
                    for (i, r) in n["rows"].as_array().into_iter().flatten().enumerate() {
                        if !r.as_object().is_some_and(|o| o.values().all(is_value)) {
                            self.issue(
                                &format!("{path}.rows[{i}]"),
                                "a row holds plain values only",
                            );
                        }
                    }
                }
                self.opt_string(n, "emptyText", path);
                if let Some(Value::Array(hrefs)) = n.get("rowHref")
                    && !hrefs
                        .iter()
                        .all(|h| h.is_null() || h.as_str().is_some_and(safe_href))
                {
                    self.issue(path, "`rowHref` holds an unsafe link");
                }
            }
            "key-value" => {
                if let Some(Value::Array(rows)) = n.get_mut("rows") {
                    for (i, row) in rows.iter_mut().enumerate() {
                        let ok = row.get("key").is_some_and(Value::is_string)
                            && row.get("value").is_some_and(is_value);
                        if !ok {
                            self.issue(&format!("{path}.rows[{i}]"), "bad key-value row");
                            continue;
                        }
                        if row.get("masked").and_then(Value::as_bool) == Some(true)
                            && let Some(obj) = row.as_object_mut()
                        {
                            obj.insert("value".into(), Value::String(MASK.into()));
                        }
                    }
                } else {
                    self.issue(path, "`rows` must be a list");
                }
            }
            "log-stream" => {
                self.string(n, "streamId", path);
                n.insert("socketUrl".into(), Value::String(String::new()));
                n.remove("seed");
            }
            "metric" => {
                self.string(n, "label", path);
                if !n
                    .get("value")
                    .is_some_and(|v| v.is_string() || v.is_number())
                {
                    self.issue(path, "`value` must be a string or a number");
                }
                if let Some(delta) = n.get("delta").filter(|d| !d.is_null()) {
                    let ok = delta.get("value").is_some_and(is_value)
                        && delta
                            .get("direction")
                            .and_then(Value::as_str)
                            .is_some_and(|d| matches!(d, "up" | "down" | "flat"));
                    if !ok {
                        self.issue(path, "bad `delta`");
                    }
                }
            }
            "iframe" => self.issue(path, "`iframe` nodes are never rendered"),
            "" => self.issue(path, "a node needs a `kind`"),
            other => self.issue(path, &format!("unknown kind `{other}` (kit {KIT})")),
        }
    }
}

/// Validates (and sanitises) a `RenderedView` in place; `Err` lists every problem found.
///
/// # Errors
/// The issues, when the view must not be rendered.
pub fn view(view: &mut Value) -> Result<(), Vec<String>> {
    let mut w = Walker {
        issues: Vec::new(),
        nodes: 0,
    };
    let Some(v) = view.as_object_mut() else {
        return Err(vec!["the view is not an object".into()]);
    };
    for key in ["route", "title"] {
        if v.get(key).and_then(Value::as_str).is_none_or(str::is_empty) {
            w.issue("view", &format!("`{key}` must be a non-empty string"));
        }
    }
    if !matches!(
        v.get("tier").and_then(Value::as_str),
        Some("cached" | "live")
    ) {
        w.issue("view", "`tier` must be cached or live");
    }
    match v.get_mut("nodes") {
        Some(Value::Array(nodes)) => {
            for (i, node) in nodes.iter_mut().enumerate() {
                w.node(node, &format!("nodes[{i}]"), 1);
            }
        }
        _ => w.issue("view", "`nodes` must be a list"),
    }
    if w.issues.is_empty() {
        Ok(())
    } else {
        Err(w.issues)
    }
}

/// Whether an envelope's kit version is one this platform renders.
#[must_use]
pub fn kit_supported(kit: &str) -> bool {
    kit == KIT || kit.starts_with(&format!("{KIT}."))
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    #[test]
    fn a_full_view_validates_and_is_sanitised() {
        let mut v = json!({
            "route": "/deployments", "title": "Deployments", "tier": "live",
            "nodes": [
                { "kind": "nav", "items": [{ "href": "/", "label": "Home", "active": false }] },
                { "kind": "section", "title": "Prod", "body": [
                    { "kind": "status-badge", "status": "active", "label": "Live" },
                    { "kind": "key-value", "rows": [{ "key": "TOKEN", "value": "s3cret", "masked": true }] },
                    { "kind": "table", "columns": [{ "key": "id", "label": "Id" }], "rows": [{ "id": "dpl_1" }] },
                    { "kind": "log-stream", "streamId": "s", "socketUrl": "ws://internal:9/x?t=tok" },
                    { "kind": "metric", "label": "Requests", "value": 42, "delta": { "value": 3, "direction": "up" } },
                    { "kind": "action", "label": "Open", "route": "/deployments/1" }
                ]}
            ]
        });
        super::view(&mut v).unwrap();
        let body = &v["nodes"][1]["body"];
        assert_eq!(body[1]["rows"][0]["value"], "••••••••");
        assert_eq!(body[3]["socketUrl"], "");
    }

    #[test]
    fn unknown_kinds_iframes_and_bad_shapes_fail_closed() {
        for bad in [
            json!({ "kind": "iframe", "src": "https://evil" }),
            json!({ "kind": "marquee" }),
            json!({ "kind": "heading", "level": 7, "text": "x" }),
            json!({ "kind": "action", "label": "x", "route": "https://evil.example" }),
            json!({ "kind": "table", "columns": [], "rows": [{ "a": { "nested": 1 } }] }),
            json!({ "kind": "link", "href": "javascript:alert(1)", "label": "x" }),
            json!({ "kind": "button-link", "label": "x", "href": " JaVaScRiPt:alert(1)", "variant": "default" }),
            json!({ "kind": "nav", "items": [{ "href": "data:text/html,x", "label": "x", "active": false }] }),
        ] {
            let mut v = json!({ "route": "/", "title": "T", "tier": "cached", "nodes": [bad] });
            assert!(super::view(&mut v).is_err(), "{v}");
        }
        let mut v = json!({ "route": "", "title": "T", "tier": "cached", "nodes": [] });
        assert!(super::view(&mut v).is_err());
    }

    #[test]
    fn kit_versions() {
        assert!(super::kit_supported("0.3.0"));
        assert!(super::kit_supported("0.3.7"));
        assert!(!super::kit_supported("0.4.0"));
        assert_eq!(super::NODE_KINDS.len(), 22);
    }

    /// R72: the node list is the framework's own, as vendored by `scripts/sync-kit.mjs` from the
    /// pinned `@ever-zero/plugin-ui` catalog. A kit bump refreshes the fixture and fails here until the
    /// validator follows.
    #[test]
    fn the_node_kinds_are_the_frameworks() {
        let fixture: serde_json::Value =
            serde_json::from_str(include_str!("../fixtures/kit.json")).unwrap();
        let kinds: Vec<&str> = fixture["nodeKinds"]
            .as_array()
            .unwrap()
            .iter()
            .map(|k| k.as_str().unwrap())
            .collect();
        assert_eq!(
            kinds,
            super::NODE_KINDS,
            "run scripts/sync-kit.mjs and follow the kit"
        );
        assert!(
            super::kit_supported(fixture["version"].as_str().unwrap()),
            "the vendored kit version is one this validator renders"
        );
    }
}
