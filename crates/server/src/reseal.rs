//! `ever-one reseal`: re-seals every sealed value under the first key of `ONE_SEAL_KEYS`, so an
//! older key can be retired (security walkthrough §6 item 20).
//!
//! Each plugin lists its sealed columns and the AAD each value is sealed under
//! ([`SealedColumn`]). For every value not already under the current key, the ring opens it
//! (any key it holds) and seals it again. The write is compare-and-swap, so a value someone
//! changed in the meantime is left to them.
//!
//! Rotation, in this order:
//! 1. put the new key first in `ONE_SEAL_KEYS` (`k2:…,k1:…`) and restart **every** process, so
//!    all of them seal with `k2` and can still open `k1`;
//! 2. `ever-one reseal --to k2` (`--to` must name the current key: a shell with a stale ring
//!    is refused);
//! 3. drop `k1` only once a run (or `--dry-run`) exits 0: nothing is left under any other key.
//!
//! The report counts, per column, the values found under each other key id, so it says which
//! keys are still needed. Mail waiting in the job queue (`one_job`, parked mail included) is
//! re-sealed too, except a job a worker holds at that moment: run again once it is sent. Parked
//! mail under a key this ring does not hold also keeps the run from exiting 0
//! (`parked_unheld`): run it with that key in the ring, or delete those jobs on purpose. Only
//! parked mail that a key the ring holds cannot open (damaged, or sealed for something else)
//! holds no key back.
//!
//! The ring is loaded as `serve` loads it ([`crate::app::seal_ring`]), so the public test key is
//! refused here too off loopback.

use std::collections::BTreeMap;

use ever_one_crypto::Sealer;
use ever_one_plugin_api::SealedColumn;
use serde::Serialize;
use sqlx::{PgPool, Row};

/// What a run did to one column.
#[derive(Debug, Default, Clone, Serialize, PartialEq, Eq)]
pub(crate) struct ColumnReport {
    pub(crate) plugin: String,
    pub(crate) table: String,
    pub(crate) column: String,
    /// Values found not under the current key, by the key id they named (`plain` for values
    /// that are not sealed at all).
    pub(crate) found: BTreeMap<String, u64>,
    /// Re-sealed under the current key (or, in a dry run, would be).
    pub(crate) resealed: u64,
    /// Changed by someone else between the read and the write, and still not under the current
    /// key; left to them (a value cleared or re-sealed meanwhile is not counted).
    pub(crate) changed_meanwhile: u64,
    /// No key in the ring opens it with its AAD: left as it is.
    pub(crate) unreadable: u64,
    /// Parked jobs (mail) that a key the ring holds does not open (damaged, or sealed for
    /// something else). No key will ever open them, so they hold no key back: reported, and left
    /// out of [`ColumnReport::left`].
    pub(crate) parked: u64,
    /// Parked jobs (mail) under a key id this ring does not hold, by that id. The key may still
    /// open them, so retiring it would lose them: they count as left.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub(crate) parked_unheld: BTreeMap<String, u64>,
    /// The column could not be read at all (a plugin whose tables do not exist here).
    pub(crate) error: Option<String>,
}

impl ColumnReport {
    /// Whether anything in this column is still not under the current key.
    pub(crate) fn left(&self, dry_run: bool) -> bool {
        self.unreadable > 0
            || self.changed_meanwhile > 0
            || !self.parked_unheld.is_empty()
            || self.error.is_some()
            || (dry_run && self.resealed > 0)
    }
}

/// A name that is safe to put in SQL as an identifier (`schema.table` or a column).
fn identifier(name: &str) -> bool {
    !name.is_empty()
        && name
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_' || b == b'.')
}

fn quoted(name: &str) -> String {
    name.split('.')
        .map(|part| format!("\"{part}\""))
        .collect::<Vec<_>>()
        .join(".")
}

/// A legacy plain value worth sealing: the 48-hex tokens written before sealing. Anything else
/// that is not sealed is not ours to turn into a secret.
fn legacy_token(value: &str) -> bool {
    value.len() == 48 && value.bytes().all(|b| b.is_ascii_hexdigit())
}

