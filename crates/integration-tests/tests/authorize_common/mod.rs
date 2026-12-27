//! What `Authorizer::authorize` answers every kind of principal, written out. `authorize_pinned.rs`
//! holds `authorize` to it one token at a time, and `authorize_each.rs` holds
//! `TenancyAuthorizer::authorize_each` to it with every token at once;
//! `authorize_each_statements.rs` counts what a batch runs for some of its principals. The table is
//! literal, never computed by the code under test, so it pins each refusal's kind and words and the
//! order the checks run in: a non-member hears "not found" before a team's sign-in rule is looked
//! at, the second factor is asked before the sign-in method, a key's scopes are asked only about a
//! token its role holds, and its restriction only about a token in its scopes. Two cases pin the
//! last two orders.

#![allow(dead_code, reason = "each test file uses a different part")]

use ever_one_core::{AccountId, OneError, Principal, SessionId, WorkspaceId};
use ever_one_db::PgPool;
use serde_json::json;

/// What every principal is asked about: a token no catalog has, the team's own tokens and the
/// plugins' (some held, some not), and near misses of held ones (another case, wildcards, empty),
/// which no role holds.
pub(crate) const TOKENS: [&str; 10] = [
    "nothing:here",
    "teams:read",
    "flows:run",
    "teams:manage",
    "flows:read",
    "backups:run",
    "Flows:Read",
    "*",
    "flows:*",
    "",
];

/// The plugins' tokens in the catalog (the team's own come with every catalog).
pub(crate) const PLUGIN_TOKENS: [&str; 3] = ["flows:read", "flows:run", "backups:run"];

/// The sign-in method the SSO team requires.
const SSO: &str = "sso:cfg_pinned";

/// The migrated database, or `None` (with a message) when `DATABASE_URL` is not set.
pub(crate) async fn pool() -> Option<PgPool> {
    let Ok(url) = std::env::var("DATABASE_URL") else {
        eprintln!("DATABASE_URL not set; skipping (run `just db`)");
        return None;
    };
    let pool = ever_one_db::connect(&url, 5).await.expect("connect");
    for set in [
        ever_one_db::core_migration_set(),
        ever_one_audit::migration_set(),
        ever_one_auth::migration_set(),
        ever_one_tenancy::migration_set(),
    ] {
        ever_one_db::apply(&pool, &set).await.expect("migrations");
    }
    Some(pool)
}

/// An answer as text: `ok`, or the refusal as it prints (its kind, then its words).
pub(crate) fn said(answer: &Result<(), OneError>) -> String {
    match answer {
        Ok(()) => "ok".to_owned(),
        Err(e) => e.to_string(),
    }
}

/// One principal asking about one workspace, and what it is answered for each of [`TOKENS`].
pub(crate) struct Case {
    pub(crate) who: &'static str,
    pub(crate) principal: Principal,
    pub(crate) workspace: WorkspaceId,
    pub(crate) want: Vec<String>,
}

fn case(
    who: &'static str,
    principal: Principal,
    workspace: WorkspaceId,
    want: Vec<String>,
) -> Case {
    Case {
        who,
        principal,
        workspace,
        want,
    }
}

/// The answers for [`TOKENS`], one letter each in their order: `o` allowed, or refused by `r` the
/// role, `s` the key's scopes, `x` the key's restriction, `w` the workflow's saved permissions.
fn row(letters: &str) -> Vec<String> {
    assert_eq!(
        letters.len(),
        TOKENS.len(),
        "one letter per token: {letters}"
    );
    letters
        .chars()
        .zip(TOKENS)
        .map(|(letter, token)| match letter {
            'o' => "ok".to_owned(),
            'r' => format!("forbidden: your role does not include `{token}`"),
            's' => format!("forbidden: this API key is not scoped for `{token}`"),
            'x' => format!(
                "forbidden: this API key is restricted to some scopes; `{token}` acts on the whole workspace"
            ),
            'w' => format!("forbidden: this workflow was saved by someone without `{token}`"),
            other => panic!("no answer is written `{other}`"),
        })
        .collect()
}

/// The same answer for every token: a refusal before any token is looked at.
fn every(answer: &str) -> Vec<String> {
    vec![answer.to_owned(); TOKENS.len()]
}

