//! Cost (PS §9.3; spec 018 decisions 15–17): accrual into `machine_cost_hours`, the cost report
//! (`GET /v1/cost-report`) and the signed `CostStatement` (`GET /v1/tenants/{t}/cost-statements`),
//! with `inference_usd` from the gateway's hourly rows through the `InferenceCostSources` slot.
//! Cost only, at cost: no price a buyer sees, no margin.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use base64::Engine as _;
use ever_one_platform_api::provisioner::{
    CostReportRow, CostStatement, MachineState, Mode, SizeClass,
};
use ever_one_provisioner_api::{Isolation, Placement};
use ring::signature::{ED25519, Ed25519KeyPair, KeyPair as _, UnparsedPublicKey};
use rust_decimal::Decimal;
use serde_json::{Value, json};
use sha2::{Digest as _, Sha256};
use sqlx::Row as _;
use time::{Date, Month, OffsetDateTime, Time, UtcOffset};

use crate::Service;
use crate::mstore::{self, MachineRow};

/// Hours in a month for monthly prices (PS §9.3, the providers' own 730).
fn per_hour_of_month(eur: Decimal) -> Decimal {
    eur / Decimal::new(730, 0)
}

/// EUR per hour of one machine, by state.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct Rates {
    pub(crate) running: Decimal,
    pub(crate) stopped: Decimal,
    pub(crate) volume: Decimal,
    pub(crate) ipv4: Decimal,
    pub(crate) basis: String,
}

fn size_class(name: &str) -> SizeClass {
    match name {
        "small" => SizeClass::Small,
        "heavy" => SizeClass::Heavy,
        "xheavy" => SizeClass::Xheavy,
        _ => SizeClass::Standard,
    }
}

/// The rates of `m` on its target's cost model (decision 15).
pub(crate) async fn rates(svc: &Service, m: &MachineRow) -> Rates {
    let Some(target) = svc.target(&m.target_id) else {
        return Rates {
            basis: "unknown".into(),
            ..Rates::default()
        };
    };
    let (vcpu, ram) = size_class(&m.size_class).shape();
    let disk = Decimal::from(m.disk_gb);
    let ipv4 = m.ipv4.is_some();
    match target.cost_model.kind.as_str() {
        "rate_card" => {
            let Some(card) = &target.cost_model.rate_card else {
                return Rates {
                    basis: "rate_card".into(),
                    ..Rates::default()
                };
            };
            let compute = Decimal::from(vcpu) * card.eur_per_vcpu_hour
                + Decimal::from(ram) * card.eur_per_gb_ram_hour;
            Rates {
                running: compute,
                stopped: compute,
                volume: disk * per_hour_of_month(card.eur_per_gb_disk_month),
                ipv4: if ipv4 {
                    per_hour_of_month(card.eur_per_ipv4_month)
                } else {
                    Decimal::ZERO
                },
                basis: "rate_card".into(),
            }
        }
        "provider_pricing" => {
            let quote = match svc.backend_for(&m.target_id) {
                Ok(backend) => backend
                    .price(
                        &crate::jobs::size_of(&m.size_class).default_size(),
                        &Placement {
                            target: m.target_id.clone(),
                            region: target.regions.first().cloned().unwrap_or_default(),
                            locations: m.location.iter().cloned().collect(),
                            spread_group: None,
                        },
                        Isolation::Vm,
                    )
                    .await
                    .ok(),
                Err(_) => None,
            };
            match quote {
                Some(q) => Rates {
                    running: q.eur_per_hour_running,
                    stopped: q.eur_per_hour_stopped,
                    volume: disk * per_hour_of_month(q.eur_per_gb_month_volume),
                    ipv4: if ipv4 {
                        per_hour_of_month(q.eur_per_month_ipv4)
                    } else {
                        Decimal::ZERO
                    },
                    basis: "provider_pricing".into(),
                },
                None => Rates {
                    basis: "provider_pricing".into(),
                    ..Rates::default()
                },
            }
        }
        _ => Rates {
            basis: "tenant_paid".into(),
            ..Rates::default()
        },
    }
}

