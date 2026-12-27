//! The plugin's actions (spec 080 §5, decision 27): the assistant's tools, `/v1/actions`, MCP,
//! and the routes under `/v1/discovery`. One implementation each; the permission is checked and
//! the input validated against the schema before a body runs.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use async_trait::async_trait;
use ever_one_core::OneError;
use ever_one_plugin_api::actions::required_str;
use ever_one_plugin_api::{Action, ActionContext};
use serde_json::{Value, json};

use crate::scan::{self, Requester};
use crate::store::{self, AdoptionFilter, ItemFilter, ScanFilter};
use crate::{Deps, act, adopt, errors, ids};

macro_rules! action {
    ($ty:ident, $name:literal, $desc:literal, $perm:literal, $destructive:literal, read_only: $read_only:literal, $schema:expr, |$deps:ident, $cx:ident, $input:ident| $body:expr) => {
        pub(crate) struct $ty(pub(crate) Option<Deps>);

        #[async_trait]
        impl Action for $ty {
            fn name(&self) -> &'static str {
                $name
            }
            fn description(&self) -> &'static str {
                $desc
            }
            fn input_schema(&self) -> Value {
                $schema
            }
            fn permission(&self) -> &'static str {
                $perm
            }
            fn destructive(&self) -> bool {
                $destructive
            }
            fn read_only(&self) -> bool {
                $read_only
            }
            async fn run(&self, $cx: &ActionContext, $input: Value) -> Result<Value, OneError> {
                let $deps = self.0.as_ref().ok_or_else(|| {
                    OneError::NotConfigured("the discovery plugin is not started".into())
                })?;
                $body
            }
        }
    };
}

/// The largest page a list answers.
pub(crate) const MAX_LIMIT: i64 = 500;
/// The page a list answers without a `limit`.
pub(crate) const DEFAULT_LIMIT: i64 = 100;

fn source_prop() -> Value {
    json!({ "type": "string", "minLength": 1, "maxLength": 270,
            "description": "A source kind (`node`, `fixture`, …) or one place as `<kind>:<id>`." })
}

fn limit_prop() -> Value {
    json!({ "type": "integer", "minimum": 1, "maximum": MAX_LIMIT,
            "description": "Page size (default 100)." })
}

fn cursor_prop() -> Value {
    json!({ "type": "string", "maxLength": 2048,
            "description": "The `next` of the previous page." })
}

fn items_prop() -> Value {
    json!({ "type": "array", "minItems": 1, "maxItems": adopt::MAX_ITEMS,
            "items": { "type": "string", "maxLength": 64 },
            "description": "Item ids (dsi_…), at most 200." })
}

/// `kind` or `kind:id` (a kind id has no `:`, so the first one splits).
fn split_source(source: Option<&str>) -> (Option<String>, Option<String>) {
    match source {
        None => (None, None),
        Some(s) => match s.split_once(':') {
            Some((kind, id)) => (Some(kind.to_owned()), Some(id.to_owned())),
            None => (Some(s.to_owned()), None),
        },
    }
}

fn opt_str(input: &Value, field: &str) -> Option<String> {
    input.get(field).and_then(Value::as_str).map(str::to_owned)
}

fn limit(input: &Value) -> i64 {
    input
        .get("limit")
        .and_then(Value::as_i64)
        .unwrap_or(DEFAULT_LIMIT)
        .clamp(1, MAX_LIMIT)
}

fn ids_of(input: &Value) -> Vec<String> {
    input["items"]
        .as_array()
        .map(|all| {
            all.iter()
                .filter_map(|v| v.as_str().map(str::to_owned))
                .collect()
        })
        .unwrap_or_default()
}

action!(
    Sources,
    "discovery.sources",
    "List the places this workspace can scan (servers with the agent, attached clusters, connected accounts, fixtures), each with its last scan, and the item kinds a scan can report.",
    "discovery:read",
    false,
    read_only: true,
    json!({ "type": "object", "properties": {}, "additionalProperties": false }),
    |deps, cx, _input| sources(deps, cx).await
);

