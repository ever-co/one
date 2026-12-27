//! Migrations — per-plugin sets, applied under an advisory lock.
//!
//! Two problems this solves, both of which bite in production rather than in development:
//!
//! 1. **Concurrent migrators.** Kubernetes starts three replicas at once and all three try to
//!    migrate. Without coordination they race: two `CREATE TABLE`s, one crash loop, or worse, two
//!    halves of one migration interleaved. Every migration run therefore takes a Postgres
//!    **session-level advisory lock** first, so concurrent migrators serialise instead of racing —
//!    the second one waits, then finds the work already done.
//!
//! 2. **Migrations that change after they are applied.** An edited migration means the database
//!    and the source no longer agree, and nothing detects it until a fresh environment builds a
//!    different schema. Every applied migration's SQL is stored with a checksum; a changed
//!    checksum fails the run and names the file.
//!
//! Each plugin owns its own set and its own schema (`p_{id}`), so compiling a plugin out simply
//! means its set is not applied. A single shared set could not do this: the plugin's applied rows
//! would be "missing from the resolved set" and the boot would fail — which is exactly why the
//! contract carries migrations as per-plugin data.

use sqlx::{Acquire, PgPool, Row};

use ever_one_plugin_api::MigrationSet;

use crate::error::{DbError, DbResult};

/// The advisory-lock key. Arbitrary but fixed, and it must never change: replicas of different
/// versions (during a rolling deploy) serialise their migrations on this same key.
pub(crate) const MIGRATION_LOCK_KEY: i64 = 3_238_792_705;

/// Whether the checksum a database `recorded` for `version` of `schema` matches `sql`: its own
/// checksum, or an earlier text of a [`REWORDED`] migration whose current text is `sql`.
pub(crate) fn recorded_matches(schema: &str, version: i64, recorded: &str, sql: &str) -> bool {
    let current = checksum(sql);
    recorded == current
        || REWORDED
            .iter()
            .filter(|&&(s, _, _)| s == schema)
            .flat_map(|&(_, _, pins)| pins)
            .any(|&(v, earlier, now)| v == version && current == now && earlier.contains(&recorded))
}

/// The bookkeeping table. With per-plugin roles it is created once by `ever-one db-roles
/// bootstrap`, never by a migrator acting as a schema owner: Postgres checks `CREATE` on the
/// schema before it notices that the table exists.
pub(crate) const BOOKKEEPING: &str = "CREATE TABLE IF NOT EXISTS one_migrations (
             schema_name TEXT    NOT NULL,
             version     BIGINT  NOT NULL,
             name        TEXT    NOT NULL,
             checksum    TEXT    NOT NULL,
             applied_at  TIMESTAMPTZ NOT NULL DEFAULT now(),
             PRIMARY KEY (schema_name, version)
         )";

/// Applies one migration set, serialising against any concurrent migrator.
///
/// # Errors
/// - [`DbError::MigrationOutOfOrder`] if the set's versions are not strictly ascending.
/// - [`DbError::MigrationChanged`] if an already-applied migration's SQL has changed.
/// - [`DbError::Sql`] for anything the database rejects.
pub async fn apply(pool: &PgPool, set: &MigrationSet) -> DbResult<AppliedReport> {
    apply_as(pool, set, None).await
}

/// Applies one migration set as `owner`, the role that owns its schema (spec 010), or as the
/// connecting role when `owner` is `None` (exactly [`apply`]).
///
/// With an owner, a missing plugin schema is created `AUTHORIZATION owner`, and each migration
/// runs after `SET LOCAL ROLE owner`, so everything it creates belongs to that owner and a
/// migration that reaches outside its schema fails with `42501`. The bookkeeping row is written
/// after `RESET ROLE`, as the migrator. The connecting role must be able to `SET ROLE` to the
/// owner (the migrator is a member of every owner role `WITH SET TRUE`).
///
/// # Errors
/// As [`apply`]; and [`DbError::Roles`] when `owner` is not a plain role name.
pub async fn apply_as(
    pool: &PgPool,
    set: &MigrationSet,
    owner: Option<&str>,
) -> DbResult<AppliedReport> {
    if !set.is_well_ordered() {
        return Err(DbError::MigrationOutOfOrder {
            schema: set.schema.to_owned(),
        });
    }

    // One connection for the whole run: a session-level advisory lock lives on its connection,
    // so taking it on a pooled connection we then return would release it immediately.
    let mut conn = pool.acquire().await.map_err(DbError::sql)?;

    lock(&mut conn).await?;
    let outcome = apply_locked(&mut conn, set, owner).await;
    // Release even if the run failed: holding the lock after a failure would wedge every other
    // replica behind a migrator that has already given up.
    unlock(&mut conn).await;

    outcome
}

