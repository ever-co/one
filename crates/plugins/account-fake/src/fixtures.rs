//! The fake accounts: named fixtures (`fixtures/<name>.json`), compiled in.
//!
//! - `small`: one object of every kind;
//! - `paged`: seven servers (pages of two);
//! - `sentinel`: a database whose provider answer carries a password in a `connection` field,
//!   and a project whose variable value carries one (only `describe` with values gives it);
//! - `churn-a`, `churn-b`: the same account a scan apart: one server added, one server and its
//!   volume removed;
//! - `leaky`: a project whose provider answer carries values where only names belong (a variable
//!   value, a token in its start command, a password in a URL of its build command, a secret-looking
//!   default), which nothing may keep.

use std::collections::BTreeMap;

use ever_one_account_api::ProviderObject;
use serde::Deserialize;
use serde_json::Value;

/// The fixture names.
pub const NAMES: &[&str] = &["small", "paged", "sentinel", "churn-a", "churn-b", "leaky"];

/// What every leaked value of the `leaky` fixture starts with.
pub const LEAK: &str = "SENTINEL-H60-LEAK";

/// The password the `sentinel` database's answer carries in its `connection` field.
pub const SENTINEL_DB_PASSWORD: &str = "SENTINEL-H60-DB-PASSWORD-7f3a";

/// The value the `sentinel` project's variable `API_SECRET` has.
pub const SENTINEL_VALUE: &str = "SENTINEL-H60-VALUE-7f3a";

/// The account a fixture belongs to.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct Account {
    /// Its id at the fake provider.
    pub id: String,
    /// Its name.
    pub name: String,
}

/// One fake account.
#[derive(Debug, Clone, Deserialize)]
pub struct Fixture {
    /// The account.
    pub account: Account,
    /// Everything it holds.
    pub objects: Vec<ProviderObject>,
    /// What `describe` adds, by `<kind>:<native id>`.
    #[serde(default)]
    pub details: BTreeMap<String, Value>,
    /// The variable values `describe` gives when asked, by `<kind>:<native id>`.
    #[serde(default)]
    pub values: BTreeMap<String, BTreeMap<String, String>>,
}

impl Fixture {
    /// The objects of `kind`, in the fixture's order.
    pub fn of_kind<'a>(&'a self, kind: &'a str) -> impl Iterator<Item = &'a ProviderObject> + 'a {
        self.objects.iter().filter(move |o| o.kind == kind)
    }

    /// The object of `kind` with id `native_id`.
    #[must_use]
    pub fn object(&self, kind: &str, native_id: &str) -> Option<&ProviderObject> {
        self.objects
            .iter()
            .find(|o| o.kind == kind && o.native_id == native_id)
    }
}

/// The fixture `name`.
#[must_use]
pub fn named(name: &str) -> Option<Fixture> {
    let text = match name {
        "small" => include_str!("../fixtures/small.json"),
        "paged" => include_str!("../fixtures/paged.json"),
        "sentinel" => include_str!("../fixtures/sentinel.json"),
        "churn-a" => include_str!("../fixtures/churn-a.json"),
        "churn-b" => include_str!("../fixtures/churn-b.json"),
        "leaky" => include_str!("../fixtures/leaky.json"),
        _ => return None,
    };
    serde_json::from_str(text).ok()
}

#[cfg(test)]
mod tests {
    use ever_one_account_api::kinds;

    use super::{NAMES, SENTINEL_DB_PASSWORD, SENTINEL_VALUE, named};

    #[test]
    fn every_fixture_parses_and_holds_account_kinds_only() {
        for name in NAMES {
            let fixture = named(name).unwrap_or_else(|| panic!("{name}"));
            assert!(!fixture.objects.is_empty(), "{name}");
            for object in &fixture.objects {
                assert!(
                    kinds::ALL.contains(&object.kind.as_str()),
                    "{name}: {}",
                    object.kind
                );
            }
        }
        assert!(named("nope").is_none());
        let small = named("small").unwrap();
        for kind in kinds::ALL {
            assert_eq!(small.of_kind(kind).count(), 1, "small has one {kind}");
        }
        assert_eq!(named("paged").unwrap().of_kind(kinds::SERVER).count(), 7);
        let sentinel = named("sentinel").unwrap();
        let db = sentinel.object(kinds::DATABASE, "db-s").unwrap();
        assert!(
            db.facts["connection"]
                .as_str()
                .unwrap()
                .contains(SENTINEL_DB_PASSWORD)
        );
        assert_eq!(
            sentinel.values["app.project:prj-s"]["API_SECRET"],
            SENTINEL_VALUE
        );
    }

    /// The leaks of `leaky` are in its answer and in nothing kept from it.
    #[test]
    fn the_leaky_fixture_leaks_and_the_allow_list_keeps_none_of_it() {
        let leaky = named("leaky").unwrap();
        let project = leaky.object(kinds::PROJECT, "prj-l").unwrap();
        assert!(
            serde_json::to_string(&project.facts)
                .unwrap()
                .contains(super::LEAK),
            "control: the answer leaks"
        );
        let kept = kinds::keep_facts(kinds::PROJECT, project.facts.clone());
        let text = serde_json::to_string(&kept).unwrap();
        assert!(!text.contains(super::LEAK), "{text}");
        assert!(
            text.contains("API_TOKEN") && text.contains("npm start"),
            "{text}"
        );
    }
}
