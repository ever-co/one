//! A secrets backend in memory and the plugin's tables, for the tests.

use std::collections::BTreeMap;
use std::sync::Mutex;

use async_trait::async_trait;
use ever_one_secrets_api::{SecretMeta, SecretTarget, SecretValue, SecretsBackend, SecretsError};

/// The backend's values by address, and how many times values were read.
#[derive(Default)]
pub(crate) struct Memory(
    Mutex<BTreeMap<String, String>>,
    std::sync::atomic::AtomicUsize,
);

impl Memory {
    pub(crate) fn names(&self) -> Vec<String> {
        self.0.lock().unwrap().keys().cloned().collect()
    }

    /// How many times values were read (`resolve`).
    pub(crate) fn reads(&self) -> usize {
        self.1.load(std::sync::atomic::Ordering::SeqCst)
    }
}

#[async_trait]
impl SecretsBackend for Memory {
    fn id(&self) -> &'static str {
        "ever"
    }
    fn readable(&self) -> bool {
        true
    }
    async fn list(
        &self,
        _target: &SecretTarget,
        _environment: Option<&str>,
    ) -> Result<Vec<SecretMeta>, SecretsError> {
        Ok(Vec::new())
    }
    async fn set(
        &self,
        target: &SecretTarget,
        environment: &str,
        name: &str,
        value: &SecretValue,
    ) -> Result<(), SecretsError> {
        let at = target.address(environment, name);
        self.0.lock().unwrap().insert(at, value.expose().to_owned());
        Ok(())
    }
    async fn delete(
        &self,
        target: &SecretTarget,
        environment: &str,
        name: &str,
    ) -> Result<bool, SecretsError> {
        let at = target.address(environment, name);
        Ok(self.0.lock().unwrap().remove(&at).is_some())
    }
    async fn resolve(
        &self,
        target: &SecretTarget,
        environment: &str,
        names: &[String],
    ) -> Result<BTreeMap<String, SecretValue>, SecretsError> {
        self.1.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let map = self.0.lock().unwrap();
        Ok(names
            .iter()
            .filter_map(|name| {
                let value = map.get(&target.address(environment, name))?;
                Some((name.clone(), SecretValue::new(value.clone())))
            })
            .collect())
    }
}

/// The plugin's tables, made in the caller's transaction when the database has none (each test
/// rolls its transaction back, the tables too).
pub(crate) async fn tables(conn: &mut sqlx::PgConnection) {
    let there: bool =
        sqlx::query_scalar("SELECT to_regclass('p_app_gateway.installation') IS NOT NULL")
            .fetch_one(&mut *conn)
            .await
            .unwrap();
    if !there {
        sqlx::raw_sql("CREATE SCHEMA IF NOT EXISTS p_app_gateway")
            .execute(&mut *conn)
            .await
            .unwrap();
        for m in crate::MIGRATIONS {
            sqlx::raw_sql(m.sql).execute(&mut *conn).await.unwrap();
        }
    }
}

/// A gateway of `workspace` on the target `target`, with no app; says its id.
pub(crate) async fn gateway_of(
    conn: &mut sqlx::PgConnection,
    workspace: ever_one_core::WorkspaceId,
    target: &str,
) -> String {
    let gateway = format!("gtw_{}", ulid::Ulid::new().to_string().to_lowercase());
    sqlx::query(
        "INSERT INTO p_app_gateway.gateways (id, workspace_id, target_id, form)
         VALUES ($1, $2, $3, 'server')",
    )
    .bind(&gateway)
    .bind(workspace.to_string())
    .bind(target)
    .execute(&mut *conn)
    .await
    .unwrap();
    gateway
}

/// A connection to the tests' database; none (and a line that says so) without `DATABASE_URL`.
#[expect(clippy::print_stderr, reason = "a skipped test says so")]
pub(crate) async fn database() -> Option<sqlx::PgConnection> {
    let Ok(url) = std::env::var("DATABASE_URL") else {
        eprintln!("DATABASE_URL not set; skipping");
        return None;
    };
    Some(
        <sqlx::PgConnection as sqlx::Connection>::connect(&url)
            .await
            .unwrap(),
    )
}
