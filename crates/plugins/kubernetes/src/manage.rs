//! Changing an attached cluster (`kubernetes.update`, spec 028 §5): replacing its credential
//! (rotation) and its settings. A new kubeconfig must name the same API server: a different
//! server is a different cluster, attached on its own.

use ever_one_core::OneError;
use ever_one_k8s_apply::kubeconfig::parse_hardened;
use ever_one_plugin_api::ActionContext;
use serde::Deserialize;
use serde_json::{Value, json};

use crate::store::{self, pg};
use crate::{Deps, attach, connection};

/// What `kubernetes.update` takes. Every field is optional; what is absent is unchanged.
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct UpdateInput {
    pub(crate) cluster: String,
    #[serde(default)]
    pub(crate) kubeconfig: Option<String>,
    #[serde(default)]
    pub(crate) context: Option<String>,
    #[serde(default)]
    pub(crate) route_api: Option<String>,
    #[serde(default)]
    pub(crate) gateway_ref: Option<String>,
    #[serde(default)]
    pub(crate) ingress_namespaces: Option<Vec<String>>,
    #[serde(default)]
    pub(crate) egress_allow: Option<Vec<String>>,
    #[serde(default)]
    pub(crate) node_selector: Option<std::collections::BTreeMap<String, String>>,
    #[serde(default)]
    pub(crate) tolerations: Option<Vec<Toleration>>,
    #[serde(default)]
    pub(crate) ingress_class: Option<String>,
    #[serde(default)]
    pub(crate) cluster_issuer: Option<String>,
    #[serde(default)]
    pub(crate) tls_mode: Option<String>,
    #[serde(default)]
    pub(crate) quota_enabled: Option<bool>,
    #[serde(default)]
    pub(crate) limit_range_enabled: Option<bool>,
    #[serde(default)]
    pub(crate) builds_enabled: Option<bool>,
}

/// A taint workloads tolerate, in the Kubernetes shape (only these fields).
#[derive(Debug, Clone, serde::Deserialize, serde::Serialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub(crate) struct Toleration {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    key: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    operator: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    value: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    effect: Option<String>,
}

/// A CIDR: an address and a prefix length that fits it.
fn cidr(v: &str) -> bool {
    let Some((ip, bits)) = v.split_once('/') else {
        return false;
    };
    match (ip.parse::<std::net::IpAddr>(), bits.parse::<u8>()) {
        (Ok(std::net::IpAddr::V4(_)), Ok(b)) => b <= 32,
        (Ok(std::net::IpAddr::V6(_)), Ok(b)) => b <= 128,
        _ => false,
    }
}

/// A label key (`[prefix/]name`) or value: what a node selector may hold.
fn label_part(v: &str, key: bool) -> bool {
    let name = |n: &str| {
        n.len() <= 63
            && n.chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
            && n.chars().next().is_none_or(|c| c.is_ascii_alphanumeric())
            && n.chars().last().is_none_or(|c| c.is_ascii_alphanumeric())
    };
    if !key {
        return name(v);
    }
    match v.split_once('/') {
        Some((prefix, rest)) => {
            !prefix.is_empty()
                && prefix.len() <= 253
                && prefix
                    .chars()
                    .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, '-' | '.'))
                && !rest.is_empty()
                && name(rest)
        }
        None => !v.is_empty() && name(v),
    }
}