/// `[from, to)` cut at hour boundaries: `(hour start, seconds)`.
pub(crate) fn split_hours(from: OffsetDateTime, to: OffsetDateTime) -> Vec<(OffsetDateTime, i64)> {
    let mut out = Vec::new();
    let mut at = from;
    while at < to {
        let hour = at
            .replace_minute(0)
            .and_then(|t| t.replace_second(0))
            .and_then(|t| t.replace_nanosecond(0))
            .unwrap_or(at);
        let next = (hour + time::Duration::hours(1)).min(to);
        let secs = (next - at).whole_seconds();
        if secs > 0 {
            out.push((hour, secs));
        }
        at = next;
    }
    out
}

/// One hour slice's cost lines: `(compute, volume, ipv4)` EUR.
pub(crate) fn slice_cost(
    rates: &Rates,
    state: MachineState,
    secs: i64,
) -> (Decimal, Decimal, Decimal) {
    let hours = Decimal::from(secs) / Decimal::new(3600, 0);
    match state {
        MachineState::Running | MachineState::Creating | MachineState::Quarantined => (
            rates.running * hours,
            rates.volume * hours,
            rates.ipv4 * hours,
        ),
        MachineState::Stopped => (
            rates.stopped * hours,
            rates.volume * hours,
            rates.ipv4 * hours,
        ),
        MachineState::Hibernated => (Decimal::ZERO, rates.volume * hours, Decimal::ZERO),
        MachineState::Deleted | MachineState::Failed => {
            (Decimal::ZERO, Decimal::ZERO, Decimal::ZERO)
        }
    }
}

/// Accrues every machine's time since its last accrual into its hour rows (decision 15). A deleted
/// or failed machine is closed out up to when it changed.
#[allow(
    clippy::too_many_lines,
    reason = "read, compare and set, then one upsert per hour"
)]
pub(crate) async fn accrue(svc: &Arc<Service>) {
    let machines = {
        let Ok(mut conn) = svc.pool.acquire().await else {
            return;
        };
        let targets: Vec<String> = svc
            .settings
            .platform_targets
            .iter()
            .map(|t| t.target_id.clone())
            .collect();
        match mstore::accruable(&mut conn, &targets).await {
            Ok(m) => m,
            Err(error) => {
                tracing::warn!(%error, "provisioner: cost accrual");
                return;
            }
        }
    };
    for (m, from, until) in machines {
        if until <= from {
            continue;
        }
        let rates = rates(svc, &m).await;
        let Ok(mut conn) = svc.pool.acquire().await else {
            return;
        };
        let Ok(mut tx) = sqlx::Connection::begin(&mut *conn).await else {
            return;
        };
        // Compare and set: an overlapping run (another replica) may have accrued this span, or the
        // machine changed state since it was read (the next run accrues it).
        let current: Option<(OffsetDateTime, String)> = sqlx::query_as(
            "SELECT coalesce(accrued_until, created_at), state FROM p_provisioner.machines
              WHERE machine_id = $1 FOR UPDATE",
        )
        .bind(&m.machine_id)
        .fetch_optional(&mut *tx)
        .await
        .ok()
        .flatten();
        if current != Some((from, mstore::state_str(m.state).to_owned())) {
            continue;
        }
        let mut failed = false;
        for (hour, secs) in split_hours(from, until) {
            let (compute, volume, ipv4) = slice_cost(&rates, m.state, secs);
            let column = match m.state {
                MachineState::Stopped => "stopped_s",
                MachineState::Hibernated => "hibernated_s",
                _ => "running_s",
            };
            let sql = format!(
                "INSERT INTO p_provisioner.machine_cost_hours AS h (hour_utc, machine_id, instance_id, caller,
                     tenant_id, client_id, group_id, labels, managed, mode, target_id, backend, location,
                     {column}, compute_eur, volume_eur, ipv4_eur, cost_basis)
                 VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15, $16, $17, $18)
                 ON CONFLICT (hour_utc, machine_id) DO UPDATE SET
                     {column} = h.{column} + EXCLUDED.{column},
                     compute_eur = h.compute_eur + EXCLUDED.compute_eur,
                     volume_eur = h.volume_eur + EXCLUDED.volume_eur,
                     ipv4_eur = h.ipv4_eur + EXCLUDED.ipv4_eur,
                     location = coalesce(EXCLUDED.location, h.location)"
            );
            if let Err(error) = sqlx::query(sqlx::AssertSqlSafe(sql))
                .bind(hour)
                .bind(&m.machine_id)
                .bind(&m.instance_id)
                .bind(&m.caller)
                .bind(&m.tenant_id)
                .bind(&m.client_id)
                .bind(&m.group_id)
                .bind(json!(m.labels))
                .bind(m.managed)
                .bind(m.mode.as_str())
                .bind(&m.target_id)
                .bind(&m.backend)
                .bind(&m.location)
                .bind(i32::try_from(secs).unwrap_or(i32::MAX))
                .bind(compute.round_dp(6))
                .bind(volume.round_dp(6))
                .bind(ipv4.round_dp(6))
                .bind(&rates.basis)
                .execute(&mut *tx)
                .await
            {
                tracing::warn!(%error, machine = %m.machine_id, "provisioner: cost accrual");
                failed = true;
                break;
            }
        }
        if failed {
            continue;
        }
        if sqlx::query("UPDATE p_provisioner.machines SET accrued_until = $2 WHERE machine_id = $1")
            .bind(&m.machine_id)
            .bind(until)
            .execute(&mut *tx)
            .await
            .is_ok()
        {
            let _ = tx.commit().await;
        }
    }
}