action!(
    Scan,
    "discovery.scan",
    "Scan one place now: a read-only look at what runs there (nothing is created, changed or restarted). Records what was found, changed, gone or back since the last scan. One on-demand scan per place every 10 seconds.",
    "discovery:scan",
    false,
    // A scan changes nothing at the place, and records what it found: not read-only.
    read_only: false,
    json!({ "type": "object", "properties": {
        "source_kind": { "type": "string", "minLength": 1, "maxLength": 64, "description": "The source kind (`node`, `fixture`, …)." },
        "source_id": { "type": "string", "minLength": 1, "maxLength": 200, "description": "The place's id at its source (a server's target id, …)." }
    }, "required": ["source_kind", "source_id"], "additionalProperties": false }),
    |deps, cx, input| {
        scan::run(
            deps,
            cx.workspace,
            &Requester::Person(cx.principal.clone()),
            required_str(&input, "source_kind")?,
            required_str(&input, "source_id")?,
        )
        .await
    }
);

action!(
    Scans,
    "discovery.scans.list",
    "List the workspace's scans, newest first: who asked, how each probe did, and how many items were found, changed, gone or back.",
    "discovery:read",
    false,
    read_only: true,
    json!({ "type": "object", "properties": {
        "source": source_prop(),
        "status":{ "type": "string", "enum": ["running", "ok", "partial", "failed"] },
        "limit": limit_prop(),
        "cursor": cursor_prop()
    }, "additionalProperties": false }),
    |deps, cx, input| {
        let (source_kind, source_id) = split_source(input.get("source").and_then(Value::as_str));
        let filter = ScanFilter {
            source_kind,
            source_id,
            status: opt_str(&input, "status"),
            cursor: opt_str(&input, "cursor"),
            limit: limit(&input),
        };
        let (scans, next) = store::scans(&deps.pool, cx.workspace, &filter).await?;
        Ok(json!({ "scans": scans, "next": next }))
    }
);

action!(
    ScanGet,
    "discovery.scans.get",
    "Show one scan: its place, status, the report of each probe and its counts.",
    "discovery:read",
    false,
    read_only: true,
    json!({ "type": "object", "properties": {
        "scan":{ "type": "string", "maxLength": 64, "description": "The scan's id (scn_…)." }
    }, "required": ["scan"], "additionalProperties": false }),
    |deps, cx, input| {
        let id = required_str(&input, "scan")?;
        if !ids::valid(id, ids::SCAN) {
            return Err(OneError::not_found(format!("scan `{id}`")));
        }
        let mut conn = deps.pool.acquire().await.map_err(store::pg)?;
        store::scan(&mut conn, cx.workspace, id).await
    }
);

action!(
    Items,
    "discovery.items.list",
    "List what scans found in the workspace (containers, stacks, services, sites, certificates, schedules, databases, open ports, …), by place. Gone items are hidden unless asked for.",
    "discovery:read",
    false,
    read_only: true,
    json!({ "type": "object", "properties": {
        "source": source_prop(),
        "kind":{ "type": "string", "maxLength": 64, "description": "An item kind (`container`, `unit`, …)." },
        "class": { "type": "string", "maxLength": 64, "description": "A role class (`app`, `database`, `cache`, …)." },
        "state": { "type": "string", "enum": ["running", "stopped", "failed", "unknown"] },
        "adopted": { "type": "boolean" },
        "gone": { "type": "boolean", "description": "true: only gone items; false (default): only present ones." },
        "limit": limit_prop(),
        "cursor": cursor_prop()
    }, "additionalProperties": false }),
    |deps, cx, input| {
        let (source_kind, source_id) = split_source(input.get("source").and_then(Value::as_str));
        let filter = ItemFilter {
            source_kind,
            source_id,
            kind: opt_str(&input, "kind"),
            class: opt_str(&input, "class"),
            state: opt_str(&input, "state"),
            adopted: input.get("adopted").and_then(Value::as_bool),
            gone: Some(input.get("gone").and_then(Value::as_bool).unwrap_or(false)),
            cursor: opt_str(&input, "cursor"),
            limit: limit(&input),
        };
        let (items, next) = store::items(&deps.pool, cx.workspace, &filter).await?;
        Ok(json!({ "items": items, "next": next }))
    }
);

