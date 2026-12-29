//! Local test people are policy inputs. Only the operator's separate profile selects a person.
use std::collections::{BTreeMap, BTreeSet};
use std::io::Read as _;
use std::path::Path;

use anyhow::{Context as _, Result, ensure};
use ever_one_app_gateway_core::PreviewPerson;
use ever_one_yaml::Yaml;
use serde_json::{Value, json};

#[derive(PartialEq, Eq)]
pub(super) struct Roster {
    pub(super) people: BTreeMap<String, PreviewPerson>,
    pub(super) policy: Value,
}

fn field(text: &str) -> bool {
    (1..=48).contains(&text.len())
        && text.starts_with(|c: char| c.is_ascii_alphabetic())
        && text.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
}

fn fields(item: &Yaml, allowed: &[&str]) -> Result<()> {
    ensure!(
        item.as_hash().is_some_and(|map| map
            .keys()
            .all(|k| k.as_str().is_some_and(|s| allowed.contains(&s)))),
        "unexpected field in .ever/dev.yml"
    );
    Ok(())
}

fn list<'a>(item: &'a Yaml, key: &str) -> Result<&'a [Yaml]> {
    match &item[key] {
        Yaml::BadValue => Ok(&[]),
        Yaml::Array(values) if values.len() <= 32 => Ok(values),
        _ => anyhow::bail!("expected at most 32 entries in {key}"),
    }
}

fn label(entry: &Yaml) -> Result<&str> {
    entry["name"]
        .as_str()
        .filter(|s| field(s))
        .context("invalid test name")
}

fn names<'a>(item: &'a Yaml, key: &str, allowed: &[String]) -> Result<BTreeSet<&'a str>> {
    let mut found = BTreeSet::new();
    for raw in list(item, key)? {
        let value = raw.as_str().context("expected a name")?;
        ensure!(
            allowed.iter().any(|n| n == value) && found.insert(value),
            "unknown or repeated name in {key}"
        );
    }
    Ok(found)
}

fn settings(root: &Path) -> Result<Option<String>> {
    let dir = root.join(".ever");
    match dir.symlink_metadata() {
        Ok(meta) => ensure!(meta.is_dir(), "expected an ordinary .ever directory"),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e.into()),
    }
    let file = dir.join("dev.yml");
    match file.symlink_metadata() {
        Ok(meta) => ensure!(meta.is_file(), "expected an ordinary .ever/dev.yml"),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e.into()),
    }
    let mut bytes = Vec::new();
    std::fs::File::open(file)?
        .take(16_385)
        .read_to_end(&mut bytes)?;
    ensure!(bytes.len() <= 16_384, ".ever/dev.yml exceeds 16 KiB");
    Ok(Some(String::from_utf8(bytes).map_err(|_| {
        anyhow::anyhow!("expected UTF-8 dev settings")
    })?))
}

impl Roster {
    pub(super) fn load(root: &Path, roles: &[String]) -> Result<Self> {
        Self::parse(settings(root)?.as_deref().unwrap_or("{}"), roles)
    }

    fn parse(text: &str, declared: &[String]) -> Result<Self> {
        let doc = ever_one_yaml::load(text)
            .ok()
            .flatten()
            .context("invalid .ever/dev.yml")?;
        fields(&doc, &["groups", "people"])?;
        let mut roles = vec!["admin".to_owned(), "user".to_owned()];
        roles.extend_from_slice(declared);
        let mut people = BTreeMap::from([
            ("Ana".to_owned(), PreviewPerson::Ana),
            ("Ben".to_owned(), PreviewPerson::Ben),
            ("Visitor".to_owned(), PreviewPerson::Visitor),
        ]);
        let mut members = vec![
            json!({"id":"per_ana","status":"active","groups":["admins","members"]}),
            json!({"id":"per_ben","status":"active","groups":["members"]}),
        ];
        let mut grants = vec![
            json!({"subject":"per_ana","role":"admin"}),
            json!({"subject":"per_ben","role":"user"}),
        ];
        let mut groups = Vec::new();
        let mut known = Vec::<String>::new();
        for group in list(&doc, "groups")? {
            fields(group, &["name", "roles"])?;
            let name = label(group)?;
            ensure!(
                !known.iter().any(|n| n.eq_ignore_ascii_case(name))
                    && !["admins", "members"]
                        .iter()
                        .any(|n| n.eq_ignore_ascii_case(name)),
                "duplicate or reserved test group"
            );
            known.push(name.to_owned());
            let id = format!("grp_{name}");
            groups.push(json!({"id":id,"name":name}));
            for role in names(group, "roles", &roles)? {
                grants.push(json!({"subject":id,"role":role}));
            }
        }
        let mut add =
            |name: &str, direct: BTreeSet<&str>, memberships: BTreeSet<&str>| -> Result<()> {
                ensure!(
                    !people.keys().any(|n| n.eq_ignore_ascii_case(name)),
                    "duplicate or reserved test person"
                );
                let id = format!("per_test_{name}");
                let groups: Vec<_> = memberships.iter().map(|n| format!("grp_{n}")).collect();
                members.push(json!({"id":id,"status":"active","groups":groups}));
                for role in direct {
                    grants.push(json!({"subject":id,"role":role}));
                }
                people.insert(name.to_owned(), PreviewPerson::Named(name.to_owned()));
                Ok(())
            };
        for role in declared {
            add(
                &format!("role-{role}"),
                BTreeSet::from([role.as_str()]),
                BTreeSet::new(),
            )?;
        }
        for item in list(&doc, "people")? {
            fields(item, &["name", "roles", "groups"])?;
            add(
                label(item)?,
                names(item, "roles", &roles)?,
                names(item, "groups", &known)?,
            )?;
        }
        Ok(Self {
            people,
            policy: json!({"roles":roles,"people":members,"groups":groups,"grants":grants}),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn only_explicit_local_roles_and_groups() -> Result<()> {
        let roles = ["editor".to_owned()];
        let sheet = Roster::parse(
            "groups: [{name: writers, roles: [editor]}]\npeople: [{name: Jo, groups: [writers]}]",
            &roles,
        )?;
        assert!(sheet.people.contains_key("role-editor"));
        assert_eq!(sheet.policy["people"][3]["groups"], json!(["grp_writers"]));
        assert_eq!(
            sheet.policy["grants"][2],
            json!({"subject":"grp_writers","role":"editor"})
        );
        for bad in [
            "people: [{name: vIsItOr}]",
            "people: [{name: Ben}]",
            "people: [{name: role-editor}]",
            "groups: [{name: Admins}]",
            "people: [{name: Jo, groups: [writers]}]",
            "people: [{name: Jo, roles: [other]}]",
            "people: [{name: Jo, roles: [user, user]}]",
            "people: [{name: Jo, id: per_ana}]",
            "people: [{name: Jo, name: Bo}]",
            "people: [{name: Jo},{name: jo}]",
            "people: &p []",
            "selected: Ana",
            "people: []\npeople: []",
        ] {
            assert!(Roster::parse(bad, &roles).is_err(), "{bad}");
        }
        Ok(())
    }
}
