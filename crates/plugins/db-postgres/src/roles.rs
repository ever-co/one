//! Roles, rotation and temporary logins on PostgreSQL (spec 035 / H14 decisions 15, 16, 18, 20).
//!
//! A role `<role>` of logical database `<database>` is a group `<database>_<role>` (`NOLOGIN`,
//! holding the grants) and two logins, `<group>_a` and `<group>_b`, members of it with
//! `SET role = '<group>'`, so what a login creates belongs to the group. Slot `a` logs in with its
//! password; slot `b` exists from the start, `NOLOGIN` and without a password, until a
//! rotation gives it one.
//!
//! What each kind may do in its logical database (decision 15):
//! - `owner`: create in the database and in `public`, and everything on rows and sequences, its
//!   own and the others' (it owns what it creates);
//! - `app`, `worker`: read and write rows (tables and sequences), now and in what is created later;
//! - `ro`: read rows, now and later;
//! - `custom`: the grants the spec lists, each checked against [`grant`]'s narrow form.
//!
//! "Later" is `ALTER DEFAULT PRIVILEGES` for the objects the platform's superuser and every
//! `owner` group of the database create. Every statement may run again: a role that exists is
//! altered, not created twice. Passwords reach the session only through `\getenv` from the op's
//! environment, never in a statement.

use std::collections::BTreeMap;

use ever_one_database_engine_api::{
    DbCtx, DbSpec, EngineOp, OpRole, Problem, RoleDiff, RoleKind, RoleNames, RoleSpec, RotateStep,
    Slot, TempLogin,
};
use ever_one_deploy_api::workload::SecretRef;

use crate::engine::{ADMIN, ident, literal};

/// What a kind may do on tables and sequences in `public`, now and on objects made later. `None`
/// for `custom` (its own grants).
const fn rows(kind: RoleKind) -> Option<(&'static str, &'static str)> {
    match kind {
        RoleKind::Owner => Some(("ALL", "ALL")),
        RoleKind::App | RoleKind::Worker => {
            Some(("SELECT, INSERT, UPDATE, DELETE", "USAGE, SELECT, UPDATE"))
        }
        RoleKind::Ro => Some(("SELECT", "SELECT")),
        RoleKind::Custom => None,
    }
}

/// The privileges a `custom` grant may name.
const PRIVILEGES: [&str; 8] = [
    "SELECT",
    "INSERT",
    "UPDATE",
    "DELETE",
    "TRUNCATE",
    "REFERENCES",
    "TRIGGER",
    "USAGE",
];

fn identifier(text: &str) -> bool {
    let mut chars = text.chars();
    chars
        .next()
        .is_some_and(|c| c.is_ascii_lowercase() || c == '_')
        && chars.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_')
        && text.len() <= 63
}

/// A `custom` role's grant in the narrow form the driver writes out: `<privileges> ON <object>`,
/// the privileges from [`PRIVILEGES`] (comma-separated), the object `[TABLE|SEQUENCE] name`,
/// `schema.name`, `SCHEMA name` or `ALL TABLES IN SCHEMA name`, every name a plain lower-case
/// identifier. Answers the statement's `GRANT … TO` part without the grantee; `None` for anything
/// else, which is refused (a grant is spec text: never passed on as SQL).
#[must_use]
pub fn grant(text: &str) -> Option<String> {
    let (privileges, object) = text.trim().split_once(" ON ")?;
    let privileges: Vec<String> = privileges
        .split(',')
        .map(|p| p.trim().to_ascii_uppercase())
        .collect();
    if privileges.is_empty() || privileges.iter().any(|p| !PRIVILEGES.contains(&p.as_str())) {
        return None;
    }
    let words: Vec<&str> = object.split_whitespace().collect();
    let target = match words.as_slice() {
        [name] | ["TABLE", name] => qualified(name)?,
        ["SEQUENCE", name] => format!("SEQUENCE {}", qualified(name)?),
        ["SCHEMA", name] if identifier(name) => format!("SCHEMA {}", ident(name)),
        ["ALL", "TABLES", "IN", "SCHEMA", name] if identifier(name) => {
            format!("ALL TABLES IN SCHEMA {}", ident(name))
        }
        _ => return None,
    };
    Some(format!("{} ON {target}", privileges.join(", ")))
}

