//! `fleet.reconcile` (PS §7.9; spec 018 decisions 11, 14): every target's managed resources against
//! the rows — orphans reported (never deleted), missing machines failed, unexpectedly powered-off
//! ones started once, label and image drift reported; the ready watcher's fallback; hibernation
//! after 72 h stopped. Plus the cost accrual tick (decision 15). One replica at a time.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Weak};
use std::time::Duration;

use ever_one_platform_api::provisioner::MachineState;
use ever_one_provisioner_api::labels::key;
use ever_one_provisioner_api::{
    ExportQuery, ExportVerdict, LabelSelector, MachineRef, ProviderResource,
};
use serde_json::json;
use sqlx::Row as _;
use time::OffsetDateTime;

use crate::Service;
use crate::mstore::{self, MachineRow};

/// Starts the reconciler and the accrual loops; both end when the service is dropped. Each first
/// runs one interval after boot (a restart loop never hammers the providers).
pub(crate) fn spawn(service: &Arc<Service>) {
    let weak: Weak<Service> = Arc::downgrade(service);
    let reconcile_first = Duration::from_secs(service.settings.reconcile_interval_s);
    let accrue_first = Duration::from_secs(service.settings.cost_accrue_interval_s);
    tokio::spawn({
        let weak = weak.clone();
        async move {
            tokio::time::sleep(reconcile_first).await;
            loop {
                let Some(svc) = weak.upgrade() else { break };
                run(&svc).await;
                let pause = Duration::from_secs(svc.settings.reconcile_interval_s);
                drop(svc);
                tokio::time::sleep(pause).await;
            }
        }
    });
    tokio::spawn(async move {
        tokio::time::sleep(accrue_first).await;
        loop {
            let Some(svc) = weak.upgrade() else { break };
            crate::cost::accrue(&svc).await;
            let pause = Duration::from_secs(svc.settings.cost_accrue_interval_s);
            drop(svc);
            tokio::time::sleep(pause).await;
        }
    });
}

/// What one run found, counted.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub(crate) struct Counts {
    pub(crate) targets: i32,
    pub(crate) resources: i32,
    pub(crate) machines: i32,
    pub(crate) orphans: i32,
    pub(crate) missing: i32,
    pub(crate) powered_off: i32,
    pub(crate) label_drift: i32,
    pub(crate) image_drift: i32,
    pub(crate) ready: i32,
    pub(crate) hibernated: i32,
    pub(crate) hibernate_due: i32,
}

/// One finding.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Finding {
    pub(crate) kind: &'static str,
    pub(crate) target_id: String,
    pub(crate) provider_id: Option<String>,
    pub(crate) machine_id: Option<String>,
    pub(crate) detail: serde_json::Value,
}

/// What the comparison says about one target (pure: table-tested).
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub(crate) struct Comparison {
    /// Resources without a live row (orphans once seen for longer than the grace).
    pub(crate) orphans: Vec<ProviderResource>,
    /// Rows `running`/`stopped` whose server is absent.
    pub(crate) missing: Vec<String>,
    /// Rows whose resource carries other tenancy labels.
    pub(crate) label_drift: Vec<(String, String)>,
}

/// The machine label value of a row (as PS §1 writes it).
fn label_of(machine_id: &str) -> String {
    ever_one_provisioner_api::labels::label_value(
        machine_id.split_once('_').map_or(machine_id, |(_, r)| r),
    )
}

