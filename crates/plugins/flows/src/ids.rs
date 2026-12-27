//! The plugin's ids (spec 082 §1): `wfl_` workflows, `wfr_` runs, `wfh_` webhook hooks, `wft_`
//! a workspace's templates, `wfb_` debounce buckets; each `<prefix>_<ULID>` from the resource
//! model's one generator.

use ever_one_resources_api::ids::{is_id, new_id};

/// A workflow's prefix.
pub(crate) const WORKFLOW: &str = "wfl";
/// A run's prefix.
pub(crate) const RUN: &str = "wfr";
/// A webhook hook's prefix.
pub(crate) const HOOK: &str = "wfh";
/// A workspace template's prefix.
pub(crate) const TEMPLATE: &str = "wft";

/// A fresh workflow id.
pub(crate) fn workflow() -> String {
    new_id(WORKFLOW)
}

/// A fresh hook id.
pub(crate) fn hook() -> String {
    new_id(HOOK)
}

/// Whether `id` is an id with `prefix`. An id of another shape is never looked up: it is not
/// found.
pub(crate) fn valid(id: &str, prefix: &str) -> bool {
    is_id(id, prefix)
}

#[cfg(test)]
mod tests {
    #[test]
    fn ids_have_their_prefix_and_other_shapes_are_refused() {
        assert!(super::valid(&super::workflow(), super::WORKFLOW));
        assert!(super::valid(&super::hook(), super::HOOK));
        assert!(
            !super::valid(&super::workflow(), super::RUN),
            "control: another prefix"
        );
        assert!(!super::valid("wfl_../../etc", super::WORKFLOW));
    }
}