action!(
    ItemGet,
    "discovery.items.get",
    "Show one found item: its facts, links, role, notes, state, its history (found, changed, gone, back) and its adoptions.",
    "discovery:read",
    false,
    read_only: true,
    json!({ "type": "object", "properties": {
        "item":{ "type": "string", "maxLength": 64, "description": "The item's id (dsi_…)." }
    }, "required": ["item"], "additionalProperties": false }),
    |deps, cx, input| {
        let id = required_str(&input, "item")?;
        if !ids::valid(id, ids::ITEM) {
            return Err(OneError::not_found(format!("item `{id}`")));
        }
        let mut item = store::item(&deps.pool, cx.workspace, id).await?;
        item["history"] = Value::Array(store::item_events(&deps.pool, cx.workspace, id, 50).await?);
        item["adoptions"] = Value::Array(store::adoptions_of(&deps.pool, &deps.sources, cx.workspace, id).await?);
        Ok(item)
    }
);

action!(
    Adoptions,
    "discovery.adoptions.list",
    "List the workspace's adoptions, newest first: what was adopted, where it runs, the name it has, who adopted it and when. `verbs` is what each answers to at its place now; `not_offered` lists what its place does not carry out now, each with why; `place_refused` says why its place will not act on it at all. Released adoptions are listed only when asked for.",
    "discovery:read",
    false,
    read_only: true,
    json!({ "type": "object", "properties": {
        "source": source_prop(),
        "resource": { "type": "string", "minLength": 1, "maxLength": 64,
                      "description": "Only the adoption that made this resource (res_…)." },
        "active": { "type": "boolean", "description": "true (default): adoptions in force; false: released ones." },
        "limit": limit_prop(),
        "cursor": cursor_prop()
    }, "additionalProperties": false }),
    |deps, cx, input| {
        let (source_kind, source_id) = split_source(input.get("source").and_then(Value::as_str));
        let filter = AdoptionFilter {
            source_kind,
            source_id,
            resource: opt_str(&input, "resource"),
            active: input.get("active").and_then(Value::as_bool).unwrap_or(true),
            cursor: opt_str(&input, "cursor"),
            limit: limit(&input),
        };
        let (adoptions, next) = store::adoptions(&deps.pool, &deps.sources, cx.workspace, &filter).await?;
        Ok(json!({ "adoptions": adoptions, "next": next }))
    }
);

action!(
    Plan,
    "discovery.plan",
    "Plan the adoption of found items: per item the name it gets, what changes where it runs (nothing), the verbs it will answer to there (only what its place says it carries out now; each other verb is under `missing` with why, and `detail` says what would allow it), what comes with it and the notes to read first; items that cannot be adopted are listed with the reason (a part of the host itself is `protected`, a part of the system `part_of_the_system`).",
    "discovery:adopt",
    false,
    // A plan changes nothing anywhere: it says what adopting would mean.
    read_only: true,
    json!({ "type": "object", "properties": { "items": items_prop() },
            "required": ["items"], "additionalProperties": false }),
    |deps, cx, input| adopt::plan(deps, cx.workspace, &ids_of(&input)).await
);

