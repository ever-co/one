//! Private releases require two dedicated scopes, with no alternate route to
//! either host or process. Compare what was sent *and* what the proxy serves.

use super::{Edge, Sent};
use ever_one_edge_api::{HttpRoute, Tls, Upstream};
use ever_one_node_proto::gateway::{GatewayPlacement, GatewayScope};

fn overlaps(a: &str, b: &str) -> bool {
    a == b
        || a.strip_prefix("*.").is_some_and(|suffix| {
            b.split_once('.')
                .is_some_and(|(_, domain)| suffix == domain)
        })
}

fn same_process(a: &str, b: &str) -> bool {
    a == b || b.split_once('/').is_some_and(|(_, short)| a == short)
}

fn shadows(state: &ever_one_edge_api::EdgeState, wanted: &HttpRoute) -> bool {
    let alias = |h: &String| wanted.hosts.iter().any(|host| overlaps(h, host));
    let reaches = |u: &Upstream| {
        wanted
            .upstreams
            .iter()
            .any(|w| same_process(&u.process, &w.process))
    };
    state
        .http_routes
        .iter()
        .any(|r| r.hosts.iter().any(alias) || r.upstreams.iter().any(reaches))
        || state
            .l4_routes
            .iter()
            .any(|r| r.hosts.iter().any(alias) || r.upstreams.iter().any(reaches))
}

/// Consider an alias in another scope a conflict even when it also uses the
/// gateway. In particular a more specific path must never shadow the private host.
fn placement(sent: &Sent, scope: &str, wanted: &HttpRoute) -> GatewayPlacement {
    if scope.is_empty()
        || wanted.hosts.len() != 1
        || !wanted.auth.is_app()
        || wanted.path != "/"
        || !matches!(wanted.tls, Tls::Acme | Tls::Certificate { .. })
        || sent
            .scopes
            .iter()
            .any(|(name, state)| name != scope && shadows(state, wanted))
    {
        return GatewayPlacement::Conflict;
    }
    match sent.scopes.get(scope) {
        None => GatewayPlacement::Vacant,
        Some(state)
            if state.http_routes.is_empty()
                && state.l4_routes.is_empty()
                && state.certificates.is_empty() =>
        {
            GatewayPlacement::Vacant
        }
        Some(state)
            if state.http_routes.as_slice() == std::slice::from_ref(wanted)
                && state.l4_routes.is_empty() =>
        {
            GatewayPlacement::Bound
        }
        _ => GatewayPlacement::Conflict,
    }
}

/// A later route (including a more specific path) cannot add a second way to
/// an existing private app. Removing the scope remains possible.
pub(super) fn guard(
    sent: &Sent,
    next: &Sent,
    changed: &str,
) -> Result<(), ever_one_edge_api::EdgeError> {
    let private =
        |state: &ever_one_edge_api::EdgeState| state.http_routes.iter().any(|r| r.auth.is_app());
    let conflict = || {
        ever_one_edge_api::EdgeError::Invalid(
            "a private gateway route cannot be shadowed or replaced by a direct route".into(),
        )
    };
    if sent.scopes.get(changed).is_some_and(private)
        && next.scopes.get(changed).is_some_and(|s| {
            !s.l4_routes.is_empty() || s.http_routes.iter().any(|r| !r.auth.is_app())
        })
    {
        return Err(conflict());
    }
    let Some(new) = next.scopes.get(changed) else {
        return Ok(());
    };
    for (name, state) in &next.scopes {
        for route in state.http_routes.iter().filter(|r| r.auth.is_app()) {
            if (name == changed && placement(next, name, route) != GatewayPlacement::Bound)
                || (name != changed && shadows(new, route))
            {
                return Err(conflict());
            }
        }
    }
    Ok(())
}

impl Edge {
    /// Match the exact, dedicated home and app scopes. A matching route may be
    /// waiting for the app's first ready replica or the proxy's next refresh.
    pub async fn gateway_scopes(
        &self,
        scopes: &[GatewayScope; 2],
    ) -> ([GatewayPlacement; 2], bool) {
        let sent = self.sent.lock().await;
        let served = self.provider.served().await;
        let mut placements = [GatewayPlacement::Conflict; 2];
        let mut ready = scopes[0].scope != scopes[1].scope;
        for (i, request) in scopes.iter().enumerate() {
            let Ok(mut wanted) = serde_json::from_value::<HttpRoute>(request.route.clone()) else {
                return ([GatewayPlacement::Conflict; 2], false);
            };
            placements[i] = placement(&sent, &request.scope, &wanted);
            wanted.upstreams = self.resolve_all(&wanted.upstreams).await;
            ready &= placements[i] == GatewayPlacement::Bound
                && (i == 0 || !wanted.upstreams.is_empty())
                && served
                    .as_ref()
                    .is_some_and(|s| s.http_routes.contains(&wanted));
        }
        (placements, ready)
    }
}