fn qualified(name: &str) -> Option<String> {
    match name.split_once('.') {
        Some((schema, table)) if identifier(schema) && identifier(table) => {
            Some(format!("{}.{}", ident(schema), ident(table)))
        }
        None if identifier(name) => Some(ident(name)),
        _ => None,
    }
}

/// `CREATE ROLE <role> NOLOGIN [IN ROLE <group>]` once: `\gexec` runs it only when the role is
/// missing, and both names reach it as `format`'s `%I` arguments.
fn create_once(role: &str, in_role: Option<&str>) -> String {
    let (clause, arg) = in_role.map_or((String::new(), String::new()), |group| {
        (" IN ROLE %I".to_owned(), format!(", {}", literal(group)))
    });
    format!(
        "SELECT format('CREATE ROLE %I NOLOGIN{clause}', {}{arg}) WHERE NOT EXISTS (SELECT FROM pg_roles WHERE rolname = {})\\gexec",
        literal(role),
        literal(role)
    )
}

fn timeout(login: &str, role: &RoleSpec) -> String {
    match role.statement_timeout_ms() {
        Some(ms) => format!("ALTER ROLE {} SET statement_timeout = {ms}", ident(login)),
        None => format!("ALTER ROLE {} RESET statement_timeout", ident(login)),
    }
}

fn sql(
    statements: Vec<String>,
    database: Option<String>,
    env: BTreeMap<String, SecretRef>,
) -> EngineOp {
    EngineOp::Sql {
        statements,
        as_role: OpRole::Admin,
        database,
        env_refs: env,
    }
}

fn database_of(role: &RoleSpec) -> String {
    role.database.clone().unwrap_or_default()
}

/// The `owner` groups of `database` among `spec`'s roles, and the platform's superuser: whose
/// new objects the other roles' default privileges cover.
fn creators(spec: &DbSpec, resource: &str, database: &str) -> Vec<String> {
    let mut out = vec![ADMIN.to_owned()];
    out.extend(
        spec.roles_in_force(resource)
            .into_iter()
            .filter(|r| r.kind == RoleKind::Owner && database_of(r) == database)
            .map(|r| RoleNames::of(database, &r.name).group),
    );
    out
}

/// The statements, run in `role`'s logical database, that give it its kind's privileges.
fn privileges(spec: &DbSpec, resource: &str, role: &RoleSpec) -> Result<Vec<String>, Vec<Problem>> {
    let database = database_of(role);
    let group = ident(&RoleNames::of(&database, &role.name).group);
    let mut out = vec![format!("GRANT USAGE ON SCHEMA public TO {group}")];
    match role.kind {
        RoleKind::Custom => {
            for (i, text) in role.grants.iter().enumerate() {
                let Some(granted) = grant(text) else {
                    return Err(vec![Problem::new(
                        format!("/roles/{}/grants/{i}", role.name),
                        format!(
                            "`{text}` is not a grant this driver writes: `<privileges> ON [TABLE|SEQUENCE] <name>`, `ON SCHEMA <name>` or `ON ALL TABLES IN SCHEMA <name>`, privileges from {}",
                            PRIVILEGES.join(", ")
                        ),
                    )]);
                };
                out.push(format!("GRANT {granted} TO {group}"));
            }
        }
        kind => {
            if kind == RoleKind::Owner {
                out.push(format!("GRANT CREATE ON SCHEMA public TO {group}"));
                out.push(format!(
                    "GRANT CREATE ON DATABASE {} TO {group}",
                    ident(&database)
                ));
            }
            if let Some((tables, sequences)) = rows(kind) {
                out.push(format!(
                    "GRANT {tables} ON ALL TABLES IN SCHEMA public TO {group}"
                ));
                out.push(format!(
                    "GRANT {sequences} ON ALL SEQUENCES IN SCHEMA public TO {group}"
                ));
                for creator in creators(spec, resource, &database) {
                    out.push(format!(
                        "ALTER DEFAULT PRIVILEGES FOR ROLE {} IN SCHEMA public GRANT {tables} ON TABLES TO {group}",
                        ident(&creator)
                    ));
                    out.push(format!(
                        "ALTER DEFAULT PRIVILEGES FOR ROLE {} IN SCHEMA public GRANT {sequences} ON SEQUENCES TO {group}",
                        ident(&creator)
                    ));
                }
            }
        }
    }
    Ok(out)
}