/// Where workloads run and what they may reach, checked.
fn check_placement(input: &UpdateInput) -> Result<(), OneError> {
    if let Some(ranges) = &input.egress_allow
        && (ranges.len() > 50 || !ranges.iter().all(|r| cidr(r)))
    {
        return Err(OneError::invalid(
            "invalid-input: `egress_allow` is up to 50 address ranges (`10.20.0.0/16`)",
        ));
    }
    if let Some(selector) = &input.node_selector
        && (selector.len() > 20
            || !selector
                .iter()
                .all(|(k, v)| label_part(k, true) && label_part(v, false)))
    {
        return Err(OneError::invalid(
            "invalid-input: `node_selector` is up to 20 node labels (`pool: tenants`)",
        ));
    }
    if let Some(tolerations) = &input.tolerations {
        let fine = tolerations.len() <= 20
            && tolerations.iter().all(|t| {
                matches!(t.operator.as_deref(), None | Some("Equal" | "Exists"))
                    && matches!(
                        t.effect.as_deref(),
                        None | Some("NoSchedule" | "PreferNoSchedule" | "NoExecute")
                    )
                    && t.key.as_deref().is_none_or(|k| label_part(k, true))
                    && t.value.as_deref().is_none_or(|v| label_part(v, false))
            });
        if !fine {
            return Err(OneError::invalid(
                "invalid-input: `tolerations` is up to 20 tolerations (`key`, `operator` Equal or Exists, `value`, `effect`)",
            ));
        }
    }
    Ok(())
}

fn one_of(field: &str, value: Option<&str>, allowed: &[&str]) -> Result<(), OneError> {
    match value {
        Some(v) if !allowed.contains(&v) => Err(OneError::invalid(format!(
            "invalid-input: `{field}` is one of {}",
            allowed.join(", ")
        ))),
        _ => Ok(()),
    }
}

/// The settings of an update, checked.
fn check_settings(input: &UpdateInput) -> Result<(), OneError> {
    one_of(
        "route_api",
        input.route_api.as_deref(),
        &["gateway", "ingress", "none"],
    )?;
    one_of(
        "tls_mode",
        input.tls_mode.as_deref(),
        &["cert-manager", "upstream-terminated", "custom-only"],
    )?;
    let dns = |v: &str| {
        !v.is_empty()
            && v.len() <= 63
            && v.chars()
                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
    };
    check_placement(input)?;
    if let Some(namespaces) = &input.ingress_namespaces
        && (namespaces.len() > 20 || !namespaces.iter().all(|n| dns(n)))
    {
        return Err(OneError::invalid(
            "invalid-input: `ingress_namespaces` is up to 20 namespace names (where the route controller runs)",
        ));
    }
    if let Some(gateway) = input.gateway_ref.as_deref()
        && !gateway
            .split_once('/')
            .is_some_and(|(ns, name)| dns(ns) && dns(name))
    {
        return Err(OneError::invalid(
            "invalid-input: `gateway_ref` is `<namespace>/<name>` of the Gateway routes attach to",
        ));
    }
    for (field, value) in [
        ("ingress_class", &input.ingress_class),
        ("cluster_issuer", &input.cluster_issuer),
    ] {
        if value.as_deref().is_some_and(|v| {
            v.is_empty()
                || v.len() > 253
                || !v
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '.'))
        }) {
            return Err(OneError::invalid(format!(
                "invalid-input: `{field}` is a Kubernetes object name"
            )));
        }
    }
    Ok(())
}

/// A new credential: hardened, for the same API server, pinned again, sealed again.
async fn rotate(
    deps: &Deps,
    cluster: &store::Cluster,
    text: &str,
    context: Option<&str>,
) -> Result<(connection::Pinned, String, String), OneError> {
    let access = parse_hardened(text, context)
        .map_err(|refusal| OneError::invalid(format!("refused-kubeconfig: {refusal}")))?;
    if Some(access.server.as_str()) != cluster.api_server.as_deref() {
        return Err(OneError::invalid(
            "server-changed: the kubeconfig names another API server; attach that cluster on its own",
        ));
    }
    let pinned = connection::pin(&access, deps.settings.allow_private_api_servers).await?;
    let (kind, credential) = connection::stored_credential(&access.credential);
    let sealed = deps
        .sealer
        .seal_str(&credential, &store::credential_aad(&cluster.target_id))
        .map_err(OneError::internal)?;
    Ok((pinned, kind, sealed))
}

