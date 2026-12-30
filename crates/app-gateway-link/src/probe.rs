//! One approved stage per provider. The hub is shared only with One's authenticated
//! link handler. Losing this process loses in-flight checks and fails the release
//! closed. Never reconstruct a check from a later report or resend an old order.

use std::{
    collections::HashMap,
    sync::{Arc, Mutex, MutexGuard, PoisonError},
    time::Duration,
};

use async_trait::async_trait;
use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use ever_one_app_gateway_api::{
    AppProbe, AppRef, AppRoute, AppUpstream, DefaultAccess, Form, GatewayMode, GatewayWish, Place,
    ProbeCall, ProbeMethod, ProbeResult, SignInMode,
};
use ever_one_app_gateway_core::{
    NONCE_BYTES, Reach, Upstream, link_body, link_nonce,
    probe::{Claims, EdgeTarget, LIFETIME, Outcome, Receipt, Stage},
};
use ever_one_core::OneError;
use ever_one_crypto::es256::{Es256PublicKey, Es256Signer};
use ring::rand::{SecureRandom as _, SystemRandom};
use tokio::sync::{Notify, oneshot};

use super::{Clock, system_seconds};

#[cfg(test)]
mod tests;

/// Supplied by the trusted promotion controller after installation, admission
/// and approval. Never construct from a probe caller's request.
#[derive(Clone, Copy)]
pub struct ApprovedStage<'a> {
    /// Installed, enforcing gateway.
    pub wish: &'a GatewayWish,
    /// Issuer of the pinned policy.
    pub owner: &'a str,
    /// Verified release envelope digest.
    pub version: &'a str,
    /// Route to precisely the staged port or Service, with the approved paths.
    pub route: &'a AppRoute,
}

/// A bounded queue of single-use orders for the authenticated link. Install
/// one clone on the link and bind the other to each release independently.
#[derive(Clone)]
pub struct ProbeHub(Arc<Inner>);

impl Default for ProbeHub {
    fn default() -> Self {
        Self::with_clock(Arc::new(system_seconds))
    }
}

struct Inner {
    clock: Clock,
    pending: Mutex<HashMap<String, Pending>>,
    changed: Notify,
}

struct Pending {
    gateway: String,
    program: String,
    snapshot: Option<Snapshot>,
    expires: u64,
    token: Option<String>,
    reply: oneshot::Sender<Outcome>,
}

/// An edge check cannot be used as a generic successful version probe.
/// Match the correlation id to an independent provider observation first.
pub struct BindingProbe(Bound);

/// An authenticated, content-free gateway response with its correlation id.
/// It is not evidence that the version override was applied.
pub struct BindingReply {
    /// Random id from the one-use signed order.
    pub id: String,
    /// When the gateway order was issued, in whole Unix seconds.
    pub issued_at: u64,
    /// Status, latency and digest only.
    pub result: ProbeResult,
}

impl BindingProbe {
    /// Send an order over the existing authenticated control link.
    ///
    /// # Errors
    /// Refuses unapproved requests, stale policy or an unconfirmed response.
    pub async fn call(&self, probe: &ProbeCall) -> Result<BindingReply, OneError> {
        self.0.request(probe).await
    }
}

struct Bound {
    hub: ProbeHub,
    snapshot: Option<Snapshot>,
    app: AppRef,
    stage: Stage,
    reach: Reach,
    signer: Arc<Es256Signer>,
}

#[derive(Clone)]
struct Snapshot {
    key: String,
    policy: u64,
}

impl Snapshot {
    fn matches(&self, key: &str, policy: u64) -> bool {
        self.key == key && self.policy == policy
    }
}

fn refused() -> OneError {
    tracing::warn!("gateway test call refused");
    OneError::forbidden("test_path_refused")
}

fn unavailable() -> OneError {
    OneError::internal("gateway test call failed")
}

impl ProbeHub {
    /// Create a hub with the same clock as the link for integration tests.
    /// All its clones share the one time source.
    #[must_use]
    pub fn with_clock(clock: Clock) -> Self {
        Self(Arc::new(Inner {
            clock,
            pending: Mutex::default(),
            changed: Notify::new(),
        }))
    }