/// Takes the migration lock on this connection (waiting for any other migrator).
pub(crate) async fn lock(conn: &mut sqlx::PgConnection) -> DbResult<()> {
    sqlx::query("SELECT pg_advisory_lock($1)")
        .bind(MIGRATION_LOCK_KEY)
        .execute(&mut *conn)
        .await
        .map_err(DbError::sql)?;
    Ok(())
}

/// Releases the migration lock; a failure is ignored (the lock goes with the connection).
pub(crate) async fn unlock(conn: &mut sqlx::PgConnection) {
    let _ = sqlx::query("SELECT pg_advisory_unlock($1)")
        .bind(MIGRATION_LOCK_KEY)
        .execute(&mut *conn)
        .await;
}

/// The migrations of `sets` the database has not applied, or applied with different SQL, one
/// line each (`p_webhooks 20261022100000 webhooks: not applied`). Empty when the database is
/// current. With per-plugin roles the runtime checks this instead of migrating, and refuses to
/// start until `ever-one migrate` has run.
///
/// # Errors
/// [`DbError::Sql`] when `one_migrations` cannot be read.
pub async fn pending(pool: &PgPool, sets: &[MigrationSet]) -> DbResult<Vec<String>> {
    let rows = sqlx::query("SELECT schema_name, version, checksum FROM one_migrations")
        .fetch_all(pool)
        .await
        .map_err(|e| DbError::from_sqlx(&e))?;
    let mut recorded: std::collections::BTreeMap<(String, i64), String> =
        std::collections::BTreeMap::new();
    for row in rows {
        let schema: String = row.try_get("schema_name").map_err(DbError::sql)?;
        let version: i64 = row.try_get("version").map_err(DbError::sql)?;
        let checksum: String = row.try_get("checksum").map_err(DbError::sql)?;
        recorded.insert((schema, version), checksum);
    }
    let mut out = Vec::new();
    for set in sets {
        for migration in set.migrations {
            match recorded.get(&(set.schema.to_owned(), migration.version)) {
                None => out.push(format!(
                    "{} {} {}: not applied",
                    set.schema, migration.version, migration.name
                )),
                Some(c) if !recorded_matches(set.schema, migration.version, c, migration.sql) => {
                    out.push(format!(
                        "{} {} {}: changed since it was applied",
                        set.schema, migration.version, migration.name
                    ));
                }
                Some(_) => {}
            }
        }
    }
    Ok(out)
}

/// A plain role name, safe to put in DDL.
pub(crate) fn plain_role(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 63
        && name.starts_with(|c: char| c.is_ascii_lowercase())
        && name
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
}

/// What a run did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AppliedReport {
    /// The schema the set owns.
    pub schema: String,
    /// Versions applied by this run (empty when everything was already applied).
    pub applied: Vec<i64>,
    /// Versions that were already present.
    pub skipped: Vec<i64>,
}