/// Compares one target's managed resources with its rows (decision 14).
pub(crate) fn compare(resources: &[ProviderResource], rows: &[MachineRow]) -> Comparison {
    let mut out = Comparison::default();
    let live: Vec<&MachineRow> = rows
        .iter()
        .filter(|m| !matches!(m.state, MachineState::Deleted))
        .collect();
    let by_label: BTreeMap<String, &MachineRow> =
        live.iter().map(|m| (label_of(&m.machine_id), *m)).collect();
    let kept_volumes: BTreeSet<&str> = live
        .iter()
        .filter_map(|m| m.volume_provider_id.as_deref())
        .collect();
    let servers: BTreeSet<&str> = resources
        .iter()
        .filter(|r| matches!(r.kind.as_str(), "server" | "vm" | "pod"))
        .map(|r| r.provider_id.as_str())
        .collect();
    // Machines and their volumes only: images, firewalls and placement groups are shared.
    for r in resources
        .iter()
        .filter(|r| matches!(r.kind.as_str(), "server" | "vm" | "pod" | "volume" | "pvc"))
    {
        let label = r.labels.get(&key("machine"));
        let owner = label.and_then(|l| by_label.get(l));
        let kept = r.kind == "volume" && kept_volumes.contains(r.provider_id.as_str());
        match owner {
            Some(m) => {
                let tenant = r.labels.get(&key("tenant")).cloned();
                if tenant.is_some()
                    && tenant != Some(ever_one_provisioner_api::labels::label_value(&m.tenant_id))
                {
                    out.label_drift
                        .push((m.machine_id.clone(), r.provider_id.clone()));
                }
            }
            None if kept => {}
            None => out.orphans.push(r.clone()),
        }
    }
    for m in live {
        if matches!(m.state, MachineState::Running | MachineState::Stopped)
            && let Some(id) = &m.provider_server_id
            && !servers.contains(id.as_str())
        {
            out.missing.push(m.machine_id.clone());
        }
    }
    out
}

/// One reconciler run under an advisory lock (one replica at a time).
pub(crate) async fn run(svc: &Arc<Service>) {
    let Ok(mut lock_conn) = svc.pool.acquire().await else {
        return;
    };
    let locked: bool = sqlx::query_scalar(
        "SELECT pg_try_advisory_lock(hashtextextended('provisioner fleet.reconcile', 19))",
    )
    .fetch_one(&mut *lock_conn)
    .await
    .unwrap_or(false);
    if !locked {
        return;
    }
    // The lock is a session lock on `lock_conn`; the run uses connections of its own, so a
    // one-connection pool would wait forever: release it first in that case.
    let solo = svc.pool.options().get_max_connections() <= 1;
    if solo {
        let _ = sqlx::query(
            "SELECT pg_advisory_unlock(hashtextextended('provisioner fleet.reconcile', 19))",
        )
        .execute(&mut *lock_conn)
        .await;
        drop(lock_conn);
        run_locked(svc).await;
        return;
    }
    run_locked(svc).await;
    let _ = sqlx::query(
        "SELECT pg_advisory_unlock(hashtextextended('provisioner fleet.reconcile', 19))",
    )
    .execute(&mut *lock_conn)
    .await;
}

