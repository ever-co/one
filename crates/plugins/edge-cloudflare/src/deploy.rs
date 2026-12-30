//! Two explicit traffic writes. Only one successful shape is accepted for
//! each one, both in the response and in a new read of the current deployment.
use ever_one_edge_cloud_api::{Deployment, Operation, ProviderError as Error};
use serde_json::{Value, json};

use super::client::{Api, valid_version};

pub(super) fn exact(
    reply: &Value,
    id: &str,
    candidate: &str,
    old: Option<&str>,
) -> Result<(), Error> {
    let mismatch = Error::Conflict("deployment changed or traffic split");
    let rows = reply["versions"]
        .as_array()
        .ok_or_else(|| mismatch.clone())?;
    let has = |version: &str, weight: f64| {
        rows.iter()
            .any(|r| r["version_id"] == version && r["percentage"].as_f64() == Some(weight))
    };
    if reply["id"] != id
        || reply["strategy"] != "percentage"
        || rows.len() != 1 + usize::from(old.is_some())
        || !has(candidate, if old.is_some() { 0.0 } else { 100.0 })
        || old.is_some_and(|id| id == candidate || !has(id, 100.0))
    {
        return Err(mismatch);
    }
    Ok(())
}

impl Api<'_> {
    pub(super) async fn stage(&self, version: &str) -> Result<Deployment, Error> {
        let p = self.call.plan();
        if p.rollout.is_none() || !valid_version(version) || version == p.version {
            return Err(Error::Refused("invalid stage"));
        }
        self.verify_version(version, None).await?;
        self.baseline().await?;
        self.replace(version, &p.deployment, Some(&p.version)).await
    }

    pub(super) async fn activate(&self, staged: &Deployment) -> Result<Deployment, Error> {
        let p = self.call.plan();
        if p.rollout.is_none()
            || !valid_version(&staged.id)
            || !valid_version(&staged.version)
            || staged.version == p.version
            || staged.id == p.deployment
        {
            return Err(Error::Refused("invalid staged version"));
        }
        self.read_back(staged, Some(&p.version)).await?;
        self.replace(&staged.version, &staged.id, None).await
    }

    async fn read_back(&self, expected: &Deployment, old: Option<&str>) -> Result<(), Error> {
        let op = if old.is_some() {
            Operation::Stage
        } else {
            Operation::Activate
        };
        if self.observe_traffic(op, &expected.version).await? != *expected {
            return Err(Error::Conflict("deployment changed during read-back"));
        }
        Ok(())
    }

    pub(super) async fn observe_traffic(
        &self,
        op: Operation,
        version: &str,
    ) -> Result<Deployment, Error> {
        let p = self.call.plan();
        let old = match op {
            Operation::Stage => Some(p.version.as_str()),
            Operation::Activate => None,
            _ => return Err(Error::Refused("invalid traffic operation")),
        };
        if p.rollout.is_none() || !valid_version(version) || version == p.version {
            return Err(Error::Refused("invalid candidate"));
        }
        self.isolated().await?;
        self.verify_version(version, None).await?;
        let current = self.get(format!("{}/deployments", self.script)).await?;
        let receipt = &current["deployments"][0];
        let id = receipt["id"]
            .as_str()
            .filter(|id| valid_version(id) && **id != p.deployment)
            .ok_or(Error::Conflict("missing or reused deployment id"))?;
        if receipt["annotations"]["workers/message"] != self.call.key() {
            return Err(Error::Conflict("deployment belongs to a different plan"));
        }
        exact(receipt, id, version, old)?;
        Ok(Deployment {
            id: id.into(),
            version: version.into(),
        })
    }

    async fn replace(
        &self,
        version: &str,
        previous: &str,
        old: Option<&str>,
    ) -> Result<Deployment, Error> {
        let (op, versions) = if let Some(baseline) = old {
            (
                Operation::Stage,
                json!([
                    {"version_id":baseline, "percentage":100},
                    {"version_id":version, "percentage":0}
                ]),
            )
        } else {
            (
                Operation::Activate,
                json!([{"version_id":version,"percentage":100}]),
            )
        };
        let request = self
            .provider
            .http
            .post(format!("{}/deployments", self.script))
            .header("Content-Type", "application/json")
            .body(
                json!({
                    "strategy":"percentage",
                    "versions":versions,
                    "annotations":{"workers/message":self.call.key()}
                })
                .to_string(),
            );
        let (_, reply) = self.send(op, request, None).await?;
        let id = reply["id"]
            .as_str()
            .filter(|id| {
                valid_version(id) && *id != previous && **id != self.call.plan().deployment
            })
            .ok_or(Error::Conflict("missing or reused deployment id"))?;
        exact(&reply, id, version, old)?;
        let result = Deployment {
            id: id.into(),
            version: version.into(),
        };
        self.read_back(&result, old).await?;
        Ok(result)
    }
}
