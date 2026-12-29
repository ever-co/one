//! Serialize budget decisions by the provider's account id, across workspaces.
//! Keep one hour of ten-second buckets. Count a partly overlapping bucket in
//! full so a burst across a slot boundary cannot exceed the provider budget.

use ever_one_edge_cloud_api::{EdgeUse, ProviderError as Error, UploadPlan};

use crate::{Controller, store::db};

impl Controller {
    pub(crate) async fn charge(
        &self,
        p: &UploadPlan,
        usage: EdgeUse<'_>,
        count: i32,
    ) -> Result<(), Error> {
        let (lane, limit) = match usage {
            EdgeUse::Read => ("other", 200),
            EdgeUse::Write(_) => ("deploy", 400),
        };
        let mut tx = self.services.pool.begin().await.map_err(db)?;
        sqlx::query(
            "INSERT INTO p_edge_cloud.blocked(provider,account_id)
            VALUES ($1,$2) ON CONFLICT DO NOTHING",
        )
        .bind(&p.provider)
        .bind(&p.account)
        .execute(&mut *tx)
        .await
        .map_err(db)?;
        let blocked: i64 = sqlx::query_scalar(
            "SELECT until_epoch FROM p_edge_cloud.blocked
            WHERE provider=$1 AND account_id=$2 FOR UPDATE",
        )
        .bind(&p.provider)
        .bind(&p.account)
        .fetch_one(&mut *tx)
        .await
        .map_err(db)?;
        let now: i64 =
            sqlx::query_scalar("SELECT floor(extract(epoch FROM clock_timestamp()))::bigint")
                .fetch_one(&mut *tx)
                .await
                .map_err(db)?;
        if now < blocked {
            return Err(Error::RateLimited(blocked));
        }
        let (used, first): (i64, Option<i64>) = sqlx::query_as(
            "SELECT COALESCE(SUM(calls),0),MIN(started) FROM p_edge_cloud.budget
             WHERE provider=$1 AND account_id=$2 AND lane=$3 AND started>$4",
        )
        .bind(&p.provider)
        .bind(&p.account)
        .bind(lane)
        .bind(now - 310)
        .fetch_one(&mut *tx)
        .await
        .map_err(db)?;
        if used + i64::from(count) > limit {
            return Err(Error::RateLimited(first.unwrap_or(now) + 310));
        }
        let start = now - now % 10;
        sqlx::query("INSERT INTO p_edge_cloud.budget AS b(provider,account_id,lane,slot,started,calls)
           VALUES ($1,$2,$3,$4,$5,$6) ON CONFLICT(provider,account_id,lane,slot)
           DO UPDATE SET started=excluded.started,
             calls=CASE WHEN b.started=excluded.started THEN b.calls+excluded.calls ELSE excluded.calls END")
            .bind(&p.provider).bind(&p.account).bind(lane).bind(start/10%360).bind(start)
            .bind(count).execute(&mut *tx).await.map_err(db)?;
        tx.commit().await.map_err(db)
    }

    pub(crate) async fn block_account(&self, p: &UploadPlan, until: i64) -> Result<(), Error> {
        sqlx::query(
            "INSERT INTO p_edge_cloud.blocked AS b(provider,account_id,until_epoch)
            VALUES ($1,$2,$3) ON CONFLICT(provider,account_id)
            DO UPDATE SET until_epoch=GREATEST(b.until_epoch,excluded.until_epoch)",
        )
        .bind(&p.provider)
        .bind(&p.account)
        .bind(until)
        .execute(&self.services.pool)
        .await
        .map_err(db)?;
        Ok(())
    }
}
