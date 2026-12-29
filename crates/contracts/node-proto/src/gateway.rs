//! The node's app gateway (spec 088 / H67): `app_gateway.apply` runs the wanted image of one gateway
//! beside the one that serves and moves the requests to it once it listens (the switch of decision 11).
//!
//! Its payload never carries a secret. The agent makes the gateway's sealing keys on the node, at the
//! first apply, and the pin is public: the policy's key and the control plane that owns it. The gateway
//! reaches One only through the agent's socket, which carries its signed requests on as they are (plan
//! section 3, L6).
//!
//! The gateway is never on an environment's own network. For each environment network with an app
//! behind it, the agent makes an internal network where only the gateway (as
//! `gateway.ever.internal`, its services listener answering only the key set) and the containers of
//! those apps are. Both answers say whether those environments are private (`privateNetwork`, spec 088 decision 9): false when any way into their processes skips the
//! gateway (a port of the host published by a container on their network, a layer-4 route, or an HTTP
//! route that the gateway does not decide). It is a fact for One to report, never a refusal here.

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

/// `app_gateway.apply`: run this gateway with this image. A task: the new one may take a minute to listen.
pub const APP_GATEWAY_APPLY: &str = "app_gateway.apply";
/// `app_gateway.look`: what serves and how private its environments are; it changes nothing.
pub const APP_GATEWAY_LOOK: &str = "app_gateway.look";

/// Optional `check` of `app_gateway.look`. Old agents return only [`GatewayLooked`],
/// which intentionally cannot satisfy a private release check. No keys beyond the
/// gateway's public pin or edge certificate contents travel in this request.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct GatewayCheck {
    /// What the controller expects to be installed.
    pub gateway: GatewayApply,
    /// The approved environment network, even before the first process exists.
    pub network: String,
    /// The home and app routes, in that order.
    pub routes: [GatewayScope; 2],
}

/// A dedicated edge scope and its one and only HTTP route.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GatewayScope {
    /// Environment and resource, as in `edge.apply`.
    pub scope: String,
    /// The exact unresolved HTTP route from the approved state's `http_routes`.
    /// The edge owns its wire format. No certificates or other scopes are returned.
    pub route: Value,
}

/// Whether one part of a private install can be created or reused.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum GatewayPlacement {
    /// Not installed yet.
    Vacant,
    /// Exactly the requested configuration.
    Bound,
    /// Unknown, already used for something else, or another way reaches this app.
    Conflict,
}

/// The answer to a [`GatewayCheck`], freshly read on the node.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GatewayInspection {
    /// The usual readback, including the live network check.
    pub status: GatewayLooked,
    /// Match against the full image and configuration kept on the node.
    pub gateway: GatewayPlacement,
    /// Match against each edge scope, in request order.
    pub routes: [GatewayPlacement; 2],
    /// Both routes are served, the app upstreams resolve to ready replicas and
    /// the provider has exactly those addresses.
    pub ready: bool,
}

/// What `app_gateway.apply` takes.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct GatewayApply {
    /// The image, by digest: `<name>@sha256:<64 small hexadecimal digits>`. A tag is refused.
    pub digest: String,
    /// The gateway it runs.
    pub config: GatewayConfig,
}

/// Which gateway a node runs, and the key its policies are signed with.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct GatewayConfig {
    /// The gateway (`gtw_…`).
    pub gateway: String,
    /// Its workspace (`wks_…`).
    pub workspace: String,
    /// The host of its home (`apps.example.com`).
    pub home: String,
    /// The pin, as the program reads it: kept from the first apply on. A later apply with another pin is
    /// refused: a new policy key comes in a document, signed by the key before.
    pub pin: GatewayPin,
}

/// The policy's public key and the control plane that owns it (the core's `Pin`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct GatewayPin {
    /// A public JWK.
    pub key: Map<String, Value>,
    /// The control plane (`cp_…`).
    pub owner: String,
}

/// What `app_gateway.apply` answers.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GatewayApplied {
    /// The generation that serves now.
    pub generation: u64,
    /// The image it runs.
    pub serving: String,
    /// No way into the environments behind the gateway skips it (see the module).
    #[serde(rename = "privateNetwork", default)]
    pub private_network: bool,
    /// The environment networks with an app behind it, each with its internal network.
    #[serde(default)]
    pub networks: Vec<String>,
    /// What did not go as it must after the new generation began to serve: the apply still
    /// served. The apps' networks the node mends on its own within a minute; a file of what One
    /// asked for that did not take its place (the agent writes it before the switch, so this
    /// is a failed rename) takes One's next apply.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub warning: Option<String>,
}

/// What `app_gateway.look` answers.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GatewayLooked {
    /// The generation that serves and its image; none before an apply has served.
    pub serving: Option<GatewayServing>,
    /// No way into the environments behind the gateway skips it (see the module).
    #[serde(rename = "privateNetwork")]
    pub private_network: bool,
    /// The environment networks with an app behind it, each with its internal network.
    pub networks: Vec<String>,
}

/// The generation that serves, in [`GatewayLooked`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GatewayServing {
    /// The generation.
    pub generation: u64,
    /// The image it runs.
    pub digest: String,
}

