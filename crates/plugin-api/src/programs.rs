//! Durable programs a plugin contributes (spec 023, H02).
//!
//! The engine that runs them (`crates/programs`, a T2 primitive) needs Postgres, which this
//! contract must not; so a plugin hands the host an opaque [`ProgramDefinition`]: the kind, which
//! the host checks (namespaced by the plugin's id, unique in the installation, declared with
//! [`crate::Capability::ProgramsRun`]), and a handle only the engine opens. A plugin builds one
//! with `ever_one_programs::contribute(MyProgram)`.

use std::any::Any;
use std::sync::Arc;

/// A program definition, as the plugin host sees it.
pub trait ProgramDefinition: Send + Sync + 'static {
    /// `<plugin id>.<name>`.
    fn kind(&self) -> &'static str;

    /// The engine's own handle on the definition. Opaque here: the engine downcasts it.
    fn engine_handle(&self) -> Arc<dyn Any + Send + Sync>;
}
