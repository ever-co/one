//! `ever-one-instance-fakes` — doubles of everything the agent runtime (`ever-instance-agent`,
//! spec 016) talks to, so it can be proven without a cloud account, a controller or a model key
//! (constitution I: a fake beside every provider):
//!
//! - [`FakeController`]: the Runtime API a controller serves (`instance-proto`): enrollment signed
//!   with an Ed25519 key, identities from a development Instance CA ([`DevCa`]), the link, meter
//!   events, uploads, GitHub tokens, certificate renewal, the secrets lease and release bundles;
//! - [`FakeGateway`]: Ever One's inference gateway, replaying recorded Anthropic / `OpenAI` responses
//!   with `X-Ever-Cost-Micros`;
//! - [`FakeBao`]: Ever One's bao-edge (certificate login, KV reads, renew, revoke);
//! - [`FakeProvider`]: a model provider (Anthropic and `OpenAI` wire) behind the real gateway
//!   (spec 017).
//!
//! Every fake listens on `127.0.0.1` with TLS from the same [`DevCa`] and keeps what it receives for
//! the tests to inspect. None uses a timer, so tests may run under a paused tokio clock. A test
//! double, never a service.

#![cfg_attr(
    test,
    allow(
        clippy::unwrap_used,
        clippy::expect_used,
        reason = "assertions in tests are the point"
    )
)]

pub mod bao;
pub mod bundle;
pub mod ca;
pub mod controller;
pub mod gateway;
pub mod provider;
pub mod scenario;
mod tls;

use std::sync::Arc;

pub use bao::{BaoOptions, FakeBao};
pub use bundle::{pack_bundle, sha256_hex, unpack_bundle};
pub use ca::{ClientAuth, DevCa, SignedCert, instance_id_of};
pub use controller::{ControllerOptions, FakeController, SignatureMode, TokenSpec};
pub use gateway::{Canned, FakeGateway, GatewayOptions, GatewayRequest};
pub use provider::{FakeProvider, ProviderRequest, ProviderStep};
pub use scenario::{Answer, Pause, Scenario, Step};
pub use tls::PeerInstance;

/// What [`Fakes::start`] starts.
#[derive(Debug, Default, Clone)]
pub struct FakesOptions {
    /// The controller.
    pub controller: ControllerOptions,
    /// The inference gateway.
    pub gateway: GatewayOptions,
    /// bao-edge.
    pub bao: BaoOptions,
}

/// The three fakes, wired together: one CA, the controller's enrollment pointing at the gateway and
/// bao-edge, the gateway accepting bao's `llm.token`.
#[derive(Debug, Clone)]
pub struct Fakes {
    /// The development Instance CA (trust anchor of every fake).
    pub ca: Arc<DevCa>,
    /// The controller.
    pub controller: FakeController,
    /// The inference gateway.
    pub gateway: FakeGateway,
    /// bao-edge.
    pub bao: FakeBao,
}

impl Fakes {
    /// Starts bao-edge, the gateway and the controller on ephemeral loopback ports.
    ///
    /// # Errors
    /// Binding, TLS or key generation.
    pub async fn start(opts: FakesOptions) -> anyhow::Result<Self> {
        let ca = Arc::new(DevCa::new()?);
        let bao = FakeBao::start(ca.clone(), opts.bao).await?;
        let mut gateway_opts = opts.gateway;
        if gateway_opts.token.is_none() {
            gateway_opts.token = Some(bao.llm_token());
        }
        let gateway = FakeGateway::start(ca.clone(), gateway_opts).await?;
        let controller =
            FakeController::start(ca.clone(), opts.controller, &gateway.url(), &bao.url()).await?;
        Ok(Self {
            ca,
            controller,
            gateway,
            bao,
        })
    }
}