/// An instant from `YYYY-MM-DD` (midnight UTC) or RFC 3339.
pub(crate) fn instant(text: &str) -> Option<OffsetDateTime> {
    if let Ok(t) = OffsetDateTime::parse(text, &time::format_description::well_known::Rfc3339) {
        return Some(t);
    }
    let mut parts = text.split('-');
    let (y, m, d) = (parts.next()?, parts.next()?, parts.next()?);
    if parts.next().is_some() {
        return None;
    }
    let date = Date::from_calendar_date(
        y.parse().ok()?,
        Month::try_from(m.parse::<u8>().ok()?).ok()?,
        d.parse().ok()?,
    )
    .ok()?;
    Some(date.with_time(Time::MIDNIGHT).assume_offset(UtcOffset::UTC))
}

/// `YYYY-MM` → the month and the next.
pub(crate) fn month(period: &str) -> Option<(OffsetDateTime, OffsetDateTime)> {
    let (y, m) = period.split_once('-')?;
    if y.len() != 4 || m.len() != 2 {
        return None;
    }
    let start = instant(&format!("{y}-{m}-01"))?;
    let month = start.month();
    let next = if month == Month::December {
        Date::from_calendar_date(start.year() + 1, Month::January, 1).ok()?
    } else {
        Date::from_calendar_date(start.year(), month.next(), 1).ok()?
    };
    Some((
        start,
        next.with_time(Time::MIDNIGHT).assume_offset(UtcOffset::UTC),
    ))
}

/// One accrued hour row, as read.
#[derive(Debug, Clone)]
struct HourRow {
    hour: OffsetDateTime,
    machine_id: String,
    instance_id: String,
    tenant_id: String,
    client_id: Option<String>,
    group_id: Option<String>,
    labels: BTreeMap<String, Option<String>>,
    managed: bool,
    mode: String,
    target_id: String,
    backend: String,
    location: Option<String>,
    running_s: i64,
    stopped_s: i64,
    hibernated_s: i64,
    compute: Decimal,
    volume: Decimal,
    ipv4: Decimal,
    traffic: Decimal,
    basis: String,
}

