//! A server's inventory for its page (spec 026 / H05, A-H05-17): what its agent finds
//! on the host now. H59's `inventory.scan` gives the containers, stacks, volumes and networks,
//! One's own (`managed`, labelled) and everything else (the orphans report: the agent never
//! touches those); H05's `images.list` gives every image with the containers that use it and
//! whether the prune keeps it. Read-only: both commands only read, and nothing is stored.

use std::sync::Arc;

use async_trait::async_trait;
use axum::extract::{Path, State};
use axum::{Json, Router};
use ever_one_core::OneError;
use ever_one_deploy_api::workload_target::{AgentChannel as _, IdempotencyKey, TargetError};
use ever_one_discovery_api::page::{self, PageRef, ScanPage};
use ever_one_discovery_api::{Inventory, SCAN_COMMAND, ScanRequest, kinds};
use ever_one_http_api::{ApiResult, CurrentPrincipal};
use ever_one_node_proto::command::IMAGES_LIST;
use ever_one_plugin_api::{Action, ActionContext};
use serde_json::{Value, json};

use crate::ssh_surface::{owned, server_schema, started, text};
use crate::{Deps, link, targets};

/// The most pages one scan may take (as H59's source takes).
const MAX_PAGES: usize = 64;

/// The kinds the page shows (a node scan's other kinds are H59's to show).
const SHOWN: &[&str] = &[
    kinds::CONTAINER,
    kinds::STACK,
    kinds::VOLUME,
    kinds::NETWORK,
];

struct ServerInventory(Option<Deps>);

#[async_trait]
impl Action for ServerInventory {
    fn name(&self) -> &'static str {
        "compute.servers.inventory"
    }
    fn description(&self) -> &'static str {
        "What a server's agent finds on the host now: containers, stacks, volumes and networks (One's own, labelled, and everything else, which the agent never touches), and every image with the containers that use it and whether the prune keeps it. Reads the host; changes nothing."
    }
    fn input_schema(&self) -> Value {
        server_schema(&json!({}))
    }
    fn permission(&self) -> &'static str {
        "compute:read"
    }
    fn destructive(&self) -> bool {
        false
    }
    async fn run(&self, cx: &ActionContext, input: Value) -> Result<Value, OneError> {
        let deps = started(self.0.as_ref())?;
        let server =
            text(&input, "server").ok_or_else(|| OneError::invalid("`server` is required"))?;
        owned(deps, cx, server).await?;
        let channel = link::Channel {
            hub: deps.links.clone(),
            server: server.to_owned(),
        };
        if !channel.connected() {
            return Err(OneError::Conflict(format!(
                "not-linked: the agent of `{server}` is not linked; its inventory is read live"
            )));
        }
        // An agent built without the scanner does not know `inventory.scan`, and an older one
        // not `images.list`: each part is null then, and the page says so.
        let inventory = match scan(&channel).await {
            Ok(inventory) => Some(inventory),
            Err(Scan::Unsupported) => None,
            Err(Scan::Failed(e)) => return Err(e),
        };
        let images = match channel
            .call(IMAGES_LIST, json!({}), read_key("images"))
            .await
        {
            Ok(answer) => answer.get("images").cloned().unwrap_or_else(|| json!([])),
            Err(TargetError::Unsupported(_)) => Value::Null,
            Err(e) => return Err(e.into()),
        };
        Ok(shape(server, inventory.as_ref(), images))
    }
}

/// The answer: the scan's items the page shows, by kind (null without a scan), and the images.
fn shape(server: &str, inventory: Option<&Inventory>, images: Value) -> Value {
    let of = |inventory: &Inventory, kind: &str| -> Value {
        inventory
            .items
            .iter()
            .filter(|i| i.kind == kind)
            .map(|i| {
                json!({
                    "key": i.key,
                    "name": i.name,
                    "state": i.state,
                    "managed": i.managed,
                    "attrs": i.attrs,
                })
            })
            .collect()
    };
    let mut out = json!({
        "server": server,
        "scanned_at_ms": inventory.map(|i| i.scanned_at_ms),
        "truncated": inventory.is_some_and(|i| i.truncated),
    });
    out["images"] = images;
    for kind in SHOWN {
        out[format!("{kind}s")] = inventory.map_or(Value::Null, |i| of(i, kind));
    }
    out
}