async fn account(pool: &PgPool, name: &str) -> AccountId {
    let id = AccountId::new();
    sqlx::query("INSERT INTO one_accounts (id, name) VALUES ($1, $2)")
        .bind(id.to_string())
        .bind(name)
        .execute(pool)
        .await
        .unwrap();
    id
}

async fn team(pool: &PgPool, owner: AccountId) -> WorkspaceId {
    let mut conn = pool.acquire().await.unwrap();
    ever_one_tenancy::workspaces::create(
        &mut conn,
        owner,
        &format!("Pinned {}", ulid::Ulid::new()),
        false,
    )
    .await
    .unwrap()
}

async fn member(pool: &PgPool, workspace: WorkspaceId, account: AccountId, role: &str) {
    let mut conn = pool.acquire().await.unwrap();
    ever_one_tenancy::workspaces::upsert_member(&mut conn, workspace, account, role)
        .await
        .unwrap();
}

async fn execute(pool: &PgPool, sql: &'static str, binds: Vec<String>) {
    let mut query = sqlx::query(sql);
    for bind in binds {
        query = query.bind(bind);
    }
    query.execute(pool).await.unwrap();
}

/// A key of `account` in `workspace`, issued with no sign-in method recorded, with `scopes`
/// (none: everything its role holds) and `restrict` (a JSON list of scopes it may act in, or
/// null).
async fn key(
    pool: &PgPool,
    account: AccountId,
    workspace: WorkspaceId,
    scopes: &[&str],
    restrict: serde_json::Value,
) -> Principal {
    let id = ulid::Ulid::new().to_string();
    let scopes: Vec<String> = scopes.iter().map(|s| (*s).to_owned()).collect();
    sqlx::query(
        "INSERT INTO one_api_keys (id, prefix, key_hash, account_id, workspace_id, name, scopes,
                restrict)
         VALUES ($1, $2, 'not-a-hash', $3, $4, 'pinned', $5, $6)",
    )
    .bind(&id)
    .bind(format!("p{}", &id[16..]))
    .bind(account.to_string())
    .bind(workspace.to_string())
    .bind(scopes)
    .bind((!restrict.is_null()).then_some(restrict))
    .execute(pool)
    .await
    .unwrap();
    Principal::ApiKey {
        account,
        workspace,
        key: id,
        team_sso: false,
    }
}

/// A browser session with no proof of any sign-in method.
fn person(account: AccountId) -> Principal {
    Principal::Account {
        account,
        session: SessionId::new(),
    }
}

/// A session a team's own identity provider made, bound to `workspace`, with no proof stored.
fn team_session(account: AccountId, workspace: WorkspaceId) -> Principal {
    Principal::WorkspaceSession {
        account,
        session: SessionId::new(),
        workspace,
    }
}

fn assistant(account: AccountId) -> Principal {
    Principal::Assistant {
        on_behalf_of: account,
        team_sso: false,
    }
}

fn run_of(
    account: AccountId,
    workspace: WorkspaceId,
    permissions: &[&str],
    sign_in_method: Option<&str>,
) -> Principal {
    Principal::Workflow {
        on_behalf_of: account,
        workspace,
        workflow: "wfl_01J9ZQ8XW3V5T7Y2K4M6N8P0RS".into(),
        run: "wfr_01J9ZQ8XW3V5T7Y2K4M6N8P0RT".into(),
        step: None,
        team_sso: false,
        sign_in_method: sign_in_method.map(str::to_owned),
        permissions: permissions.iter().map(|p| (*p).to_owned()).collect(),
    }
}

/// Every case, in four teams: one with no sign-in rule, one that requires its own sign-in
/// method, one that requires a second factor, and one that requires both.
pub(crate) async fn cases(pool: &PgPool) -> Vec<Case> {
    let mut all = plain_team(pool).await;
    all.extend(sso_team(pool).await);
    all.extend(second_factor_team(pool).await);
    all.extend(both_rules_team(pool).await);
    all
}