async fn hours(
    svc: &Service,
    caller: &str,
    tenant: Option<&str>,
    from: OffsetDateTime,
    to: OffsetDateTime,
) -> sqlx::Result<Vec<HourRow>> {
    let mut conn = svc.pool.acquire().await?;
    let rows = sqlx::query(
        "SELECT hour_utc, machine_id, instance_id, tenant_id, client_id, group_id, labels, managed, mode,
                target_id, backend, location, running_s, stopped_s, hibernated_s, compute_eur, volume_eur,
                ipv4_eur, traffic_eur, cost_basis
           FROM p_provisioner.machine_cost_hours
          WHERE caller = $1 AND ($2::text IS NULL OR tenant_id = $2) AND hour_utc >= $3 AND hour_utc < $4
          ORDER BY hour_utc, machine_id",
    )
    .bind(caller)
    .bind(tenant)
    .bind(from)
    .bind(to)
    .fetch_all(&mut *conn)
    .await?;
    rows.iter()
        .map(|r| {
            let labels: Value = r.try_get("labels")?;
            Ok(HourRow {
                hour: r.try_get("hour_utc")?,
                machine_id: r.try_get("machine_id")?,
                instance_id: r.try_get("instance_id")?,
                tenant_id: r.try_get("tenant_id")?,
                client_id: r.try_get("client_id")?,
                group_id: r.try_get("group_id")?,
                labels: serde_json::from_value(labels).unwrap_or_default(),
                managed: r.try_get("managed")?,
                mode: r.try_get("mode")?,
                target_id: r.try_get("target_id")?,
                backend: r.try_get("backend")?,
                location: r.try_get("location")?,
                running_s: i64::from(r.try_get::<i32, _>("running_s")?),
                stopped_s: i64::from(r.try_get::<i32, _>("stopped_s")?),
                hibernated_s: i64::from(r.try_get::<i32, _>("hibernated_s")?),
                compute: r.try_get("compute_eur")?,
                volume: r.try_get("volume_eur")?,
                ipv4: r.try_get("ipv4_eur")?,
                traffic: r.try_get("traffic_eur")?,
                basis: r.try_get("cost_basis")?,
            })
        })
        .collect()
}

impl HourRow {
    /// An inference-only row of an instance no machine row names.
    fn bare(instance: &str) -> Self {
        Self {
            hour: OffsetDateTime::UNIX_EPOCH,
            machine_id: String::new(),
            instance_id: instance.to_owned(),
            tenant_id: String::new(),
            client_id: None,
            group_id: None,
            labels: BTreeMap::new(),
            managed: false,
            mode: "production".to_owned(),
            target_id: String::new(),
            backend: String::new(),
            location: None,
            running_s: 0,
            stopped_s: 0,
            hibernated_s: 0,
            compute: Decimal::ZERO,
            volume: Decimal::ZERO,
            ipv4: Decimal::ZERO,
            traffic: Decimal::ZERO,
            basis: "inference_only".to_owned(),
        }
    }
}

/// Each instance's latest machine, as an inference-only row (its attributes, no cost).
async fn latest_machines(
    svc: &Service,
    caller: &str,
    instances: &[String],
) -> sqlx::Result<BTreeMap<String, HourRow>> {
    let mut conn = svc.pool.acquire().await?;
    let rows = sqlx::query(
        "SELECT DISTINCT ON (instance_id) instance_id, client_id, group_id, labels, managed, mode,
                target_id, backend, location
           FROM p_provisioner.machines WHERE caller = $1 AND instance_id = ANY($2)
          ORDER BY instance_id, created_at DESC",
    )
    .bind(caller)
    .bind(instances)
    .fetch_all(&mut *conn)
    .await?;
    rows.iter()
        .map(|r| {
            let instance: String = r.try_get("instance_id")?;
            let labels: Value = r.try_get("labels")?;
            let mut row = HourRow::bare(&instance);
            row.client_id = r.try_get("client_id")?;
            row.group_id = r.try_get("group_id")?;
            row.labels = serde_json::from_value(labels).unwrap_or_default();
            row.managed = r.try_get("managed")?;
            row.mode = r.try_get("mode")?;
            row.target_id = r.try_get("target_id")?;
            row.backend = r.try_get("backend")?;
            row.location = r.try_get("location")?;
            Ok((instance, row))
        })
        .collect()
}

/// The report's grouping key of a row.
fn key_of(row: &HourRow, group_by: &str) -> String {
    match group_by {
        "tenant" => row.tenant_id.clone(),
        "client" => row.client_id.clone().unwrap_or_default(),
        "group" => row.group_id.clone().unwrap_or_default(),
        "target" => row.target_id.clone(),
        "backend" => row.backend.clone(),
        "mode" => row.mode.clone(),
        other => other.strip_prefix("label:").map_or_else(
            || row.instance_id.clone(),
            |k| row.labels.get(k).cloned().flatten().unwrap_or_default(),
        ),
    }
}

