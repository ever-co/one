//! Signed test calls carried exclusively by the control link. A private stage
//! can be checked before its policy is published. It never enters the live
//! policy, session store or token cache.

use crate::flow::Go;
use crate::text::{b64, digest, unb64};
use crate::{
    App, Core, Decision, Flow, Head, Lifetimes, Millis, Peer, Person, Place, Policy, Reach, Rights,
    StoreOp, Upstream,
};
use serde::{Deserialize, Serialize};
use std::{fmt, sync::Arc};

/// Lifetime of a test order, in seconds.
pub const LIFETIME: u64 = 60;
/// The only accepted JOSE header. An identity or link proof cannot be an order.
const HEADER: &[u8] = br#"{"alg":"ES256","typ":"ever-app-probe+jwt"}"#;

/// A worker reachable only through its gateway's installed service binding.
/// The override selects a version. Independent evidence is still required to
/// establish which version actually handled a successful request.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct EdgeTarget {
    /// Digest of the authorized transition.
    pub plan: String,
    /// Worker named by the approved binding.
    pub script: String,
    /// Expected deployment, even for a request without an override.
    pub deployment: String,
    /// Expected runtime version.
    pub version: String,
    /// Expected runtime version of the issuing gateway.
    pub gateway_version: String,
    /// Only a zero-percent candidate needs a version override.
    pub staged: bool,
}

impl EdgeTarget {
    fn valid(&self, binding: &str) -> bool {
        let uuid = |s: &str| {
            s.len() == 36
                && s.bytes().enumerate().all(|(i, b)| {
                    if matches!(i, 8 | 13 | 18 | 23) {
                        b == b'-'
                    } else {
                        b.is_ascii_digit() || (b'a'..=b'f').contains(&b)
                    }
                })
        };
        binding.starts_with(|c: char| c.is_ascii_uppercase())
            && binding.len() <= 64
            && binding
                .bytes()
                .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'_')
            && label(&self.script)
            && self.script.starts_with(|c: char| c.is_ascii_lowercase())
            && hash(&self.plan)
            && uuid(&self.deployment)
            && uuid(&self.version)
            && uuid(&self.gateway_version)
    }
}

/// The exact app and version named by the approved release. Its stage and
/// allowed paths are signed together with each test operation.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct Stage {
    /// The issuer of the gateway policy.
    pub owner: String,
    /// The one gateway that can carry out the order.
    pub gateway: String,
    /// The gateway program's image digest.
    pub program: String,
    /// The workspace (`wks_…`).
    pub workspace: String,
    /// App id.
    pub app: String,
    /// Logical environment.
    pub environment: String,
    /// The one private host.
    pub host: String,
    /// Release envelope digest.
    pub version: String,
    /// Private node port, version-specific cluster Service or installed binding.
    pub to: Upstream,
    /// Required only for a worker on the edge. Older orders remain byte-compatible.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub edge: Option<EdgeTarget>,
    /// Only the approved health and post-release paths.
    pub checks: Vec<String>,
    /// Reserved paths on the app that must never be reached by a health call.
    pub closed: Vec<String>,
}

/// The signed claims. The policy key signs a fresh order for each call.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct Claims {
    /// Service only.
    pub kind: String,
    /// App and environment, in the identity token's audience format.
    pub aud: String,
    /// The signed release binding.
    pub stage: Stage,
    /// GET or HEAD.
    pub method: String,
    /// The exact path, without query.
    pub path: String,
    /// Whether to use the built-in service identity.
    pub signed_in: bool,
    /// A fresh, random 128-bit nonce encoded as base64url.
    pub jti: String,
    /// Issued at, whole epoch seconds.
    pub iat: u64,
    /// Expires at, whole epoch seconds.
    pub exp: u64,
}

fn lower_hex(s: &str, n: usize) -> bool {
    s.len() == n
        && s.bytes()
            .all(|c| c.is_ascii_digit() || (b'a'..=b'f').contains(&c))
}

fn hash(s: &str) -> bool {
    s.strip_prefix("sha256:").is_some_and(|s| lower_hex(s, 64))
}

fn label(s: &str) -> bool {
    (1..=63).contains(&s.len())
        && !s.starts_with('-')
        && !s.ends_with('-')
        && s.bytes()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'-')
}

