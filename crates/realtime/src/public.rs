//! What a subscriber is allowed to see.
//!
//! The committed outbox row keeps the whole fact — the notification and webhook fan-outs read the
//! table and need all of it. What crosses into the hub is a **projection**: per event type, an
//! allow-list of payload fields, declared by the plugin that emits the type. A field nobody named
//! is dropped, and an **unclassified event type crosses with an empty payload** (and a warning in
//! the log), never with its raw payload.
//!
//! Why an allow-list and not a deny-list: the next event type someone adds will carry a field
//! nobody thought to deny. Forgetting to allow a field means a page does not update — visible the
//! first time anyone looks. Forgetting to deny one means data on a socket it should not be on.
//!
//! This is a projection, not an authorisation boundary: the subscription endpoint authorises every
//! topic against the plugin's [`ever_one_http_api::TopicRule`] before attaching anyone.

use std::collections::HashMap;

use ever_one_core::Event;
use serde_json::{Map, Value};
use tracing::warn;

type FieldPath = Vec<String>;

/// Which payload fields of which event types may reach a subscriber.
#[derive(Debug, Clone, Default)]
pub struct PublicProjection {
    rules: HashMap<String, Vec<FieldPath>>,
}

impl PublicProjection {
    /// A projection that publishes no payload field at all.
    #[must_use]
    pub fn nothing() -> Self {
        Self::default()
    }

    /// Declares the payload fields of one event type as publishable. Fields are dotted paths
    /// (`deployment.url`), so a nested secret can stay behind while its siblings travel.
    #[must_use]
    pub fn publishing(mut self, event_type: impl Into<String>, fields: &[&str]) -> Self {
        self.rules.insert(
            event_type.into(),
            fields
                .iter()
                .map(|field| field.split('.').map(str::to_owned).collect())
                .collect(),
        );
        self
    }

    /// Folds in every plugin's declared rules.
    #[must_use]
    pub fn with_rules<'a>(
        mut self,
        rules: impl IntoIterator<Item = (&'a str, &'a [&'a str])>,
    ) -> Self {
        for (event_type, fields) in rules {
            self = self.publishing(event_type, fields);
        }
        self
    }

    /// Whether this event type has been classified.
    #[must_use]
    pub fn knows(&self, event_type: &str) -> bool {
        self.rules.contains_key(event_type)
    }

    /// How many event types this projection classifies.
    #[must_use]
    pub fn len(&self) -> usize {
        self.rules.len()
    }

    /// Whether this projection classifies nothing.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.rules.is_empty()
    }

    /// The projected view of one payload: the allow-listed fields and nothing else.
    #[must_use]
    pub fn project(&self, event_type: &str, data: &Value) -> Value {
        let mut public = Map::new();
        if let Some(paths) = self.rules.get(event_type) {
            for path in paths {
                if let Some(value) = read(data, path) {
                    graft(&mut public, path, value.clone());
                }
            }
        }
        Value::Object(public)
    }

    /// Rewrites a committed event into what a subscriber may receive. The envelope (`id`, `seq`,
    /// `topic`, `type`, `ts`) is untouched; only `data` is projected.
    #[must_use]
    pub fn redact(&self, mut event: Event) -> PublicEvent {
        if !self.knows(&event.event_type) {
            warn!(
                event_type = %event.event_type,
                topic = %event.topic,
                "unclassified event type published with an empty payload; declare its fields in the plugin's HttpSurface::event_fields"
            );
        }
        event.data = self.project(&event.event_type, &event.data);
        PublicEvent(event)
    }
}

fn read<'v>(data: &'v Value, path: &[String]) -> Option<&'v Value> {
    path.iter().try_fold(data, |value, key| value.get(key))
}

fn graft(target: &mut Map<String, Value>, path: &[String], value: Value) {
    let Some((last, parents)) = path.split_last() else {
        return;
    };
    let mut cursor = target;
    for key in parents {
        let entry = cursor
            .entry(key.clone())
            .or_insert_with(|| Value::Object(Map::new()));
        if !entry.is_object() {
            *entry = Value::Object(Map::new());
        }
        let Some(next) = entry.as_object_mut() else {
            return;
        };
        cursor = next;
    }
    cursor.insert(last.clone(), value);
}

/// An event that has been through a [`PublicProjection`] — the only thing the hub accepts. The
/// field is private and no constructor is exported, so the projection cannot be skipped.
#[derive(Debug, Clone)]
pub struct PublicEvent(Event);

impl PublicEvent {
    /// The projected event.
    #[must_use]
    pub const fn event(&self) -> &Event {
        &self.0
    }

    /// Unwraps the projected event.
    #[must_use]
    pub fn into_event(self) -> Event {
        self.0
    }

    /// Wraps an event without projecting it — tests within this crate only.
    #[cfg(test)]
    pub(crate) const fn unprojected_for_test(event: Event) -> Self {
        Self(event)
    }
}

#[cfg(test)]
mod tests {
    use ever_one_core::Event;
    use serde_json::json;
    use time::macros::datetime;
    use ulid::Ulid;

    use super::PublicProjection;

    fn event(event_type: &str, data: serde_json::Value) -> Event {
        Event::new(
            Ulid::new(),
            1,
            "project:01J9",
            event_type,
            datetime!(2026-10-20 12:00 UTC),
            data,
        )
    }

    #[test]
    fn only_allow_listed_fields_cross() {
        let projection =
            PublicProjection::nothing().publishing("deployment.ready", &["id", "env", "site.url"]);
        let public = projection.redact(event(
            "deployment.ready",
            json!({
                "id": "d1",
                "env": "production",
                "site": { "url": "https://one-acme.ever.app", "token": "secret" },
                "actor_email": "ana@example.com"
            }),
        ));
        assert_eq!(
            public.event().data,
            json!({ "id": "d1", "env": "production", "site": { "url": "https://one-acme.ever.app" } })
        );
    }

    /// Known-bad control: an event type nobody classified crosses with nothing.
    #[test]
    fn an_unclassified_type_crosses_empty() {
        let public =
            PublicProjection::nothing().redact(event("secrets.set", json!({ "value": "x" })));
        assert_eq!(public.event().data, json!({}));
    }

    #[test]
    fn rules_fold_in_from_plugins() {
        let rules: [(&str, &[&str]); 2] = [("a.b", &["x"]), ("c.d", &[])];
        let projection = PublicProjection::nothing().with_rules(rules);
        assert!(projection.knows("a.b") && projection.knows("c.d"));
        assert_eq!(projection.len(), 2);
    }
}