fn period_start(t: OffsetDateTime, period: &str) -> OffsetDateTime {
    let day = t
        .date()
        .with_time(Time::MIDNIGHT)
        .assume_offset(UtcOffset::UTC);
    match period {
        "hour" => t,
        "day" => day,
        _ => Date::from_calendar_date(t.year(), t.month(), 1).map_or(day, |d| {
            d.with_time(Time::MIDNIGHT).assume_offset(UtcOffset::UTC)
        }),
    }
}

fn period_end(start: OffsetDateTime, period: &str) -> OffsetDateTime {
    match period {
        "hour" => start + time::Duration::hours(1),
        "day" => start + time::Duration::days(1),
        _ => month(&format!(
            "{:04}-{:02}",
            start.year(),
            u8::from(start.month())
        ))
        .map_or(start, |(_, next)| next),
    }
}

/// The report's query.
#[derive(Debug, Clone)]
pub(crate) struct Query {
    pub(crate) tenant: Option<String>,
    pub(crate) from: OffsetDateTime,
    pub(crate) to: OffsetDateTime,
    pub(crate) period: String,
    pub(crate) group_by: String,
}

/// The cost report (decision 16): one row per group key per period.
///
/// # Errors
/// Database or inference source failures (the caller answers `503`).
#[allow(
    clippy::too_many_lines,
    reason = "the report's grouping and its pass-through sums, in order"
)]
pub(crate) async fn report(
    svc: &Service,
    caller: &str,
    q: &Query,
    fx: Decimal,
) -> Result<Vec<CostReportRow>, String> {
    let mut rows = hours(svc, caller, q.tenant.as_deref(), q.from, q.to)
        .await
        .map_err(|e| e.to_string())?;
    // Inference per (period, tenant, instance), from the gateway's hours.
    let mut inference: BTreeMap<(OffsetDateTime, String, String), Decimal> = BTreeMap::new();
    if let Some(source) = svc.inference_costs.get() {
        for h in source
            .usd_by_hour(caller, q.tenant.as_deref(), q.from, q.to)
            .await?
        {
            *inference
                .entry((
                    period_start(h.hour_utc, &q.period),
                    h.tenant_id,
                    h.instance_id,
                ))
                .or_default() += h.usd;
        }
    }
    // An instance with inference but no machine time in a period (its machine was deleted, or it
    // ran inference before accruing) still gets its row, attributed from its latest machine.
    let seen: BTreeSet<(OffsetDateTime, String, String)> = rows
        .iter()
        .map(|r| {
            (
                period_start(r.hour, &q.period),
                r.tenant_id.clone(),
                r.instance_id.clone(),
            )
        })
        .collect();
    let missing: Vec<(OffsetDateTime, String, String)> = inference
        .keys()
        .filter(|k| !seen.contains(*k))
        .cloned()
        .collect();
    if !missing.is_empty() {
        let instances: Vec<String> = missing
            .iter()
            .map(|(_, _, i)| i.clone())
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect();
        let latest = latest_machines(svc, caller, &instances)
            .await
            .map_err(|e| e.to_string())?;
        for (start, tenant, instance) in missing {
            let mut row = latest
                .get(&instance)
                .cloned()
                .unwrap_or_else(|| HourRow::bare(&instance));
            row.hour = start;
            row.tenant_id = tenant;
            rows.push(row);
        }
    }
    let mut grouped: BTreeMap<(OffsetDateTime, String), CostReportRow> = BTreeMap::new();
    let mut counted: BTreeSet<(OffsetDateTime, String, String)> = BTreeSet::new();
    for r in &rows {
        let start = period_start(r.hour, &q.period);
        let key = key_of(r, &q.group_by);
        let by_instance = q.group_by == "instance";
        let entry = grouped
            .entry((start, key.clone()))
            .or_insert_with(|| CostReportRow {
                period_start: start,
                period_end: period_end(start, &q.period),
                caller: caller.to_owned(),
                tenant_id: r.tenant_id.clone(),
                client_id: r.client_id.clone(),
                group_id: r.group_id.clone(),
                labels: if by_instance {
                    r.labels.clone()
                } else {
                    BTreeMap::new()
                },
                instance_id: by_instance.then(|| r.instance_id.clone()),
                machine_ids: Vec::new(),
                managed: r.managed,
                mode: match r.mode.as_str() {
                    "trial" => Some(Mode::Trial),
                    "eval" => Some(Mode::Eval),
                    _ => Some(Mode::Production),
                },
                target_id: (!r.target_id.is_empty()).then(|| r.target_id.clone()),
                backend: (!r.backend.is_empty()).then(|| r.backend.clone()),
                location: r.location.clone(),
                running_hours: Decimal::ZERO,
                stopped_hours: Decimal::ZERO,
                hibernated_hours: Decimal::ZERO,
                compute_eur: Decimal::ZERO,
                volume_eur: Decimal::ZERO,
                ipv4_eur: Decimal::ZERO,
                object_storage_eur: Decimal::ZERO,
                traffic_eur: Decimal::ZERO,
                machine_eur: Decimal::ZERO,
                fx_eur_usd: fx,
                machine_usd: Decimal::ZERO,
                inference_usd: Decimal::ZERO,
                total_usd: Decimal::ZERO,
                cost_basis: r.basis.clone(),
                basis_state: "estimated".to_owned(),
                adjustment_of: None,
            });
        // An inference-only row adds no machine, target or cost basis.
        if !r.machine_id.is_empty() {
            if !entry.machine_ids.contains(&r.machine_id) {
                entry.machine_ids.push(r.machine_id.clone());
            }
            if entry.target_id.as_deref() != Some(r.target_id.as_str()) {
                entry.target_id = Some("multi".to_owned());
            }
            if entry.cost_basis != r.basis {
                "mixed".clone_into(&mut entry.cost_basis);
            }
        }
        let h = |s: i64| Decimal::from(s) / Decimal::new(3600, 0);
        entry.running_hours += h(r.running_s);
        entry.stopped_hours += h(r.stopped_s);
        entry.hibernated_hours += h(r.hibernated_s);
        entry.compute_eur += r.compute;
        entry.volume_eur += r.volume;
        entry.ipv4_eur += r.ipv4;
        entry.traffic_eur += r.traffic;
        // Each instance's inference once per group and period.
        if counted.insert((start, key.clone(), r.instance_id.clone())) {
            entry.inference_usd += inference
                .get(&(start, r.tenant_id.clone(), r.instance_id.clone()))
                .copied()
                .unwrap_or_default();
        }
    }
    Ok(grouped
        .into_values()
        .map(|mut row| {
            row.running_hours = row.running_hours.round_dp(2);
            row.stopped_hours = row.stopped_hours.round_dp(2);
            row.hibernated_hours = row.hibernated_hours.round_dp(2);
            row.compute_eur = row.compute_eur.round_dp(4);
            row.volume_eur = row.volume_eur.round_dp(4);
            row.ipv4_eur = row.ipv4_eur.round_dp(4);
            row.traffic_eur = row.traffic_eur.round_dp(4);
            row.machine_eur = row.compute_eur
                + row.volume_eur
                + row.ipv4_eur
                + row.object_storage_eur
                + row.traffic_eur;
            row.machine_usd = (row.machine_eur * fx).round_dp(4);
            row.inference_usd = row.inference_usd.round_dp(6);
            row.total_usd = (row.machine_usd + row.inference_usd).round_dp(4);
            row
        })
        .collect())
}

