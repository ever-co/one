//! The REST routes of a team's channels and rules (spec 038 / H17 §3.7 item 28), over the
//! same functions as the actions ([`crate::manage`]), and the page that confirms a fixed email
//! address: its link opens a page whose button confirms, so a mail scanner that follows
//! links confirms nothing.

use axum::body::Bytes;
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::response::Html;
use axum::routing::{get, post};
use axum::{Json, Router};
use ever_one_core::Principal;
use ever_one_http_api::{ApiResult, CurrentPrincipal, SignedIn};
use ever_one_notify_api::render::escape_html;
use ever_one_tenancy::{Access, TenancyAuthorizer};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::manage::{LogFilter, MANAGE, Manage, confirm, input};
use crate::personal::Personal;

/// The routes' state.
#[derive(Clone)]
pub(crate) struct Http {
    pub(crate) manage: Manage,
    pub(crate) personal: Personal,
    pub(crate) tenancy: TenancyAuthorizer,
}

/// `/v1/notifications/channels…`, `/rules…` and `/email/confirm`.
pub(crate) fn router(http: Http) -> Router {
    Router::new()
        .route("/channels", get(list_channels).post(create_channel))
        .route("/kinds", get(list_kinds))
        .route(
            "/channels/{id}",
            get(get_channel)
                .patch(update_channel)
                .delete(delete_channel),
        )
        .route("/channels/{id}/enable", post(enable_channel))
        .route("/channels/{id}/test", post(test_channel))
        .route("/rules", get(list_rules).post(create_rule))
        .route("/rules/preview", post(preview_rule))
        .route(
            "/rules/{id}",
            axum::routing::patch(update_rule).delete(delete_rule),
        )
        .route("/email/confirm", get(confirm_page).post(confirm_address))
        .route("/deliveries", get(list_deliveries))
        .route("/deliveries/{id}/replay", post(replay_delivery))
        .route(
            "/preferences",
            get(get_preferences).patch(update_preferences),
        )
        .route("/catalogue", get(catalogue))
        .route("/digest/preview", get(digest_preview))
        .with_state(http)
}

async fn access(h: &Http, p: &Principal) -> ApiResult<Access> {
    Ok(Access::require(&h.manage.pool, &h.tenancy, p, MANAGE).await?)
}

/// A JSON body, or an empty object when there is none.
fn body_of(bytes: &Bytes) -> ApiResult<Value> {
    if bytes.iter().all(u8::is_ascii_whitespace) {
        return Ok(json!({}));
    }
    serde_json::from_slice(bytes)
        .map_err(|e| ever_one_http_api::ApiError::invalid(format!("the body is not JSON: {e}")))
}

async fn list_channels(
    State(h): State<Http>,
    CurrentPrincipal(p): CurrentPrincipal,
) -> ApiResult<Json<Vec<Value>>> {
    let a = access(&h, &p).await?;
    Ok(Json(h.manage.channels(a.workspace).await?))
}

/// The kinds a team may add, with their schemas (the console's channel form).
async fn list_kinds(
    State(h): State<Http>,
    CurrentPrincipal(p): CurrentPrincipal,
) -> ApiResult<Json<Vec<Value>>> {
    access(&h, &p).await?;
    Ok(Json(h.manage.kinds()))
}

async fn get_channel(
    State(h): State<Http>,
    CurrentPrincipal(p): CurrentPrincipal,
    Path(id): Path<String>,
) -> ApiResult<Json<Value>> {
    let a = access(&h, &p).await?;
    Ok(Json(h.manage.channel(a.workspace, &id).await?))
}

async fn create_channel(
    State(h): State<Http>,
    CurrentPrincipal(p): CurrentPrincipal,
    body: Bytes,
) -> ApiResult<(StatusCode, Json<Value>)> {
    let a = access(&h, &p).await?;
    let made = h
        .manage
        .create_channel(&p, a.workspace, input(body_of(&body)?)?)
        .await?;
    Ok((StatusCode::CREATED, Json(made)))
}

async fn update_channel(
    State(h): State<Http>,
    CurrentPrincipal(p): CurrentPrincipal,
    Path(id): Path<String>,
    body: Bytes,
) -> ApiResult<Json<Value>> {
    let a = access(&h, &p).await?;
    let patch = input(body_of(&body)?)?;
    Ok(Json(
        h.manage.update_channel(&p, a.workspace, &id, patch).await?,
    ))
}