/// The custom role `deployer` in `workspace`: a stored wildcard and a token no catalog has grant
/// nothing.
async fn deployer_role(pool: &PgPool, workspace: WorkspaceId) {
    let mut conn = pool.acquire().await.unwrap();
    ever_one_tenancy::custom_roles::upsert(
        &mut conn,
        workspace,
        &ever_one_tenancy::custom_roles::CustomRole {
            name: "deployer".into(),
            label: None,
            permissions: ["flows:run", "teams:read", "flows:*", "not:in-catalog"]
                .map(str::to_owned)
                .to_vec(),
        },
    )
    .await
    .unwrap();
}

async fn plain_team(pool: &PgPool) -> Vec<Case> {
    let owner = account(pool, "owner").await;
    let viewer = account(pool, "viewer").await;
    let deployer = account(pool, "deployer").await;
    let staff = account(pool, "staff").await;
    let stranger = account(pool, "stranger").await;
    let deleted = account(pool, "deleted").await;
    let w = team(pool, owner).await;
    let elsewhere = team(pool, owner).await;
    member(pool, w, viewer, "viewer").await;
    deployer_role(pool, w).await;
    member(pool, w, deployer, "deployer").await;
    // Staff under a live support grant: no token of the team (spec 044 decision 25).
    execute(
        pool,
        "INSERT INTO one_support_grants (id, workspace_id, staff_account_id, scopes, level, reason,
                status, decided_at, expires_at)
         VALUES ($1, $2, $3, '[]', 'viewer', 'pinned', 'approved', now(), now() + interval '1 hour')",
        vec![ulid::Ulid::new().to_string(), w.to_string(), staff.to_string()],
    )
    .await;
    member(pool, w, deleted, "viewer").await;
    execute(
        pool,
        "UPDATE one_accounts SET deleted_at = now() WHERE id = $1",
        vec![deleted.to_string()],
    )
    .await;
    let scoped = key(pool, owner, w, &["flows:read", "teams:read"], json!(null)).await;
    let restricted = key(
        pool,
        owner,
        w,
        &[],
        json!([{ "project": "prj_01J9ZQ8XW3V5T7Y2K4M6N8P0RS" }]),
    )
    .await;
    let scoped_and_restricted = key(
        pool,
        owner,
        w,
        &["flows:read", "teams:read"],
        json!([{ "project": "prj_01J9ZQ8XW3V5T7Y2K4M6N8P0RS" }]),
    )
    .await;
    let other_workspaces = key(pool, owner, elsewhere, &[], json!(null)).await;
    let not_found = every("not found: workspace");
    let sign_in = every("forbidden: sign in required");
    vec![
        case("the owner", person(owner), w, row("rooooorrrr")),
        case("a viewer", person(viewer), w, row("rorrorrrrr")),
        case("a custom role", person(deployer), w, row("roorrrrrrr")),
        case("support staff", person(staff), w, row("rrrrrrrrrr")),
        case("a non-member", person(stranger), w, not_found.clone()),
        case("a deleted member", person(deleted), w, not_found.clone()),
        case(
            "the owner's team session",
            team_session(owner, w),
            w,
            row("rooooorrrr"),
        ),
        case(
            "a team session of another workspace",
            team_session(owner, elsewhere),
            w,
            not_found.clone(),
        ),
        case(
            "the assistant, for the owner",
            assistant(owner),
            w,
            row("rooooorrrr"),
        ),
        case("the platform", Principal::System, w, sign_in.clone()),
        case("nobody", Principal::Anonymous, w, sign_in),
        // Role before scope: a token the role lacks says so, whatever the key's scopes.
        case("a key with scopes", scoped, w, row("rossosrrrr")),
        case("a restricted key", restricted, w, row("rxxxxxrrrr")),
        // Scope before restriction: a token outside the key's scopes says so, restricted or not;
        // one inside them hears of the restriction.
        case(
            "a key with scopes and a restriction",
            scoped_and_restricted,
            w,
            row("rxssxsrrrr"),
        ),
        case("a key of another workspace", other_workspaces, w, not_found),
        case(
            "a workflow run",
            run_of(owner, w, &["flows:read", "backups:run"], None),
            w,
            row("rwwwoorrrr"),
        ),
    ]
}

