//! Read-only snapshots of droplets and volumes. Never copy a name, tag, access URL or upstream error.
use ever_one_account_api::kinds;
use ever_one_account_api::kinds::snapshot_uuid as uuid;
use ever_one_cloud_api::Credentials;
use ever_one_cloud_api::inventory::{CloudError, CloudObject, InventoryPage};
use serde_json::{Value, json};

use super::{DigitalOcean, MAX_PAGE, facts, id_of};

fn invalid() -> CloudError {
    CloudError::Invalid("inconsistent DigitalOcean snapshot response or selector".into())
}

pub(super) fn safe_error(error: CloudError) -> CloudError {
    match error {
        CloudError::Unauthorized(_) => CloudError::Unauthorized("account access denied".into()),
        CloudError::Forbidden(_) => CloudError::Forbidden("read permission required".into()),
        CloudError::Transient(_) => CloudError::Transient("DigitalOcean read failed".into()),
        e @ (CloudError::NotFound | CloudError::RateLimited { .. }) => e,
        _ => invalid(),
    }
}

fn numeric(id: &str) -> bool {
    id.bytes().all(|c| c.is_ascii_digit()) && !id.starts_with('0') && id.parse::<u64>().is_ok()
}

pub(super) fn object(value: &Value) -> Option<CloudObject> {
    let native_id = id_of(value, "id")?;
    let source_id = id_of(value, "resource_id")?;
    let source_kind = match value["resource_type"].as_str()? {
        "droplet" if numeric(&native_id) && numeric(&source_id) => kinds::SERVER,
        "volume" if uuid(&native_id) && uuid(&source_id) => kinds::VOLUME,
        _ => return None,
    };
    let metadata = facts([
        ("source_kind", json!(source_kind)),
        ("source_id", json!(source_id)),
        ("created_at", value["created_at"].clone()),
        ("regions", value["regions"].clone()),
        ("size_gb", value["size_gigabytes"].clone()),
        ("min_disk_gb", value["min_disk_size"].clone()),
    ]);
    Some(CloudObject {
        kind: kinds::SNAPSHOT.into(),
        name: format!("Snapshot {native_id}"),
        native_id,
        state: "unknown".into(),
        facts: kinds::keep_facts(kinds::SNAPSHOT, metadata),
        tags: Vec::new(),
        links: Vec::new(),
    })
}

// Only the page number is used. Even an absolute link never controls the request URL.
fn continuation(body: &Value, path: &str) -> Result<Option<u32>, CloudError> {
    if body.get("links").is_some_and(|v| !v.is_object())
        || body.pointer("/links/pages").is_some_and(|v| !v.is_object())
    {
        return Err(invalid());
    }
    let Some(next) = body.pointer("/links/pages/next").filter(|v| !v.is_null()) else {
        return Ok(None);
    };
    let url = url::Url::parse(next.as_str().ok_or_else(invalid)?).map_err(|_| invalid())?;
    let mut pages = url.query_pairs().filter(|(k, _)| k == "page");
    let (_, page) = pages.next().ok_or_else(invalid)?;
    if url.path() != path || pages.next().is_some() {
        return Err(invalid());
    }
    page.parse().map(Some).map_err(|_| invalid())
}

fn cursor(token: Option<&str>, limit: u32) -> Result<(u32, Option<u32>), CloudError> {
    let Some(token) = token else {
        return Ok((1, None));
    };
    let (page, total) = token.split_once(':').ok_or_else(invalid)?;
    let page: u32 = page.parse().map_err(|_| invalid())?;
    let total: u32 = total.parse().map_err(|_| invalid())?;
    if !(2..=MAX_PAGE).contains(&page) || (page - 1) * limit >= total {
        return Err(invalid());
    }
    Ok((page, Some(total)))
}

impl DigitalOcean {
    fn require_snapshots(&self) -> Result<(), CloudError> {
        if self.snapshot_inventory {
            Ok(())
        } else {
            Err(CloudError::Unsupported(kinds::SNAPSHOT.into()))
        }
    }

    pub(super) async fn snapshot_page(
        &self,
        credentials: &Credentials,
        path: &str,
        token: Option<&str>,
    ) -> Result<InventoryPage, CloudError> {
        self.require_snapshots()?;
        let limit = self.per_page;
        let (page, expected) = cursor(token, limit)?;
        let body = self
            .read(credentials, &format!("{path}?page={page}&per_page={limit}"))
            .await
            .map_err(safe_error)?;
        let rows = body["snapshots"].as_array().ok_or_else(invalid)?;
        let total = body["meta"]["total"]
            .as_u64()
            .and_then(|n| u32::try_from(n).ok())
            .ok_or_else(invalid)?;
        let remaining = total.checked_sub((page - 1) * limit).ok_or_else(invalid)?;
        let next = (remaining > limit).then_some(page + 1);
        if total > MAX_PAGE * limit
            || expected.is_some_and(|n| n != total)
            || u32::try_from(rows.len()).ok() != Some(remaining.min(limit))
            || continuation(&body, path)? != next
        {
            return Err(invalid());
        }
        let objects = rows
            .iter()
            .map(|row| object(row).ok_or_else(invalid))
            .collect::<Result<_, _>>()?;
        Ok(InventoryPage {
            objects,
            next: next.map(|n| format!("{n}:{total}")),
            calls: 1,
        })
    }

    pub(super) async fn snapshot_detail(
        &self,
        credentials: &Credentials,
        path: &str,
        id: &str,
    ) -> Result<Option<CloudObject>, CloudError> {
        self.require_snapshots()?;
        if !numeric(id) && !uuid(id) {
            return Err(invalid());
        }
        match self
            .read(credentials, &format!("{path}/{id}"))
            .await
            .map_err(safe_error)
        {
            Ok(body) => object(&body["snapshot"])
                .filter(|s| s.native_id == id)
                .map(Some)
                .ok_or_else(invalid),
            Err(CloudError::NotFound) => Ok(None),
            Err(error) => Err(error),
        }
    }
}
