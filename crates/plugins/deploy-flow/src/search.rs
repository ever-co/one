//! `deploy-flow.search_public` (spec 083 decision 3): public repositories by name, on one host or
//! the first host that searches (GitHub first). Answers are kept 60 s per host, query and page,
//! and a workspace searches at most 60 times a minute.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use ever_one_core::OneError;
use ever_one_vcs_api::{ReadCx, SourceRepo};
use serde_json::{Value, json};

use crate::Deps;
use crate::errors::{self, Reason, from_host};

/// How long an answer is kept.
pub(crate) const CACHE_TTL: Duration = Duration::from_secs(60);
/// The most answers kept.
const CACHE_MAX: usize = 1_000;

type Key = (String, String, u32);
type Entries = HashMap<Key, (Instant, Vec<SourceRepo>)>;

/// Answers of the last minute, per host, query and page.
#[derive(Clone, Default)]
pub(crate) struct Cache {
    inner: Arc<Mutex<Entries>>,
}

impl std::fmt::Debug for Cache {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Cache").finish_non_exhaustive()
    }
}

impl Cache {
    fn get(&self, key: &Key) -> Option<Vec<SourceRepo>> {
        let map = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
        map.get(key)
            .filter(|(at, _)| at.elapsed() < CACHE_TTL)
            .map(|(_, found)| found.clone())
    }

    fn put(&self, key: Key, found: Vec<SourceRepo>) {
        let mut map = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
        if map.len() >= CACHE_MAX {
            map.retain(|_, (at, _)| at.elapsed() < CACHE_TTL);
        }
        if map.len() < CACHE_MAX {
            map.insert(key, (Instant::now(), found));
        }
    }
}

/// The hosts to try, GitHub first.
fn hosts(deps: &Deps, host: Option<&str>) -> Vec<String> {
    if let Some(host) = host {
        return vec![host.to_owned()];
    }
    let mut ids: Vec<String> = deps.vcs.list().into_iter().map(|(id, _)| id).collect();
    ids.sort_by_key(|id| (id != "github", id.clone()));
    ids
}

/// The hosts that search public repositories (`deploy-flow.search_hosts`), in the order a
/// search without a host tries them: what the deploy screen's host select offers.
pub(crate) fn searching(deps: &Deps) -> Value {
    let mut found = deps.vcs.searching();
    found.sort_by_key(|(id, _)| (id != "github", id.clone()));
    let hosts: Vec<Value> = found
        .into_iter()
        .map(|(id, label)| json!({ "id": id, "label": label }))
        .collect();
    json!({ "hosts": hosts })
}

fn listed(host: &str, repo: &SourceRepo) -> Value {
    json!({
        "host": host,
        "owner": repo.owner,
        "name": repo.name,
        "repository": format!("{host}:{}/{}", repo.owner, repo.name),
        "default_branch": repo.default_branch,
        "html_url": repo.html_url,
    })
}

/// Searches public repositories for `query`.
///
/// # Errors
/// [`OneError::NotConfigured`] (`host_unsupported`) when no host can search; the host's failures.
pub(crate) async fn run(
    deps: &Deps,
    cx: &ReadCx,
    query: &str,
    host: Option<&str>,
    page: u32,
) -> Result<Value, OneError> {
    let query = query.trim();
    if query.is_empty() || query.chars().count() > 100 {
        return Err(errors::invalid("`query` is 1 to 100 characters"));
    }
    let page = page.clamp(1, 10);
    let mut last_unsupported = None;
    for host in hosts(deps, host) {
        let key = (host.clone(), query.to_lowercase(), page);
        if let Some(found) = deps.search_cache.get(&key) {
            return Ok(answer(&host, query, page, &found, true));
        }
        match deps.reader.search_public(cx, &host, query, page).await {
            Ok(found) => {
                let found: Vec<SourceRepo> = found.into_iter().filter(|r| !r.private).collect();
                deps.search_cache.put(key, found.clone());
                return Ok(answer(&host, query, page, &found, false));
            }
            Err(OneError::NotConfigured(why)) => last_unsupported = Some(why),
            Err(e) => return Err(from_host(e)),
        }
    }
    Err(errors::refuse(
        Reason::HostUnsupported,
        &last_unsupported.unwrap_or_else(|| "no Git host here searches public repositories".into()),
    ))
}

fn answer(host: &str, query: &str, page: u32, found: &[SourceRepo], cached: bool) -> Value {
    json!({
        "host": host,
        "query": query,
        "page": page,
        "cached": cached,
        "repositories": found.iter().map(|r| listed(host, r)).collect::<Vec<_>>(),
    })
}

#[cfg(test)]
mod tests {
    use ever_one_vcs_api::SourceRepo;

    use super::Cache;

    #[test]
    fn the_cache_answers_within_its_minute() {
        let cache = Cache::default();
        let key = ("fake".to_owned(), "shop".to_owned(), 1);
        assert!(cache.get(&key).is_none());
        cache.put(
            key.clone(),
            vec![SourceRepo {
                owner: "o".into(),
                name: "shop".into(),
                external_id: None,
                default_branch: "main".into(),
                private: false,
                html_url: None,
            }],
        );
        assert_eq!(cache.get(&key).unwrap()[0].name, "shop");
        assert!(cache.get(&("fake".into(), "other".into(), 1)).is_none());
    }
}