/// A team that requires its own sign-in method: membership is asked first, so a non-member
/// learns nothing of the rule.
async fn sso_team(pool: &PgPool) -> Vec<Case> {
    let owner = account(pool, "sso owner").await;
    let viewer = account(pool, "sso viewer").await;
    let stranger = account(pool, "sso stranger").await;
    let s = team(pool, owner).await;
    member(pool, s, viewer, "viewer").await;
    let issued_before = key(pool, owner, s, &[], json!(null)).await;
    {
        let mut conn = pool.acquire().await.unwrap();
        ever_one_tenancy::workspaces::set_sso(&mut conn, s, Some(SSO))
            .await
            .unwrap();
    }
    let required = every(&format!("sign-in method required: {SSO}"));
    vec![
        case(
            "a non-member, SSO",
            person(stranger),
            s,
            every("not found: workspace"),
        ),
        case(
            "a member's session, SSO",
            person(viewer),
            s,
            required.clone(),
        ),
        case("a team session, SSO", team_session(viewer, s), s, required),
        case(
            "a key issued before the rule",
            issued_before,
            s,
            every(
                "forbidden: this key was issued before the team required its sign-in method; issue a new one",
            ),
        ),
        case(
            "a workflow saved before the rule",
            run_of(owner, s, &["flows:read"], None),
            s,
            every(
                "forbidden: this workflow was saved before the team required its sign-in method; save it again after signing in that way",
            ),
        ),
        case(
            "a workflow saved with the team's sign-in",
            run_of(owner, s, &["flows:read"], Some(SSO)),
            s,
            row("rwwwowrrrr"),
        ),
        case("the assistant, SSO", assistant(owner), s, row("rooooorrrr")),
    ]
}

/// A team that requires a second factor: a person without one is refused whatever they act
/// through; a service account is exempt; membership is asked first.
async fn second_factor_team(pool: &PgPool) -> Vec<Case> {
    let owner = account(pool, "2fa owner").await;
    let without = account(pool, "no second factor").await;
    let with = account(pool, "a second factor").await;
    let service = account(pool, "service").await;
    let stranger = account(pool, "2fa stranger").await;
    let f = team(pool, owner).await;
    for who in [without, with] {
        member(pool, f, who, "viewer").await;
    }
    execute(
        pool,
        "UPDATE one_accounts SET has_second_factor = true WHERE id = $1",
        vec![with.to_string()],
    )
    .await;
    execute(
        pool,
        "UPDATE one_accounts SET kind = 'service', service_workspace_id = $2 WHERE id = $1",
        vec![service.to_string(), f.to_string()],
    )
    .await;
    member(pool, f, service, "viewer").await;
    let their_key = key(pool, without, f, &[], json!(null)).await;
    let service_key = key(pool, service, f, &[], json!(null)).await;
    execute(
        pool,
        "UPDATE one_workspaces SET require_second_factor = true WHERE id = $1",
        vec![f.to_string()],
    )
    .await;
    let lacking = every("second factor required");
    vec![
        case(
            "a person without a second factor",
            person(without),
            f,
            lacking.clone(),
        ),
        case("their key", their_key, f, lacking.clone()),
        case(
            "a workflow they saved",
            run_of(without, f, &["flows:read"], None),
            f,
            lacking,
        ),
        case(
            "a person with a second factor",
            person(with),
            f,
            row("rorrorrrrr"),
        ),
        case("a service account's key", service_key, f, row("rorrorrrrr")),
        case(
            "a non-member without a second factor",
            person(stranger),
            f,
            every("not found: workspace"),
        ),
    ]
}

/// A team that requires both its own sign-in method and a second factor: the second factor is asked
/// first, so a member with neither hears of the second factor.
async fn both_rules_team(pool: &PgPool) -> Vec<Case> {
    let owner = account(pool, "both rules owner").await;
    let neither = account(pool, "neither").await;
    let b = team(pool, owner).await;
    member(pool, b, neither, "viewer").await;
    {
        let mut conn = pool.acquire().await.unwrap();
        ever_one_tenancy::workspaces::set_sso(&mut conn, b, Some(SSO))
            .await
            .unwrap();
    }
    execute(
        pool,
        "UPDATE one_workspaces SET require_second_factor = true WHERE id = $1",
        vec![b.to_string()],
    )
    .await;
    vec![case(
        "a member with neither, both rules",
        person(neither),
        b,
        every("second factor required"),
    )]
}
