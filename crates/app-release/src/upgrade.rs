//! Compare signed releases offline without constructing an installation grant.
use std::collections::{BTreeMap, BTreeSet};

use anyhow::{Context as _, Result, ensure};
use ever_app_package::PackageConfig;
use serde_json::{Value, json};

use super::{Inspection, Source, authenticate, inspection, review};

type Histories<'a> = BTreeMap<&'a str, Vec<(&'a str, &'a str)>>;

fn histories(config: &PackageConfig) -> Result<Histories<'_>> {
    let mut groups = Histories::new();
    for file in config.migrations.iter().flat_map(|m| &m.files) {
        let (store, path) = file.path.split_once('/').context("missing SQL binding")?;
        groups.entry(store).or_default().push((path, &file.digest));
    }
    Ok(groups)
}

// Each need has its own migration ledger. Inserting a file at the end of one
// store can put it *before* all the files of another store in the archive.
fn additions(before: &Histories<'_>, after: &Histories<'_>) -> Result<Vec<Value>> {
    for (name, old) in before {
        ensure!(
            after.get(name).is_some_and(|new| new.starts_with(old)),
            "migrations_ahead: keep the complete ordered migration history of each database"
        );
    }
    Ok(after
        .iter()
        .map(|(name, steps)| {
            let prior = before.get(name).map_or(0, Vec::len);
            json!({"store":name,"retained":prior,"added":steps.len()-prior})
        })
        .collect())
}

fn by_name(items: &[Value]) -> Result<BTreeMap<&str, &Value>> {
    let mut named = BTreeMap::new();
    for item in items {
        let key = item["name"].as_str().context("missing declaration name")?;
        ensure!(
            named.insert(key, item).is_none(),
            "duplicate declaration name"
        );
    }
    Ok(named)
}

fn differences(before: &[Value], after: &[Value], tool: bool) -> Result<Vec<Value>> {
    let old = by_name(before)?;
    let new = by_name(after)?;
    let names = old.keys().chain(new.keys()).collect::<BTreeSet<_>>();
    let mut result = Vec::new();
    for name in names {
        let a = old.get(name).copied();
        let b = new.get(name).copied();
        let change = match (a, b) {
            (Some(left), Some(right)) if left == right => continue,
            (Some(_), Some(_)) => "changed",
            (None, Some(_)) => "added",
            (Some(_), None) => "removed",
            (None, None) => continue,
        };
        // Tool metadata was reduced to name/effect/hash at authentication.
        // Never echo raw service definitions, settings, credentials or URLs.
        let shown = |item: &Value| {
            if tool {
                item.clone()
            } else {
                item["type"].clone()
            }
        };
        result
            .push(json!({"name":name,"change":change,"before":a.map(shown),"after":b.map(shown)}));
    }
    Ok(result)
}

/// Check an upgrade against a pinned, independently authenticated baseline.
/// Applies S6's prefix rule per database for the supported additive profile.
/// S1 rights are compared for local development. This checks package history,
/// not the actual state of a running target or its grants.
///
/// # Errors
/// Refuses a wrong key, source, tag or baseline digest, an identity change or
/// replacement of an existing migration.
pub fn inspect_upgrade(
    source: &Source,
    bytes: &[u8],
    pem: &str,
    previous: &[u8],
    previous_digest: &str,
) -> Result<(Inspection, Value)> {
    let repo = Source::parse(&source.repository())?;
    let (base, old_tools) = authenticate(&repo, None, previous, pem)?;
    ensure!(
        base.details().digest == previous_digest,
        "previous release differs from the requested digest"
    );
    let previous_attachment = base.envelope_digest().to_owned();
    let mut old = base.into_details();
    old.assets.clear();
    old.worker.clear();
    let (release, tools) = authenticate(source, source.tag(), bytes, pem)?;
    let app = release.details();
    ensure!(
        old.config.name == app.config.name,
        "release changed the App name"
    );
    ensure!(
        old.tag != app.tag || old.digest == app.digest,
        "the signed package at this release tag changed"
    );
    let history = additions(&histories(&old.config)?, &histories(&app.config)?)?;
    let mut info = review::changes(Some(&old), app)?;
    info["previous"]["attachment"] = json!(previous_attachment);
    info["attachment"] = json!(release.envelope_digest());
    info["publisher"] = json!(release.publisher_digest());
    info["schemaChanges"] = json!(history);
    info["toolChanges"] = json!(differences(&old_tools, &tools, true)?);
    info["tools"] = json!(tools);
    let list = |spec: &Value| spec["needs"].as_array().cloned().unwrap_or_default();
    info["serviceChanges"] = json!(differences(&list(&old.spec), &list(&app.spec), false)?);
    Ok((inspection(release, tools), info))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn every_database_retains_its_own_prefix() -> Result<()> {
        let old = BTreeMap::from([
            ("db", vec![("a.sql", "a")]),
            ("spare", vec![("b.sql", "b")]),
        ]);
        let mut new = old.clone();
        new.get_mut("db")
            .context("missing db")?
            .push(("c.sql", "c"));
        assert_eq!(additions(&old, &new)?[0]["added"], 1);
        assert!(additions(&new, &old).is_err());
        for changes in [
            vec![("b.sql", "different")],
            vec![("renamed.sql", "b")],
            vec![("a.sql", "a"), ("b.sql", "b")],
        ] {
            new.insert("spare", changes);
            assert!(additions(&old, &new).is_err());
        }
        new.remove("spare");
        assert!(additions(&old, &new).is_err());
        Ok(())
    }

    #[test]
    fn report_effective_tool_hashes_and_hide_need_values() -> Result<()> {
        let old = json!({"name":"get","hash":"a","effect":"read"});
        let new = json!({"name":"get","hash":"b","effect":"read"});
        assert_eq!(differences(&[old], &[new], true)?[0]["change"], "changed");
        let a = json!({"name":"x","type":"sql","config":"value"});
        let b = json!({"name":"x","type":"sql","config":"private"});
        let changes = differences(&[a], &[b], false)?;
        assert_eq!(
            changes[0],
            json!({"name":"x","change":"changed","before":"sql","after":"sql"})
        );
        Ok(())
    }
}
