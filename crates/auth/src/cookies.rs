//! The two cookies: `one_session` (HttpOnly) and `one_csrf` (readable, double-submit).

use axum::http::HeaderMap;
use axum::http::header::COOKIE;
use time::OffsetDateTime;

/// The session cookie's name.
pub const SESSION: &str = "one_session";
/// The CSRF cookie's name (read by the SPA, echoed in `x-one-csrf`).
pub const CSRF: &str = "one_csrf";
/// The CSRF header the SPA sends on mutating requests.
pub const CSRF_HEADER: &str = "x-one-csrf";
/// A short-lived cookie that binds an OAuth flow to the browser that started it (login CSRF).
pub const FLOW: &str = "one_flow";

/// `Set-Cookie` binding an OAuth `state` to this browser for ten minutes, scoped to `path`.
#[must_use]
pub fn flow(state: &str, path: &str, secure: bool) -> String {
    format!(
        "{FLOW}={state}; Path={path}; Max-Age=600; HttpOnly; SameSite=Lax{}",
        if secure { "; Secure" } else { "" }
    )
}

/// `Set-Cookie` clearing the flow cookie at `path`.
#[must_use]
pub fn clear_flow(path: &str) -> String {
    format!("{FLOW}=; Path={path}; Max-Age=0; HttpOnly; SameSite=Lax")
}

/// A cookie value from the request headers.
#[must_use]
pub fn read(headers: &HeaderMap, name: &str) -> Option<String> {
    headers
        .get_all(COOKIE)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(';'))
        .filter_map(|pair| pair.trim().split_once('='))
        .find(|(k, _)| *k == name)
        .map(|(_, v)| v.to_owned())
}

/// `Set-Cookie` for the session.
#[must_use]
pub fn session(token: &str, expires: OffsetDateTime, secure: bool) -> String {
    let max_age = (expires - OffsetDateTime::now_utc()).whole_seconds().max(0);
    format!(
        "{SESSION}={token}; Path=/; Max-Age={max_age}; HttpOnly; SameSite=Lax{}",
        if secure { "; Secure" } else { "" }
    )
}

/// `Set-Cookie` for the CSRF token (not HttpOnly: the SPA must read it).
#[must_use]
pub fn csrf(token: &str, expires: OffsetDateTime, secure: bool) -> String {
    let max_age = (expires - OffsetDateTime::now_utc()).whole_seconds().max(0);
    format!(
        "{CSRF}={token}; Path=/; Max-Age={max_age}; SameSite=Lax{}",
        if secure { "; Secure" } else { "" }
    )
}

/// `Set-Cookie` values that clear both cookies.
#[must_use]
pub fn clear() -> [String; 2] {
    [
        format!("{SESSION}=; Path=/; Max-Age=0; HttpOnly; SameSite=Lax"),
        format!("{CSRF}=; Path=/; Max-Age=0; SameSite=Lax"),
    ]
}

#[cfg(test)]
mod tests {
    use axum::http::{HeaderMap, HeaderValue};

    use super::read;

    #[test]
    fn reads_one_cookie_among_many() {
        let mut headers = HeaderMap::new();
        headers.insert(
            "cookie",
            HeaderValue::from_static("a=1; one_session=tok; one_csrf=x"),
        );
        assert_eq!(read(&headers, "one_session").as_deref(), Some("tok"));
        assert_eq!(read(&headers, "missing"), None);
    }
}