/// Re-seals every column in `columns`, each on the pool of the plugin that declares it
/// (`pool_of(plugin id)`): under per-plugin database roles only that plugin's login can read its
/// tables, and the core's cannot (spec 010). `dry_run` counts without writing.
pub(crate) async fn run(
    pool_of: impl Fn(&str) -> PgPool,
    sealer: &Sealer,
    columns: &[(String, SealedColumn)],
    dry_run: bool,
) -> Vec<ColumnReport> {
    let mut reports = Vec::new();
    for (plugin, column) in columns {
        let pool = pool_of(plugin);
        let mut report = ColumnReport {
            plugin: plugin.clone(),
            table: column.table.to_owned(),
            column: column.column.to_owned(),
            ..ColumnReport::default()
        };
        if let Err(e) = reseal_column(&pool, sealer, column, dry_run, &mut report).await {
            report.error = Some(e);
        }
        tracing::info!(
            table = column.table,
            column = column.column,
            resealed = report.resealed,
            unreadable = report.unreadable,
            "reseal: column done"
        );
        reports.push(report);
    }
    reports
}

#[allow(
    clippy::too_many_lines,
    reason = "one read-reseal-write loop over a column"
)]
async fn reseal_column(
    pool: &PgPool,
    sealer: &Sealer,
    column: &SealedColumn,
    dry_run: bool,
    report: &mut ColumnReport,
) -> Result<(), String> {
    let mut named: Vec<&str> = column.key.to_vec();
    for c in column.aad_columns() {
        if !named.contains(&c) {
            named.push(c);
        }
    }
    if !identifier(column.table)
        || !identifier(column.column)
        || !named.iter().all(|c| identifier(c))
    {
        return Err("not a plain identifier".into());
    }
    let table = quoted(column.table);
    let value = quoted(column.column);
    let select = named
        .iter()
        .map(|c| format!("{}::text AS {}", quoted(c), quoted(c)))
        .collect::<Vec<_>>()
        .join(", ");
    let current = format!("v1.{}.", sealer.current_kid());
    let matches = column
        .key
        .iter()
        .enumerate()
        .map(|(i, k)| format!("{}::text IS NOT DISTINCT FROM ${}", quoted(k), i + 3))
        .collect::<Vec<_>>()
        .join(" AND ");
    let update = format!("UPDATE {table} SET {value} = $1 WHERE {value} = $2 AND {matches}");
    let reread = format!(
        "SELECT {value} AS sealed__ FROM {table} WHERE {}",
        column
            .key
            .iter()
            .enumerate()
            .map(|(i, k)| format!("{}::text IS NOT DISTINCT FROM ${}", quoted(k), i + 1))
            .collect::<Vec<_>>()
            .join(" AND ")
    );
    // Everything not already under the current key, plain values included. Read whole before
    // writing: the writes take a connection of their own, and a plugin's pool under per-plugin
    // database roles may hold one (spec 010). Sealed columns hold credentials, not bulk data.
    let read = format!(
        "SELECT {select}, {value} AS sealed__ FROM {table}
          WHERE {value} IS NOT NULL AND left({value}, $1) <> $2"
    );
    let prefix_len = i32::try_from(current.len()).unwrap_or(i32::MAX);
    let rows = sqlx::query(sqlx::AssertSqlSafe(read))
        .bind(prefix_len)
        .bind(&current)
        .fetch_all(pool)
        .await
        .map_err(|e| e.to_string())?;
    for row in rows {
        let text = |c: &str| row.try_get::<Option<String>, _>(c).ok().flatten();
        let Some(stored) = text("sealed__") else {
            continue;
        };
        let kid = Sealer::kid_of(&stored).map_or_else(|| "plain".to_owned(), str::to_owned);
        *report.found.entry(kid).or_default() += 1;
        let Some(aad) = column.aad_for(text) else {
            report.unreadable += 1;
            continue;
        };
        let plain = column.seals_plain && legacy_token(&stored);
        let fresh = match sealer.reseal(&stored, &aad, plain) {
            Ok(Some(fresh)) => fresh,
            Ok(None) => continue,
            Err(_) => {
                report.unreadable += 1;
                continue;
            }
        };
        if dry_run {
            report.resealed += 1;
            continue;
        }
        let keys: Vec<Option<String>> = column.key.iter().map(|k| text(k)).collect();
        let mut query = sqlx::query(sqlx::AssertSqlSafe(update.clone()))
            .bind(&fresh)
            .bind(&stored);
        for k in &keys {
            query = query.bind(k);
        }
        let done = query.execute(pool).await.map_err(|e| e.to_string())?;
        if done.rows_affected() > 0 {
            report.resealed += 1;
            continue;
        }
        // Changed meanwhile: it only matters if what is there now is still under an old key.
        let mut again = sqlx::query(sqlx::AssertSqlSafe(reread.clone()));
        for k in &keys {
            again = again.bind(k);
        }
        let now: Option<String> = again
            .fetch_optional(pool)
            .await
            .map_err(|e| e.to_string())?
            .and_then(|r| r.try_get::<Option<String>, _>("sealed__").ok().flatten());
        if now.is_some_and(|v| !v.starts_with(&current)) {
            report.changed_meanwhile += 1;
        }
    }
    Ok(())
}