/// The cost-statement key (decision 16).
pub(crate) struct StatementKey {
    pair: Ed25519KeyPair,
    pub(crate) public_b64: String,
    pub(crate) key_id: String,
    pub(crate) ephemeral: bool,
}

impl std::fmt::Debug for StatementKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StatementKey")
            .field("key_id", &self.key_id)
            .finish_non_exhaustive()
    }
}

impl StatementKey {
    /// From a base64 32-byte seed, or a fresh one.
    ///
    /// # Errors
    /// Not base64 of 32 bytes.
    pub(crate) fn new(seed: Option<&str>) -> Result<Self, String> {
        let (bytes, ephemeral) = if let Some(text) = seed {
            let raw = base64::engine::general_purpose::STANDARD
                .decode(text.trim())
                .map_err(|_| "the statement key is not base64".to_owned())?;
            let seed: [u8; 32] = raw
                .try_into()
                .map_err(|_| "the statement key is not 32 bytes".to_owned())?;
            (seed, false)
        } else {
            let mut seed = [0u8; 32];
            rand::RngCore::fill_bytes(&mut rand::rng(), &mut seed);
            (seed, true)
        };
        let pair = Ed25519KeyPair::from_seed_unchecked(&bytes)
            .map_err(|_| "the statement key is not an Ed25519 seed".to_owned())?;
        let public = pair.public_key().as_ref().to_vec();
        Ok(Self {
            pair,
            public_b64: base64::engine::general_purpose::STANDARD.encode(&public),
            key_id: hex::encode(Sha256::digest(&public))[..16].to_owned(),
            ephemeral,
        })
    }
}