#[allow(
    clippy::too_many_lines,
    reason = "one locked pass over a set: bookkeeping, schema, then each migration"
)]
pub(crate) async fn apply_locked(
    conn: &mut sqlx::PgConnection,
    set: &MigrationSet,
    owner: Option<&str>,
) -> DbResult<AppliedReport> {
    if let Some(owner) = owner
        && !plain_role(owner)
    {
        return Err(DbError::Roles(format!("invalid owner role `{owner}`")));
    }
    if owner.is_none() {
        sqlx::query(BOOKKEEPING)
            .execute(&mut *conn)
            .await
            .map_err(DbError::sql)?;
    }

    let rows =
        sqlx::query("SELECT version, name, checksum FROM one_migrations WHERE schema_name = $1")
            .bind(set.schema)
            .fetch_all(&mut *conn)
            .await
            .map_err(|e| match owner {
                Some(_) => DbError::Roles(format!(
                    "cannot read one_migrations ({}): run `ever-one db-roles bootstrap` first",
                    crate::error::describe(&e)
                )),
                None => DbError::sql(e),
            })?;

    let mut already: std::collections::BTreeMap<i64, (String, String)> =
        std::collections::BTreeMap::new();
    for row in rows {
        let version: i64 = row.try_get("version").map_err(DbError::sql)?;
        let name: String = row.try_get("name").map_err(DbError::sql)?;
        let checksum: String = row.try_get("checksum").map_err(DbError::sql)?;
        already.insert(version, (name, checksum));
    }

    let mut report = AppliedReport {
        schema: set.schema.to_owned(),
        applied: Vec::new(),
        skipped: Vec::new(),
    };

    // A plugin's schema is created for it, so its first migration cannot forget to; the name is
    // derived from the plugin id and checked again here because it is interpolated as an
    // identifier.
    if set.schema != "core" {
        let valid = set
            .schema
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_');
        if !valid || set.schema.is_empty() {
            return Err(DbError::Sql(format!(
                "invalid schema name `{}`",
                set.schema
            )));
        }
        let create = match owner {
            None => format!("CREATE SCHEMA IF NOT EXISTS {}", set.schema),
            Some(owner) => format!(
                "CREATE SCHEMA IF NOT EXISTS {} AUTHORIZATION {owner}",
                set.schema
            ),
        };
        sqlx::raw_sql(sqlx::AssertSqlSafe(create))
            .execute(&mut *conn)
            .await
            .map_err(|e| DbError::from_sqlx(&e))?;
    }

    for migration in set.migrations {
        let checksum = checksum(migration.sql);

        if let Some((recorded_name, recorded_checksum)) = already.get(&migration.version) {
            if !recorded_matches(
                set.schema,
                migration.version,
                recorded_checksum,
                migration.sql,
            ) {
                return Err(DbError::MigrationChanged {
                    schema: set.schema.to_owned(),
                    version: migration.version,
                    name: recorded_name.clone(),
                });
            }
            report.skipped.push(migration.version);
            continue;
        }

        // The migration and its bookkeeping row commit together. A migration that ran without
        // being recorded would re-run on the next boot and fail on the second CREATE.
        let mut tx = conn.begin().await.map_err(DbError::sql)?;
        if let Some(owner) = owner {
            sqlx::raw_sql(sqlx::AssertSqlSafe(format!("SET LOCAL ROLE {owner}")))
                .execute(&mut *tx)
                .await
                .map_err(|e| DbError::from_sqlx(&e))?;
        }
        sqlx::raw_sql(migration.sql)
            .execute(&mut *tx)
            .await
            .map_err(|e| match owner {
                Some(owner) => DbError::Sql(format!(
                    "{} {} as `{owner}`: {}",
                    set.schema,
                    migration.name,
                    crate::error::describe(&e)
                )),
                None => DbError::sql(e),
            })?;
        if owner.is_some() {
            sqlx::raw_sql("RESET ROLE")
                .execute(&mut *tx)
                .await
                .map_err(DbError::sql)?;
        }
        sqlx::query(
            "INSERT INTO one_migrations (schema_name, version, name, checksum)
             VALUES ($1, $2, $3, $4)",
        )
        .bind(set.schema)
        .bind(migration.version)
        .bind(migration.name)
        .bind(&checksum)
        .execute(&mut *tx)
        .await
        .map_err(DbError::sql)?;
        tx.commit().await.map_err(DbError::sql)?;

        report.applied.push(migration.version);
    }

    Ok(report)
}

/// A stable checksum of a migration's SQL.
///
/// FNV-1a rather than a cryptographic hash: this detects accidental edits, and an attacker who can
/// edit the binary's embedded SQL has already won. Keeping it dependency-free matters more here.
pub(crate) fn checksum(sql: &str) -> String {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in sql.as_bytes() {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x1000_0000_01b3);
    }
    format!("{hash:016x}")
}

/// One reworded migration: its version, the checksums databases recorded for its earlier texts,
/// and the checksum of its text in the source now.
type Pin = (i64, &'static [&'static str], &'static str);