    /// Construct a probe restricted to exactly one private release. The provider
    /// should live only for that release's promotion.
    ///
    /// # Errors
    /// Returns `test_path_refused` for a mismatched key, unsupported form or
    /// invalid stage. A public route cannot be staged through this provider.
    pub fn bind(
        &self,
        approved: ApprovedStage<'_>,
        signer: Arc<Es256Signer>,
    ) -> Result<Arc<dyn AppProbe>, OneError> {
        Ok(Arc::new(self.bound(approved, signer, None, None)?))
    }

    /// Pin the control key and confirmed policy from the publisher's
    /// enrollment check. Do not send an order to another installation.
    ///
    /// # Errors
    /// As for [`Self::bind`], or absent confirmation or key.
    pub fn bind_at(
        &self,
        approved: ApprovedStage<'_>,
        signer: Arc<Es256Signer>,
        key: String,
        policy: u64,
    ) -> Result<Arc<dyn AppProbe>, OneError> {
        if key.is_empty() || policy == 0 {
            return Err(refused());
        }
        Ok(Arc::new(self.bound(
            approved,
            signer,
            Some(Snapshot { key, policy }),
            None,
        )?))
    }

    /// Issue orders for one approved worker deployment only through the
    /// confirmed enrollment, policy and private service binding.
    ///
    /// # Errors
    /// Rejects missing confirmation, wrong form, unsafe selectors and public routes.
    pub fn bind_edge_at(
        &self,
        approved: ApprovedStage<'_>,
        signer: Arc<Es256Signer>,
        key: String,
        policy: u64,
        target: EdgeTarget,
    ) -> Result<BindingProbe, OneError> {
        if key.is_empty() || policy == 0 {
            return Err(refused());
        }
        self.bound(
            approved,
            signer,
            Some(Snapshot { key, policy }),
            Some(target),
        )
        .map(BindingProbe)
    }

    fn bound(
        &self,
        approved: ApprovedStage<'_>,
        signer: Arc<Es256Signer>,
        snapshot: Option<Snapshot>,
        edge: Option<EdgeTarget>,
    ) -> Result<Bound, OneError> {
        let ApprovedStage {
            wish,
            owner,
            version,
            route,
        } = approved;
        if wish.mode != GatewayMode::On
            || (wish.form == Form::Worker) != edge.is_some()
            || wish.place != Place::Yours
            || wish.target != route.target
            || wish.workspace != route.app.workspace
            || wish.home_host == route.host
            || route.resource.as_deref().is_none_or(str::is_empty)
            || route.access.default == DefaultAccess::Public
            || !route.access.public_routes.is_empty()
            || route.sign_in.mode != SignInMode::Identity
            || route.sign_in.headers.is_some()
            || Es256PublicKey::from_jwk(&wish.policy_key).as_ref() != Some(signer.public())
        {
            return Err(refused());
        }
        let (reach, to) = match &route.upstream {
            AppUpstream::Binding(name) => (Reach::Edge, Upstream::Binding(name.clone())),
            AppUpstream::Port(port) => (Reach::Node, Upstream::Port(*port)),
            AppUpstream::Service(url) => (Reach::Cluster, Upstream::Service(url.clone())),
            AppUpstream::Inner(_) => return Err(refused()),
        };
        let stage = Stage {
            gateway: wish.gateway.clone(),
            program: wish.digest.clone(),
            owner: owner.to_owned(),
            workspace: format!("wks_{}", wish.workspace),
            app: route.app.app.clone(),
            environment: route.app.environment.clone(),
            host: route.host.clone(),
            version: version.to_owned(),
            to,
            edge,
            checks: route.check_paths.clone(),
            closed: route.closed_paths.clone(),
        };
        if !stage.permits(reach) {
            return Err(refused());
        }
        Ok(Bound {
            hub: self.clone(),
            snapshot,
            app: route.app.clone(),
            stage,
            reach,
            signer,
        })
    }