// Only names emitted by the private cluster renderer. No scheme selection,
// host override, ordinary Service, IP address or arbitrary DNS name.
fn service(url: &str) -> bool {
    let Some((name, port)) = url.strip_prefix("http://").and_then(|s| s.rsplit_once(':')) else {
        return false;
    };
    let Some((svc, ns)) = name.split_once(".eo-private-") else {
        return false;
    };
    label(svc)
        && svc.len() <= 52
        && lower_hex(ns, 32)
        && svc
            .strip_prefix("app-")
            .and_then(|s| s.split_once('-'))
            .is_some_and(|(version, process)| lower_hex(version, 32) && label(process))
        && port
            .parse::<u16>()
            .is_ok_and(|p| p != 0 && p.to_string() == port)
}

fn id(value: &str, prefix: &str) -> bool {
    value.strip_prefix(prefix).is_some_and(|s| {
        !s.is_empty()
            && s.len() <= 128
            && s.bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
    })
}

fn safe_path(s: &str) -> bool {
    s.len() <= 1024
        && s.starts_with('/')
        && !s.contains("//")
        && !s.split('/').any(|p| matches!(p, "." | ".."))
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'/' | b'-' | b'.' | b'~' | b'_'))
}

impl Stage {
    /// The exact audience of this app in this environment.
    #[must_use]
    pub fn audience(&self) -> String {
        format!("app:{}:{}", self.app, self.environment)
    }

    /// Valid private placement for this gateway form. No network request is made.
    #[must_use]
    pub fn permits(&self, reach: Reach) -> bool {
        id(&self.owner, "cp_")
            && id(&self.gateway, "gtw_")
            && id(&self.workspace, "wks_")
            && id(&self.app, "app_")
            && (id(&self.environment, "") || id(&self.environment, "preview:"))
            && hash(&self.program)
            && hash(&self.version)
            && self.host.contains('.')
            && self.host.len() <= 253
            && self.host.split('.').all(label)
            && self
                .host
                .rsplit('.')
                .next()
                .is_some_and(|n| n.bytes().any(|b| b.is_ascii_lowercase()))
            && (1..=2).contains(&self.checks.len())
            && self.checks.iter().all(|p| safe_path(p))
            && self.closed.len() <= 128
            && self.destination(reach)
    }

    fn destination(&self, reach: Reach) -> bool {
        match (reach, &self.to, &self.edge) {
            (Reach::Node, Upstream::Port(port), None) => *port > 0,
            (Reach::Cluster, Upstream::Service(url), None) => service(url),
            (Reach::Edge, Upstream::Binding(name), Some(target)) => target.valid(name),
            _ => false,
        }
    }

    fn app(&self) -> App {
        App {
            id: self.app.clone(),
            environment: self.environment.clone(),
            host: self.host.clone(),
            to: self.to.clone(),
            closed_paths: self.closed.clone(),
            ..App::default()
        }
    }
}

impl Claims {
    /// Verify the signed values independently of their signature.
    #[must_use]
    pub fn permits(&self, reach: Reach, now: u64) -> bool {
        self.kind == "service"
            && self.aud == self.stage.audience()
            && self.stage.permits(reach)
            && matches!(self.method.as_str(), "GET" | "HEAD")
            && self.stage.checks.contains(&self.path)
            && crate::request::route_path(&self.stage.app(), &self.path, &self.method).is_ok_and(
                |route| {
                    matches!(route.kind, ever_app_route::PathKind::Private)
                        && route.path == self.path
                },
            )
            && self.iat <= now
            && now < self.exp
            && self.iat.checked_add(LIFETIME) == Some(self.exp)
            && unb64(&self.jti).is_some_and(|n| n.len() == crate::NONCE_BYTES)
    }

    /// The ASCII signing input of the order, before its ES256 signature.
    #[must_use]
    pub fn signing_input(&self) -> Option<String> {
        let payload = serde_json::to_vec(self).ok()?;
        (payload.len() <= 16 * 1024).then(|| format!("{}.{}", b64(HEADER), b64(&payload)))
    }
}

/// The dedicated control message carrying a test result. It names the
/// exact policy under which the signed order was delivered.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Proof {
    /// The gateway that signed this message.
    pub gateway: String,
    /// Its installed program digest.
    pub program: String,
    /// Version in force when the gateway asked for the order.
    pub policy: u64,
    /// The single-use receipt.
    pub receipt: Receipt,
}

impl Proof {
    /// Only canonical program digests and complete, bounded observations.
    #[must_use]
    pub fn valid_for(&self, gateway: &str) -> bool {
        self.gateway == gateway && hash(&self.program) && self.receipt.valid()
    }
}

