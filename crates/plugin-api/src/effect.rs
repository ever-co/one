//! Effects — what a plugin asks the core to do.
//!
//! A plugin **proposes**; the core **performs**. A plugin returns a list of [`Effect`]s and the
//! core applies them inside one transaction, after checking that the plugin declared the
//! capability each one requires. So a bug in a plugin cannot publish an event out of band or
//! enqueue work it was never allowed to run.
//!
//! The quiet benefit is testability: because a plugin returns a description of what should
//! happen rather than doing it, most plugin logic is testable with no database at all — call the
//! function, assert on the effects.
//!
//! (Billing movements join this enum, behind `MoneyPropose`, when the billing phase lands.)

use ever_one_core::{JobSpec, PendingEvent};

use crate::manifest::Capability;

/// Something a plugin asks the core to do.
#[derive(Debug, Clone, PartialEq)]
#[non_exhaustive]
pub enum Effect {
    /// Publish a committed fact, via the transactional outbox.
    Event(PendingEvent),
    /// Enqueue deferred work.
    Job(JobSpec),
}

impl Effect {
    /// The capability a plugin must declare before the core will apply this effect.
    #[must_use]
    pub const fn required_capability(&self) -> Capability {
        match self {
            // An event is a statement about something the plugin already did within its own
            // schema; the outbox makes it true-by-commit.
            Self::Event(_) => Capability::RealtimeTopic,
            Self::Job(_) => Capability::JobsEnqueue,
        }
    }
}

/// The effects one action produced, in the order the plugin asked for them.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Effects(Vec<Effect>);

impl Effects {
    /// No effects — a read, or an action that decided to do nothing.
    #[must_use]
    pub const fn none() -> Self {
        Self(Vec::new())
    }

    /// Adds an effect.
    #[must_use]
    pub fn with(mut self, effect: Effect) -> Self {
        self.0.push(effect);
        self
    }

    /// Publishes a committed fact.
    #[must_use]
    pub fn event(self, event: PendingEvent) -> Self {
        self.with(Effect::Event(event))
    }

    /// Enqueues deferred work.
    #[must_use]
    pub fn job(self, job: JobSpec) -> Self {
        self.with(Effect::Job(job))
    }

    /// The effects, in order.
    #[must_use]
    pub fn as_slice(&self) -> &[Effect] {
        &self.0
    }

    /// How many effects.
    #[must_use]
    pub fn len(&self) -> usize {
        self.0.len()
    }

    /// Whether there are none.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// Checks every effect against what the plugin declared.
    ///
    /// Called by the core **before applying anything**, so a set containing one forbidden effect
    /// applies none of them — a partially-applied action is the worst outcome available.
    ///
    /// # Errors
    /// [`crate::PluginError::Forbidden`] naming the first capability the plugin lacks.
    pub fn check_permitted(
        &self,
        plugin: crate::PluginId,
        declared: &[Capability],
    ) -> crate::PluginResult<()> {
        for capability in self.0.iter().map(Effect::required_capability) {
            if !declared.contains(&capability) {
                return Err(crate::PluginError::Forbidden {
                    plugin: plugin.to_string(),
                    capability,
                });
            }
        }
        Ok(())
    }
}

impl FromIterator<Effect> for Effects {
    fn from_iter<T: IntoIterator<Item = Effect>>(iter: T) -> Self {
        Self(iter.into_iter().collect())
    }
}

#[cfg(test)]
mod tests {
    use ever_one_core::{JobSpec, PendingEvent};
    use serde_json::json;

    use super::{Capability, Effects};
    use crate::{PluginError, PluginId};

    const HELLO: PluginId = PluginId::new("hello");

    #[test]
    fn declared_capabilities_permit_their_effects() {
        let effects = Effects::none()
            .event(PendingEvent::new(
                "hello:greetings",
                "hello.greeted",
                json!({}),
            ))
            .job(JobSpec::now("hello.tidy", json!({})));
        effects
            .check_permitted(HELLO, &[Capability::RealtimeTopic, Capability::JobsEnqueue])
            .expect("both declared");
        assert_eq!(effects.len(), 2);
    }

    /// One forbidden effect must stop the whole set.
    #[test]
    fn one_forbidden_effect_refuses_the_entire_set() {
        let effects = Effects::none()
            .event(PendingEvent::new(
                "hello:greetings",
                "hello.greeted",
                json!({}),
            ))
            .job(JobSpec::now("hello.tidy", json!({})));
        let error = effects
            .check_permitted(HELLO, &[Capability::RealtimeTopic])
            .expect_err("JobsEnqueue was not declared");
        assert!(
            matches!(
                error,
                PluginError::Forbidden {
                    capability: Capability::JobsEnqueue,
                    ..
                }
            ),
            "got {error:?}"
        );
    }

    #[test]
    fn an_empty_set_needs_nothing() {
        assert!(Effects::none().is_empty());
        Effects::none()
            .check_permitted(HELLO, &[])
            .expect("nothing to check");
    }
}