    fn pending(&self) -> MutexGuard<'_, HashMap<String, Pending>> {
        self.0
            .pending
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    async fn dispatch(
        &self,
        claims: &Claims,
        token: String,
        snapshot: Option<Snapshot>,
    ) -> Result<ProbeResult, OneError> {
        let id = link_body(token.as_bytes());
        let (reply, receive) = oneshot::channel();
        {
            let mut queue = self.pending();
            if queue.len() >= 256
                || queue.contains_key(&id)
                || queue
                    .values()
                    .filter(|p| p.gateway == claims.stage.gateway)
                    .count()
                    >= 8
            {
                return Err(unavailable());
            }
            queue.insert(
                id.clone(),
                Pending {
                    gateway: claims.stage.gateway.clone(),
                    program: claims.stage.program.clone(),
                    snapshot,
                    expires: claims.exp,
                    token: Some(token),
                    reply,
                },
            );
        }
        let _guard = Cancel { hub: self, id };
        self.0.changed.notify_waiters();
        let reply = tokio::time::timeout(Duration::from_secs(LIFETIME), receive).await;
        match reply {
            Ok(Ok(Outcome::Response {
                status,
                milliseconds,
                body_sha256,
            })) => Ok(ProbeResult {
                status,
                milliseconds,
                body_sha256,
            }),
            Ok(Ok(Outcome::Refused)) => Err(refused()),
            _ => Err(unavailable()),
        }
    }

    /// The held policy question is already authenticated. Hand the order out
    /// exactly once, even when two generations of a gateway are asking.
    pub(super) async fn next(&self, gateway: &str, key: &str, policy: u64) -> (String, String) {
        loop {
            let wake = self.0.changed.notified();
            let now = (self.0.clock)();
            let token = self
                .pending()
                .values_mut()
                .find(|p| {
                    p.gateway == gateway
                        && p.expires > now
                        && p.token.is_some()
                        && p.snapshot.as_ref().is_none_or(|s| s.matches(key, policy))
                })
                .and_then(|p| {
                    p.snapshot.get_or_insert_with(|| Snapshot {
                        key: key.into(),
                        policy,
                    });
                    p.token.take().map(|token| (token, p.program.clone()))
                });
            if let Some(token) = token {
                return token;
            }
            wake.await;
        }
    }

    /// The control plane refused dispatch after the held question was woken.
    pub(super) fn cancel_delivery(&self, token: &str) {
        self.pending().remove(&link_body(token.as_bytes()));
    }

    /// A receipt only resolves a delivered order on the original enrollment.
    pub(super) fn accept(
        &self,
        gateway: &str,
        key: &str,
        policy: u64,
        program: &str,
        receipt: Receipt,
    ) -> bool {
        let mut queue = self.pending();
        if let Some(p) = queue.get(&receipt.id)
            && p.gateway == gateway
            && program == p.program
            && p.snapshot.as_ref().is_some_and(|s| s.matches(key, policy))
            && p.expires > (self.0.clock)()
            && p.token.is_none()
            && let Some(p) = queue.remove(&receipt.id)
        {
            return p.reply.send(receipt.result).is_ok();
        }
        false
    }
}

struct Cancel<'a> {
    hub: &'a ProbeHub,
    id: String,
}

impl Drop for Cancel<'_> {
    fn drop(&mut self) {
        self.hub.pending().remove(&self.id);
    }
}

#[async_trait]
impl AppProbe for Bound {
    async fn call(&self, probe: &ProbeCall) -> Result<ProbeResult, OneError> {
        Ok(self.request(probe).await?.result)
    }
}

impl Bound {
    async fn request(&self, probe: &ProbeCall) -> Result<BindingReply, OneError> {
        if self.app != probe.app
            || self.stage.version != probe.version
            || !self.stage.checks.contains(&probe.path)
        {
            return Err(refused());
        }
        let mut nonce = [0; NONCE_BYTES];
        SystemRandom::new()
            .fill(&mut nonce)
            .map_err(|_| unavailable())?;
        let iat = (self.hub.0.clock)();
        let claims = Claims {
            kind: "service".into(),
            aud: self.stage.audience(),
            stage: self.stage.clone(),
            path: probe.path.clone(),
            method: match probe.method {
                ProbeMethod::Get => "GET",
                ProbeMethod::Head => "HEAD",
            }
            .into(),
            signed_in: probe.signed_in,
            jti: link_nonce(&nonce),
            iat,
            exp: iat.saturating_add(LIFETIME),
        };
        if !claims.permits(self.reach, iat) {
            return Err(refused());
        }
        let input = claims.signing_input().ok_or_else(refused)?;
        let signature = self
            .signer
            .sign(input.as_bytes())
            .map_err(|_| unavailable())?;
        let token = format!("{input}.{}", URL_SAFE_NO_PAD.encode(signature));
        let result = self
            .hub
            .dispatch(&claims, token, self.snapshot.clone())
            .await?;
        Ok(BindingReply {
            id: claims.jti,
            issued_at: iat,
            result,
        })
    }
}
