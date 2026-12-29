//! `ever-one-app-gateway-api` — the app gateway contract (spec 088 / H67).
//!
//! An **app gateway** stands in front of a workspace's apps, in the customer's own place. It signs
//! people in and decides alone, from one signed document, who may open what. One writes that document,
//! installs the gateway and hears from it. This crate holds the words the two sides and the other
//! plugins share:
//!
//! - [`policy`]: the document (the contract S2, section 5, in `specs/088-app-gateway/contracts`);
//! - [`apps`]: [`GatewayApps`], where `resources` and the app catalog publish an app, withdraw it, and
//!   say what state it is in;
//! - [`hosts`]: [`GatewayHosts`], where each target kind says how a gateway is installed on it;
//! - [`link`]: [`GatewayLinks`], which tells a gateway that a newer document waits; [`AppProbes`], the
//!   test call to one version of an app; [`GatewayServices`], the part of the document that another
//!   plugin writes; [`GatewayControls`], what One answers a gateway that asks over the link;
//! - [`fake`]: one in-memory provider for all of them.
//!
//! The `app-gateway` plugin fills [`GatewayApps`], [`AppProbes`] and [`GatewayControls`]. Without it nothing here runs, and
//! a route with `auth: app` is refused at deploy with the reason (decision 70).

#![cfg_attr(
    test,
    allow(
        clippy::unwrap_used,
        clippy::expect_used,
        clippy::panic,
        reason = "assertions in tests are the point"
    )
)]

pub mod apps;
pub mod changes;
pub mod fake;
pub mod hosts;
pub mod link;
pub mod policy;

pub use ever_app_spec::Right;

pub use apps::{AppPublisher, AppRef, AppRoute, AppState, GatewayApps, Published};
pub use hosts::{
    Form, GatewayHost, GatewayHosts, GatewayMode, GatewayWish, HostState, HostStep, Place,
    PlanAction, PlanLine, Waiting,
};
pub use link::{
    Acks, AppProbe, AppProbes, GatewayControl, GatewayControls, GatewayLink, GatewayLinks,
    GatewayServices, ProbeCall, ProbeMethod, ProbeResult, Reported, ServiceReport, ServicesPart,
    ServicesSource,
};
pub use policy::{
    Access, AccessSummary, AnsweredBy, AppEntry, AppMode, AppSignIn, AppUpstream, DefaultAccess,
    Grant, Group, Lifetimes, LocalChange, Person, PersonStatus, Policy, PublicRoute,
    ResourcePolicy, SecondFactor, SignInHeaders, SignInMode, SignInRules, Subject,
};