impl GatewayApply {
    /// Why the payload cannot be run, for a person; `None` when it can.
    #[must_use]
    pub fn refusal(&self) -> Option<&'static str> {
        let config = &self.config;
        if !by_digest_lower(&self.digest) {
            return Some(
                "`digest` is an image by digest: `<name>@sha256:<64 small hexadecimal digits>`",
            );
        }
        if !id_with(&config.gateway, "gtw_") {
            return Some("`config.gateway` is a gateway's id (`gtw_…`)");
        }
        if !id_with(&config.workspace, "wks_") {
            return Some("`config.workspace` is a workspace's id (`wks_…`)");
        }
        if !host(&config.home) {
            return Some("`config.home` is a host name");
        }
        if !id_with(&config.pin.owner, "cp_") || config.pin.key.is_empty() {
            return Some("`config.pin` is a public key and its owner (`cp_…`)");
        }
        None
    }

    /// The digest of the image alone (`sha256:<hex>`), as the program's `--digest` takes it.
    #[must_use]
    pub fn image_digest(&self) -> Option<&str> {
        let (_, hex) = self.digest.split_once('@')?;
        Some(hex)
    }
}

/// `name@sha256:<64 small hexadecimal digits>`, the name without blanks.
fn by_digest_lower(image: &str) -> bool {
    image.split_once("@sha256:").is_some_and(|(name, hex)| {
        !name.is_empty()
            && name.bytes().all(|b| b.is_ascii_graphic() && b != b'@')
            && hex.len() == 64
            && hex
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    })
}

/// `prefix` and then letters, digits and `_`, at most 64 in all: it stands in a container's arguments.
fn id_with(id: &str, prefix: &str) -> bool {
    id.strip_prefix(prefix).is_some_and(|rest| {
        !rest.is_empty()
            && id.len() <= 64
            && rest.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
    })
}

/// A host name: small letters, digits, `-` and `.`, at most 253.
fn host(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 253
        && !name.starts_with(['.', '-'])
        && !name.ends_with('.')
        && name
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-' || b == b'.')
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn apply() -> GatewayApply {
        let payload = json!({
            "digest": format!("registry.example.com/ever-app-gateway@sha256:{}", "0a".repeat(32)),
            "config": {
                "gateway": "gtw_1",
                "workspace": "wks_1",
                "home": "apps.example.com",
                "pin": { "key": { "kty": "EC", "crv": "P-256", "x": "x", "y": "y" }, "owner": "cp_1" },
            },
        });
        serde_json::from_value(payload).unwrap()
    }

    /// A change that spoils a payload.
    type Change = fn(&mut GatewayApply);

    #[test]
    fn a_payload_names_an_image_by_digest_and_one_gateway() {
        let good = apply();
        assert_eq!(good.refusal(), None);
        assert_eq!(
            good.image_digest(),
            Some(format!("sha256:{}", "0a".repeat(32)).as_str())
        );
        let changes: [(&str, Change); 8] = [
            ("a tag", |a| {
                a.digest = "registry.example.com/ever-app-gateway:1".into();
            }),
            ("capitals", |a| a.digest = a.digest.to_uppercase()),
            ("a short digest", |a| a.digest.truncate(a.digest.len() - 1)),
            ("no gateway id", |a| a.config.gateway = "gtw_".into()),
            ("an argument", |a| {
                a.config.gateway = "gtw_1 --keys -".into();
            }),
            ("no workspace id", |a| a.config.workspace = "gtw_1".into()),
            ("a home with a path", |a| {
                a.config.home = "apps.example.com/x".into();
            }),
            ("no owner", |a| a.config.pin.owner = String::new()),
        ];
        for (why, change) in changes {
            let mut bad = apply();
            change(&mut bad);
            assert!(bad.refusal().is_some(), "{why}");
        }
    }

    #[test]
    fn the_answer_round_trips() {
        let applied = GatewayApplied {
            generation: 3,
            serving: apply().digest,
            private_network: false,
            networks: vec!["ever-env-1".into()],
            warning: None,
        };
        let text = serde_json::to_value(&applied).unwrap();
        assert_eq!(text["generation"], 3);
        assert_eq!(text["privateNetwork"], false);
        assert_eq!(text["networks"][0], "ever-env-1");
        assert!(text.get("warning").is_none(), "left out when all went well");
        assert_eq!(
            serde_json::from_value::<GatewayApplied>(text).unwrap(),
            applied
        );
        let warned = GatewayApplied {
            warning: Some("the apps' networks: web-0".into()),
            ..applied
        };
        let text = serde_json::to_value(&warned).unwrap();
        assert_eq!(text["warning"], "the apps' networks: web-0");
        assert_eq!(
            serde_json::from_value::<GatewayApplied>(text).unwrap(),
            warned
        );
        let looked = GatewayLooked {
            serving: None,
            private_network: true,
            networks: Vec::new(),
        };
        let text = serde_json::to_value(&looked).unwrap();
        assert_eq!(text["privateNetwork"], true);
        assert!(text["serving"].is_null());
        assert_eq!(
            serde_json::from_value::<GatewayLooked>(text).unwrap(),
            looked
        );
    }
}
