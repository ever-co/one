//! The node ports One allocates (spec 027 / H06 decision 16):
//! `p_target_node.node_ports`, one per layer-4 route of a workload's scope on a server.
//!
//! - A route that names its port gets that one, unless another route of the server holds it.
//!   Only TLS routes share a port, and only when each of them asked for it; the edge tells them
//!   apart by SNI name.
//! - A route that names none gets the lowest free port of the server's range
//!   ([`RANGE`]) for its transport, a port of its own.
//! - A route keeps its port across rollouts, and gives it back when it goes from the workload, or
//!   when its workload is destroyed ([`Scopes::forget`]).
//!
//! The allocation runs under a transaction-scoped lock of the server, so two rollouts on one
//! server never take the same port.

use std::collections::BTreeMap;

use ever_one_core::OneError;
use ever_one_deploy_api::workload::{Protocol, Workload};
use sqlx::Row;

use crate::scopes::Scopes;

/// The ports a server lends routes that name none.
pub const RANGE: std::ops::RangeInclusive<u16> = 10_000..=19_999;

/// What one layer-4 route of a workload asks for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Ask {
    /// The route's name.
    pub route: String,
    /// `tcp` or `udp`: its process port's.
    pub protocol: &'static str,
    /// The port it names.
    pub node_port: Option<u16>,
    /// It is TLS (`terminate` or `passthrough`).
    pub tls: bool,
}

/// What `workload`'s layer-4 routes ask for; a route whose port is unknown is left out (the
/// workload's own problems name it).
#[must_use]
pub fn asks(workload: &Workload) -> Vec<Ask> {
    workload
        .l4_routes
        .iter()
        .filter_map(|r| {
            let port = workload
                .processes
                .iter()
                .find(|p| p.name == r.process)?
                .ports
                .iter()
                .find(|p| p.name == r.port)?;
            Some(Ask {
                route: r.name.clone(),
                protocol: protocol(port.protocol),
                node_port: r.node_port,
                tls: !r.tls.is_none(),
            })
        })
        .collect()
}

const fn protocol(p: Protocol) -> &'static str {
    match p {
        Protocol::Tcp => "tcp",
        Protocol::Udp => "udp",
    }
}

/// Whether `route`'s allocation still fits what it asks.
fn fits(ask: &Ask, protocol: &str, port: u16, asked: bool, tls: bool) -> bool {
    ask.protocol == protocol
        && ask.tls == tls
        && match ask.node_port {
            Some(n) => asked && n == port,
            None => !asked,
        }
}

pub(crate) fn pg(e: sqlx::Error) -> OneError {
    OneError::from(ever_one_db::DbError::sql(e))
}

fn port_of(value: i32) -> u16 {
    u16::try_from(value).unwrap_or(0)
}

/// The node port `n` that `ask` names, when it may take it: free, or held only by TLS routes
/// that asked for it too, `ask` being TLS.
async fn asked_port(
    tx: &mut sqlx::PgConnection,
    target: &str,
    ask: &Ask,
    n: u16,
) -> Result<u16, OneError> {
    let others = sqlx::query(
        "SELECT asked, tls FROM p_target_node.node_ports
          WHERE target_id = $1 AND protocol = $2 AND node_port = $3",
    )
    .bind(target)
    .bind(ask.protocol)
    .bind(i32::from(n))
    .fetch_all(&mut *tx)
    .await
    .map_err(pg)?;
    let shared = others.iter().all(|row| {
        row.try_get::<bool, _>("asked").unwrap_or(false)
            && row.try_get::<bool, _>("tls").unwrap_or(false)
    });
    if others.is_empty() || (ask.tls && shared) {
        return Ok(n);
    }
    Err(OneError::Conflict(format!(
        "layer-4 route `{}`: {} node port {n} on this server is another route's (only TLS \
         routes asking for it share a port)",
        ask.route, ask.protocol
    )))
}

/// The lowest port of [`RANGE`] that no route holds for `ask`'s transport.
async fn free_port(tx: &mut sqlx::PgConnection, target: &str, ask: &Ask) -> Result<u16, OneError> {
    let free: Option<i32> = sqlx::query_scalar(
        "SELECT p FROM generate_series($3::int, $4::int) p
          WHERE NOT EXISTS (
                SELECT 1 FROM p_target_node.node_ports n
                 WHERE n.target_id = $1 AND n.protocol = $2 AND n.node_port = p)
          ORDER BY p LIMIT 1",
    )
    .bind(target)
    .bind(ask.protocol)
    .bind(i32::from(*RANGE.start()))
    .bind(i32::from(*RANGE.end()))
    .fetch_optional(&mut *tx)
    .await
    .map_err(pg)?;
    free.map(port_of).ok_or_else(|| {
        OneError::Conflict(format!(
            "layer-4 route `{}`: every {} node port of this server's range ({}-{}) is taken",
            ask.route,
            ask.protocol,
            RANGE.start(),
            RANGE.end()
        ))
    })
}

