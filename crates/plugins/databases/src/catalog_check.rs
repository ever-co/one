//! A database spec against its engine's catalogue, where the spec is written.
//!
//! - **What the catalogue cannot give** (decisions 4 and 25): a version, a flavour or an
//!   extension it lacks. The kind's compile refuses those too, but a compile runs only when a
//!   database is placed and released, and the placement check keeps only its `/volumes` problems.
//!   Checking the spec where it is written refuses them at the API, placed or not.
//! - **A major past its end of life** (decision 5, Q-H14-7: "warn, never force"): a new database
//!   is refused one, but a database made before then keeps its version and keeps releasing on it.
//!   The kind's compile cannot tell the two apart (it is a plain function of the spec), so
//!   the refusal is here, in the `SpecChecks` slot, which sees the spec a change replaces: a new
//!   resource (created, cloned, imported, a ref's instance) has none, and a change that keeps the
//!   engine, the flavour and the major keeps what the database already runs.
//!
//! An engine no installed driver serves passes: its driver may come later (the deploy flow
//! creates `mysql` and `mongodb` databases before their drivers exist), and the kind's compile
//! names the installed engines when such a database is placed.

use async_trait::async_trait;
use ever_one_core::OneError;
use ever_one_database_engine_api::{Catalog, DbSpec, effective_version, refuse_past_eol, resolve};
use ever_one_resources_api::schema::Problem;
use ever_one_resources_api::slots::{SpecCheck, SpecCheckRequest};
use serde_json::Value;
use time::Date;

/// The problems of `spec` on `today`, where it replaces `previous` (`None`: a new database).
/// None when the spec does not read as a database spec (the kind's schema decides that) or
/// names an engine no catalogue has.
#[must_use]
pub fn problems(
    spec: &Value,
    previous: Option<&Value>,
    catalogs: &[Catalog],
    today: Date,
) -> Vec<Problem> {
    let Ok(spec) = serde_json::from_value::<DbSpec>(spec.clone()) else {
        return Vec::new();
    };
    let Some(catalog) = catalogs.iter().find(|c| c.engine == spec.engine) else {
        return Vec::new();
    };
    if let Err(problems) = resolve(&spec, catalog, today) {
        return problems
            .into_iter()
            .map(|p| Problem::new(p.pointer, p.message))
            .collect();
    }
    let kept = previous
        .and_then(|before| serde_json::from_value::<DbSpec>(before.clone()).ok())
        .is_some_and(|before| {
            before.engine == spec.engine
                && effective_version(&before, catalog) == effective_version(&spec, catalog)
        });
    if kept {
        return Vec::new();
    }
    refuse_past_eol(&spec, catalog, today)
        .map(|p| Problem::new(p.pointer, p.message))
        .into_iter()
        .collect()
}

/// The check: a `database` spec against the installed engines' catalogues.
#[derive(Debug, Default)]
pub struct CatalogCheck;

#[async_trait]
impl SpecCheck for CatalogCheck {
    async fn check(&self, request: SpecCheckRequest<'_>) -> Result<Vec<Problem>, OneError> {
        if request.kind != crate::kind::DATABASE.id {
            return Ok(Vec::new());
        }
        let today = time::OffsetDateTime::now_utc().date();
        Ok(problems(
            request.spec,
            request.previous,
            &crate::drivers().catalogs(),
            today,
        ))
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;
    use time::{Date, Month};

    use super::problems;
    use ever_one_database_engine_api::DatabaseEngine;

    fn fake() -> Vec<ever_one_database_engine_api::Catalog> {
        ever_one_database_engine_api::testing::FakeEngine::new()
            .unwrap()
            .catalogs()
            .to_vec()
    }

    fn today() -> Date {
        Date::from_calendar_date(2026, Month::June, 1).unwrap()
    }

    /// Decision 5 over the fake's catalogue (major 1 past its end of life, 2 open and the
    /// default): a new database is refused major 1 naming the open one; one that already runs
    /// major 1 keeps it through any other change, written out or not; moving to major 1 is
    /// refused; an engine no catalogue has is the compile's to name.
    #[test]
    fn only_a_new_database_is_refused_an_eol_major() {
        let (catalogs, today) = (fake(), today());
        let old = json!({ "engine": "fake", "version": "1" });

        let refused = problems(&old, None, &catalogs, today);
        assert_eq!(refused.len(), 1, "{refused:?}");
        assert_eq!(refused[0].pointer, "/version");
        assert!(refused[0].message.contains("end of life"), "{refused:?}");
        assert!(refused[0].message.contains("use 2"), "{refused:?}");
        assert_eq!(
            problems(&json!({ "engine": "fake" }), None, &catalogs, today),
            [],
            "the default major is open"
        );

        let grown = json!({ "engine": "fake", "version": "1", "storage_gib": 4 });
        assert_eq!(
            problems(&grown, Some(&old), &catalogs, today),
            [],
            "a database on major 1 keeps it"
        );
        let spelled = json!({ "engine": "fake", "version": "1", "flavour": "standard" });
        assert_eq!(
            problems(&spelled, Some(&old), &catalogs, today),
            [],
            "the default flavour written out is the same flavour"
        );
        assert_eq!(
            problems(&old, Some(&json!({ "engine": "fake" })), &catalogs, today).len(),
            1,
            "moving to an EOL major is refused"
        );
        assert_eq!(
            problems(
                &old,
                Some(&json!({ "engine": "fake", "version": "1", "flavour": "vector" })),
                &catalogs,
                today
            )
            .len(),
            1,
            "another flavour's image is a new one"
        );
        assert_eq!(
            problems(
                &json!({ "engine": "nope", "version": "1" }),
                None,
                &catalogs,
                today
            ),
            []
        );
    }

    /// What the catalogue cannot give is refused where the spec is written, new or
    /// changed, each problem at its pointer: a version it lacks naming the ones it has, an
    /// unknown flavour naming the listed ones, an extension the flavour lacks naming the flavour
    /// that carries it.
    #[test]
    fn what_the_catalogue_lacks_is_refused_by_pointer() {
        let (catalogs, today) = (fake(), today());
        let main = json!({ "engine": "fake" });
        for (spec, pointer) in [
            (json!({ "engine": "fake", "version": "9" }), "/version"),
            (json!({ "engine": "fake", "flavour": "nope" }), "/flavour"),
            (
                json!({ "engine": "fake",
                        "databases": [{ "name": "app", "extensions": ["vector"] }] }),
                "/databases/0/extensions/0",
            ),
        ] {
            for previous in [None, Some(&main)] {
                let found = problems(&spec, previous, &catalogs, today);
                assert!(
                    found.iter().any(|p| p.pointer == pointer),
                    "{spec} after {previous:?}: {found:?}"
                );
            }
        }
        let carried = problems(
            &json!({ "engine": "fake", "flavour": "vector",
                     "databases": [{ "name": "app", "extensions": ["vector"] }] }),
            None,
            &catalogs,
            today,
        );
        assert_eq!(carried, [], "the flavour that carries it (the control)");
    }
}
