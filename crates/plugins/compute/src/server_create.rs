//! `compute.servers.create` (spec 081, plan §4): the creation behind `POST
//! /v1/compute/servers` as an action, so another plugin creates a server through the action
//! registry (`accounts.adopt_server`). The REST route is unchanged. Only `kind: byo` through the
//! action for now (H27 adds the others); a `request_key` makes a call safe to repeat: the same
//! key and input answer the same server, without its token.
//!
//! `compute.servers.token.rotate`: `POST /v1/compute/servers/{id}/token` as an
//! action, so a caller whose first answer was lost (a repeat shows no token) can still enrol the
//! machine through the registry. Both answer a token once (`shown_once`): they are on
//! `/v1/actions`, the CLI, MCP and the assistant, where a call waits for the person's
//! confirmation, whose answer alone shows the token (spec 081). The old token stops working:
//! the server's enrolment ends and its open link closes. The
//! action refuses a server the platform manages (the REST route, behind the console's
//! warning, does not), and with `unless_linked_before` issues none for a server whose agent has
//! linked.

use std::sync::Arc;

use async_trait::async_trait;
use ever_one_core::OneError;
use ever_one_plugin_api::{Action, ActionContext};
use ever_one_tenancy::Access;
use serde_json::{Value, json};

use crate::Deps;
use crate::labels::MAX_LABELS;
use crate::servers::{Issue, NewServer, issue_token, known_providers, make};

/// The action's name.
pub(crate) const NAME: &str = "compute.servers.create";
/// The action that issues a server a new token.
pub(crate) const TOKEN: &str = "compute.servers.token.rotate";

/// What a repeated creation's answer says, in place of the token it no longer shows.
const ENROL: &str = "this request_key made this server before, and its token is shown only once. \
     If the machine has not linked yet, enrol it with a new token (`compute.servers.token.rotate`, \
     which answers the token and the install command once; the old token stops working), or over \
     SSH (`compute.servers.ssh.set`, then `compute.servers.bootstrap`)";

/// The action.
pub(crate) struct CreateServer(pub(crate) Option<Deps>);

/// The input schema: what [`make`] enforces. `provider` lists the providers installed here when
/// the plugin is started.
fn schema(providers: Option<&[String]>) -> Value {
    let mut provider = json!({ "type": "string", "minLength": 1, "maxLength": 40,
        "description": "The provider the machine is at, when it was adopted from a connected account: one installed here (a cloud, or a connected account's provider)" });
    if let Some(known) = providers.filter(|k| !k.is_empty()) {
        provider["enum"] = json!(known);
    }
    json!({
        "type": "object",
        "properties": {
            "name": { "type": "string", "minLength": 1, "maxLength": 63,
                      "description": "The server's name: lowercase letters, digits and hyphens" },
            "kind": { "type": "string", "enum": ["byo"],
                      "description": "`byo`: a machine of yours that runs the agent (the default, and the only kind here for now)" },
            "provider": provider,
            "provider_ref": { "type": "string", "minLength": 1, "maxLength": 200,
                              "description": "The machine's id at `provider`; removing the server never calls the provider" },
            "labels": { "type": "object", "maxProperties": MAX_LABELS,
                        "additionalProperties": { "type": "string", "maxLength": 63 },
                        "description": "Labels to set, at most 64, with the rules of `compute.servers.labels.set`: a key is an optional DNS prefix and `/`, then up to 63 of `A-Za-z0-9._-`, starting and ending with a letter or digit; a value is empty or the same; none under `ever.`" },
            "request_key": { "type": "string", "minLength": 1, "maxLength": 200,
                             "description": "A key for this creation, the workspace's: the same key and input answer the same server, without its token; the same key with another input is refused, naming the fields that differ" }
        },
        "required": ["name"],
        "additionalProperties": false
    })
}

fn text(input: &Value, key: &str) -> Option<String> {
    input.get(key).and_then(Value::as_str).map(str::to_owned)
}

fn started(deps: Option<&Deps>) -> Result<&Deps, OneError> {
    deps.ok_or_else(|| OneError::NotConfigured("the compute plugin is not started".into()))
}

/// The caller's access in the action's workspace.
fn access(cx: &ActionContext) -> Result<Access, OneError> {
    let account = cx
        .principal
        .account()
        .ok_or_else(|| OneError::forbidden("sign in required"))?;
    Ok(Access {
        principal: cx.principal.clone(),
        account,
        workspace: cx.workspace,
        scope: None,
    })
}