impl Scopes {
    /// Allocates the node ports of `scope`'s layer-4 routes on `target` (`asks`), keeping those
    /// already allocated and giving back those of routes gone: each route's port, by name.
    ///
    /// # Errors
    /// [`OneError::Conflict`] when a port asked for is another route's, or the range is full;
    /// the store's.
    pub async fn allocate(
        &self,
        target: &str,
        scope: &str,
        workspace: &str,
        asks: &[Ask],
    ) -> Result<BTreeMap<String, u16>, OneError> {
        let mut tx = self.pool.begin().await.map_err(pg)?;
        sqlx::query(
            "SELECT pg_advisory_xact_lock(hashtextextended('p_target_node.node_ports:' || $1, 0))",
        )
        .bind(target)
        .execute(&mut *tx)
        .await
        .map_err(pg)?;
        let held = sqlx::query(
            "SELECT route, protocol, node_port, asked, tls FROM p_target_node.node_ports
              WHERE target_id = $1 AND scope = $2",
        )
        .bind(target)
        .bind(scope)
        .fetch_all(&mut *tx)
        .await
        .map_err(pg)?;
        let mut ports = BTreeMap::new();
        for row in held {
            let route: String = row.try_get("route").map_err(pg)?;
            let protocol: String = row.try_get("protocol").map_err(pg)?;
            let port = port_of(row.try_get("node_port").map_err(pg)?);
            let asked: bool = row.try_get("asked").map_err(pg)?;
            let tls: bool = row.try_get("tls").map_err(pg)?;
            let keep = asks
                .iter()
                .find(|a| a.route == route)
                .is_some_and(|a| fits(a, &protocol, port, asked, tls));
            if keep {
                ports.insert(route, port);
            } else {
                sqlx::query(
                    "DELETE FROM p_target_node.node_ports
                      WHERE target_id = $1 AND scope = $2 AND route = $3",
                )
                .bind(target)
                .bind(scope)
                .bind(&route)
                .execute(&mut *tx)
                .await
                .map_err(pg)?;
            }
        }
        let missing: Vec<&Ask> = asks
            .iter()
            .filter(|a| !ports.contains_key(&a.route))
            .collect();
        for ask in missing {
            let port = if let Some(n) = ask.node_port {
                asked_port(&mut tx, target, ask, n).await?
            } else {
                free_port(&mut tx, target, ask).await?
            };
            sqlx::query(
                "INSERT INTO p_target_node.node_ports
                    (target_id, scope, route, workspace_id, protocol, node_port, asked, tls)
                 VALUES ($1, $2, $3, $4, $5, $6, $7, $8)",
            )
            .bind(target)
            .bind(scope)
            .bind(&ask.route)
            .bind(workspace)
            .bind(ask.protocol)
            .bind(i32::from(port))
            .bind(ask.node_port.is_some())
            .bind(ask.tls)
            .execute(&mut *tx)
            .await
            .map_err(pg)?;
            ports.insert(ask.route.clone(), port);
        }
        tx.commit().await.map_err(pg)?;
        Ok(ports)
    }

    /// The node ports `scope`'s routes hold on `target`, by route name.
    ///
    /// # Errors
    /// The store's.
    pub async fn ports(
        &self,
        target: &str,
        scope: &str,
    ) -> Result<BTreeMap<String, u16>, OneError> {
        let rows = sqlx::query(
            "SELECT route, node_port FROM p_target_node.node_ports
              WHERE target_id = $1 AND scope = $2",
        )
        .bind(target)
        .bind(scope)
        .fetch_all(&self.pool)
        .await
        .map_err(pg)?;
        rows.into_iter()
            .map(|row| {
                Ok((
                    row.try_get("route").map_err(pg)?,
                    port_of(row.try_get("node_port").map_err(pg)?),
                ))
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use ever_one_deploy_api::workload::Workload;
    use serde_json::json;

    use super::{Ask, asks, fits};

    fn workload() -> Workload {
        serde_json::from_value(json!({
            "processes": [{
                "name": "db",
                "image": { "registry": "ghcr.io", "repository": "acme/db", "digest": format!("sha256:{}", "a".repeat(64)) },
                "ports": [
                    { "name": "pg", "port": 5432, "expose": "public" },
                    { "name": "stats", "port": 8125, "protocol": "udp", "expose": "public" },
                ],
            }],
            "l4_routes": [
                { "name": "sql", "process": "db", "port": "pg", "node_port": 15432, "tls": "passthrough" },
                { "name": "stats", "process": "db", "port": "stats" },
                { "name": "gone", "process": "db", "port": "missing" },
            ],
        }))
        .unwrap()
    }

    /// Each route asks with its port's transport; a route whose port is unknown asks nothing.
    #[test]
    fn routes_ask_with_their_ports_transport() {
        assert_eq!(
            asks(&workload()),
            [
                Ask {
                    route: "sql".into(),
                    protocol: "tcp",
                    node_port: Some(15432),
                    tls: true,
                },
                Ask {
                    route: "stats".into(),
                    protocol: "udp",
                    node_port: None,
                    tls: false,
                },
            ]
        );
    }

    /// A route keeps its port while it asks the same: the port it named, or any one lent.
    #[test]
    fn an_allocation_is_kept_while_the_route_asks_the_same() {
        let all = asks(&workload());
        let (sql, stats) = (&all[0], &all[1]);
        assert!(fits(sql, "tcp", 15432, true, true));
        assert!(!fits(sql, "tcp", 15433, true, true), "another port named");
        assert!(!fits(sql, "tcp", 15432, true, false), "TLS changed");
        assert!(fits(stats, "udp", 10007, false, false));
        assert!(
            !fits(stats, "tcp", 10007, false, false),
            "the transport changed"
        );
        assert!(
            !fits(stats, "udp", 10007, true, false),
            "a named port is not kept unnamed"
        );
    }
}
