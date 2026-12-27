//! Counting a workspace's stored hosting lines for another plugin (spec 037 / H16 decision 25): the
//! [`LogCounter`] behind the `LogCounts` slot, which an alert's `log` rule reads.
//!
//! - `q` is the search grammar ([`search::parse`]). Words and phrases match bodies only, so a
//!   workspace that keeps no hosting bodies (the installation's mode, or its own
//!   `retain_bodies = off`) is refused them when a rule is made.
//! - A count reads `[from, to)`, at most [`MAX_WINDOW_S`], under the search's filters and the
//!   ask's scope, grouped by columns of [`GROUP_LABELS`] (at most [`MAX_GROUPS`] groups, the
//!   largest first). The workspace's `(workspace_id, ts)` index serves a count that names no
//!   resource.
//!
//! [`search::parse`]: crate::search::parse
//! [`GROUP_LABELS`]: ever_one_logs_api::count::GROUP_LABELS

use std::collections::BTreeMap;

use async_trait::async_trait;
use ever_one_core::{OneError, WorkspaceId};
use ever_one_logs_api::count::{
    CountAsk, GroupCount, LogCounter, MAX_GROUPS, MAX_WINDOW_S, check_by,
};
use sqlx::Row;

use crate::Deps;
use crate::search::{FILTERS, Search, parse};

/// The counter over the plugin's lines.
pub(crate) struct Counter(pub(crate) Deps);

/// The column (or expression over one) of a group label; every one is a constant.
fn column(label: &str) -> Option<&'static str> {
    Some(match label {
        "project" => "project_id",
        "environment" => "environment_id",
        "resource" => "resource_id",
        "node" => "node_id",
        "target" => "target_id",
        "process" => "split_part(process_key, '/', 1)",
        "level" => "level",
        "source" => "source",
        _ => return None,
    })
}

/// The statement of a count grouped by `by` (already checked): the search's filters, the ask's
/// scope (`$16` environment, `$17` node, `$18` target) and the group columns, all constants.
fn statement(by: &[String]) -> String {
    let scope = "AND ($16::text IS NULL OR environment_id = $16)
            AND ($17::text IS NULL OR node_id = $17)
            AND ($18::text IS NULL OR target_id = $18)";
    if by.is_empty() {
        return format!("SELECT count(*) AS n FROM p_logs.lines WHERE {FILTERS} {scope}");
    }
    let columns: Vec<String> = by
        .iter()
        .enumerate()
        .filter_map(|(i, label)| column(label).map(|c| format!("{c} AS g{i}")))
        .collect();
    let positions: Vec<String> = (1..=by.len()).map(|i| i.to_string()).collect();
    format!(
        "SELECT {}, count(*) AS n FROM p_logs.lines WHERE {FILTERS} {scope}
          GROUP BY {} ORDER BY n DESC LIMIT {MAX_GROUPS}",
        columns.join(", "),
        positions.join(", ")
    )
}

impl Counter {
    /// Whether `workspace`'s hosting lines keep their bodies.
    async fn keeps_bodies(&self, workspace: WorkspaceId) -> Result<bool, OneError> {
        Ok(self.0.settings.keeps_bodies(true)
            && !crate::hosting::bodies_off(&self.0.pool, workspace).await?)
    }
}

#[async_trait]
impl LogCounter for Counter {
    async fn check(&self, workspace: WorkspaceId, q: &str) -> Result<(), OneError> {
        let search = parse(q).map_err(OneError::invalid)?;
        if search.text.is_some() && !self.keeps_bodies(workspace).await? {
            return Err(OneError::invalid(
                "this workspace keeps no log bodies: count by fields (level, source, process, \
                 status, path, …), not words",
            ));
        }
        Ok(())
    }

    async fn count(&self, ask: &CountAsk) -> Result<Vec<GroupCount>, OneError> {
        check_by(&ask.by).map_err(OneError::invalid)?;
        if ask.to <= ask.from || ask.to - ask.from > time::Duration::seconds(MAX_WINDOW_S.into()) {
            return Err(OneError::invalid(format!(
                "a count reads 1 to {MAX_WINDOW_S} seconds"
            )));
        }
        let search: Search = parse(&ask.q).map_err(OneError::invalid)?;
        let sql = statement(&ask.by);
        let rows = sqlx::query(sqlx::AssertSqlSafe(sql))
            .bind(ask.workspace.to_string())
            .bind(ask.project.as_deref())
            .bind(ask.resource.as_deref())
            .bind(Some(ask.from))
            .bind(Some(ask.to))
            .bind(search.text.as_deref())
            .bind(search.min_rank)
            .bind(search.level.as_deref())
            .bind(search.source.as_deref())
            .bind(search.process_key.as_deref())
            .bind(search.release.as_deref())
            .bind(search.stream.as_deref())
            .bind(search.node.as_deref())
            .bind(search.status.as_deref())
            .bind(search.path.as_deref())
            .bind(ask.environment.as_deref())
            .bind(ask.node.as_deref())
            .bind(ask.target.as_deref())
            .fetch_all(&self.0.pool)
            .await
            .map_err(crate::pg)?;
        let mut out = Vec::with_capacity(rows.len());
        for row in rows {
            let n: i64 = row.try_get("n").map_err(crate::pg)?;
            let mut labels = BTreeMap::new();
            for (i, label) in ask.by.iter().enumerate() {
                let value: Option<String> = row.try_get(i).map_err(crate::pg)?;
                if let Some(value) = value.filter(|v| !v.is_empty()) {
                    labels.insert(label.clone(), value);
                }
            }
            out.push((labels, u64::try_from(n).unwrap_or(0)));
        }
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use ever_one_logs_api::count::GROUP_LABELS;

    use super::{column, statement};

    #[test]
    fn every_group_label_has_a_column_and_the_statement_groups_by_them() {
        for label in GROUP_LABELS {
            assert!(column(label).is_some(), "{label}");
        }
        assert_eq!(column("message"), None);
        let plain = statement(&[]);
        assert!(
            plain.starts_with("SELECT count(*) AS n FROM p_logs.lines WHERE workspace_id = $1")
        );
        assert!(!plain.contains("GROUP BY"));
        let grouped = statement(&["resource".into(), "process".into()]);
        assert!(
            grouped.starts_with(
                "SELECT resource_id AS g0, split_part(process_key, '/', 1) AS g1, count(*) AS n"
            ),
            "{grouped}"
        );
        assert!(
            grouped.contains("GROUP BY 1, 2 ORDER BY n DESC LIMIT 1000"),
            "{grouped}"
        );
        assert!(grouped.contains("$18"), "{grouped}");
    }
}
