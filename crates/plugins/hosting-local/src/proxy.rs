//! The Host-routed reverse proxy in front of local sites.

use std::time::Duration;

use axum::Router;
use axum::body::Body;
use axum::extract::{Request, State};
use axum::http::{HeaderMap, HeaderName, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use futures_util::TryStreamExt as _;

use crate::Deps;

/// Headers that belong to one hop and are never forwarded.
const HOP_BY_HOP: [&str; 8] = [
    "connection",
    "keep-alive",
    "proxy-authenticate",
    "proxy-authorization",
    "te",
    "trailer",
    "transfer-encoding",
    "upgrade",
];

/// Starts the proxy listener and records its port.
pub(crate) async fn listen(deps: Deps) -> std::io::Result<()> {
    let listener = tokio::net::TcpListener::bind(&deps.settings.bind).await?;
    deps.sites.set_port(listener.local_addr()?.port());
    let client = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_secs(120))
        .build()
        .map_err(std::io::Error::other)?;
    let app = Router::new().fallback(handle).with_state((deps, client));
    tokio::spawn(async move {
        if let Err(e) = axum::serve(listener, app).await {
            tracing::error!(error = %e, "hosting-local: the proxy stopped");
        }
    });
    Ok(())
}

/// The request's host, lowercased and without a port.
fn host_of(headers: &HeaderMap) -> Option<String> {
    let raw = headers.get(header::HOST)?.to_str().ok()?;
    let host = raw.rsplit_once(':').map_or(raw, |(h, port)| {
        if port.bytes().all(|b| b.is_ascii_digit()) {
            h
        } else {
            raw
        }
    });
    Some(host.trim_end_matches('.').to_ascii_lowercase())
}

fn plain(status: StatusCode, message: &str) -> Response {
    (status, message.to_owned()).into_response()
}

async fn handle(
    State((deps, client)): State<(Deps, reqwest::Client)>,
    request: Request,
) -> Response {
    let Some(host) = host_of(request.headers()) else {
        return plain(StatusCode::BAD_REQUEST, "no Host header");
    };
    let port = match deps.sites.ensure(&deps, &host).await {
        Ok(Some(port)) => port,
        Ok(None) => return plain(StatusCode::NOT_FOUND, "No site is deployed here."),
        Err(e) => {
            tracing::warn!(error = %e, %host, "hosting-local: site unavailable");
            return plain(StatusCode::BAD_GATEWAY, "This site could not be started.");
        }
    };
    let (parts, body) = request.into_parts();
    let path = parts
        .uri
        .path_and_query()
        .map_or("/", axum::http::uri::PathAndQuery::as_str);
    let mut forward = client.request(
        parts.method.clone(),
        format!("http://127.0.0.1:{port}{path}"),
    );
    for (name, value) in &parts.headers {
        if name == header::HOST || HOP_BY_HOP.contains(&name.as_str()) {
            continue;
        }
        forward = forward.header(name, value);
    }
    forward = forward
        .header("x-forwarded-host", host.as_str())
        .header("x-forwarded-proto", "http");
    let stream = body.into_data_stream().map_err(std::io::Error::other);
    let sent = forward
        .body(reqwest::Body::wrap_stream(stream))
        .send()
        .await;
    let upstream = match sent {
        Ok(r) => r,
        Err(e) => {
            tracing::warn!(error = %e, %host, "hosting-local: the site did not answer");
            return plain(StatusCode::BAD_GATEWAY, "The site did not answer.");
        }
    };
    let mut response = Response::builder().status(upstream.status().as_u16());
    if let Some(headers) = response.headers_mut() {
        for (name, value) in upstream.headers() {
            if HOP_BY_HOP.contains(&name.as_str()) {
                continue;
            }
            if let (Ok(n), Ok(v)) = (
                HeaderName::from_bytes(name.as_str().as_bytes()),
                HeaderValue::from_bytes(value.as_bytes()),
            ) {
                headers.append(n, v);
            }
        }
    }
    response
        .body(Body::from_stream(upstream.bytes_stream()))
        .unwrap_or_else(|_| plain(StatusCode::BAD_GATEWAY, "bad upstream response"))
}

#[cfg(test)]
mod tests {
    use axum::http::{HeaderMap, HeaderValue, header};

    #[test]
    fn hosts_drop_the_port() {
        let mut h = HeaderMap::new();
        h.insert(
            header::HOST,
            HeaderValue::from_static("Acme.Localhost:8971"),
        );
        assert_eq!(super::host_of(&h).as_deref(), Some("acme.localhost"));
        h.insert(header::HOST, HeaderValue::from_static("acme.example.com"));
        assert_eq!(super::host_of(&h).as_deref(), Some("acme.example.com"));
    }
}