/// Re-seals the mail waiting in the job queue (`mail.send` jobs not completed, parked ones
/// included) under the current key. A job's payload is not a column a plugin declares, so it is
/// handled here. The message is opened with the ring and sealed again, and the write is a
/// compare-and-swap that skips a job a worker holds (claimed in the last five minutes, as
/// `claim_job` counts a claim). A held job counts as changed meanwhile: run again once it is
/// sent. A parked job that a key the ring holds cannot open can never be sent, so it is only
/// reported; one under a key the ring lacks is left, by that key's id.
pub(crate) async fn reseal_queued_mail(
    pool: &PgPool,
    sealer: &Sealer,
    dry_run: bool,
) -> ColumnReport {
    let mut report = ColumnReport {
        plugin: "mail".into(),
        table: "one_job".into(),
        column: format!("payload ({})", ever_one_mail_api::SEND_JOB),
        ..ColumnReport::default()
    };
    if let Err(e) = reseal_mail(pool, sealer, dry_run, &mut report).await {
        report.error = Some(e);
    }
    report
}

async fn reseal_mail(
    pool: &PgPool,
    sealer: &Sealer,
    dry_run: bool,
    report: &mut ColumnReport,
) -> Result<(), String> {
    let current = format!("v1.{}.", sealer.current_kid());
    let prefix_len = i32::try_from(current.len()).unwrap_or(i32::MAX);
    let rows = sqlx::query(
        "SELECT id, payload, parked_at IS NOT NULL AS parked FROM one_job
          WHERE kind = $1 AND completed_at IS NULL AND payload ->> 'sealed' IS NOT NULL
            AND left(payload ->> 'sealed', $2) <> $3",
    )
    .bind(ever_one_mail_api::SEND_JOB)
    .bind(prefix_len)
    .bind(&current)
    .fetch_all(pool)
    .await
    .map_err(|e| e.to_string())?;
    for row in rows {
        let id: i64 = row.try_get("id").map_err(|e| e.to_string())?;
        let payload: serde_json::Value = row.try_get("payload").map_err(|e| e.to_string())?;
        let parked: bool = row.try_get("parked").map_err(|e| e.to_string())?;
        let Some(stored) = payload.get("sealed").and_then(serde_json::Value::as_str) else {
            continue;
        };
        let kid = Sealer::kid_of(stored).unwrap_or("unknown");
        *report.found.entry(kid.to_owned()).or_default() += 1;
        let fresh = match sealer.reseal(stored, ever_one_mail_api::SEAL_AAD, false) {
            Ok(Some(fresh)) => fresh,
            Ok(None) => continue,
            // A key this ring lacks may still open it: that key is still needed.
            Err(_) if parked && Sealer::kid_of(stored).is_some_and(|k| !sealer.holds(k)) => {
                *report.parked_unheld.entry(kid.to_owned()).or_default() += 1;
                continue;
            }
            Err(_) if parked => {
                report.parked += 1;
                continue;
            }
            Err(_) => {
                report.unreadable += 1;
                continue;
            }
        };
        if dry_run {
            report.resealed += 1;
            continue;
        }
        let mut next = payload.clone();
        next["sealed"] = serde_json::Value::String(fresh);
        let done = sqlx::query(
            "UPDATE one_job SET payload = $1
              WHERE id = $2 AND payload = $3 AND completed_at IS NULL
                AND (parked_at IS NOT NULL OR claimed_at IS NULL
                     OR claimed_at < now() - interval '5 minutes')",
        )
        .bind(&next)
        .bind(id)
        .bind(&payload)
        .execute(pool)
        .await
        .map_err(|e| e.to_string())?;
        if done.rows_affected() > 0 {
            report.resealed += 1;
            continue;
        }
        // Held by a worker, or changed: it only matters if it still waits under an old key.
        let still_old: Option<bool> = sqlx::query_scalar(
            "SELECT left(payload ->> 'sealed', $2) <> $3 FROM one_job
              WHERE id = $1 AND completed_at IS NULL AND payload ->> 'sealed' IS NOT NULL",
        )
        .bind(id)
        .bind(prefix_len)
        .bind(&current)
        .fetch_optional(pool)
        .await
        .map_err(|e| e.to_string())?;
        if still_old == Some(true) {
            report.changed_meanwhile += 1;
        }
    }
    Ok(())
}