impl StatementKey {
    /// The base64 Ed25519 signature of `message` (cost statements, wipe reports).
    pub(crate) fn sign_b64(&self, message: &[u8]) -> String {
        base64::engine::general_purpose::STANDARD.encode(self.pair.sign(message).as_ref())
    }
}

fn canonical(statement: &CostStatement) -> String {
    let mut value = serde_json::to_value(statement).unwrap_or_default();
    value["signature"] = Value::String(String::new());
    ever_one_instance_proto::canonical_json(&value)
}

/// Whether a statement's signature verifies under the public key it declares in its totals: its
/// integrity, not its origin. A caller pins the installation's `key_id` / `public_key` (spec 018
/// §5) before trusting a statement.
#[must_use]
pub fn verify(statement: &CostStatement) -> bool {
    let engine = base64::engine::general_purpose::STANDARD;
    let Some(public) = statement.totals["public_key"].as_str() else {
        return false;
    };
    let (Ok(public), Ok(signature)) = (engine.decode(public), engine.decode(&statement.signature))
    else {
        return false;
    };
    UnparsedPublicKey::new(&ED25519, public)
        .verify(canonical(statement).as_bytes(), &signature)
        .is_ok()
}

/// The tenant's signed statement for `period` (decision 16).
///
/// # Errors
/// As [`report`]; a bad period.
pub(crate) async fn statement(
    svc: &Service,
    caller: &str,
    tenant: &str,
    period: &str,
    fx: Decimal,
) -> Result<CostStatement, String> {
    let (from, to) = month(period).ok_or_else(|| "period is YYYY-MM".to_owned())?;
    let rows = report(
        svc,
        caller,
        &Query {
            tenant: Some(tenant.to_owned()),
            from,
            to,
            period: "month".into(),
            group_by: "instance".into(),
        },
        fx,
    )
    .await?;
    let by = |f: &dyn Fn(&CostReportRow) -> String| {
        let mut out: BTreeMap<String, Decimal> = BTreeMap::new();
        for r in &rows {
            *out.entry(f(r)).or_default() += r.total_usd;
        }
        out
    };
    let by_client = by(&|r| r.client_id.clone().unwrap_or_default());
    let by_group = by(&|r| r.group_id.clone().unwrap_or_default());
    let by_mode = by(&|r| r.mode.map_or_default(|m| m.as_str().to_owned()));
    let by_target = by(&|r| r.target_id.clone().unwrap_or_default());
    let sum = |f: &dyn Fn(&CostReportRow) -> Decimal| rows.iter().map(f).sum::<Decimal>();
    let machine_usd = sum(&|r| r.machine_usd);
    let inference_usd = sum(&|r| r.inference_usd);
    let fx_of = |eur: Decimal| (eur * fx).round_dp(4);
    let by_kind = json!({
        "machine": fx_of(sum(&|r| r.compute_eur)).to_string(),
        "storage": fx_of(sum(&|r| r.volume_eur + r.object_storage_eur)).to_string(),
        "egress": fx_of(sum(&|r| r.ipv4_eur + r.traffic_eur)).to_string(),
        "inference": inference_usd.to_string(),
    });
    let now = OffsetDateTime::now_utc();
    let status = if now >= to + time::Duration::days(2) {
        "closed"
    } else {
        "open"
    };
    let statement_id = format!(
        "cst_{}",
        &hex::encode(Sha256::digest(
            format!("{caller}\n{tenant}\n{period}").as_bytes()
        ))[..24]
    );
    let mut statement = CostStatement {
        statement_id,
        caller: caller.to_owned(),
        tenant_id: tenant.to_owned(),
        period: period.to_owned(),
        revision: 1,
        status: status.to_owned(),
        totals: json!({
            "machine_usd": machine_usd.to_string(),
            "inference_usd": inference_usd.to_string(),
            "total_usd": (machine_usd + inference_usd).to_string(),
            "by_kind": by_kind,
            "by_client": by_client.iter().map(|(k, v)| (k.clone(), json!(v.to_string()))).collect::<serde_json::Map<_, _>>(),
            "by_group": by_group.iter().map(|(k, v)| (k.clone(), json!(v.to_string()))).collect::<serde_json::Map<_, _>>(),
            "by_mode": by_mode.iter().map(|(k, v)| (k.clone(), json!(v.to_string()))).collect::<serde_json::Map<_, _>>(),
            "by_target": by_target.iter().map(|(k, v)| (k.clone(), json!(v.to_string()))).collect::<serde_json::Map<_, _>>(),
            "fx_eur_usd": fx.to_string(),
            "key_id": svc.statement_key.key_id,
            "public_key": svc.statement_key.public_b64,
        }),
        rows,
        adjustments: Vec::new(),
        signature: String::new(),
    };
    let canonical = canonical(&statement);
    statement.signature = base64::engine::general_purpose::STANDARD
        .encode(svc.statement_key.pair.sign(canonical.as_bytes()).as_ref());
    Ok(statement)
}