/// `kubernetes.update`.
pub(crate) async fn update(
    deps: &Deps,
    cx: &ActionContext,
    input: UpdateInput,
) -> Result<Value, OneError> {
    let cluster = store::get(&deps.pool, cx.workspace, &input.cluster).await?;
    check_settings(&input)?;
    let rotated = match input.kubeconfig.as_deref() {
        None => None,
        Some(text) => Some(rotate(deps, &cluster, text, input.context.as_deref()).await?),
    };

    let mut tx = deps.pool.begin().await.map_err(pg)?;
    if let Some((pinned, kind, sealed)) = &rotated {
        sqlx::query(
            "UPDATE p_kubernetes.clusters
                SET api_ip = $2, tls_server_name = $3, ca_pem = $4, credential_kind = $5,
                    credential_sealed = $6, updated_at = now()
              WHERE target_id = $1",
        )
        .bind(&cluster.target_id)
        .bind(pinned.ip.to_string())
        .bind(&pinned.tls_server_name)
        .bind(&pinned.ca_pem)
        .bind(kind)
        .bind(sealed)
        .execute(&mut *tx)
        .await
        .map_err(pg)?;
    }
    sqlx::query(
        "UPDATE p_kubernetes.clusters
            SET route_api = coalesce($2, route_api),
                ingress_class = coalesce($3, ingress_class),
                gateway_ref = coalesce($9, gateway_ref),
                cluster_issuer = coalesce($4, cluster_issuer),
                tls_mode = coalesce($5, tls_mode),
                quota_enabled = coalesce($6, quota_enabled),
                limit_range_enabled = coalesce($7, limit_range_enabled),
                builds_enabled = coalesce($8, builds_enabled),
                ingress_namespaces = coalesce($10, ingress_namespaces),
                egress_allow = coalesce($11, egress_allow),
                node_selector = coalesce($12, node_selector),
                tolerations = coalesce($13, tolerations),
                updated_at = now()
          WHERE target_id = $1",
    )
    .bind(&cluster.target_id)
    .bind(&input.route_api)
    .bind(&input.ingress_class)
    .bind(&input.cluster_issuer)
    .bind(&input.tls_mode)
    .bind(input.quota_enabled)
    .bind(input.limit_range_enabled)
    .bind(input.builds_enabled)
    .bind(&input.gateway_ref)
    .bind(input.ingress_namespaces.as_ref().map(|n| json!(n)))
    .bind(input.egress_allow.as_ref().map(|n| json!(n)))
    .bind(input.node_selector.as_ref().map(|n| json!(n)))
    .bind(input.tolerations.as_ref().map(|n| json!(n)))
    .execute(&mut *tx)
    .await
    .map_err(pg)?;
    let changed: Vec<&str> = [
        ("credential", rotated.is_some()),
        ("route_api", input.route_api.is_some()),
        ("gateway_ref", input.gateway_ref.is_some()),
        ("ingress_namespaces", input.ingress_namespaces.is_some()),
        ("egress_allow", input.egress_allow.is_some()),
        ("node_selector", input.node_selector.is_some()),
        ("tolerations", input.tolerations.is_some()),
        ("ingress_class", input.ingress_class.is_some()),
        ("cluster_issuer", input.cluster_issuer.is_some()),
        ("tls_mode", input.tls_mode.is_some()),
        ("quota_enabled", input.quota_enabled.is_some()),
        ("limit_range_enabled", input.limit_range_enabled.is_some()),
        ("builds_enabled", input.builds_enabled.is_some()),
    ]
    .into_iter()
    .filter_map(|(field, set)| set.then_some(field))
    .collect();
    store::audit(
        &mut tx,
        &cx.principal,
        Some(cx.workspace),
        "kubernetes.cluster_updated",
        &cluster.target_id,
        json!({ "changed": changed }),
    )
    .await?;
    if let Some(row) = store::by_target_in(&mut tx, &cluster.target_id).await? {
        store::announce(&mut tx, &row, "unknown").await?;
    }
    tx.commit().await.map_err(pg)?;
    // A rotated credential is checked at once; an attach that waited for it goes on.
    if rotated.is_some() {
        let fresh = store::get(&deps.pool, cx.workspace, &cluster.target_id).await?;
        if attach::validate_now(deps, &fresh).await?.passes() {
            attach::wake_attach(deps, &cluster.target_id).await?;
        }
    }
    Ok(store::get(&deps.pool, cx.workspace, &cluster.target_id)
        .await?
        .view())
}