#[allow(
    clippy::too_many_lines,
    reason = "one run over every target, finding by finding"
)]
async fn run_locked(svc: &Arc<Service>) {
    let run_id = crate::mint("rcn");
    let now = OffsetDateTime::now_utc();
    let mut counts = Counts::default();
    let mut findings: Vec<Finding> = Vec::new();
    let mut errors: Vec<String> = Vec::new();
    let grace =
        time::Duration::seconds(i64::try_from(svc.settings.orphan_grace_s).unwrap_or(i64::MAX / 4));
    let callers: Vec<String> = svc.settings.callers.keys().cloned().collect();
    // Targets can share one provider account: a resource belongs to the target its label names; one
    // without a target label is reported once per run, with the first target that sees it.
    let mut unlabelled_seen: BTreeSet<String> = BTreeSet::new();
    for target in &svc.settings.platform_targets {
        let Ok(backend) = svc.backend_for(&target.target_id) else {
            continue;
        };
        counts.targets += 1;
        let selector = LabelSelector(BTreeMap::from([(key("env"), svc.settings.env.clone())]));
        let resources = match backend.find_by_labels(&selector).await {
            Ok(r) => r,
            Err(e) => {
                errors.push(format!("{}: {e}", target.target_id));
                continue;
            }
        };
        let ours = ever_one_provisioner_api::labels::label_value(&target.target_id);
        let resources: Vec<ProviderResource> = resources
            .into_iter()
            .filter(|r| match r.labels.get(&key("target")) {
                Some(t) => *t == ours,
                None => unlabelled_seen.insert(format!("{}/{}", r.kind, r.provider_id)),
            })
            .collect();
        let rows = {
            let Ok(mut conn) = svc.pool.acquire().await else {
                return;
            };
            match mstore::machines_on_target(&mut conn, &target.target_id, &callers).await {
                Ok(rows) => rows,
                Err(e) => {
                    errors.push(e.to_string());
                    continue;
                }
            }
        };
        counts.resources += i32::try_from(resources.len()).unwrap_or(i32::MAX);
        counts.machines += i32::try_from(rows.len()).unwrap_or(i32::MAX);
        let cmp = compare(&resources, &rows);
        for r in &cmp.orphans {
            // A resource may lag its row by a moment (a create in flight): an orphan is one that
            // stayed unowned for longer than the grace (decision 14).
            if !unowned_for(svc, &target.target_id, &r.provider_id, now, grace).await {
                continue;
            }
            counts.orphans += 1;
            tracing::error!(target = %target.target_id, resource = %r.provider_id, kind = %r.kind, "EverOrphanedMachine: a managed resource has no machine row (never deleted automatically)");
            findings.push(Finding {
                kind: "orphan",
                target_id: target.target_id.clone(),
                provider_id: Some(r.provider_id.clone()),
                machine_id: r.labels.get(&key("machine")).cloned(),
                detail: json!({ "kind": r.kind, "labels": r.labels }),
            });
        }
        for (machine, resource) in &cmp.label_drift {
            counts.label_drift += 1;
            tracing::error!(machine = %machine, resource = %resource, "EverMachineLabelDrift: never relabelled automatically");
            findings.push(Finding {
                kind: "label_drift",
                target_id: target.target_id.clone(),
                provider_id: Some(resource.clone()),
                machine_id: Some(machine.clone()),
                detail: json!({}),
            });
        }
        for machine in &cmp.missing {
            let Some(m) = rows.iter().find(|m| &m.machine_id == machine) else {
                continue;
            };
            if has_job(svc, &m.machine_id).await || !gone(&*backend, m).await {
                continue;
            }
            counts.missing += 1;
            findings.push(Finding {
                kind: "missing",
                target_id: target.target_id.clone(),
                provider_id: m.provider_server_id.clone(),
                machine_id: Some(m.machine_id.clone()),
                detail: json!({}),
            });
            failed(svc, m, "provider_missing").await;
        }
        // Powered off behind the provisioner's back: start once, then fail (PS §7.9).
        for m in rows.iter().filter(|m| m.state == MachineState::Running) {
            let Some(id) = &m.provider_server_id else {
                continue;
            };
            if cmp.missing.contains(&m.machine_id) || has_job(svc, &m.machine_id).await {
                continue;
            }
            let r = MachineRef {
                provider: crate::jobs::kind_of(&m.backend),
                provider_id: id.clone(),
                machine_id: m.machine_id.clone(),
            };
            let Ok(status) = backend.status(&r).await else {
                continue;
            };
            if status.state != ever_one_provisioner_api::MachineState::Off {
                if status.state == ever_one_provisioner_api::MachineState::Running {
                    clear_off(svc, &m.machine_id).await;
                }
                continue;
            }
            // The provider's answer is a moment old: a `:stop` may have been admitted since.
            if !still_now(svc, m, MachineState::Running).await {
                continue;
            }
            counts.powered_off += 1;
            findings.push(Finding {
                kind: "powered_off",
                target_id: target.target_id.clone(),
                provider_id: Some(id.clone()),
                machine_id: Some(m.machine_id.clone()),
                detail: json!({}),
            });
            if restarted_before(svc, &m.machine_id).await {
                failed(svc, m, "provider_off").await;
            } else {
                event(
                    svc,
                    m,
                    "machine.unhealthy",
                    json!({ "check": "provider_off" }),
                )
                .await;
                mark_restart(svc, &m.machine_id).await;
                let started = async {
                    let handle = backend
                        .start(
                            &r,
                            ever_one_provisioner_api::IdempotencyKey::or_digest(&format!(
                                "{}.reconcile-start.{run_id}",
                                m.machine_id
                            )),
                        )
                        .await?;
                    backend
                        .wait(&handle, svc.settings.driver.running_timeout())
                        .await
                }
                .await;
                if let Err(e) = started {
                    errors.push(format!("{}: {e}", m.machine_id));
                }
            }
        }
        // The ready watcher's fallback (decision 14).
        for m in rows.iter().filter(|m| {
            m.state == MachineState::Running && m.identity_issued && m.ready_at.is_none()
        }) {
            if crate::identity::check_ready(svc, &m.machine_id).await {
                counts.ready += 1;
            }
        }
        // Hibernate after 72 h stopped (decision 11).
        let limit = time::Duration::seconds(
            i64::try_from(svc.settings.hibernate_after_s).unwrap_or(i64::MAX / 4),
        );
        // Kubernetes pods hibernate with their namespace (PS §3.8), not on this timer.
        for m in rows
            .iter()
            .filter(|m| m.state == MachineState::Stopped && m.backend != "k8s")
        {
            let Some(since) = m.last_running_at else {
                continue;
            };
            if now - since < limit || has_job(svc, &m.machine_id).await {
                continue;
            }
            match hibernate_due(svc, m, since).await {
                Some(true) => counts.hibernated += 1,
                Some(false) => counts.hibernate_due += 1,
                None => {}
            }
        }
    }
    record(svc, &run_id, now, &counts, &findings, &errors).await;
}

