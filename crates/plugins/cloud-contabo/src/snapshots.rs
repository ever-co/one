//! Each step makes one authenticated GET. The first public page combines the
//! instance step with the first snapshot step so a probe also checks child access.
//! Each subsequent page reserves one request.

use std::collections::BTreeSet;
use std::num::NonZeroU64;

use ever_one_account_api::{AccountCx, AccountError, Described, ListPage, ProviderObject, kinds};
use ever_one_discovery_api::inventory::MAX_ITEMS;
use serde::{Deserialize, Serialize};

use super::{Contabo, Envelope, PAGE_SIZE, Scope, invalid_page, scope};

// Keep previously visited parents to detect duplicate IDs even if both copies
// have no snapshots. Never let a huge tenant create unbounded continuation data.
const MAX_PARENTS: usize = 1_000;
const MAX_CURSOR_BYTES: usize = 22_000;

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Cursor {
    owner: String,
    total: Option<u32>,
    parents: Vec<NonZeroU64>,
    index: usize,
    page: u32,
    snapshots: Option<u32>,
}

impl Cursor {
    fn resume(token: Option<&str>, selected: &Scope<'_>) -> Result<Self, AccountError> {
        let owner = format!("{}:{}", selected.tenant, selected.customer);
        let Some(token) = token else {
            return Ok(Self {
                owner,
                total: None,
                parents: Vec::new(),
                index: 0,
                page: 1,
                snapshots: None,
            });
        };
        if token.len() > MAX_CURSOR_BYTES {
            return Err(invalid_page());
        }
        let cursor: Self = serde_json::from_str(token).map_err(|_| invalid_page())?;
        if cursor.owner != owner || cursor.token()?.as_deref() != Some(token) {
            return Err(invalid_page());
        }
        Ok(cursor)
    }

    fn token(&self) -> Result<Option<String>, AccountError> {
        let total = self.total.ok_or_else(invalid_page)? as usize;
        let count = self.parents.len();
        let mut ids = BTreeSet::new();
        if total > MAX_PARENTS
            || count == 0
            || count > total
            || (count != total && !count.is_multiple_of(PAGE_SIZE as usize))
            || self.index > count
            || self.index / (PAGE_SIZE as usize) < (count - 1) / PAGE_SIZE as usize
            || self
                .parents
                .iter()
                .any(|id| i64::try_from(id.get()).is_err() || !ids.insert(id))
            || match self.snapshots {
                Some(n) => {
                    n as usize > MAX_ITEMS
                        || self.index == count
                        || self.page < 2
                        || self.page > n.div_ceil(PAGE_SIZE)
                }
                None => self.page != 1,
            }
        {
            return Err(invalid_page());
        }
        if self.index == total {
            return Ok(None);
        }
        let token = serde_json::to_string(self).map_err(|_| invalid_page())?;
        if token.len() > MAX_CURSOR_BYTES {
            return Err(invalid_page());
        }
        Ok(Some(token))
    }
}

// Do not decode user labels, descriptions, links, or the backing image.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Snapshot {
    tenant_id: String,
    customer_id: String,
    instance_id: NonZeroU64,
    #[serde(rename = "snapshotId")]
    id: String,
    created_date: Option<String>,
    auto_delete_date: Option<String>,
}

fn invalid_snapshot() -> AccountError {
    AccountError::Invalid("invalid Contabo snapshot metadata".into())
}

fn valid_id(id: &str, selected: &Scope<'_>) -> bool {
    (1..=64).contains(&id.len())
        && id.starts_with(|c: char| c.is_ascii_alphanumeric())
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
        && !id.contains(selected.token)
}

impl Snapshot {
    fn object(
        self,
        selected: &Scope<'_>,
        parent: NonZeroU64,
    ) -> Result<ProviderObject, AccountError> {
        if self.tenant_id != selected.tenant
            || self.customer_id != selected.customer
            || self.instance_id != parent
            || !valid_id(&self.id, selected)
            || self
                .created_date
                .as_deref()
                .is_some_and(|s| !kinds::valid_snapshot_time(s))
            || self
                .auto_delete_date
                .as_deref()
                .is_some_and(|s| !kinds::valid_snapshot_time(s))
        {
            return Err(invalid_snapshot());
        }
        let id = self.id;
        Ok(ProviderObject::new(
            kinds::SNAPSHOT,
            &format!("{parent}:{id}"),
            &format!("Snapshot {id}"),
        )
        .fact("source_kind", kinds::SERVER)
        .fact("source_id", parent.to_string())
        .fact("created_at", self.created_date)
        .fact("expires_at", self.auto_delete_date))
    }
}

impl Contabo {
    pub(super) async fn snapshots(
        &self,
        cx: &AccountCx<'_>,
        page: Option<&str>,
    ) -> Result<ListPage, AccountError> {
        let selected = scope(cx.credential)?;
        let mut cursor = Cursor::resume(page, &selected)?;
        let mut objects = Vec::new();
        if let Some(&parent) = cursor.parents.get(cursor.index) {
            let suffix = format!("/{parent}/snapshots?page={}&size={PAGE_SIZE}", cursor.page);
            let body: Envelope<Snapshot> =
                self.read(cx, &selected, kinds::SNAPSHOT, &suffix).await?;
            let meta = body.check_page(cursor.page, cursor.snapshots)?;
            if meta.page < meta.total_pages {
                cursor.page += 1;
                cursor.snapshots = Some(meta.total_elements);
            } else {
                cursor.index += 1;
                cursor.page = 1;
                cursor.snapshots = None;
            }
            // A well-formed empty child page is legitimate for a verified parent.
            let mut ids = BTreeSet::new();
            for row in body.data {
                let object = row.object(&selected, parent)?;
                if !ids.insert(object.native_id.clone()) {
                    return Err(invalid_snapshot());
                }
                objects.push(object);
            }
        } else {
            let next = u32::try_from(cursor.index).map_err(|_| invalid_page())? / PAGE_SIZE + 1;
            let body = self.instances(cx, &selected, next, kinds::SNAPSHOT).await?;
            cursor.total = Some(body.check_page(next, cursor.total)?.total_elements);
            cursor
                .parents
                .extend(body.data.into_iter().map(|row| row.id));
        }
        Ok(ListPage {
            objects,
            next: cursor.token()?,
            calls: 1,
        })
    }

    pub(super) async fn snapshot(
        &self,
        cx: &AccountCx<'_>,
        native_id: &str,
    ) -> Result<Described, AccountError> {
        let selected = scope(cx.credential)?;
        let (raw, id) = native_id.split_once(':').ok_or_else(invalid_snapshot)?;
        let parent = raw.parse::<NonZeroU64>().map_err(|_| invalid_snapshot())?;
        if parent.to_string() != raw
            || i64::try_from(parent.get()).is_err()
            || !valid_id(id, &selected)
        {
            return Err(invalid_snapshot());
        }
        let suffix = format!("/{parent}/snapshots/{id}");
        let mut body: Envelope<Snapshot> =
            self.read(cx, &selected, kinds::SNAPSHOT, &suffix).await?;
        let row = body.data.pop().ok_or_else(invalid_snapshot)?;
        if !body.data.is_empty() || body.pagination.is_some() || row.id != id {
            return Err(invalid_snapshot());
        }
        let object = row.object(&selected, parent)?;
        Ok(Described {
            details: serde_json::to_value(&object.facts).map_err(|_| invalid_snapshot())?,
            object,
            values: None,
        })
    }
}