async fn delete_channel(
    State(h): State<Http>,
    CurrentPrincipal(p): CurrentPrincipal,
    Path(id): Path<String>,
) -> ApiResult<StatusCode> {
    let a = access(&h, &p).await?;
    h.manage.delete_channel(&p, a.workspace, &id).await?;
    Ok(StatusCode::NO_CONTENT)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Enable {
    enabled: bool,
}

async fn enable_channel(
    State(h): State<Http>,
    CurrentPrincipal(p): CurrentPrincipal,
    Path(id): Path<String>,
    body: Bytes,
) -> ApiResult<Json<Value>> {
    let a = access(&h, &p).await?;
    let Enable { enabled } = input(body_of(&body)?)?;
    Ok(Json(
        h.manage
            .enable_channel(&p, a.workspace, &id, enabled)
            .await?,
    ))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Test {
    #[serde(default)]
    event_type: Option<String>,
}

async fn test_channel(
    State(h): State<Http>,
    CurrentPrincipal(p): CurrentPrincipal,
    Path(id): Path<String>,
    body: Bytes,
) -> ApiResult<Json<Value>> {
    let a = access(&h, &p).await?;
    let Test { event_type } = input(body_of(&body)?)?;
    Ok(Json(
        h.manage
            .test_channel(&p, a.workspace, &id, event_type.as_deref())
            .await?,
    ))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Preview {
    channel_ids: Vec<String>,
}

/// Whom a rule's channels reach (the rules editor's preview).
async fn preview_rule(
    State(h): State<Http>,
    CurrentPrincipal(p): CurrentPrincipal,
    body: Bytes,
) -> ApiResult<Json<Vec<Value>>> {
    let a = access(&h, &p).await?;
    let Preview { channel_ids } = input(body_of(&body)?)?;
    Ok(Json(h.manage.preview(a.workspace, &channel_ids).await?))
}

async fn list_rules(
    State(h): State<Http>,
    CurrentPrincipal(p): CurrentPrincipal,
) -> ApiResult<Json<Vec<Value>>> {
    let a = access(&h, &p).await?;
    Ok(Json(h.manage.rules(a.workspace).await?))
}

async fn create_rule(
    State(h): State<Http>,
    CurrentPrincipal(p): CurrentPrincipal,
    body: Bytes,
) -> ApiResult<(StatusCode, Json<Value>)> {
    let a = access(&h, &p).await?;
    let made = h
        .manage
        .create_rule(&p, a.workspace, input(body_of(&body)?)?)
        .await?;
    Ok((StatusCode::CREATED, Json(made)))
}

async fn update_rule(
    State(h): State<Http>,
    CurrentPrincipal(p): CurrentPrincipal,
    Path(id): Path<String>,
    body: Bytes,
) -> ApiResult<Json<Value>> {
    let a = access(&h, &p).await?;
    let patch = input(body_of(&body)?)?;
    Ok(Json(
        h.manage.update_rule(&p, a.workspace, &id, patch).await?,
    ))
}

async fn delete_rule(
    State(h): State<Http>,
    CurrentPrincipal(p): CurrentPrincipal,
    Path(id): Path<String>,
) -> ApiResult<StatusCode> {
    let a = access(&h, &p).await?;
    h.manage.delete_rule(&p, a.workspace, &id).await?;
    Ok(StatusCode::NO_CONTENT)
}

async fn list_deliveries(
    State(h): State<Http>,
    CurrentPrincipal(p): CurrentPrincipal,
    Query(filter): Query<LogFilter>,
) -> ApiResult<Json<Vec<Value>>> {
    let a = access(&h, &p).await?;
    Ok(Json(h.manage.deliveries(a.workspace, filter).await?))
}

async fn replay_delivery(
    State(h): State<Http>,
    CurrentPrincipal(p): CurrentPrincipal,
    Path(id): Path<String>,
) -> ApiResult<Json<Value>> {
    let a = access(&h, &p).await?;
    Ok(Json(h.manage.replay_delivery(&p, a.workspace, &id).await?))
}

async fn get_preferences(State(h): State<Http>, me: SignedIn) -> ApiResult<Json<Value>> {
    Ok(Json(h.personal.preferences(me.account).await?))
}

async fn update_preferences(
    State(h): State<Http>,
    me: SignedIn,
    body: Bytes,
) -> ApiResult<Json<Value>> {
    let patch = input(body_of(&body)?)?;
    Ok(Json(
        h.personal.update_preferences(me.account, patch).await?,
    ))
}

async fn catalogue(State(h): State<Http>, _me: SignedIn) -> Json<Vec<Value>> {
    Json(h.personal.catalogue())
}

async fn digest_preview(State(h): State<Http>, me: SignedIn) -> ApiResult<Json<Value>> {
    Ok(Json(h.personal.digest_preview(me.account).await?))
}

#[derive(Deserialize)]
struct Token {
    #[serde(default)]
    token: String,
}

fn page(title: &str, body: &str) -> Html<String> {
    Html(format!(
        "<!doctype html><html lang=\"en\"><head><meta charset=\"utf-8\">\
         <meta name=\"viewport\" content=\"width=device-width, initial-scale=1\">\
         <title>{title}</title></head>\
         <body style=\"font-family:system-ui,sans-serif;max-width:32rem;margin:4rem auto;\
         padding:0 1rem\"><h1 style=\"font-size:1.25rem\">{title}</h1>{body}</body></html>"
    ))
}

/// The link in a confirmation email: a page with the button that confirms.
async fn confirm_page(Query(q): Query<Token>) -> Html<String> {
    page(
        "Confirm this address",
        &format!(
            "<p>Confirm to receive a team's notifications at this address.</p>\
             <form method=\"post\" action=\"?token={}\"><button type=\"submit\">Confirm</button></form>",
            escape_html(&q.token)
        ),
    )
}

/// The button: the address is confirmed when the link is known, unused and at most 7 days old.
async fn confirm_address(
    State(h): State<Http>,
    Query(q): Query<Token>,
) -> ApiResult<(StatusCode, Html<String>)> {
    Ok(match confirm(&h.manage.pool, &q.token).await? {
        Some((address, channel)) => (
            StatusCode::OK,
            page(
                "Address confirmed",
                &format!(
                    "<p>{} now receives the notifications \"{}\".</p>",
                    escape_html(&address),
                    escape_html(&channel)
                ),
            ),
        ),
        None => (
            StatusCode::NOT_FOUND,
            page(
                "This link does not confirm anything",
                "<p>It was used already, is older than 7 days, or was never sent. Ask the team \
                 to add the address again.</p>",
            ),
        ),
    })
}