/// Applied migrations whose comments were reworded after they were applied, by schema and by the
/// crate directory (under `crates/`) whose `migrations` hold them. Only comments changed, so a
/// database that applied an earlier text holds the same schema; each pin names every earlier text
/// and the current one, so any other edit is still refused.
// One line per migration: rustfmt would spread each pin over five.
#[rustfmt::skip]
const REWORDED: &[(&str, &str, &[Pin])] = &[
    ("core", "audit", &[
        (20_261_114_100_000, &["2ea818939b0c6e67"], "c955da58cebf95c6"),
        (20_261_117_100_000, &["cdad01bf3a8d55ce"], "b6d10737a8d1dff1"),
        (20_261_122_100_000, &["db10a002abbd49da"], "12f9fbc93bb94e03"),
    ]),
    ("core", "auth", &[
        (20_261_020_100_000, &["7cbc27d956e31c61"], "7d6b865f8123410d"),
        (20_261_114_130_000, &["c439b04b2350dc71"], "ad77a0086597c505"),
        (20_261_123_200_000, &["3066ea77e85744dc"], "50cf55189f61070c"),
    ]),
    ("core", "db", &[
        (20_261_022_000_200, &["dab35872e1490115"], "f1568fbf60490464"),
        (20_261_022_000_300, &["dcfcfcf46cb5cd54"], "b509828dc7f99c51"),
        (20_261_202_000_100, &["491658eb998b1071"], "e276e27290d5d9d5"),
    ]),
    ("core", "ledger", &[
        (20_261_022_200_200, &["bb7fbcc4fa2f49ac"], "7dbfbed56d7e0667"),
        (20_261_022_200_300, &["39ff3bdbaef5d0d8"], "47a005210986a2c7"),
        (20_261_022_200_400, &["4a37049c7e0b76ea"], "f131da2462b18339"),
        (20_261_022_200_500, &["7425c186c9991999"], "12cf3bc80cfe4a54"),
    ]),
    ("core", "programs", &[
        (20_261_115_120_000, &["2fb8d942cc1e8108"], "fb70879dc201fcf2"),
    ]),
    ("core", "tenancy", &[
        (20_261_020_100_100, &["8501c2185c7a4af8"], "8fbd94c37b5fee15"),
        (20_261_113_100_000, &["745e6961a36395f3"], "c7f2edaacbcdeef3"),
        (20_261_123_200_100, &["1327d9cef00040b1"], "200a698f66624ba1"),
    ]),
    ("p_account", "plugins/account", &[
        (20_261_122_200_000, &["4cf5f0d1fadc44dd"], "a631e89b505e0c27"),
        (20_261_123_100_000, &["2fe6b55bce048474"], "c4704606f0a411b6"),
    ]),
    ("p_accounts", "plugins/accounts", &[
        (20_261_113_210_000, &["4255bb5d14763a9b"], "2c86ad12e00e1a50"),
        (20_261_114_100_000, &["4ebeb2b297cd85e5"], "2e5b2be94cf13c50"),
        (20_261_114_200_000, &["16546fc74c69d646"], "58ad996ffe88de9e"),
        (20_261_114_210_000, &["51093ef7969da63d"], "4b52dc91b788ae4e"),
        (20_261_122_100_000, &["d3c386d763b3c73d"], "d5dc82859fe486a6"),
        (20_261_122_110_000, &["32746132886b0877"], "33da0a312a292604"),
    ]),
    ("p_billing", "plugins/billing", &[
        (20_261_028_100_000, &["74d21b5dd4ffb4e4"], "369fda90e9d94af0"),
        (20_261_028_100_100, &["5a9ac2cc566785d5"], "10a94741cfec469c"),
    ]),
    ("p_builds", "plugins/builds", &[
        (20_261_128_100_000, &["d9bbbda54387fc9e"], "1c0836a91872437a"),
        (20_261_128_110_000, &["be54112cba4576ba"], "6b5c791780f46277"),
        (20_261_128_120_000, &["fefc6d950716b7e6"], "9953aa41db50f64c"),
    ]),
    ("p_compute", "plugins/compute", &[
        (20_261_114_010_000, &["f3f0d9687cf8b505"], "a06d0bb495e6da50"),
        (20_261_114_020_000, &["f565b55cbd47c458"], "e2a51756dd325526"),
        (20_261_114_030_000, &["613ba1fa7ed6f9c7"], "dba9940428c0edf1"),
        (20_261_114_050_000, &["a4ad6a3086efc5bf"], "ce0c7d20dd13aafb"),
        (20_261_115_100_000, &["9ac771b9e1765979"], "aafd25c66883520f"),
        (20_261_115_200_000, &["8e2807d166eb56dc"], "59f4dff2b6f26f85"),
        (20_261_115_300_000, &["f7bc37d70c6a3fd3"], "7b3715409ec89cfe"),
    ]),
    ("p_console", "plugins/console", &[
        (20_261_025_900_000, &["26ff1350f9e22c09"], "72bb5ccf382d5ca6"),
        (20_261_026_300_000, &["1d2b326b0f7e4444"], "1b706d4d40160ed1"),
        (20_261_027_200_000, &["7e0801c535b1f274"], "cedb5a5df20c6da7"),
    ]),
    ("p_contact", "plugins/contact", &[
        (20_261_024_400_000, &["0d0cab878af1edb0"], "1353069a75730d53"),
    ]),
    ("p_databases", "plugins/databases", &[
        (20_261_116_200_000, &["1a46a6f771fa22eb"], "77d6347fe716470a"),
    ]),
    ("p_deploy_flow", "plugins/deploy-flow", &[
        (20_261_113_200_000, &["d8eb788222cb70dd"], "684969713f1eb955"),
        (20_261_114_100_000, &["b68b0b4b0a978299"], "4528d8c67b47e303"),
        (20_261_114_120_000, &["bbf9a7d01974bfe5"], "d1c7ea417232fe2d"),
    ]),
    ("p_deployments", "plugins/deployments", &[
        (20_261_114_120_000, &["97bcf2c2b40a37a5"], "5d21e22783ceeb22"),
    ]),
    ("p_discovery", "plugins/discovery", &[
        (20_261_113_140_000, &["85ba88a0b96fed97"], "ed9185d24d323b44"),
        (20_261_114_120_000, &["c495639cd5b2eb12"], "bfd1ee5abf7c9dd9"),
        (20_261_115_120_000, &["a03f722aad96ba25"], "de985a5e23c05ff7"),
        (20_261_121_120_000, &["c05b46d53f5e95ce"], "e370d9e8827685dc"),
        (20_261_128_120_000, &["f53c349c6ef8df54"], "01b7c5a38f4f945a"),
        (20_261_128_130_000, &["08106e59fcf89487"], "ee9990b58ef011be"),
        (20_261_128_130_100, &["cd4ea4aa45e05325"], "7595b6ecb383e4b2"),
    ]),
    ("p_domains", "plugins/domains", &[
        (20_261_021_120_000, &["f15493ae68ade243"], "07b980a032faeb80"),
        (20_261_114_170_000, &["970809f655223fe1"], "30e9b316e9159d35"),
        (20_261_115_090_000, &["fcd13117d786b916"], "88ad564c8f5868bc"),
        (20_261_115_120_000, &["a736863ed6b3fd8d"], "762c967c548fb1d1"),
        (20_261_115_150_000, &["20a4954078a2aa18"], "5f20e57b4832dde4"),
        (20_261_115_170_000, &["ec8f5c9a591672c8", "760c6669efacc47e"], "02e2808bcac29f3f"),
        (20_261_115_200_000, &["8b6d2602f07ef8c3"], "2a3d441b3e7688c7"),
        (20_261_116_090_000, &["4839ec413890569d"], "4b35f5fe8fc3a59d"),
        (20_261_117_090_000, &["600c0d6ebf826d6e"], "1e716eb6dccca49f"),
        (20_261_122_090_000, &["46b5a2791a3ff80e"], "c02ee6838cf87937"),
        (20_261_122_150_000, &["d9dc9b790b2c1ae8"], "8e287878693e2b43"),
        (20_261_123_090_000, &["d9af625f80865465"], "141ccbc92efc2424"),
        (20_261_123_180_000, &["640477188061b16e"], "5b510a15bb84a218"),
        (20_261_124_100_000, &["a41065aeaf2e870c"], "a1d8c9975c0bdbf4"),
        (20_261_124_120_000, &["508db1db9e6a9955"], "695740748fad8086"),
        (20_261_128_090_000, &["367aafb879a810b9"], "5ebe82b528f3224e"),
        (20_261_129_090_000, &["1adbc054356c190b"], "b598d5c90be32f0e"),
        (20_261_201_100_000, &["cf73e65c4c9039d9"], "6f2929a1a152bce3"),
    ]),
    ("p_flows", "plugins/flows", &[
        (20_261_113_190_000, &["40fe8b4504a77075"], "55012953c342e966"),
        (20_261_114_120_000, &["465527b81dc590fd"], "cddbf0decba20fe2"),
        (20_261_114_130_000, &["60e3cdedb1becb0e"], "bd40fb9f51704c86"),
        (20_261_114_140_000, &["39bcbfdf3c98f544"], "c0ac7225a36f3b77"),
        (20_261_115_120_000, &["42448119b4434a4c"], "611c17c5af477f74"),
        (20_261_115_130_000, &["2d66ae190eb67cba"], "20a695623f8ab2dc"),
        (20_261_115_140_000, &["324acb6de2bbe3d8"], "22229ed03c77c028"),
        (20_261_115_150_000, &["af0655d079da67ba"], "e4f89913032ce42a"),
        (20_261_115_160_000, &["d49600d6ddc3f632"], "395276c9a74537d1"),
        (20_261_121_120_000, &["1d9179ac86aefdbe"], "729063613a8d31fe"),
        (20_261_121_130_000, &["f27395c18afa4606"], "55f3dbdc968665d2"),
        (20_261_122_120_000, &["e2dbecee4e519e13"], "7785a6f0bb8c5299"),
        (20_261_122_180_000, &["19264909c0f9efe2"], "77def491812c2595"),
        (20_261_122_200_000, &["f4c4c304a3332eda"], "c0d9385d84e945ca"),
        (20_261_123_120_000, &["1c986c6eab176fcd"], "8061aa080360a3c3"),
        (20_261_123_130_000, &["037f583dd3bc875c"], "8117ba7eb19b7f06"),
        (20_261_123_140_000, &["6f2d4a86a3a063fb"], "4135fa227e542c8d"),
        (20_261_124_120_000, &["404e7509947646c6"], "5c661d2c2656fa60"),
        (20_261_124_130_000, &["59805c42173e53f6"], "c5c4956542e87980"),
        (20_261_125_120_000, &["d3b29130f2c7620a"], "458e9d075ace0686"),
        (20_261_125_130_000, &["d1cf912b23868588"], "c26ac0e26123947a"),
    ]),
    ("p_inference_gateway", "plugins/inference-gateway", &[
        (20_261_024_100_000, &["7ae962c5bba9708f"], "728d3837b075c9ee"),
        (20_261_025_200_000, &["4c270b1258bdd6cf"], "6f5b80ec409d6622"),
    ]),
    ("p_jobs", "plugins/jobs", &[
        (20_261_128_100_000, &["5a848a36c8bc9d42"], "df825d5c5c2175a4"),
        (20_261_129_120_000, &["351d6f75abf1bc03"], "0c25a9f855d35209"),
        (20_261_130_100_000, &["7fe8fe60f08807e1"], "f8943106121d7244"),
        (20_261_130_160_000, &["088d765bf65eb5e1"], "7c8813e96721bfec"),
        (20_261_201_100_000, &["0cd4ff23b52fb3b9"], "807cbe8004c706e6"),
        (20_261_201_200_000, &["02b6ab1b29a322cd"], "fd9548156c86ecb1"),
    ]),
    ("p_kubernetes", "plugins/kubernetes", &[
        (20_261_115_180_000, &["b143d09ca10b516f"], "f7627409c8746b1a"),
    ]),
    ("p_logs", "plugins/logs", &[
        (20_261_031_100_000, &["2677bbb3551e1ee7"], "fef06496c34e006e"),
        (20_261_123_130_000, &["18703fdba5806ad9"], "7b94998af795b421"),
        (20_261_124_070_000, &["07dd4ebdae0e10d5"], "52ef55c91fa37978"),
        (20_261_201_090_000, &["7771f2d9971d1f58"], "c203bcf61e173acd"),
    ]),
    ("p_notifications", "plugins/notifications", &[
        (20_261_123_300_000, &["9d8e8134c1c77406"], "ef6e9666bca4b454"),
        (20_261_124_300_000, &["0668ca293e7d7f7e"], "e928a47562a5527a"),
        (20_261_129_300_000, &["4a7c0f81261c895c"], "69e49f00fa0f5a2b"),
        (20_261_129_300_100, &["205f1e75b8d87fb0"], "fdc454a8fce9b791"),
        (20_261_129_300_200, &["7839a66ce39ac489"], "1d08c9c57e77cc27"),
        (20_261_130_300_000, &["2f8a7d4e0501e0da"], "392d7eafa5ec1e70"),
        (20_261_201_300_000, &["f40f66be6757ba3f"], "d964cff9c61675e9"),
    ]),
    ("p_observe", "plugins/observe", &[
        (20_261_124_100_000, &["671b79ae8b95386d"], "11960895e72fa085"),
        (20_261_128_120_000, &["ea9e81f323834234"], "4686c9ee723a41e0"),
        (20_261_128_130_000, &["0438d3ad9483a6c4"], "f1f1adeae96a1478"),
        (20_261_129_100_000, &["8d0459400571eb35"], "9d85b000a0271a93"),
        (20_261_129_120_000, &["397f9fee7bf80650"], "ffb2a01d0be36ae4"),
        (20_261_129_140_000, &["251c5ecc3c849c6b"], "88b8b2783d9b7a4d"),
        (20_261_201_130_000, &["b1072d6254abbf2c"], "967325d825a468ed"),
        (20_261_201_150_000, &["9413ce7022e4ab04"], "1d06659d8e253b27"),
        (20_261_201_170_000, &["f171e007d1cd3f25"], "615d90ff89d1b21e"),
    ]),
    ("p_previews", "plugins/previews", &[
        (20_261_116_150_000, &["8c4389fcacb53ad8"], "1c0c221e1150eacc"),
        (20_261_122_140_000, &["e6fcd512b59da3d5"], "7e4597f734b8e390"),
        (20_261_123_100_000, &["babe947a53dde1c7"], "8f54c972c71955b0"),
        (20_261_123_110_000, &["ec16dd878aca7513"], "a2351f3ec8bbe48f"),
    ]),
    ("p_projects", "plugins/projects", &[
        (20_261_020_150_000, &["71b6082063db04fb"], "66f402c7ff5de418"),
        (20_261_026_200_000, &["287da1d1f290412d"], "7f442e92d120069c"),
        (20_261_113_210_000, &["9e9a26a808acbf57"], "1c17bbffdd3bd95a"),
        (20_261_114_120_000, &["79a3e7d250cae0f2"], "357cb6d25d259349"),
        (20_261_114_150_000, &["d7c3c35621c1dad7"], "fcf60e08338a9514"),
    ]),
    ("p_provisioner", "plugins/provisioner", &[
        (20_261_024_100_000, &["2d117fe893e33487"], "7ba786fd3bc03666"),
        (20_261_025_100_000, &["ebf1ef10a0fa4afd"], "afe84cea45742b88"),
        (20_261_025_300_000, &["a322c55c94bf6eeb"], "70ab8154cee5f2fa"),
        (20_261_026_100_000, &["5bdec9363ebb7450"], "c3dd8edb66f16024"),
    ]),
    ("p_resources", "plugins/resources", &[
        (20_261_113_210_000, &["52d141bc505fb463"], "38d528a017fbd86a"),
        (20_261_114_120_000, &["c1c2500b4680e3ec"], "31ad767fa7a1ae95"),
        (20_261_114_150_000, &["25ab610a05c0a3d6"], "f6d8de800bf1040f"),
        (20_261_116_120_000, &["93ef5dada35135bf"], "4aa9f4b49a0f5a03"),
        (20_261_122_120_000, &["28028212f50f5e0d"], "1b128330bd7e49a1"),
    ]),
    ("p_secrets", "plugins/secrets", &[
        (20_261_122_190_000, &["bfdd6cf72b4f4e97"], "59602244f0c29009"),
        (20_261_122_210_000, &["1be01ab88211bc08"], "7a6759dc97dfe1c9"),
    ]),
    ("p_sources", "plugins/sources", &[
        (20_261_113_210_000, &["2e4671963d421ddf"], "546d4a9d6f4736d4"),
        (20_261_114_100_000, &["ac57ea004513bfff"], "70ac64fdcba6a0ae"),
        (20_261_114_110_000, &["4682160aba861678"], "fd27971562dc97cb"),
        (20_261_114_120_000, &["4bcb06c8fbd88712"], "06d85ac9f4c37d9d"),
        (20_261_114_130_000, &["0a6c1292e303a566"], "3bfc916aac465b4b"),
        (20_261_114_150_000, &["2049b65174c422f5"], "8de928603b5331e8"),
        (20_261_122_150_000, &["fa982ef329feecd0"], "7d891345b43911e1"),
    ]),
    ("p_sso_oidc", "plugins/sso-oidc", &[
        (20_261_029_200_000, &["4383e46fd81e8864"], "ec83c0bbc9c30f35"),
        (20_261_124_110_000, &["5b113e517c0d0d94"], "c28f39f54463079c"),
    ]),
    ("p_target_node", "plugins/target-node", &[
        (20_261_115_190_000, &["298cf45202b5170f"], "f49d68db467c04ee"),
        (20_261_130_000_000, &["374344549059c740"], "c7d4334d207af26c"),
        (20_261_201_000_000, &["f8fea6538fac3084"], "9d0f626705a10ec3"),
    ]),
    ("p_tasks", "plugins/tasks", &[
        (20_261_028_100_000, &["acf0c53bc45c0587"], "696ab2bb1b6c86e8"),
    ]),
    ("p_teams", "plugins/teams", &[
        (20_261_122_120_000, &["9905cdee50b93e36"], "6d3bbc288fe7b1c8"),
        (20_261_123_100_000, &["0b81f29d90effb40"], "12b0a0520ca7fe0c"),
    ]),
    ("p_vcs_gitlab", "plugins/vcs-gitlab", &[
        (20_261_025_200_000, &["db2fc497bbe7b5a0"], "32e4b4d2b232d7fb"),
    ]),
    ("p_volumes", "plugins/volumes", &[
        (20_261_122_100_000, &["ede8328fd362a0b3"], "7faed42fc15a7f45"),
        (20_261_201_100_000, &["def5e0d397757052"], "9f157df868435b13"),
    ]),
];

