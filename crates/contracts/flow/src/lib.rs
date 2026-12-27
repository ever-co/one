//! `ever-one-flow-api` — operations workflows (spec 082 / H61): the contract.
//!
//! A person describes what should happen and when: "on a push to main: back up the database,
//! deploy, check the site, and if the check fails roll back and tell me". That description is a
//! **workflow document** (`ever-flow/v1`), plain data that two editors, the CLI, agents and files
//! all write. The `flows` plugin stores documents with versions and runs them; it knows almost no
//! step or trigger by name. Every kind is a **registration** by the plugin that owns the capability
//! (constitution I): removing a plugin removes its kinds, and a document that uses a missing kind
//! reads "needs plugin …" and cannot run.
//!
//! - [`doc`]: the document's types, JSON and YAML parsing, the limits, the **canonical form** (one
//!   byte string per document, whatever the key order or whitespace it was written with) and its
//!   `hash`, and the JSON Schema of the format;
//! - [`placeholder`]: `{{ ns.path }}` references to the trigger, the inputs, earlier steps'
//!   outputs and the workspace, parsed in one pass, and their resolution against a [`placeholder::Scope`];
//! - [`condition`]: the condition tree an `if` step evaluates;
//! - [`carry`]: what a step's outputs carry of what it was given, for who chose a value;
//! - [`step`]: [`step::StepKindSpec`], how a kind runs ([`step::Runner`], [`step::StepRun`]), what
//!   a kind may ask of the engine ([`step::StepEnv`], [`step::CheckEnv`]), and the
//!   [`step::FlowSteps`] slot;
//! - [`trigger`]: [`trigger::TriggerKindSpec`], [`trigger::TriggerMatch`] and the
//!   [`trigger::FlowTriggers`] slot;
//! - [`hold`]: [`hold::HoldProvider`] (a maintenance window, a silence) and the [`hold::Holds`] slot;
//! - [`template`]: documents with inputs that plugins ship, and the [`template::FlowTemplates`] slot;
//! - [`catalogue`]: which plugin is expected to register each planned kind, so a missing one is
//!   named;
//! - [`mod@validate`]: every save-time [`validate::Problem`] a document can have;
//! - `testing` (feature `testing`): scripted providers and the kind conformance kit.
//!
//! The contract grows additively: a new field has a default, a new kind is a registration.

#![cfg_attr(
    test,
    allow(
        clippy::unwrap_used,
        clippy::expect_used,
        clippy::panic,
        reason = "assertions in tests are the point"
    )
)]

pub mod carry;
pub mod catalogue;
pub mod condition;
pub mod doc;
pub mod hold;
pub mod placeholder;
pub mod step;
pub mod template;
#[cfg(any(test, feature = "testing"))]
pub mod testing;
pub mod trigger;
pub mod validate;

pub use condition::{Condition, ConditionError, Op};
pub use doc::{
    Concurrency, Document, Edge, HoldRule, Input, InputType, Layout, Retry, Settings, Step, Target,
    Trigger, When,
};
pub use hold::{Hold, HoldProvider, Holds};
pub use placeholder::{MapScope, Namespace, Reference, Scope, Unresolved};
pub use step::{
    CheckEnv, FlowSteps, Follow, KeyedProgram, Lookup, OnRule, Output, Polled, ProgramState,
    Registered, RunRef, Runner, Started, StepCheck, StepDoc, StepEnv, StepFault, StepInput,
    StepKind, StepKindSpec, StepRun, ValueKind,
};
pub use template::{FlowTemplates, Need, Template};
pub use trigger::{
    Fired, FlowTriggers, Subject, SubjectKind, TriggerKind, TriggerKindSpec, TriggerMatch,
    TriggerSource, topic_workspace,
};
pub use validate::{Kinds, KindsView, Problem, SaveContext, validate};