action!(
    Adopt,
    "discovery.adopt",
    "Adopt found items as the workspace's own, in place: nothing where they run is created, changed, restarted or relabelled. Each becomes a resource of kind `adopted` in the project and environment named (default: the project Imported, made when missing, and production). Pass the plan's `digest` to adopt exactly the plan you saw.",
    "discovery:adopt",
    false,
    read_only: false,
    json!({ "type": "object", "properties": {
        "items": items_prop(),
        "project": { "type": "string", "minLength": 1, "maxLength": 100, "description": "The slug of the project the resources go to (default: Imported, made when missing)." },
        "environment": { "type": "string", "minLength": 1, "maxLength": 63, "description": "Their environment, one the project has (default: production)." },
        "names": { "type": "object", "description": "A name per item id, instead of the item's own.",
                   "additionalProperties": { "type": "string", "minLength": 1, "maxLength": 200 } },
        "digest": { "type": "string", "maxLength": 64, "description": "The `digest` of the plan you confirmed." }
    }, "required": ["items"], "additionalProperties": false }),
    |deps, cx, input| {
        let input: adopt::AdoptInput =
            serde_json::from_value(input).map_err(|e| errors::invalid(&e.to_string()))?;
        adopt::adopt(deps, cx, input).await
    }
);

action!(
    Release,
    "discovery.release",
    "Release an adoption: the item is no longer the workspace's own, and its `adopted` resource is removed. Nothing where it runs changes, and its history stays.",
    "discovery:adopt",
    true,
    read_only: false,
    json!({ "type": "object", "properties": {
        "adoption":{ "type": "string", "maxLength": 64, "description": "The adoption's id (adp_…)." }
    }, "required": ["adoption"], "additionalProperties": false }),
    |deps, cx, input| adopt::release(deps, cx, required_str(&input, "adoption")?).await
);

action!(
    Inspect,
    "discovery.inspect",
    "Read an adopted item where it runs: its `status` or its `logs`, among the verbs it answers to now. Nothing at the place changes; every read is audited with who asked. A verb its place does not offer now is refused before it is sent (`source_unsupported`, saying what would allow it), and an item its place will not act on answers `aliases_refused` with the place's reason.",
    "discovery:read",
    false,
    // Reads only: MCP marks it read-only.
    read_only: true,
    json!({ "type": "object", "properties": {
        "adoption": { "type": "string", "maxLength": 64, "description": "The adoption's id (adp_…)." },
        "verb": { "type": "string", "enum": ["status", "logs"], "description": "What to read." },
        "args": { "type": "object", "description": "The verb's own arguments (`{\"lines\": 200}` for logs).",
                  "properties": { "lines": { "type": "integer", "minimum": 1, "maximum": 2000 } } }
    }, "required": ["adoption", "verb"], "additionalProperties": false }),
    |deps, cx, input| {
        let input: act::ActInput =
            serde_json::from_value(input).map_err(|e| errors::invalid(&e.to_string()))?;
        act::act(deps, cx, input).await
    }
);

action!(
    Act,
    "discovery.act",
    "Change an adopted item where it runs: `start`, `stop`, `restart` or `reload` it, among the verbs it answers to now. The place acts only on objects that were adopted there; every act is audited with who asked. A verb its place does not offer now is refused before it is sent (`source_unsupported`, saying what would allow it), and an item its place will not act on answers `aliases_refused` with the place's reason. Name the act (`request`) to make a retry the same act: the place answers it again instead of running it twice. A change sent and not confirmed in time answers `act_unconfirmed`: check the status before trying again.",
    "discovery:operate",
    // It changes what runs: the assistant asks before it acts, and no surface counts it a read.
    true,
    read_only: false,
    json!({ "type": "object", "properties": {
        "adoption": { "type": "string", "maxLength": 64, "description": "The adoption's id (adp_…)." },
        "verb": { "type": "string", "enum": ["start", "stop", "restart", "reload", "exec", "backup"],
                  "description": "What to do; it must be among the adoption's verbs." },
        "args": { "type": "object", "description": "The verb's own arguments. Never a secret value." },
        "request": { "type": "string", "minLength": 1, "maxLength": 64,
                     "description": "Your name for this act (an idempotency key): the same name is the same act." }
    }, "required": ["adoption", "verb"], "additionalProperties": false }),
    |deps, cx, input| {
        let input: act::ActInput =
            serde_json::from_value(input).map_err(|e| errors::invalid(&e.to_string()))?;
        act::act(deps, cx, input).await
    }
);