#[async_trait]
impl Action for CreateServer {
    fn name(&self) -> &'static str {
        NAME
    }

    fn description(&self) -> &'static str {
        "Add a server of your own (`kind: byo`): a machine that runs the agent. The answer carries the server's token and install command, shown once and never again. With a `request_key`, calling again with the same key and input answers the same server without its token, and says how to enrol it without one. `provider` and `provider_ref` name an adopted machine at its provider; removing the server never calls that provider."
    }

    fn input_schema(&self) -> Value {
        schema(self.0.as_ref().map(known_providers).as_deref())
    }

    fn permission(&self) -> &'static str {
        "compute:manage"
    }

    fn shown_once(&self) -> &'static [&'static str] {
        &["/token", "/install"]
    }

    async fn run(&self, cx: &ActionContext, input: Value) -> Result<Value, OneError> {
        let deps = started(self.0.as_ref())?;
        let made = make(
            deps,
            &access(cx)?,
            NewServer {
                name: text(&input, "name").unwrap_or_default(),
                kind: text(&input, "kind"),
                provider: text(&input, "provider"),
                provider_ref: text(&input, "provider_ref"),
                labels: input
                    .get("labels")
                    .and_then(Value::as_object)
                    .cloned()
                    .unwrap_or_default(),
                request_key: text(&input, "request_key"),
                ..NewServer::default()
            },
        )
        .await?;
        let mut answer = made.answer(deps);
        answer["target"] = json!(made.target);
        answer["repeated"] = json!(made.repeated);
        if made.repeated {
            answer["next"] = json!(ENROL);
        }
        Ok(answer)
    }
}

/// The action that issues a server a new token.
pub(crate) struct RotateToken(pub(crate) Option<Deps>);

#[async_trait]
impl Action for RotateToken {
    fn name(&self) -> &'static str {
        TOKEN
    }

    fn description(&self) -> &'static str {
        "Issue a server a new token: the old one stops working (an agent linked with it is cut off, and an unexpired enrolment ends). The answer carries the token and the install command, shown once and never again. For a machine whose agent never linked, its first answer having been lost. With `unless_linked_before`, a server whose agent has ever linked keeps its token: the answer says `rotated: false` and carries none. Refused for a server the platform manages: you cannot restart its agent, so it would stay offline."
    }

    fn input_schema(&self) -> Value {
        crate::ssh_surface::server_schema(&json!({
            "unless_linked_before": { "type": "boolean",
                "description": "Issue no token when the server's agent has ever linked (its token works): the answer then says `rotated: false`" }
        }))
    }

    fn permission(&self) -> &'static str {
        "compute:manage"
    }

    /// The old token stops working: an agent still using it is cut off.
    fn destructive(&self) -> bool {
        true
    }

    fn shown_once(&self) -> &'static [&'static str] {
        &["/token", "/install"]
    }

    async fn run(&self, cx: &ActionContext, input: Value) -> Result<Value, OneError> {
        let deps = started(self.0.as_ref())?;
        let server =
            text(&input, "server").ok_or_else(|| OneError::invalid("`server` is required"))?;
        let how = Issue {
            refuse_managed: true,
            unless_linked_before: input
                .get("unless_linked_before")
                .and_then(Value::as_bool)
                .unwrap_or(false),
        };
        let mut answer = issue_token(deps, &access(cx)?, &server, how).await?;
        answer["server"] = json!(server);
        Ok(answer)
    }
}

/// The actions of a started plugin, or their descriptions.
pub(crate) fn actions(deps: Option<&Deps>) -> Vec<Arc<dyn Action>> {
    vec![
        Arc::new(CreateServer(deps.cloned())),
        Arc::new(RotateToken(deps.cloned())),
    ]
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    /// The schema says what is enforced: the labels' limit is
    /// `compute.servers.labels.set`'s, and `provider` lists the providers installed here. Before
    /// the plugin is started, or with no provider installed, it lists none (`make` then refuses
    /// every provider, saying none is installed).
    #[test]
    fn the_schema_says_what_is_enforced() {
        let started = super::schema(Some(&["digitalocean".to_owned(), "fake".to_owned()]));
        assert_eq!(
            started["properties"]["labels"]["maxProperties"],
            json!(super::MAX_LABELS)
        );
        assert_eq!(super::MAX_LABELS, 64);
        assert_eq!(
            started["properties"]["provider"]["enum"],
            json!(["digitalocean", "fake"])
        );
        let unstarted = super::schema(None);
        assert!(unstarted["properties"]["provider"].get("enum").is_none());
        let none = super::schema(Some(&[]));
        assert!(none["properties"]["provider"].get("enum").is_none());
    }
}