#[cfg(test)]
mod tests {
    use ever_one_platform_api::provisioner::MachineState;
    use rust_decimal::Decimal;
    use time::macros::datetime;

    use super::{Rates, instant, month, slice_cost, split_hours};

    #[test]
    fn time_is_cut_at_hour_boundaries() {
        let cut = split_hours(
            datetime!(2026-10-25 09:40 UTC),
            datetime!(2026-10-25 11:10 UTC),
        );
        assert_eq!(
            cut,
            vec![
                (datetime!(2026-10-25 09:00 UTC), 1200),
                (datetime!(2026-10-25 10:00 UTC), 3600),
                (datetime!(2026-10-25 11:00 UTC), 600),
            ]
        );
        assert_eq!(
            split_hours(
                datetime!(2026-10-25 09:40 UTC),
                datetime!(2026-10-25 09:40 UTC)
            ),
            Vec::<(time::OffsetDateTime, i64)>::new()
        );
    }

    /// A1-6: running and stopped bear compute; hibernated only the volume.
    #[test]
    fn cost_follows_the_state() {
        let r = Rates {
            running: Decimal::new(36, 3),
            stopped: Decimal::new(36, 3),
            volume: Decimal::new(4, 3),
            ipv4: Decimal::new(1, 3),
            basis: "rate_card".into(),
        };
        assert_eq!(
            slice_cost(&r, MachineState::Running, 1800),
            (Decimal::new(18, 3), Decimal::new(2, 3), Decimal::new(5, 4))
        );
        assert_eq!(
            slice_cost(&r, MachineState::Stopped, 3600).0,
            Decimal::new(36, 3)
        );
        assert_eq!(
            slice_cost(&r, MachineState::Hibernated, 3600),
            (Decimal::ZERO, Decimal::new(4, 3), Decimal::ZERO)
        );
        assert_eq!(slice_cost(&r, MachineState::Deleted, 3600).1, Decimal::ZERO);
    }

    #[test]
    fn instants_and_months_parse() {
        assert_eq!(instant("2026-10-01"), Some(datetime!(2026-10-01 0:00 UTC)));
        assert_eq!(
            instant("2026-10-01T05:00:00Z"),
            Some(datetime!(2026-10-01 5:00 UTC))
        );
        assert!(instant("2026/10/01").is_none());
        assert_eq!(
            month("2026-12").map(|(_, n)| n),
            Some(datetime!(2027-01-01 0:00 UTC))
        );
        assert!(month("2026-1").is_none());
    }
}