/// The ops that apply `diff` (decisions 15–16): see the module documentation.
///
/// # Errors
/// A role without a password reference, a `custom` grant outside [`grant`]'s form, a change of a
/// role's kind or logical database (a new role does that: its privileges are another set).
pub fn role_ops(spec: &DbSpec, cx: &DbCtx, diff: &RoleDiff) -> Result<Vec<EngineOp>, Vec<Problem>> {
    let mut cluster = Vec::new();
    let mut env = BTreeMap::new();
    let mut per_database: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for (n, role) in diff.add.iter().enumerate() {
        let database = database_of(role);
        let names = RoleNames::of(&database, &role.name);
        let passwords = cx.credentials.role(role).ok_or_else(|| {
            vec![Problem::new(
                "/roles",
                format!("no password reference for `{}`", role.name),
            )]
        })?;
        let var = format!("PW_{n}");
        env.insert(var.clone(), passwords.a.clone());
        let limit = role.conn_limit();
        cluster.push(create_once(&names.group, None));
        for login in [&names.login_a, &names.login_b] {
            cluster.push(create_once(login, Some(&names.group)));
            cluster.push(format!(
                "ALTER ROLE {} SET role = {}",
                ident(login),
                literal(&names.group)
            ));
            cluster.push(timeout(login, role));
        }
        cluster.push(format!("\\getenv pw_{n} {var}"));
        cluster.push(format!(
            "ALTER ROLE {} WITH LOGIN PASSWORD :'pw_{n}' CONNECTION LIMIT {limit}",
            ident(&names.login_a)
        ));
        // Slot `b` waits, unable to log in and without a password, for a rotation.
        cluster.push(format!(
            "ALTER ROLE {} WITH NOLOGIN PASSWORD NULL CONNECTION LIMIT {limit}",
            ident(&names.login_b)
        ));
        cluster.push(format!(
            "GRANT CONNECT, TEMPORARY ON DATABASE {} TO {}",
            ident(&database),
            ident(&names.group)
        ));
        per_database
            .entry(database)
            .or_default()
            .extend(privileges(spec, &cx.resource, role)?);
    }
    for (before, after) in &diff.change {
        if before.kind != after.kind || database_of(before) != database_of(after) {
            return Err(vec![Problem::new(
                "/roles",
                format!(
                    "`{}` keeps its kind and logical database; add a role for other privileges",
                    after.name
                ),
            )]);
        }
        let database = database_of(after);
        let names = RoleNames::of(&database, &after.name);
        for login in [&names.login_a, &names.login_b] {
            cluster.push(format!(
                "ALTER ROLE {} CONNECTION LIMIT {}",
                ident(login),
                after.conn_limit()
            ));
            cluster.push(timeout(login, after));
        }
        if after.kind == RoleKind::Custom && before.grants != after.grants {
            // Each grant the role held is taken back as it was given (any schema, any object),
            // then the new set is given: what the spec no longer lists is gone (revoking only
            // `public`'s tables would leave a removed `USAGE ON SCHEMA` in force).
            let group = ident(&names.group);
            let mut statements: Vec<String> = before
                .grants
                .iter()
                .filter_map(|text| grant(text))
                .map(|held| format!("REVOKE {held} FROM {group}"))
                .collect();
            statements.extend(privileges(spec, &cx.resource, after)?);
            per_database.entry(database).or_default().extend(statements);
        }
    }
    let drops = removal(&diff.remove, &mut per_database);
    let mut ops = Vec::new();
    if !cluster.is_empty() {
        ops.push(sql(cluster, None, env));
    }
    for (database, statements) in per_database {
        ops.push(sql(statements, Some(database), BTreeMap::new()));
    }
    if !drops.is_empty() {
        ops.push(sql(drops, None, BTreeMap::new()));
    }
    Ok(ops)
}

