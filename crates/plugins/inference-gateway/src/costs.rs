//! The gateway's side of `inference_usd` (spec 018 decision 17): the provisioner's cost report and
//! `CostStatement` read each instance's at-cost inference spend from the hourly rows here, through
//! the `InferenceCostSources` slot — never from this plugin's tables directly.

use async_trait::async_trait;
use ever_one_db::PgPool;
use ever_one_provisioner_api::{InferenceCosts, InferenceHour};
use rust_decimal::Decimal;
use time::OffsetDateTime;

/// Reads `usage_hourly`.
pub(crate) struct GatewayCosts {
    pub(crate) pool: PgPool,
}

#[async_trait]
impl InferenceCosts for GatewayCosts {
    async fn usd_by_hour(
        &self,
        caller: &str,
        tenant: Option<&str>,
        from: OffsetDateTime,
        to: OffsetDateTime,
    ) -> Result<Vec<InferenceHour>, String> {
        let rows: Vec<(OffsetDateTime, String, String, Decimal)> = sqlx::query_as(
            "SELECT hour_utc, tenant_id, instance_id, sum(cost_usd) FROM p_inference_gateway.usage_hourly
              WHERE caller = $1 AND ($2::text IS NULL OR tenant_id = $2) AND hour_utc >= $3 AND hour_utc < $4
              GROUP BY hour_utc, tenant_id, instance_id",
        )
        .bind(caller)
        .bind(tenant)
        .bind(from)
        .bind(to)
        .fetch_all(&self.pool)
        .await
        .map_err(|e| format!("inference usage: {e}"))?;
        Ok(rows
            .into_iter()
            .map(|(hour_utc, tenant_id, instance_id, usd)| InferenceHour {
                hour_utc,
                tenant_id,
                instance_id,
                usd: usd.round_dp(6),
            })
            .collect())
    }
}
