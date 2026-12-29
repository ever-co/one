//! The id this installation of One writes gateways' documents as (S2 section 5 `owner`): `cp_`
//! and a random id, made the first time it is needed and kept in the plugin's own one-row table.
//! Not the operator's config, which can be set wrong, and not One's address: after a move of its
//! domain, every gateway would see a new control plane (decision 82). A restore of the database
//! keeps it; a new installation is a new owner.

use ever_one_core::OneError;
use sqlx::PgConnection;

/// How an owner's id starts.
pub const PREFIX: &str = "cp_";

/// This installation's id; made when it has none.
///
/// # Errors
/// The database's.
pub async fn of(conn: &mut PgConnection) -> Result<String, OneError> {
    let failed = |e: sqlx::Error| OneError::internal(format!("app-gateway: the owner's id: {e}"));
    let made = format!("{PREFIX}{}", ulid::Ulid::new().to_string().to_lowercase());
    sqlx::query(
        "INSERT INTO p_app_gateway.installation (owner) VALUES ($1) ON CONFLICT DO NOTHING",
    )
    .bind(&made)
    .execute(&mut *conn)
    .await
    .map_err(failed)?;
    sqlx::query_scalar("SELECT owner FROM p_app_gateway.installation")
        .fetch_one(&mut *conn)
        .await
        .map_err(failed)
}

#[cfg(test)]
mod tests {
    use sqlx::Connection as _;

    use crate::testing::{database, tables};

    /// Made at first need, then the same each time, in one row.
    #[tokio::test]
    async fn the_owner_is_made_once_and_kept() {
        let Some(mut conn) = database().await else {
            return;
        };
        let mut tx = conn.begin().await.unwrap();
        tables(&mut tx).await;
        sqlx::query("DELETE FROM p_app_gateway.installation")
            .execute(&mut *tx)
            .await
            .unwrap();
        let first = super::of(&mut tx).await.unwrap();
        assert!(first.starts_with(super::PREFIX), "{first}");
        assert_eq!(first.len(), super::PREFIX.len() + 26, "{first}");
        assert_eq!(super::of(&mut tx).await.unwrap(), first);
        let rows: i64 = sqlx::query_scalar("SELECT count(*) FROM p_app_gateway.installation")
            .fetch_one(&mut *tx)
            .await
            .unwrap();
        assert_eq!(rows, 1);
        tx.rollback().await.unwrap();
    }
}