/// Whether `provider_id` has been unowned for at least `grace` (its first sighting is recorded).
async fn unowned_for(
    svc: &Service,
    target: &str,
    provider_id: &str,
    now: OffsetDateTime,
    grace: time::Duration,
) -> bool {
    let Ok(mut conn) = svc.pool.acquire().await else {
        return false;
    };
    let first: Option<OffsetDateTime> = sqlx::query_scalar(
        "SELECT min(found_at) FROM p_provisioner.reconcile_findings
          WHERE target_id = $1 AND provider_id = $2 AND kind IN ('unowned', 'orphan')",
    )
    .bind(target)
    .bind(provider_id)
    .fetch_one(&mut *conn)
    .await
    .unwrap_or(None);
    if let Some(at) = first {
        return now - at >= grace;
    }
    let _ = sqlx::query(
        "INSERT INTO p_provisioner.reconcile_findings (run_id, kind, target_id, provider_id, detail)
         VALUES ('first-sighting', 'unowned', $1, $2, '{}')",
    )
    .bind(target)
    .bind(provider_id)
    .execute(&mut *conn)
    .await;
    grace <= time::Duration::ZERO
}

/// Whether the provider itself answers that the machine's server is gone (`Missing`, its 404).
/// The listing is read before the rows: a provision that ends in between has a server the listing
/// never saw, and only an answer for that server tells the two apart. No answer is not gone; the
/// next run asks again.
async fn gone(backend: &dyn ever_one_provisioner_api::Provisioner, m: &MachineRow) -> bool {
    // Without a server id there is nothing to ask, and the race cannot make such a row (the rows
    // are read after the provision set the id): the listing's answer stands. Today `compare` names
    // only rows with an id, so this keeps that answer if it ever names one without.
    let Some(id) = &m.provider_server_id else {
        return true;
    };
    let r = MachineRef {
        provider: crate::jobs::kind_of(&m.backend),
        provider_id: id.clone(),
        machine_id: m.machine_id.clone(),
    };
    matches!(
        backend.status(&r).await,
        Ok(s) if s.state == ever_one_provisioner_api::MachineState::Missing
    )
}

async fn has_job(svc: &Service, machine: &str) -> bool {
    let Ok(mut conn) = svc.pool.acquire().await else {
        return true;
    };
    mstore::running_job(&mut conn, machine)
        .await
        .ok()
        .flatten()
        .is_some()
}