/// The statements that remove `roles`: per logical database, what each made is reassigned to the
/// platform's superuser and its privileges dropped (removing a role never removes data); answered,
/// the `DROP ROLE`s that follow, run in `postgres`.
fn removal(roles: &[RoleSpec], per_database: &mut BTreeMap<String, Vec<String>>) -> Vec<String> {
    let mut drops = Vec::new();
    for role in roles {
        let database = database_of(role);
        let names = RoleNames::of(&database, &role.name);
        let all = [&names.login_a, &names.login_b, &names.group]
            .map(|r| ident(r))
            .join(", ");
        per_database.entry(database).or_default().extend([
            format!("REASSIGN OWNED BY {all} TO {}", ident(ADMIN)),
            format!("DROP OWNED BY {all}"),
        ]);
        for r in [&names.login_a, &names.login_b, &names.group] {
            drops.push(format!("DROP ROLE IF EXISTS {}", ident(r)));
        }
    }
    drops
}

/// One half of a rotation of `role` to slot `to` (decision 18): the inactive login gets its new
/// password and logs in; then the old one stops logging in and loses its password. Sessions it
/// already holds run on until they end (the program waits for them).
///
/// # Errors
/// A role without a password reference.
pub fn rotate_ops(
    cx: &DbCtx,
    role: &RoleSpec,
    to: Slot,
    step: RotateStep,
) -> Result<Vec<EngineOp>, Vec<Problem>> {
    let names = RoleNames::of(&database_of(role), &role.name);
    let passwords = cx.credentials.role(role).ok_or_else(|| {
        vec![Problem::new(
            "/roles",
            format!("no password reference for `{}`", role.name),
        )]
    })?;
    Ok(vec![match step {
        RotateStep::WriteInactive => sql(
            vec![
                "\\getenv pw PW".to_owned(),
                format!(
                    "ALTER ROLE {} WITH LOGIN PASSWORD :'pw'",
                    ident(names.login(to))
                ),
            ],
            None,
            BTreeMap::from([("PW".to_owned(), passwords.of(to).clone())]),
        ),
        RotateStep::DisableOld => sql(
            vec![format!(
                "ALTER ROLE {} WITH NOLOGIN PASSWORD NULL",
                ident(names.login(to.other()))
            )],
            None,
            BTreeMap::new(),
        ),
    }])
}

/// A person's temporary login (decision 20): a member of its role's group, which the engine
/// refuses once `VALID UNTIL` passes; at most two sessions.
#[must_use]
pub fn temp_login_ops(login: &TempLogin) -> Vec<EngineOp> {
    let group = RoleNames::of(&database_of(&login.member_of), &login.member_of.name).group;
    vec![sql(
        vec![
            create_once(&login.login, Some(&group)),
            "\\getenv pw PW".to_owned(),
            format!(
                "ALTER ROLE {} WITH LOGIN PASSWORD :'pw' CONNECTION LIMIT 2",
                ident(&login.login)
            ),
            format!(
                "SELECT format('ALTER ROLE %I VALID UNTIL %L', {}, now() + interval '{} seconds')\\gexec",
                literal(&login.login),
                login.ttl_seconds
            ),
        ],
        None,
        BTreeMap::from([("PW".to_owned(), login.password.clone())]),
    )]
}