/// `discovery.sources`.
async fn sources(deps: &Deps, cx: &ActionContext) -> Result<Value, OneError> {
    let last: BTreeMap<(String, String), Value> = store::last_scans(&deps.pool, cx.workspace)
        .await?
        .into_iter()
        .map(|s| {
            (
                (
                    s["source_kind"].as_str().unwrap_or_default().to_owned(),
                    s["source_id"].as_str().unwrap_or_default().to_owned(),
                ),
                s,
            )
        })
        .collect();
    let mut places = Vec::new();
    let mut listed = BTreeSet::new();
    let mut unavailable = Vec::new();
    let mut kinds_of_sources = Vec::new();
    for source in deps.sources.all() {
        kinds_of_sources.push(json!({ "kind": source.kind(), "title": source.title() }));
        match source.list(cx.workspace).await {
            Ok(refs) => {
                for place in refs {
                    let key = (place.kind.clone(), place.id.clone());
                    places.push(json!({
                        "kind": place.kind, "title": source.title(), "id": place.id,
                        "name": place.name, "online": place.online, "detail": place.detail,
                        "listed": true, "last_scan": last.get(&key).cloned(),
                    }));
                    listed.insert(key);
                }
            }
            Err(e) => {
                tracing::warn!(kind = source.kind(), error = %e, "discovery: a source could not list its places");
                unavailable.push(json!({ "kind": source.kind(), "reason": "source_failed" }));
            }
        }
    }
    // Places scanned before that their source does not list (it cannot list them yet, or they
    // went): still shown, with their last scan.
    for ((kind, id), scan) in &last {
        if !listed.contains(&(kind.clone(), id.clone())) {
            let title = deps.sources.get(kind).map(|s| s.title());
            places.push(json!({
                "kind": kind, "title": title, "id": id, "name": id, "online": Value::Null,
                "detail": "", "listed": false, "last_scan": scan,
            }));
        }
    }
    let kinds: Vec<Value> = deps
        .kinds
        .all()
        .iter()
        .map(|k| {
            json!({
                "id": k.id, "title": k.title, "plural": k.plural, "description": k.description,
                "adoptable": k.adoptable,
                "verbs": k.verbs.iter().map(|v| v.as_str()).collect::<Vec<_>>(),
                "summary": k.summary,
            })
        })
        .collect();
    Ok(json!({
        "sources": places,
        "source_kinds": kinds_of_sources,
        "unavailable": unavailable,
        "kinds": kinds,
    }))
}

/// Every action of the plugin.
pub(crate) fn all(deps: &Deps) -> Vec<Arc<dyn Action>> {
    with(Some(deps))
}

/// The actions' descriptions without a running plugin (the `OpenAPI` document of an unstarted
/// build): running one answers "not started".
pub(crate) fn described() -> Vec<Arc<dyn Action>> {
    with(None)
}

fn with(deps: Option<&Deps>) -> Vec<Arc<dyn Action>> {
    let d = || deps.cloned();
    vec![
        Arc::new(Sources(d())),
        Arc::new(Scan(d())),
        Arc::new(Scans(d())),
        Arc::new(ScanGet(d())),
        Arc::new(Items(d())),
        Arc::new(ItemGet(d())),
        Arc::new(Adoptions(d())),
        Arc::new(Plan(d())),
        Arc::new(Adopt(d())),
        Arc::new(Release(d())),
        Arc::new(Inspect(d())),
        Arc::new(Act(d())),
    ]
}

#[cfg(test)]
mod tests {
    use super::split_source;

    #[test]
    fn a_source_filter_is_a_kind_or_one_place() {
        assert_eq!(split_source(None), (None, None));
        assert_eq!(split_source(Some("node")), (Some("node".into()), None));
        assert_eq!(
            split_source(Some("node:tgt_01:x")),
            (Some("node".into()), Some("tgt_01:x".into())),
            "a place id may hold a colon; a kind never does"
        );
    }
}