/// Under the tenant's lock (as a lifecycle verb takes it): whether the machine is still `state`
/// with no job running.
async fn still(conn: &mut sqlx::PgConnection, m: &MachineRow, state: MachineState) -> bool {
    if !matches!(
        crate::store::lock_tenant(&mut *conn, &m.caller, &m.tenant_id).await,
        Ok(true)
    ) {
        return false;
    }
    let row = mstore::machine_any(&mut *conn, &m.machine_id).await;
    // The row as the run saw it: the same state and the same running periods (a start and a stop
    // in between would make an older export look current to the gate).
    matches!(row, Ok(Some(ref now)) if now.state == state
        && now.running_since == m.running_since
        && now.last_running_at == m.last_running_at)
        && matches!(
            mstore::running_job(&mut *conn, &m.machine_id).await,
            Ok(None)
        )
}

/// [`still`] in a transaction of its own (a read: rolled back).
async fn still_now(svc: &Service, m: &MachineRow, state: MachineState) -> bool {
    let Ok(mut conn) = svc.pool.acquire().await else {
        return false;
    };
    let Ok(mut tx) = sqlx::Connection::begin(&mut *conn).await else {
        return false;
    };
    still(&mut tx, m, state).await
}

async fn event(svc: &Service, m: &MachineRow, kind: &str, data: serde_json::Value) {
    if let Ok(mut conn) = svc.pool.acquire().await
        && let Err(error) = mstore::event(&mut conn, kind, m, None, data).await
    {
        tracing::error!(%error, kind, "provisioner: reconcile event");
    }
}

async fn failed(svc: &Service, m: &MachineRow, check: &str) {
    let Ok(mut conn) = svc.pool.acquire().await else {
        return;
    };
    let Ok(mut tx) = sqlx::Connection::begin(&mut *conn).await else {
        return;
    };
    // Only the machine as the run saw it: a verb admitted since wins.
    if !still(&mut tx, m, m.state).await {
        return;
    }
    let ok = mstore::set_state(&mut tx, &m.machine_id, MachineState::Failed)
        .await
        .is_ok()
        && mstore::event(
            &mut tx,
            "machine.unhealthy",
            m,
            None,
            json!({ "check": check }),
        )
        .await
        .is_ok()
        && mstore::event(
            &mut tx,
            "machine.failed",
            m,
            None,
            json!({ "step": "reconcile", "code": check }),
        )
        .await
        .is_ok();
    if ok {
        let _ = tx.commit().await;
    }
}

async fn restarted_before(svc: &Service, machine: &str) -> bool {
    let Ok(mut conn) = svc.pool.acquire().await else {
        return false;
    };
    sqlx::query_scalar::<_, bool>(
        "SELECT off_restarted_at IS NOT NULL FROM p_provisioner.machines WHERE machine_id = $1",
    )
    .bind(machine)
    .fetch_one(&mut *conn)
    .await
    .unwrap_or(false)
}

async fn mark_restart(svc: &Service, machine: &str) {
    if let Ok(mut conn) = svc.pool.acquire().await {
        let _ = sqlx::query(
            "UPDATE p_provisioner.machines SET off_restarted_at = now() WHERE machine_id = $1",
        )
        .bind(machine)
        .execute(&mut *conn)
        .await;
    }
}

async fn clear_off(svc: &Service, machine: &str) {
    if let Ok(mut conn) = svc.pool.acquire().await {
        let _ = sqlx::query("UPDATE p_provisioner.machines SET off_restarted_at = NULL WHERE machine_id = $1 AND off_restarted_at IS NOT NULL")
            .bind(machine)
            .execute(&mut *conn)
            .await;
    }
}