/// Removes a temporary login.
#[must_use]
pub fn drop_login_ops(login: &str) -> Vec<EngineOp> {
    vec![sql(
        vec![format!("DROP ROLE IF EXISTS {}", ident(login))],
        None,
        BTreeMap::new(),
    )]
}

#[cfg(test)]
mod tests {
    use ever_one_database_engine_api::{EngineOp, RoleDiff, RoleKind, RoleSpec};

    use super::{grant, role_ops};

    /// A `custom` grant is written out only in its narrow form; anything else is refused, so no
    /// spec text reaches SQL as it is.
    #[test]
    fn a_custom_grant_is_written_out_in_its_narrow_form_only() {
        for (text, out) in [
            ("SELECT ON orders", "SELECT ON \"orders\""),
            (
                "select, insert ON shop.orders",
                "SELECT, INSERT ON \"shop\".\"orders\"",
            ),
            (
                "USAGE ON SEQUENCE orders_id_seq",
                "USAGE ON SEQUENCE \"orders_id_seq\"",
            ),
            ("USAGE ON SCHEMA reports", "USAGE ON SCHEMA \"reports\""),
            (
                "SELECT ON ALL TABLES IN SCHEMA reports",
                "SELECT ON ALL TABLES IN SCHEMA \"reports\"",
            ),
        ] {
            assert_eq!(grant(text).as_deref(), Some(out), "{text}");
        }
        for refused in [
            "SELECT ON orders; DROP TABLE users",
            "ALL ON orders",
            "SELECT ON \"Orders\"",
            "SELECT ON orders TO PUBLIC",
            "SELECT",
            "SELECT ON FUNCTION f()",
            "SUPERUSER ON orders",
            "SELECT ON a.b.c",
        ] {
            assert_eq!(grant(refused), None, "{refused}");
        }
    }

    /// Replacing a `custom` role's grants takes back each grant it held, in any
    /// schema, before giving the new set, so a grant the spec no longer lists is gone.
    #[test]
    fn a_custom_roles_old_grants_are_taken_back() {
        let cx = ever_one_database_engine_api::testing::test_cx("main");
        let spec = ever_one_database_engine_api::DbSpec::of("postgres");
        let custom = |grants: &[&str]| RoleSpec {
            database: Some("shop".to_owned()),
            grants: grants.iter().map(|g| (*g).to_owned()).collect(),
            ..RoleSpec::of(RoleKind::Custom)
        };
        let before = custom(&["SELECT ON orders", "USAGE ON SCHEMA reports"]);
        let after = custom(&["SELECT ON orders"]);
        let diff = RoleDiff {
            change: vec![(before, after)],
            ..RoleDiff::default()
        };
        let ops = role_ops(&spec, &cx, &diff).unwrap();
        let in_shop: Vec<&String> = ops
            .iter()
            .filter_map(|op| match op {
                EngineOp::Sql {
                    statements,
                    database: Some(db),
                    ..
                } if db == "shop" => Some(statements),
                _ => None,
            })
            .flatten()
            .collect();
        let at = |needle: &str| {
            in_shop
                .iter()
                .position(|s| s.as_str() == needle)
                .unwrap_or_else(|| panic!("{needle}: {in_shop:#?}"))
        };
        let revoke_schema = at("REVOKE USAGE ON SCHEMA \"reports\" FROM \"shop_custom\"");
        let revoke_table = at("REVOKE SELECT ON \"orders\" FROM \"shop_custom\"");
        let grant_table = at("GRANT SELECT ON \"orders\" TO \"shop_custom\"");
        assert!(revoke_schema < grant_table && revoke_table < grant_table);
        assert!(
            !in_shop
                .iter()
                .any(|s| s.contains("GRANT USAGE ON SCHEMA \"reports\"")),
            "{in_shop:#?}"
        );
    }
}
