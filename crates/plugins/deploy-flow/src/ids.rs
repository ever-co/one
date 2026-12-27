//! The plugin's ids: `dfl_<ULID>` flows, from the resource model's one monotonic generator.

use ever_one_resources_api::ids::{is_id, new_id};

/// A flow's prefix.
pub(crate) const FLOW: &str = "dfl";

/// A fresh flow id.
pub(crate) fn flow() -> String {
    new_id(FLOW)
}

/// Whether `id` is a flow id. An id of another shape is never looked up: it is not found.
pub(crate) fn valid(id: &str) -> bool {
    is_id(id, FLOW)
}

#[cfg(test)]
mod tests {
    #[test]
    fn flow_ids_have_their_prefix() {
        assert!(super::valid(&super::flow()));
        assert!(!super::valid("dfl_../../x"));
        assert!(
            !super::valid("scn_01HZZZZZZZZZZZZZZZZZZZZZZZ"),
            "control: another prefix"
        );
    }
}