#[cfg(test)]
mod tests {
    use std::path::Path;

    use super::{REWORDED, checksum, recorded_matches};

    #[test]
    fn checksum_changes_when_the_sql_changes() {
        let original = checksum("CREATE TABLE a (id INT)");
        assert_eq!(
            original,
            checksum("CREATE TABLE a (id INT)"),
            "stable across calls"
        );
        assert_ne!(
            original,
            checksum("CREATE TABLE a (id BIGINT)"),
            "sensitive to edits"
        );
        // Whitespace counts: a reformatted migration is a changed migration, because the database
        // cannot tell the difference between a harmless reformat and a semantic edit.
        assert_ne!(original, checksum("CREATE TABLE a  (id INT)"));
    }

    /// The text of migration `version` in `crates/<dir>/migrations`.
    fn migration_text(dir: &str, version: i64) -> String {
        let migrations = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("..")
            .join(dir)
            .join("migrations");
        let prefix = format!("{version}_");
        let mut found: Vec<_> = std::fs::read_dir(&migrations)
            .expect("the migrations directory")
            .map(|entry| entry.expect("a directory entry").path())
            .filter(|path| {
                path.extension().is_some_and(|ext| ext == "sql")
                    && path
                        .file_name()
                        .and_then(|name| name.to_str())
                        .is_some_and(|name| name.starts_with(&prefix))
            })
            .collect();
        assert_eq!(found.len(), 1, "one migration {version} in {dir}");
        std::fs::read_to_string(found.remove(0)).expect("the migration's text")
    }