/// A receipt carries only bounded metadata, never a body, a token or a URL.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Receipt {
    /// The link body hash of the exact signed order.
    pub id: String,
    /// What the gateway observed.
    pub result: Outcome,
}

/// A test observation signed by the gateway on the private probe link.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "outcome", rename_all = "snake_case", deny_unknown_fields)]
pub enum Outcome {
    /// The order or the destination was refused.
    Refused,
    /// No complete, bounded response arrived in time.
    Failed,
    /// One HTTP exchange.
    Response {
        /// HTTP status code. No upgrades or redirects.
        status: u16,
        /// Time spent at the gateway.
        milliseconds: u32,
        /// SHA-256 of exactly the response bytes, lower-case hexadecimal.
        body_sha256: String,
    },
}

impl Receipt {
    /// Reject anything that should not be recorded as a test response.
    #[must_use]
    pub fn valid(&self) -> bool {
        self.id
            .strip_prefix("sha256:")
            .and_then(unb64)
            .is_some_and(|b| b.len() == 32)
            && match &self.result {
                Outcome::Failed | Outcome::Refused => true,
                Outcome::Response {
                    status,
                    milliseconds,
                    body_sha256,
                } => {
                    matches!(status, 200..=299 | 400..=599)
                        && u64::from(*milliseconds) < LIFETIME * 1000
                        && lower_hex(body_sha256, 64)
                }
            }
    }
}

/// A control-plane order. The program digest comes from this gateway's own
/// settings. Keep the token out of event debug and trace serialization.
#[derive(Clone)]
pub struct Order {
    jwt: String,
    program: String,
}

impl fmt::Debug for Order {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Order").finish_non_exhaustive()
    }
}

impl Order {
    /// An untrusted signed input. The core verifies every claim before use.
    #[must_use]
    pub const fn new(jwt: String, program: String) -> Self {
        Self { jwt, program }
    }

    /// Outer time limit for the gateway's HTTP operation. This can only shorten
    /// an attempt. Authorization always requires the core's signed validation.
    #[must_use]
    pub fn deadline(&self) -> Option<Millis> {
        self.read()?.0.exp.checked_mul(1000)
    }

    pub(crate) fn service_release(&self) -> Option<(String, u64)> {
        let (claims, _, _) = self.read()?;
        claims
            .signed_in
            .then_some((claims.stage.version, claims.exp))
    }

    fn read(&self) -> Option<(Claims, &str, Vec<u8>)> {
        if self.jwt.len() > 24 * 1024 {
            return None;
        }
        let (input, sig) = self.jwt.rsplit_once('.')?;
        let (header, payload) = input.split_once('.')?;
        if header != b64(HEADER) {
            return None;
        }
        let signature = unb64(sig)?;
        if signature.len() != 64 {
            return None;
        }
        let claims: Claims = serde_json::from_slice(&unb64(payload)?).ok()?;
        Some((claims, input, signature))
    }
}

fn refused(flow: &Flow) -> Go<Decision> {
    flow.write(
        StoreOp::ProbeAudit,
        vec![flow.audit("control", None, "test.call.refused")],
    )?;
    Ok(Decision::End {
        code: "test_path_refused",
    })
}

impl Core {
    fn within_policy(&self, flow: &Flow, kept: &crate::KeptPolicy, claims: &Claims) -> Go<bool> {
        // As in learn_policy, reconstruct effective rights from the signed
        // document and local restrictions. A stored projection alone cannot
        // authorize a path, nor can a new order widen a waiting change.
        let Ok(received) = self.received(flow, kept)? else {
            return Ok(false);
        };
        let local = &kept.local;
        let taken = local.over(received.document(), Some(&kept.in_force), &[]);
        let policy = crate::document::InForce::new(taken.document, &local.former);
        let stage = &claims.stage;
        if !policy.is_open(flow.now) || policy.held(&stage.host, flow.now).is_some() {
            return Ok(false);
        }
        let current = policy
            .document()
            .apps
            .iter()
            .find(|entry| entry.id == stage.app && entry.environment == stage.environment);
        let Some(entry) = current else {
            // A worker check can only travel through an already approved
            // private binding on this installed gateway.
            return Ok(self.settings.reach != Reach::Edge
                && matches!(policy.place(&stage.host, flow.now), Place::Nowhere));
        };
        if entry.host != stage.host
            || !entry
                .check_paths
                .as_ref()
                .is_some_and(|paths| paths.contains(&claims.path))
        {
            return Ok(false);
        }
        let Place::App(app) = policy.place(&stage.host, flow.now) else {
            return Ok(false);
        };
        Ok(matches!(
            app.state,
            crate::AppState::Ready | crate::AppState::Deploying
        ) && !app.everybody
            && app.public_routes.is_empty()
            && (!matches!(self.settings.reach, Reach::Node | Reach::Edge) || app.to == stage.to)
            && crate::request::route_path(&app, &claims.path, &claims.method)
                .is_ok_and(|route| matches!(route.kind, ever_app_route::PathKind::Private)))
    }