/// `ever-one reseal --to <kid> [--dry-run]`: re-seals what every plugin declares and prints a
/// report per column on stdout. Exits 2 while anything is left under another key (in a dry run,
/// anything that would still need re-sealing), since the old key is then still needed.
pub(crate) async fn command(
    config: &crate::config::Config,
    to: &str,
    dry_run: bool,
) -> anyhow::Result<()> {
    use anyhow::Context as _;
    use std::io::Write as _;
    anyhow::ensure!(
        config.seal_keys.is_some(),
        "ONE_SEAL_KEYS is not set: a random key seals nothing that outlives the process"
    );
    let sealer = crate::app::seal_ring(config)?;
    anyhow::ensure!(
        sealer.current_kid() == to,
        "--to {to}, but this ring seals with `{}`: put `{to}` first in ONE_SEAL_KEYS (and \
         restart every process with it) before re-sealing",
        sealer.current_kid()
    );
    let plan = match config.db_roles.mode {
        ever_one_db::roles::RoleMode::Off => None,
        _ => Some(crate::db_roles::plan(&config.db_roles)?),
    };
    let mut small = config.clone();
    small.db_max_connections = 2;
    let pools = crate::db_roles::Pools::open(&small, plan.as_ref())
        .await
        .context("connect to Postgres")?;
    let mut reports = run(
        |plugin| pools.of_plugin(plugin),
        &sealer,
        &crate::composition::sealed_columns(),
        dry_run,
    )
    .await;
    reports.push(reseal_queued_mail(&pools.core, &sealer, dry_run).await);
    pools.close().await;
    let out = serde_json::json!({ "current": sealer.current_kid(), "dry_run": dry_run, "columns": reports });
    std::io::stdout()
        .write_all(format!("{}\n", serde_json::to_string_pretty(&out)?).as_bytes())
        .context("write the report")?;
    if reports.iter().any(|r| r.left(dry_run)) {
        std::process::exit(2);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    #[test]
    fn only_plain_identifiers_reach_the_sql() {
        assert!(super::identifier("p_webhooks.endpoints"));
        assert!(super::identifier("secret_sealed"));
        assert!(!super::identifier("x; DROP TABLE y"));
        assert!(!super::identifier("Name"));
        assert!(!super::identifier(""));
        assert_eq!(
            super::quoted("p_webhooks.endpoints"),
            "\"p_webhooks\".\"endpoints\""
        );
    }

    #[test]
    fn only_legacy_tokens_are_sealed_as_found() {
        assert!(super::legacy_token(&"a1".repeat(24)));
        assert!(!super::legacy_token("v1.k1."));
        assert!(!super::legacy_token("not-a-token"));
    }

    #[test]
    fn parked_mail_no_key_opens_holds_no_key_back() {
        let parked = super::ColumnReport {
            parked: 1,
            ..super::ColumnReport::default()
        };
        assert!(!parked.left(false), "nothing will ever send it");
        let unheld = super::ColumnReport {
            parked_unheld: [("k1".to_owned(), 1)].into(),
            ..super::ColumnReport::default()
        };
        assert!(
            unheld.left(false),
            "under a key this ring lacks: that key may still open it"
        );
        let held = super::ColumnReport {
            changed_meanwhile: 1,
            ..super::ColumnReport::default()
        };
        assert!(
            held.left(false),
            "a worker held it: run again once it is sent"
        );
    }

    #[test]
    fn a_dry_run_with_work_left_is_not_done() {
        let report = super::ColumnReport {
            resealed: 1,
            ..super::ColumnReport::default()
        };
        assert!(
            report.left(true),
            "a dry run that would re-seal: the old key is needed"
        );
        assert!(!report.left(false), "a real run that re-sealed: done");
    }
}
