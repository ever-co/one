//! Resolve existing One server groups through their own actions. Selection
//! never creates capacity, modifies labels or distributes a release by itself.
use super::{
    field, finish, output,
    placement::{hash, request},
    platform,
};
use anyhow::{Context as _, Result, ensure};
use serde_json::{Value, json};
use std::io::Write as _;

struct Group {
    fingerprint: String,
    servers: std::collections::BTreeSet<String>,
}

impl Group {
    fn parse(name: &str, list: &Value) -> Result<Self> {
        ensure!(
            !name.is_empty()
                && name.len() <= 63
                && field(&json!(name)).is_ok()
                && name.as_bytes()[0].is_ascii_alphanumeric()
                && name.as_bytes()[name.len() - 1].is_ascii_alphanumeric(),
            "expected a One server group name"
        );
        let mut matches = list
            .as_array()
            .context("missing server groups")?
            .iter()
            .filter(|g| g["name"] == name);
        let one = matches
            .next()
            .context("server group is missing or inaccessible")?;
        ensure!(
            matches.next().is_none() && one["selector"].is_string() && !one["policy"].is_null(),
            "server group is ambiguous or incomplete"
        );
        let servers = one["servers"]
            .as_array()
            .context("group membership unavailable")?
            .iter()
            .map(field)
            .collect::<Result<_>>()?;
        Ok(Self {
            fingerprint: hash(&json!([
                field(&one["id"])?,
                name,
                one["selector"],
                one["policy"]
            ]))?,
            servers,
        })
    }

    async fn read(name: &str) -> Result<Self> {
        Self::parse(
            name,
            &request("compute.server_groups.list", json!({})).await?,
        )
    }

    fn includes(&self, target: &Value) -> bool {
        target["kind"] == "node"
            && target["config"]["server_id"]
                .as_str()
                .is_some_and(|s| self.servers.contains(s))
    }
}

/// Keep membership checks on every target re-read. Persist only the digest
/// of the approved policy and selector, never the group list or configuration.
pub(super) async fn pin(name: &str, target: &Value) -> Result<String> {
    let group = Group::read(name).await?;
    ensure!(
        group.includes(target),
        "target is outside the selected server group"
    );
    Ok(group.fingerprint)
}

fn candidates(rows: &Value, group: Option<&Group>) -> Result<Vec<Value>> {
    let mut list = Vec::new();
    for row in rows.as_array().context("missing workspace targets")? {
        if row["scope"] != "workspace"
            || row["health"] != "healthy"
            || !matches!(row["kind"].as_str(), Some("node" | "gitops" | "kubernetes"))
            || !row["config"].is_object()
            || row["created_at"].is_null()
            || group.is_some_and(|g| !g.includes(row))
        {
            continue;
        }
        let id = field(&row["id"])?;
        ensure!(id.starts_with("tgt_"), "missing target identity");
        list.push(json!({"id":id,"name":field(&row["name"])?,"kind":row["kind"]}));
    }
    list.sort_by(|a, b| a["id"].as_str().cmp(&b["id"].as_str()));
    Ok(list)
}

pub(super) async fn visible(name: Option<&str>) -> Result<Vec<Value>> {
    platform()?;
    let group = match name {
        Some(g) => Some(Group::read(g).await?),
        None => None,
    };
    let rows = request("compute.targets.list", json!({"scope":"workspace"})).await?;
    candidates(&rows, group.as_ref())
}

pub(super) async fn resolve(target: Option<&str>, group: Option<&str>) -> Result<String> {
    if let Some(id) = target {
        return Ok(id.to_owned());
    }
    let name = group.context("select a target or server group")?;
    let rows = visible(Some(name)).await?;
    ensure!(
        !rows.is_empty(),
        "no healthy workspace node in this server group"
    );
    ensure!(
        rows.len() == 1,
        "multiple nodes match. Run ever one app targets --server-group {name} and add --target ID"
    );
    field(&rows[0]["id"])
}

async fn show(name: Option<&str>, report: Option<&str>, json: bool) -> Result<i32> {
    if let Some(id) = report {
        platform()?;
        let description = super::placement::report(id, name).await?;
        output(true, &serde_json::to_value(description)?)?;
        return Ok(0);
    }
    let rows = visible(name).await?;
    if json {
        output(true, &json!({"serverGroup":name,"targets":rows}))?;
    } else {
        let mut out = std::io::stdout().lock();
        if rows.is_empty() {
            writeln!(out, "No matching healthy workspace targets.")?;
        }
        for row in &rows {
            writeln!(
                out,
                "{}  {:<12} {}",
                field(&row["id"])?,
                field(&row["kind"])?,
                field(&row["name"])?
            )?;
        }
    }
    Ok(0)
}

pub(crate) async fn targets(name: Option<&str>, report: Option<&str>, json: bool) -> i32 {
    finish(show(name, report, json).await, json)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn membership_is_scoped_and_list_output_never_contains_configuration() -> Result<()> {
        let record = json!({"id":"grp_1","name":"west","selector":"zone=west","policy":{},"servers":["srv_1"]});
        let group = Group::parse("west", &json!([record]))?;
        let node = json!({"id":"tgt_a","name":"a","kind":"node","created_at":"today","health":"healthy","scope":"workspace","config":{"server_id":"srv_1","path":"private"}});
        let mut rows = vec![node.clone()];
        for (key, value) in [
            ("kind", json!("kubernetes")),
            ("scope", json!("platform")),
            ("health", json!("unknown")),
            ("config", json!({"server_id":"srv_2"})),
        ] {
            let mut other = node.clone();
            other[key] = value;
            rows.push(other);
        }
        assert_eq!(
            candidates(&json!(rows), Some(&group))?,
            vec![json!({"id":"tgt_a","name":"a","kind":"node"})]
        );
        assert!(Group::parse("west", &json!([record, record])).is_err());
        assert!(Group::parse("other", &json!([record])).is_err());
        let mut changed = record.clone();
        changed["selector"] = json!("zone!=east");
        assert_ne!(
            Group::parse("west", &json!([changed]))?.fingerprint,
            group.fingerprint
        );
        Ok(())
    }
}
