//! Program definitions: the typed [`Program`] a plugin writes, and the object-safe
//! [`ErasedProgram`] the engine holds.

use std::collections::BTreeMap;
use std::sync::{Arc, PoisonError, RwLock};

use async_trait::async_trait;
use ever_one_core::OneError;
use serde::Serialize;
use serde::de::DeserializeOwned;

use crate::cx::StepCx;
use crate::model::{Spec, StepError, StepResult};

/// A program definition: Rust code, one `step` dispatching on the label (decision 1).
///
/// ```ignore
/// struct Rollout;
///
/// #[async_trait]
/// impl Program for Rollout {
///     const KIND: &'static str = "deployments.rollout";
///     type State = RolloutState;
///
///     async fn step(&self, cx: &mut StepCx<'_>, state: &mut RolloutState) -> StepResult {
///         match cx.label() {
///             "start" => Ok(Flow::next("wait_healthy")),
///             "wait_healthy" => Flow::done(&state.replicas),
///             other => Err(StepError::permanent(format!("no step `{other}`"))),
///         }
///     }
/// }
/// ```
///
/// A step's external side effects must be idempotent by [`StepCx::idempotency_key`]: a step that
/// is retried, or re-run after a crash, makes the same call with the same key.
#[async_trait]
pub trait Program: Send + Sync + 'static {
    /// `<plugin id>.<name>`, unique in the installation.
    const KIND: &'static str;

    /// What the program remembers between steps. References only, never secret values
    /// (Q-H02-4): it is stored as JSON in `one_program.state`.
    type State: Serialize + DeserializeOwned + Send + Sync + 'static;

    /// What the program declares: start label, group, signals, compensation, budgets, deadlines.
    fn spec(&self) -> Spec {
        Spec::DEFAULT
    }

    /// Runs the step named by [`StepCx::label`].
    async fn step(&self, cx: &mut StepCx<'_>, state: &mut Self::State) -> StepResult;
}

/// The object-safe face of a [`Program`]: what the engine registry holds, keyed by kind.
#[async_trait]
pub trait ErasedProgram: Send + Sync + 'static {
    /// The kind.
    fn kind(&self) -> &'static str;

    /// The declaration.
    fn spec(&self) -> &Spec;

    /// Runs one step on the stored state (JSON).
    async fn step(&self, cx: &mut StepCx<'_>, state: &mut serde_json::Value) -> StepResult;
}

/// A typed program behind the object-safe face.
pub struct Definition<P: Program> {
    program: P,
    spec: Spec,
}

impl<P: Program> Definition<P> {
    /// Wraps a program.
    #[must_use]
    pub fn new(program: P) -> Self {
        let spec = program.spec();
        Self { program, spec }
    }

    /// Wraps a program as the engine stores it.
    #[must_use]
    pub fn erased(program: P) -> Arc<dyn ErasedProgram> {
        Arc::new(Self::new(program))
    }
}

#[async_trait]
impl<P: Program> ErasedProgram for Definition<P> {
    fn kind(&self) -> &'static str {
        P::KIND
    }

    fn spec(&self) -> &Spec {
        &self.spec
    }

    async fn step(&self, cx: &mut StepCx<'_>, state: &mut serde_json::Value) -> StepResult {
        let mut typed: P::State = serde_json::from_value(state.clone()).map_err(|e| {
            StepError::permanent(format!(
                "the stored state does not match `{}`: {e}",
                P::KIND
            ))
        })?;
        let flow = self.program.step(cx, &mut typed).await?;
        *state = serde_json::to_value(&typed)?;
        Ok(flow)
    }
}

/// What a plugin's `Plugin::programs()` returns for `program`: the kind for the host's checks, and
/// the engine's handle (spec 023).
pub fn contribute<P: Program>(program: P) -> Arc<dyn ever_one_plugin_api::ProgramDefinition> {
    Arc::new(Contributed {
        kind: P::KIND,
        erased: Definition::erased(program),
    })
}

/// A contributed definition: the plugin API's opaque face over the engine's.
struct Contributed {
    kind: &'static str,
    erased: Arc<dyn ErasedProgram>,
}

impl ever_one_plugin_api::ProgramDefinition for Contributed {
    fn kind(&self) -> &'static str {
        self.kind
    }

    fn engine_handle(&self) -> Arc<dyn std::any::Any + Send + Sync> {
        Arc::new(self.erased.clone())
    }
}

/// The engine's definition behind a contributed one; `None` for a definition this engine did not
/// make (built by something other than [`contribute`]).
pub(crate) fn open(
    contributed: &dyn ever_one_plugin_api::ProgramDefinition,
) -> Option<Arc<dyn ErasedProgram>> {
    contributed
        .engine_handle()
        .downcast::<Arc<dyn ErasedProgram>>()
        .ok()
        .map(|handle| (*handle).clone())
}

/// Whether `kind` is `<plugin id>.<name>`: a valid plugin id, a dot, then `[a-z0-9_.-]+`.
#[must_use]
pub fn kind_is_valid(kind: &str) -> bool {
    let Some((plugin, name)) = kind.split_once('.') else {
        return false;
    };
    // The plugin id rule of `PluginId::is_valid`: `[a-z][a-z0-9-]*`, ≤ 32 bytes, no trailing `-`.
    let id = plugin.as_bytes();
    let plugin_ok = id.first().is_some_and(u8::is_ascii_lowercase)
        && id.len() <= 32
        && id.last() != Some(&b'-')
        && id
            .iter()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || *b == b'-');
    plugin_ok
        && !name.is_empty()
        && name.len() <= 64
        && name
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b"_.-".contains(&b))
}

/// The plugin a kind belongs to.
#[must_use]
pub fn owner_of(kind: &str) -> &str {
    kind.split_once('.').map_or(kind, |(plugin, _)| plugin)
}

/// The definitions an engine knows, by kind.
#[derive(Clone, Default)]
pub(crate) struct Registry {
    inner: Arc<RwLock<BTreeMap<&'static str, Arc<dyn ErasedProgram>>>>,
}

impl Registry {
    /// Adds a definition.
    pub(crate) fn add(&self, definition: Arc<dyn ErasedProgram>) -> Result<(), OneError> {
        let kind = definition.kind();
        if !kind_is_valid(kind) {
            return Err(OneError::invalid(format!(
                "program kind `{kind}` is not `<plugin id>.<name>`"
            )));
        }
        definition
            .spec()
            .validate()
            .map_err(|why| OneError::invalid(format!("program `{kind}`: {why}")))?;
        let mut map = self.inner.write().unwrap_or_else(PoisonError::into_inner);
        if map.contains_key(kind) {
            return Err(OneError::conflict(format!(
                "program kind `{kind}` is registered twice"
            )));
        }
        map.insert(kind, definition);
        Ok(())
    }

    /// A definition by kind.
    pub(crate) fn get(&self, kind: &str) -> Option<Arc<dyn ErasedProgram>> {
        self.inner
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .get(kind)
            .cloned()
    }

    /// Every registered kind.
    pub(crate) fn kinds(&self) -> Vec<String> {
        self.inner
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .keys()
            .map(|k| (*k).to_owned())
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::kind_is_valid;

    #[test]
    fn kinds_are_plugin_namespaced() {
        assert!(kind_is_valid("deployments.rollout"));
        assert!(kind_is_valid("programs.heartbeat"));
        assert!(kind_is_valid("compute.server_boot.v2"));
        assert!(!kind_is_valid("rollout"));
        assert!(!kind_is_valid("Deployments.rollout"));
        assert!(!kind_is_valid("deployments."));
        assert!(!kind_is_valid("deployments.Roll out"));
    }
}
