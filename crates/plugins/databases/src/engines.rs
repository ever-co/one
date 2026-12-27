//! `databases.engines.list` (`GET /v1/databases/engines`, decision 4 and A-H14-17): every
//! installed engine's versions with their end of life, its flavours with their licence class,
//! and whether Ever-managed capacity may run each one (decision 9). Forms, the CLI and agents read
//! it (its capabilities, the first half).

use async_trait::async_trait;
use ever_one_core::OneError;
use ever_one_database_engine_api::{Catalog, EngineDrivers};
use ever_one_licences_api::Class;
use ever_one_plugin_api::{Action, ActionContext};
use serde_json::{Value, json};
use time::Date;

/// One engine as the endpoint shows it.
#[must_use]
pub fn view(catalog: &Catalog, today: Date) -> Value {
    let flavours: Vec<Value> = catalog
        .flavours
        .iter()
        .filter(|f| f.listed)
        .map(|f| {
            let class = catalog.class_of(&f.id);
            json!({
                "id": f.id,
                "licence": catalog.licence_of(&f.id),
                "class": class.as_str(),
                "managed": class != Class::ServiceRestricted,
                "alternative": f.alternative,
                "extensions": f.extensions,
            })
        })
        .collect();
    let versions: Vec<Value> = catalog
        .images
        .iter()
        .filter(|i| catalog.flavour(&i.flavour).is_some_and(|f| f.listed))
        .map(|i| {
            json!({
                "major": i.major,
                "version": i.version,
                "flavour": i.flavour,
                "eol": i.eol,
                "open": i.eol_date().is_some_and(|eol| eol > today),
            })
        })
        .collect();
    let class = catalog.class_of(&catalog.default_flavour);
    json!({
        "engine": catalog.engine,
        "label": catalog.label,
        "licence": catalog.licence,
        "class": class.as_str(),
        "managed": class != Class::ServiceRestricted,
        "default_version": catalog.default_version,
        "default_flavour": catalog.default_flavour,
        "alternative": catalog.alternative,
        "port": catalog.port,
        "defaults": {
            "cpu_millis": catalog.defaults.cpu_millis,
            "memory_mib": catalog.defaults.memory_mib,
            "storage_gib": catalog.defaults.storage_gib,
        },
        "flavours": flavours,
        "versions": versions,
    })
}

/// `databases.engines.list`.
pub(crate) struct EnginesList(pub(crate) EngineDrivers);

#[async_trait]
impl Action for EnginesList {
    fn name(&self) -> &'static str {
        "databases.engines.list"
    }

    fn description(&self) -> &'static str {
        "List the database engines this platform runs: each one's versions with their end of life, its flavours with their licence and licence class, and whether Ever-managed capacity may run it (a service-restricted licence runs only on the workspace's own targets)."
    }

    fn input_schema(&self) -> Value {
        json!({ "type": "object", "properties": {}, "additionalProperties": false })
    }

    fn permission(&self) -> &'static str {
        crate::READ
    }

    fn destructive(&self) -> bool {
        false
    }

    async fn run(&self, _cx: &ActionContext, _input: Value) -> Result<Value, OneError> {
        let today = time::OffsetDateTime::now_utc().date();
        let engines: Vec<Value> = self.0.catalogs().iter().map(|c| view(c, today)).collect();
        Ok(json!({ "engines": engines }))
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use ever_one_database_engine_api::testing::FakeEngine;
    use ever_one_database_engine_api::{DatabaseEngine, EngineDrivers};
    use time::macros::date;

    use super::view;

    /// A-H14-17's catalogue half: versions with EOL and whether a new instance may use them,
    /// flavours with licence and class, managed availability.
    #[test]
    fn an_engine_shows_its_versions_licences_and_managed_availability() {
        let drivers = EngineDrivers::new();
        let fake: Arc<dyn DatabaseEngine> = Arc::new(FakeEngine::new().unwrap());
        drivers.register(&fake);
        let shown = view(&drivers.catalogs()[0], date!(2026 - 11 - 16));
        assert_eq!(shown["engine"], "fake");
        assert_eq!(shown["class"], "permissive");
        assert_eq!(shown["managed"], true);
        let versions = shown["versions"].as_array().unwrap();
        let v1 = versions.iter().find(|v| v["major"] == "1").unwrap();
        assert_eq!(v1["open"], false, "past its end of life");
        let v2 = versions.iter().find(|v| v["major"] == "2").unwrap();
        assert_eq!(v2["open"], true);
        let flavours: Vec<&str> = shown["flavours"]
            .as_array()
            .unwrap()
            .iter()
            .map(|f| f["id"].as_str().unwrap())
            .collect();
        assert_eq!(flavours, ["standard", "vector", "sspl", "agpl"]);
        let sspl = &shown["flavours"][2];
        assert_eq!(sspl["class"], "service-restricted", "{sspl}");
        assert_eq!(sspl["managed"], false, "{sspl}");
        assert_eq!(sspl["alternative"], "standard", "{sspl}");
    }
}
