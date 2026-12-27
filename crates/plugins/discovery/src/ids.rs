//! The plugin's ids (spec 080 decision 1): `scn_` scans, `dsi_` items, `adp_` adoptions, each
//! `<prefix>_<ULID>` from the resource model's one monotonic generator (H01 decision 7a).

use ever_one_resources_api::ids::{is_id, new_id};

/// A scan's prefix.
pub(crate) const SCAN: &str = "scn";
/// An item's prefix.
pub(crate) const ITEM: &str = "dsi";
/// An adoption's prefix.
pub(crate) const ADOPTION: &str = "adp";

/// A fresh scan id.
pub(crate) fn scan() -> String {
    new_id(SCAN)
}

/// A fresh item id.
pub(crate) fn item() -> String {
    new_id(ITEM)
}

/// A fresh adoption id.
pub(crate) fn adoption() -> String {
    new_id(ADOPTION)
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
        assert!(super::valid(&super::scan(), super::SCAN));
        assert!(super::valid(&super::item(), super::ITEM));
        assert!(super::valid(&super::adoption(), super::ADOPTION));
        assert!(
            !super::valid(&super::item(), super::SCAN),
            "control: another prefix"
        );
        assert!(!super::valid("dsi_../../etc", super::ITEM));
    }
}
