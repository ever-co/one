//! Spec 021's render (the fleet's `GitOps` layout, version 1), moved here from the `apps` plugin
//! unchanged (spec 028 / H07 decision 3). The `apps` plugin re-exports these modules under their
//! old paths.
//!
//! - [`manifest`]: the app manifest as typed values (the render's input).
//! - [`render`]: an app and an environment → the files of the layout.
//! - [`pins`]: the digests production runs, read from the deployment repository.
//! - [`readme`]: the README written beside each environment's objects.
//! - [`json`]: the JSON the render writes (fixed key order, what the repository's formatter
//!   keeps).
//!
//! **Its input type is closed.** [`manifest::AppManifest`] and every type under it refuse unknown
//! fields, and [`render::render`] takes nothing else of the app, so a field of a later manifest
//! version cannot reach this render: the test below plants such fields and shows that none gets in,
//! with the unplanted manifest as the control.

pub mod json;
pub mod manifest;
pub mod pins;
pub mod readme;
pub mod render;

#[cfg(test)]
mod isolation {
    use std::collections::BTreeMap;
    use std::path::PathBuf;

    use serde_json::{Value, json};

    use super::manifest::AppManifest;
    use super::pins::Pins;
    use super::render::{Repo, render_all};

    fn all(app: &AppManifest) -> BTreeMap<String, String> {
        render_all(app, &Repo::example(), &Pins::example(app)).expect("pinned")
    }

    fn acme_shop() -> Value {
        let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../examples/apps/acme-shop.app.json");
        serde_json::from_str(&std::fs::read_to_string(path).expect("the Acme Shop manifest"))
            .expect("JSON")
    }

    /// Fields that exist only in later manifest versions (the workload contract's process
    /// fields, the version 2 lists), each planted where a careless reader would accept it.
    fn plants() -> Vec<(&'static str, Value)> {
        vec![
            ("/functions", json!([{ "name": "resize" }])),
            ("/stores", json!([{ "name": "cache", "kind": "kv" }])),
            ("/bindings", json!({ "cache": "stores.cache" })),
            ("/schemaVersion2", json!(true)),
            (
                "/processes/0/autoscale",
                json!({ "min": 2, "max": 6, "cpu_target_pct": 70 }),
            ),
            ("/processes/0/run_as_root", json!(true)),
            ("/processes/0/ports/0/internal_tls", json!(true)),
            ("/routes/0/wake", json!({ "timeout_seconds": 30 })),
        ]
    }

    /// Sets `value` at `pointer` (its parent must exist).
    fn plant(doc: &mut Value, pointer: &str, value: Value) {
        let (parent, key) = pointer.rsplit_once('/').expect("a pointer");
        let parent = if parent.is_empty() {
            doc
        } else {
            doc.pointer_mut(parent)
                .unwrap_or_else(|| panic!("{parent} is in the Acme Shop manifest"))
        };
        parent
            .as_object_mut()
            .unwrap_or_else(|| panic!("{pointer}'s parent is an object"))
            .insert(key.to_owned(), value);
    }

    /// A-H07-3, second half: a planted field of a later version changes no version 1 output,
    /// because it never becomes a version 1 input.
    #[test]
    fn a_planted_later_version_field_never_reaches_the_render() {
        // The control: the manifest as committed is read and rendered.
        let clean: AppManifest = serde_json::from_value(acme_shop()).expect("the clean manifest");
        let want = all(&clean);
        assert!(!want.is_empty());

        for (pointer, value) in plants() {
            let mut doc = acme_shop();
            plant(&mut doc, pointer, value);
            match serde_json::from_value::<AppManifest>(doc) {
                // Refused: the field has nowhere to go.
                Err(e) => assert!(
                    e.to_string().contains("unknown field"),
                    "{pointer} was refused for another reason: {e}"
                ),
                // Read anyway (a type stopped refusing unknown fields): the output must not move.
                Ok(planted) => assert_eq!(
                    all(&planted),
                    want,
                    "{pointer} changed the version 1 render"
                ),
            }
        }
    }

    /// The control of the plants themselves: a field the manifest does have changes the render,
    /// so "the output did not move" above is not vacuous.
    #[test]
    fn a_real_field_does_change_the_render() {
        let clean: AppManifest = serde_json::from_value(acme_shop()).expect("the clean manifest");
        let mut doc = acme_shop();
        doc["processes"][0]["replicas"] = json!({ "dev": 7, "stage": 7, "prod": 7 });
        let changed: AppManifest = serde_json::from_value(doc).expect("more replicas");
        assert_ne!(all(&changed), all(&clean));
    }
}