    #[test]
    fn every_reworded_migration_accepts_its_earlier_checksums_and_nothing_else() {
        let mut seen = std::collections::BTreeSet::new();
        for &(schema, dir, pins) in REWORDED {
            // Core migrations live in core crates, a plugin's in its own crate.
            assert_eq!(
                schema == "core",
                !dir.starts_with("plugins/"),
                "{schema} in {dir}"
            );
            assert!(schema == "core" || schema.starts_with("p_"), "{schema}");
            for &(version, earlier, now) in pins {
                assert!(
                    seen.insert((schema, version)),
                    "{schema} {version} pinned twice"
                );
                assert!(
                    !earlier.is_empty(),
                    "{schema} {version} names an earlier text"
                );
                assert!(!earlier.contains(&now), "{schema} {version} was reworded");

                let sql = migration_text(dir, version);
                assert_eq!(
                    checksum(&sql),
                    now,
                    "{schema} {version}: the pinned checksum is the source's text"
                );
                assert!(recorded_matches(schema, version, now, &sql));
                for &recorded in earlier {
                    assert!(recorded_matches(schema, version, recorded, &sql));
                    // Control: an earlier checksum is no pass for another version, another
                    // schema, or a text edited again.
                    assert!(!recorded_matches(schema, version + 1, recorded, &sql));
                    assert!(!recorded_matches("p_other", version, recorded, &sql));
                    assert!(!recorded_matches(
                        schema,
                        version,
                        recorded,
                        &format!("{sql}\n")
                    ));
                }
                assert!(!recorded_matches(schema, version, "0000000000000000", &sql));
            }
        }
    }

    #[test]
    fn the_domains_migration_accepts_both_texts_it_was_applied_with() {
        // Databases that applied the first text, and databases created from its first rewording,
        // both boot on the current text.
        let sql =
            include_str!("../../plugins/domains/migrations/20261115170000_installation_dns.sql");
        for recorded in [
            "ec8f5c9a591672c8",
            "760c6669efacc47e",
            checksum(sql).as_str(),
        ] {
            assert!(recorded_matches(
                "p_domains",
                20_261_115_170_000,
                recorded,
                sql
            ));
        }
    }
}