    pub(crate) fn probe(&mut self, flow: &Flow, order: &Order) -> Go<Decision> {
        let Some((claims, input, signature)) = order.read() else {
            return refused(flow);
        };
        let stage = &claims.stage;
        let kept = flow.newest_policy()?;
        let pin = kept.map_or(&self.settings.pin, |k| &k.pin);
        if (self.settings.reach == Reach::Edge && kept.is_none())
            || stage.owner != pin.owner
            || stage.gateway != self.settings.gateway
            || stage.workspace != self.settings.workspace
            || stage.program != order.program
            || stage.host == self.settings.home
            || !claims.permits(self.settings.reach, flow.now / 1000)
            || !flow.verified(&pin.key, &signature, input.as_bytes())?
        {
            return refused(flow);
        }
        let app = Arc::new(stage.app());
        // A pre-existing app may only be probed within its already approved
        // paths. A policy holding this host for another app wins over the order.
        if let Some(kept) = kept
            && !self.within_policy(flow, kept, &claims)?
        {
            return refused(flow);
        }
        let head = Head {
            method: claims.method,
            path: claims.path,
            host: app.host.clone(),
            fields: vec![],
            query: None,
            peer: Peer::LocalSocket,
        };
        let Ok(route) = crate::request::route_path(&app, &head.path, &head.method) else {
            return refused(flow);
        };
        if !matches!(route.kind, ever_app_route::PathKind::Private) || route.path != head.path {
            return refused(flow);
        }
        let replay = digest(
            "private-test-order",
            &[stage.gateway.as_bytes(), claims.jti.as_bytes()],
        );
        let (actor, action) = if claims.signed_in {
            ("svc_probe", "test.call.signed")
        } else {
            ("nobody", "test.call.anonymous")
        };
        let op = StoreOp::ProbeUse {
            hash: replay,
            ends_at: claims.exp.saturating_mul(1000),
            revision: kept.map_or(0, |k| k.revision),
        };
        if !flow.write(op, vec![flow.audit(actor, Some(&app.id), action)])? {
            return refused(flow);
        }
        let policy: Arc<dyn Policy> = Arc::new(PrivateStage(app.clone()));
        let mut decision =
            self.probe_request(flow, &head, &policy, &app, route, claims.signed_in)?;
        if let Some(target) = &stage.edge
            && let Decision::Forward(request) = &mut decision
        {
            if !claims.signed_in || request.to != stage.to {
                return refused(flow);
            }
            request
                .fields
                .push(("X-Ever-Probe-Id".into(), claims.jti.into()));
            if target.staged {
                let selector = format!("{}=\"{}\"", target.script, target.version);
                request.fields.push((
                    "Cloudflare-Workers-Version-Overrides".into(),
                    selector.into(),
                ));
            }
        }
        Ok(decision)
    }
}

/// A candidate is never added to the live host map. It grants no person or
/// peer access. Anonymous tests use the ordinary app request decision.
struct PrivateStage(Arc<App>);
impl Policy for PrivateStage {
    fn place(&self, host: &str, _: Millis) -> Place {
        if self.0.host == host {
            Place::App(self.0.clone())
        } else {
            Place::Nowhere
        }
    }
    fn is_open(&self, _: Millis) -> bool {
        true
    }
    fn is_active(&self, _: &str) -> bool {
        false
    }
    fn is_admin(&self, _: &str) -> bool {
        false
    }
    fn rights(&self, _: &App, _: &Person, _: Millis) -> Option<Rights> {
        None
    }
    fn peer(&self, _: &App, _: &str, _: Millis) -> Option<bool> {
        None
    }
    fn has_peer(&self, _: &App, _: Millis) -> bool {
        false
    }
    fn is_read_only(&self, _: &App, _: Millis) -> bool {
        true
    }
    fn lifetimes(&self) -> Lifetimes {
        Lifetimes::default()
    }
}
