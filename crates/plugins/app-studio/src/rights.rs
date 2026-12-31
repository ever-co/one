//! A record of a page a person read. The deployment owner reopens the signed
//! release for the same requester on each call. There is no publish path here.
use crate::Deps;
use ever_app_spec::{Right, hash_rights};
use ever_one_app_gateway_api::AppRoute;
use ever_one_core::{AccountId, OneError, Result};
use ever_one_db::DbError;
use ever_one_plugin_api::{ActionContext, actions::invoke};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use time::{Duration, OffsetDateTime};

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Subject {
    workspace_id: String,
    resource: String,
    deployment: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Read {
    subject: Subject,
    placement_hash: String,
    rights_hash: String,
    package: String,
}

struct Page {
    app: String,
    placement: String,
    package: String,
    hash: String,
    rights: Vec<Right>,
}

fn invalid() -> OneError {
    OneError::conflict("open the current access list for this deployment")
}

fn pg(err: sqlx::Error) -> OneError {
    DbError::sql(err).into()
}

fn person(cx: &ActionContext) -> Result<AccountId> {
    cx.principal
        .account()
        .filter(|_| cx.principal.is_browser())
        .ok_or_else(|| OneError::forbidden("read this deployment in your signed-in browser"))
}

async fn resolve(deps: &Deps, cx: &ActionContext, s: &Subject) -> Result<Page> {
    if cx.workspace.to_string() != s.workspace_id {
        return Err(OneError::forbidden("check the active workspace"));
    }
    // Never forward caller-selected action names, decisions, or extra fields.
    let mut input = json!(s);
    input["decision"] = json!("review");
    let review = invoke(
        &deps.actions,
        &deps.tenancy,
        cx,
        "deployments.bundle_review",
        input,
    )
    .await?;
    let proposal = &review["proposal"];
    let route: AppRoute =
        serde_json::from_value(proposal["route"].clone()).map_err(|_| invalid())?;
    if review["status"] != "review"
        || review["deployment"] != s.deployment
        || !matches!(
            review["confirmation"].as_str(),
            Some("pending" | "confirmed")
        )
        || review["selection"]["workspace_id"] != s.workspace_id
        || review["selection"]["resource"] != s.resource
        || route.app.workspace != cx.workspace
        || route.resource.as_deref() != Some(s.resource.as_str())
        || route.app.app.is_empty()
    {
        return Err(invalid());
    }
    Ok(Page {
        app: route.app.app,
        placement: review["hash"].as_str().ok_or_else(invalid)?.to_owned(),
        package: proposal["package"].as_str().ok_or_else(invalid)?.to_owned(),
        hash: hash_rights(&route.rights),
        rights: route.rights,
    })
}

pub(super) async fn get(deps: &Deps, cx: &ActionContext, s: Subject) -> Result<Value> {
    let account = person(cx)?;
    let page = resolve(deps, cx, &s).await?;
    let seen: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM p_app_studio.rights_seen
        WHERE workspace_id=$1 AND app_id=$2 AND rights_hash=$3 AND account_id=$4
        AND deployment_id=$5 AND placement_hash=$6 AND package=$7)",
    )
    .bind(&s.workspace_id)
    .bind(&page.app)
    .bind(&page.hash)
    .bind(account.to_string())
    .bind(&s.deployment)
    .bind(&page.placement)
    .bind(&page.package)
    .fetch_one(&deps.pool)
    .await
    .map_err(pg)?;
    // Author text is untrusted. Keep it separate from the platform sentences.
    let lines = page
        .rights
        .iter()
        .map(|r| {
            json!({
                "kind":r.kind,"sentence":r.to_string(),"purposes":r.purposes
            })
        })
        .collect::<Vec<_>>();
    Ok(
        json!({"subject":s,"app_id":page.app,"package":page.package,"placement_hash":page.placement,
        "rights_hash":page.hash,"lines":lines,"seen":seen}),
    )
}

async fn fresh(deps: &Deps, cx: &ActionContext, account: AccountId) -> Result<()> {
    let person = deps
        .tenancy
        .approver(cx.workspace, account, cx.principal.session())
        .await?;
    let now = OffsetDateTime::now_utc();
    if !person.person
        || !person
            .proven_at
            .is_some_and(|at| at <= now && at > now - Duration::minutes(15))
    {
        return Err(OneError::forbidden(
            "sign in again before recording the access list",
        ));
    }
    Ok(())
}

pub(super) async fn seen(deps: &Deps, cx: &ActionContext, input: Read) -> Result<Value> {
    let account = person(cx)?;
    fresh(deps, cx, account).await?;
    let s = &input.subject;
    let page = resolve(deps, cx, s).await?;
    if page.hash != input.rights_hash
        || page.placement != input.placement_hash
        || page.package != input.package
    {
        return Err(invalid());
    }
    // The provider read can take time. Recheck the proof after that await.
    fresh(deps, cx, account).await?;
    let mut tx = deps.pool.begin().await.map_err(pg)?;
    let changed = sqlx::query(
        "INSERT INTO p_app_studio.rights_seen
        (workspace_id,app_id,rights_hash,account_id,deployment_id,placement_hash,package)
        VALUES ($1,$2,$3,$4,$5,$6,$7) ON CONFLICT DO NOTHING",
    )
    .bind(&s.workspace_id)
    .bind(&page.app)
    .bind(&page.hash)
    .bind(account.to_string())
    .bind(&s.deployment)
    .bind(&page.placement)
    .bind(&page.package)
    .execute(&mut *tx)
    .await
    .map_err(pg)?
    .rows_affected()
        == 1;
    if changed {
        let data = json!({
            "deployment": s.deployment,
            "rights_hash": page.hash,
            "placement_hash": page.placement,
            "package": page.package,
        });
        let event = ever_one_audit::Entry::new(&cx.principal, "app-studio.rights_seen")
            .in_workspace(cx.workspace)
            .target(format!("app:{}", page.app))
            .data(data);
        ever_one_audit::record(&mut tx, &event).await?;
    }
    tx.commit().await.map_err(pg)?;
    Ok(
        json!({"seen":true,"recorded":changed,"subject":s,"rights_hash":page.hash,
        "placement_hash":page.placement,"package":page.package}),
    )
}
