//! The plugin's ids (spec 081 plan §3): `acc_` connections, `asl_` adopted-server links, `aim_`
//! imports, each `<prefix>_<ULID>` from the resource model's one monotonic generator.

use ever_one_resources_api::ids::{is_id, new_id};

/// A connection's prefix. Its credential's slot is the connection's id, so the secrets contract's
/// [`ever_one_secrets_api::ACCOUNT_SLOT_PREFIX`] (which the generic resolution path refuses) is
/// this prefix and its `_` (checked below).
pub(crate) const CONNECTION: &str = "acc";
/// An adopted server's link prefix.
pub(crate) const SERVER_LINK: &str = "asl";
/// An import's prefix.
pub(crate) const IMPORT: &str = "aim";

/// A fresh connection id.
pub(crate) fn connection() -> String {
    new_id(CONNECTION)
}

/// A fresh adopted-server link id.
pub(crate) fn server_link() -> String {
    new_id(SERVER_LINK)
}

/// A fresh import id.
pub(crate) fn import() -> String {
    new_id(IMPORT)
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
        assert!(super::valid(&super::connection(), super::CONNECTION));
        assert!(
            !super::valid(&super::connection(), super::IMPORT),
            "control: another prefix"
        );
        assert!(!super::valid("acc_../../etc", super::CONNECTION));
    }

    /// Every connection's credential slot is one the secrets plugin's generic
    /// resolution refuses (control: another prefix of this plugin is not such a slot).
    #[test]
    fn a_connection_id_is_an_account_credential_slot() {
        assert_eq!(
            format!("{}_", super::CONNECTION),
            ever_one_secrets_api::ACCOUNT_SLOT_PREFIX
        );
        assert!(ever_one_secrets_api::account_slot(&super::connection()));
        assert!(!ever_one_secrets_api::account_slot(
            &ever_one_resources_api::ids::new_id(super::IMPORT)
        ));
    }
}