/// Decision 11: with a verified export the machine hibernates (`Some(true)`); without,
/// `machine.hibernate_due` once per stopped period (`Some(false)`); `None` when already sent.
async fn hibernate_due(svc: &Arc<Service>, m: &MachineRow, since: OffsetDateTime) -> Option<bool> {
    let needs_export = m.backend == "hetzner";
    let export = if needs_export {
        let query = ExportQuery {
            caller: m.caller.clone(),
            tenant_id: m.tenant_id.clone(),
            instance_id: m.instance_id.clone(),
            machine_id: m.machine_id.clone(),
            export_id: None,
            running_since: m.running_since,
        };
        match svc.gates.get().verified_export(&query).await {
            ExportVerdict::Verified(e) => Some(Some(e)),
            ExportVerdict::Refused(_) => None,
        }
    } else {
        Some(None)
    };
    let Some(export) = export else {
        let mut conn = svc.pool.acquire().await.ok()?;
        let fresh = sqlx::query(
            "UPDATE p_provisioner.machines SET hibernate_due_at = now()
              WHERE machine_id = $1 AND (hibernate_due_at IS NULL OR hibernate_due_at < $2) RETURNING machine_id",
        )
        .bind(&m.machine_id)
        .bind(since)
        .fetch_optional(&mut *conn)
        .await
        .ok()??;
        let _ = fresh.try_get::<String, _>("machine_id");
        mstore::event(
            &mut conn,
            "machine.hibernate_due",
            m,
            None,
            json!({ "stopped_since": since, "reason": "export_not_verified", "attention": "needs_look" }),
        )
        .await
        .ok()?;
        return Some(false);
    };
    let pjob = crate::mint("pjob");
    let row = mstore::JobRow {
        pjob_id: pjob.clone(),
        caller: m.caller.clone(),
        tenant_id: m.tenant_id.clone(),
        kind: "machine.hibernate".to_owned(),
        machine_id: Some(m.machine_id.clone()),
        state: "running".to_owned(),
        steps: json!([]),
        last_error: None,
    };
    {
        // As `:hibernate` is admitted: under the tenant's lock, still stopped, no job running.
        let mut conn = svc.pool.acquire().await.ok()?;
        let mut tx = sqlx::Connection::begin(&mut *conn).await.ok()?;
        if !still(&mut tx, m, MachineState::Stopped).await {
            return None;
        }
        mstore::insert_job(&mut tx, &row).await.ok()?;
        tx.commit().await.ok()?;
    }
    crate::jobs::spawn(
        svc,
        crate::jobs::Work::Hibernate {
            pjob,
            machine_id: m.machine_id.clone(),
            export,
            subject: Some("system:hibernate-after-72h".to_owned()),
        },
    );
    Some(true)
}