/// Why a scan gave no inventory.
enum Scan {
    /// The agent has no scanner.
    Unsupported,
    Failed(OneError),
}

/// A fresh key for a read (reads are not journalled).
fn read_key(what: &str) -> IdempotencyKey {
    IdempotencyKey::derived(&format!("inventory-{what}:{}", ulid::Ulid::new()))
}

/// `inventory.scan`, every page, joined.
async fn scan(channel: &link::Channel) -> Result<Inventory, Scan> {
    let nonce = ulid::Ulid::new().to_string();
    let mut pages: Vec<ScanPage> = Vec::new();
    let mut ask = ScanRequest::default();
    loop {
        if pages.len() >= MAX_PAGES {
            return Err(Scan::Failed(OneError::internal(format!(
                "the agent's inventory has more than {MAX_PAGES} pages"
            ))));
        }
        let offset = ask.page.as_ref().map_or(0, |p| p.offset);
        let key = IdempotencyKey::derived(&format!("inventory-scan:{nonce}:{offset}"));
        let payload = serde_json::to_value(&ask)
            .map_err(|e| Scan::Failed(OneError::internal(e.to_string())))?;
        let answer = match channel.call(SCAN_COMMAND, payload, key).await {
            Ok(answer) => answer,
            Err(TargetError::Unsupported(_)) => return Err(Scan::Unsupported),
            Err(e) => return Err(Scan::Failed(e.into())),
        };
        let one: ScanPage = serde_json::from_value(answer).map_err(|e| {
            Scan::Failed(OneError::internal(format!(
                "the agent's answer is not a scan page: {e}"
            )))
        })?;
        let next = one.next;
        let scan = one.scan.clone();
        pages.push(one);
        match next {
            None => break,
            Some(offset) => ask.page = Some(PageRef { scan, offset }),
        }
    }
    page::join(pages).map_err(|e| Scan::Failed(OneError::internal(e.to_string())))
}

pub(crate) fn actions(deps: Option<&Deps>) -> Vec<Arc<dyn Action>> {
    vec![Arc::new(ServerInventory(deps.cloned()))]
}

async fn inventory_route(
    State(h): State<targets::Http>,
    CurrentPrincipal(p): CurrentPrincipal,
    Path(server): Path<String>,
) -> ApiResult<Json<Value>> {
    h.run(&p, "compute.servers.inventory", json!({ "server": server }))
        .await
        .map(Json)
}

pub(crate) fn router(h: targets::Http) -> Router {
    Router::new()
        .route(
            "/servers/{server}/inventory",
            axum::routing::get(inventory_route),
        )
        .with_state(h)
}

#[cfg(test)]
mod tests {
    use ever_one_discovery_api::Inventory;
    use serde_json::json;

    use super::shape;

    #[test]
    fn the_answer_holds_the_shown_kinds_and_the_images() {
        let inventory: Inventory = serde_json::from_value(json!({
            "schema": 1, "scanned_at_ms": 5, "took_ms": 1, "probes": [], "truncated": false,
            "items": []
        }))
        .unwrap();
        let out = shape("srv_1", Some(&inventory), json!([{ "id": "sha256:a" }]));
        assert_eq!(out["containers"], json!([]));
        assert_eq!(out["volumes"], json!([]));
        assert_eq!(out["networks"], json!([]));
        assert_eq!(out["stacks"], json!([]));
        assert_eq!(out["images"][0]["id"], "sha256:a");
        // An older agent: no images, said as null; one without the scanner: no lists.
        assert!(shape("srv_1", Some(&inventory), serde_json::Value::Null)["images"].is_null());
        let unscanned = shape("srv_1", None, json!([]));
        assert!(unscanned["containers"].is_null() && unscanned["scanned_at_ms"].is_null());
    }
}