/// Writes the run that began at `started_at`, before it read any provider: what changed there since
/// may not be in its counts.
async fn record(
    svc: &Service,
    run_id: &str,
    started_at: OffsetDateTime,
    c: &Counts,
    findings: &[Finding],
    errors: &[String],
) {
    let Ok(mut conn) = svc.pool.acquire().await else {
        return;
    };
    let Ok(mut tx) = sqlx::Connection::begin(&mut *conn).await else {
        return;
    };
    let inserted = sqlx::query(
        "INSERT INTO p_provisioner.reconcile_runs (run_id, finished_at, targets, resources, machines, orphans,
             missing, powered_off, label_drift, image_drift, ready, hibernated, hibernate_due, errors, target_ids,
             started_at)
         VALUES ($1, now(), $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15)",
    )
    .bind(run_id)
    .bind(c.targets)
    .bind(c.resources)
    .bind(c.machines)
    .bind(c.orphans)
    .bind(c.missing)
    .bind(c.powered_off)
    .bind(c.label_drift)
    .bind(c.image_drift)
    .bind(c.ready)
    .bind(c.hibernated)
    .bind(c.hibernate_due)
    .bind(json!(errors))
    .bind(
        svc.settings
            .platform_targets
            .iter()
            .map(|t| t.target_id.clone())
            .collect::<Vec<_>>(),
    )
    .bind(started_at)
    .execute(&mut *tx)
    .await;
    if inserted.is_err() {
        return;
    }
    for f in findings {
        let _ = sqlx::query(
            "INSERT INTO p_provisioner.reconcile_findings (run_id, kind, target_id, provider_id, machine_id, detail)
             VALUES ($1, $2, $3, $4, $5, $6)",
        )
        .bind(run_id)
        .bind(f.kind)
        .bind(&f.target_id)
        .bind(&f.provider_id)
        .bind(&f.machine_id)
        .bind(&f.detail)
        .execute(&mut *tx)
        .await;
    }
    let _ = tx.commit().await;
    if c.orphans + c.missing + c.powered_off + c.label_drift > 0 {
        tracing::warn!(run_id, ?c, "provisioner: fleet.reconcile findings");
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use ever_one_platform_api::provisioner::MachineState;
    use ever_one_provisioner_api::ProviderResource;
    use ever_one_provisioner_api::labels::key;
    use time::macros::datetime;

    use super::{compare, label_of};
    use crate::mstore::MachineRow;
    #[allow(unused_imports, reason = "the row helper's timestamps")]
    use time as _;

    fn resource(id: &str, kind: &str, machine: &str, tenant: &str) -> ProviderResource {
        ProviderResource {
            provider_id: id.into(),
            kind: kind.into(),
            labels: BTreeMap::from([
                (key("machine"), label_of(machine)),
                (key("tenant"), tenant.into()),
            ]),
        }
    }

    fn row(
        id: &str,
        state: MachineState,
        server: Option<&str>,
        volume: Option<&str>,
    ) -> MachineRow {
        MachineRow {
            machine_id: id.into(),
            caller: "c".into(),
            tenant_id: "t1".into(),
            client_id: None,
            instance_id: format!("i-{id}"),
            labels: BTreeMap::new(),
            managed: true,
            mode: ever_one_platform_api::provisioner::Mode::Production,
            target_id: "tg".into(),
            backend: "hetzner".into(),
            isolation: ever_one_platform_api::provisioner::Isolation::Vm,
            size_class: "standard".into(),
            vcpu: 4,
            disk_gb: 80,
            image_channel: "stable".into(),
            image_version: None,
            provider_server_id: server.map(Into::into),
            location: None,
            size_name: None,
            ipv4: None,
            state,
            group_id: None,
            batch_id: None,
            identity_issued: false,
            est_cost_eur_hour: None,
            created_at: datetime!(2026-10-25 10:00 UTC),
            last_running_at: None,
            reached_running_at: None,
            running_since: None,
            tailnet_device_id: None,
            tailnet_ip: None,
            tailnet_tags: Vec::new(),
            identity_serial: None,
            identity_expires_at: None,
            identity_idem_key: None,
            ready_at: None,
            volume_provider_id: volume.map(Into::into),
            predecessor_machine_id: None,
        }
    }

    /// A1-4's classification: unowned resources, kept volumes owned by their row, missing servers,
    /// a tenant label that differs is drift.
    #[test]
    fn the_reconciler_classifies_every_resource() {
        let rows = vec![
            row("mch_a", MachineState::Running, Some("1"), None),
            row("mch_b", MachineState::Running, Some("2"), None),
            row("mch_c", MachineState::Hibernated, None, Some("v9")),
            row("mch_gone", MachineState::Deleted, None, None),
        ];
        let resources = vec![
            resource("1", "server", "mch_a", "t1"),
            resource("v1", "volume", "mch_a", "t1"),
            resource("v9", "volume", "mch_old", "t1"),
            resource("7", "server", "mch_stray", "t1"),
            resource("9", "server", "mch_gone", "t1"),
            resource("3", "server", "mch_b", "t-other"),
            resource("img-1", "image", "", "t1"),
        ];
        let cmp = compare(&resources, &rows);
        let orphans: Vec<&str> = cmp.orphans.iter().map(|r| r.provider_id.as_str()).collect();
        assert_eq!(
            orphans,
            vec!["7", "9"],
            "a stray and a deleted machine's server"
        );
        assert_eq!(cmp.missing, vec!["mch_b".to_owned()], "server 2 is absent");
        assert_eq!(cmp.label_drift, vec![("mch_b".to_owned(), "3".to_owned())]);
        // Without the hibernated row, its kept volume is unowned.
        let without = compare(&resources[..3], &rows[..1]);
        assert_eq!(without.orphans.len(), 1);
        assert_eq!(without.orphans[0].provider_id, "v9");
        assert_eq!(
            compare(&resources[..2], &rows[..1]).orphans,
            Vec::<ever_one_provisioner_api::ProviderResource>::new()
        );
    }
}
