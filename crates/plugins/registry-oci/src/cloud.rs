//! The cloud flavours' grants (decision 28): a short-lived credential minted per grant from the
//! row's sealed one, never the row's credential itself.
//!
//! - **`ecr`:** the row's credential is an access key (id and secret). Each grant asks the
//!   registry's region `GetAuthorizationToken` (signed with Signature Version 4): the user
//!   `AWS` and a password that lives 12 hours, of which the grant keeps what was asked.
//! - **`gar`:** the row's credential is a service account's key file (user `_json_key`, or
//!   `_json_key_base64` with the file in base64). Each grant asks Google for an access token with a
//!   signed assertion: the user `oauth2accesstoken` and the token as its password. The key file's
//!   `token_uri` is ignored: the assertion goes only to Google's own token address.
//! - **`acr`:** the row's credential is a service principal's application id and secret (or a
//!   registry token's name and password). Each grant asks the registry's own token service for a
//!   token scoped to exactly the grant's repositories.

use std::time::Duration;

use async_trait::async_trait;
use base64::Engine as _;
use ever_one_crypto::sigv4;
use ever_one_image_registry_api::{
    Credential, GrantSecret, RegistryError, RegistryGrant, RepoScope,
};
use ever_one_oci::Grants;
use serde::Deserialize;
use serde_json::{Value, json};
use time::OffsetDateTime;

/// Google's token address: the only place a service account's assertion is sent.
pub(crate) const GOOGLE_TOKEN_URL: &str = "https://oauth2.googleapis.com/token";

/// What a Google access token may do: the registry needs the cloud platform scope.
const GOOGLE_SCOPE: &str = "https://www.googleapis.com/auth/cloud-platform";

/// The ECR API's operation that mints a registry password.
const ECR_TARGET: &str = "AmazonEC2ContainerRegistry_V20150921.GetAuthorizationToken";

/// The largest token answer read.
const ANSWER_MAX: usize = 64 * 1024;

/// A grant's end: what was asked, unless the minted credential ends sooner.
fn ends(
    now: OffsetDateTime,
    ttl: Duration,
    minted_until: Option<OffsetDateTime>,
) -> OffsetDateTime {
    let asked = now + ttl;
    minted_until.map_or(asked, |until| asked.min(until))
}

/// A call that could not be made: worth asking again later.
fn not_reached(who: &str, e: reqwest::Error) -> RegistryError {
    RegistryError::Unavailable(format!("{who} is unreachable: {}", e.without_url()))
}

/// Reads an answer, at most [`ANSWER_MAX`] bytes, as JSON (`Null` when it is not).
async fn answer(response: reqwest::Response) -> Value {
    match ever_one_outbound::public::read_capped(response, ANSWER_MAX).await {
        Ok(bytes) => serde_json::from_slice(&bytes).unwrap_or(Value::Null),
        Err(_) => Value::Null,
    }
}

/// Where an ECR registry's API is: `<account>.dkr.ecr.<region>.amazonaws.com` (or `.com.cn`)
/// gives its region and `https://api.ecr.<region>.amazonaws.com`.
pub(crate) fn ecr_api(endpoint: &str) -> Option<(String, String)> {
    let (account, rest) = endpoint.split_once(".dkr.ecr.")?;
    if account.len() != 12 || !account.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let (region, suffix) = rest
        .strip_suffix(".amazonaws.com")
        .map(|r| (r, "amazonaws.com"))
        .or_else(|| {
            rest.strip_suffix(".amazonaws.com.cn")
                .map(|r| (r, "amazonaws.com.cn"))
        })?;
    if region.is_empty()
        || !region
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
    {
        return None;
    }
    Some((
        region.to_owned(),
        format!("https://api.ecr.{region}.{suffix}"),
    ))
}

/// `YYYYMMDDTHHMMSSZ`.
fn amz_date(now: OffsetDateTime) -> String {
    format!(
        "{:04}{:02}{:02}T{:02}{:02}{:02}Z",
        now.year(),
        u8::from(now.month()),
        now.day(),
        now.hour(),
        now.minute(),
        now.second()
    )
}

/// An ECR registry's grants.
pub(crate) struct Ecr {
    pub(crate) http: reqwest::Client,
    /// The registry's host (the grant's `registry`).
    pub(crate) registry: String,
    /// Its region.
    pub(crate) region: String,
    /// Its API's URL (`https://api.ecr.<region>.amazonaws.com`).
    pub(crate) api: String,
    /// The access key.
    pub(crate) credential: Credential,
}

#[async_trait]
impl Grants for Ecr {
    async fn grant(
        &self,
        scopes: &[RepoScope],
        ttl: Duration,
    ) -> Result<RegistryGrant, RegistryError> {
        let url = reqwest::Url::parse(&self.api)
            .map_err(|e| RegistryError::Invalid(format!("the ECR API address: {e}")))?;
        let host = match (url.host_str(), url.port()) {
            (Some(host), Some(port)) => format!("{host}:{port}"),
            (Some(host), None) => host.to_owned(),
            (None, _) => return Err(RegistryError::Invalid("the ECR API has no host".into())),
        };
        let now = OffsetDateTime::now_utc();
        let date = amz_date(now);
        let body = "{}";
        let headers = [
            (
                "content-type".to_owned(),
                "application/x-amz-json-1.1".to_owned(),
            ),
            ("host".to_owned(), host),
            ("x-amz-date".to_owned(), date.clone()),
            ("x-amz-target".to_owned(), ECR_TARGET.to_owned()),
        ];
        let authorization = sigv4::Credentials {
            access_key: &self.credential.username,
            secret_key: &self.credential.secret,
            region: &self.region,
        }
        .authorization_for(
            "ecr",
            &sigv4::Request {
                method: "POST",
                path: "/",
                query: &[],
                headers: &headers,
                payload_sha256: &sigv4::sha256_hex(body.as_bytes()),
            },
            &date,
        );
        let mut request = self
            .http
            .post(url)
            .header("authorization", authorization)
            .body(body);
        for (name, value) in headers.iter().filter(|(name, _)| name != "host") {
            request = request.header(name, value);
        }
        let response = request.send().await.map_err(|e| not_reached("ECR", e))?;
        let status = response.status();
        let body = answer(response).await;
        if status.is_client_error() {
            let kind = body["__type"].as_str().unwrap_or_default();
            return Err(RegistryError::Denied(format!(
                "AWS refused the registry's access key ({status}{}{kind})",
                if kind.is_empty() { "" } else { ": " }
            )));
        }
        if !status.is_success() {
            return Err(RegistryError::Unavailable(format!(
                "ECR answered {status} asking for a registry password"
            )));
        }
        let authorization = &body["authorizationData"][0];
        let decoded = authorization["authorizationToken"]
            .as_str()
            .and_then(|t| base64::engine::general_purpose::STANDARD.decode(t).ok())
            .and_then(|b| String::from_utf8(b).ok())
            .ok_or_else(|| RegistryError::Failed("ECR answered no registry password".into()))?;
        let Some((username, password)) = decoded.split_once(':') else {
            return Err(RegistryError::Failed(
                "ECR's registry password is not `user:password`".into(),
            ));
        };
        #[allow(
            clippy::cast_possible_truncation,
            reason = "a timestamp in seconds fits an i64"
        )]
        let until = authorization["expiresAt"]
            .as_f64()
            .and_then(|s| OffsetDateTime::from_unix_timestamp(s as i64).ok());
        Ok(RegistryGrant {
            registry: self.registry.clone(),
            username: username.to_owned(),
            secret: GrantSecret::Password(password.to_owned()),
            scopes: scopes.to_vec(),
            expires_at: ends(now, ttl, until),
        })
    }
}

/// What is read of a service account's key file (the rest is ignored, `token_uri` on purpose).
#[derive(Deserialize)]
pub(crate) struct AccountKey {
    client_email: String,
    private_key: String,
}

impl AccountKey {
    /// The key file a `gar` row's credential holds: user `_json_key` and the file, or
    /// `_json_key_base64` and the file in base64.
    pub(crate) fn from_credential(credential: &Credential) -> Result<Self, RegistryError> {
        let file = match credential.username.as_str() {
            "_json_key" => credential.secret.clone(),
            "_json_key_base64" => base64::engine::general_purpose::STANDARD
                .decode(credential.secret.trim())
                .ok()
                .and_then(|b| String::from_utf8(b).ok())
                .ok_or_else(|| {
                    RegistryError::Invalid("the `_json_key_base64` credential is not base64".into())
                })?,
            _ => {
                return Err(RegistryError::Invalid(
                    "a `gar` registry's user is `_json_key` (or `_json_key_base64`), its password the service account's key file".into(),
                ));
            }
        };
        serde_json::from_str(&file).map_err(|_| {
            RegistryError::Invalid(
                "the `gar` credential is not a service account's key file (client_email, private_key)"
                    .into(),
            )
        })
    }
}

/// An Artifact Registry's grants.
pub(crate) struct Gar {
    pub(crate) http: reqwest::Client,
    /// The registry's host.
    pub(crate) registry: String,
    /// Google's token address ([`GOOGLE_TOKEN_URL`]).
    pub(crate) token_url: String,
    /// The service account.
    pub(crate) key: AccountKey,
}

#[async_trait]
impl Grants for Gar {
    async fn grant(
        &self,
        scopes: &[RepoScope],
        ttl: Duration,
    ) -> Result<RegistryGrant, RegistryError> {
        let now = OffsetDateTime::now_utc();
        let assertion = ever_one_crypto::rs256_jwt(
            &self.key.private_key,
            &json!({
                "iss": self.key.client_email,
                "scope": GOOGLE_SCOPE,
                // Google checks the audience against its own token address.
                "aud": GOOGLE_TOKEN_URL,
                "iat": now.unix_timestamp(),
                "exp": now.unix_timestamp() + 600,
            }),
        )
        .map_err(|_| {
            RegistryError::Invalid("the service account key's private key cannot sign".into())
        })?;
        let response = self
            .http
            .post(&self.token_url)
            .form(&[
                ("grant_type", "urn:ietf:params:oauth:grant-type:jwt-bearer"),
                ("assertion", assertion.as_str()),
            ])
            .send()
            .await
            .map_err(|e| not_reached("Google's token service", e))?;
        let status = response.status();
        let body = answer(response).await;
        if status.is_client_error() {
            return Err(RegistryError::Denied(format!(
                "Google refused the registry's service account key ({status})"
            )));
        }
        let Some(token) = body["access_token"]
            .as_str()
            .filter(|_| status.is_success())
        else {
            return Err(RegistryError::Unavailable(format!(
                "Google answered {status} asking for an access token"
            )));
        };
        let until = body["expires_in"]
            .as_i64()
            .map(|s| now + time::Duration::seconds(s));
        Ok(RegistryGrant {
            registry: self.registry.clone(),
            username: "oauth2accesstoken".into(),
            secret: GrantSecret::Password(token.to_owned()),
            scopes: scopes.to_vec(),
            expires_at: ends(now, ttl, until),
        })
    }
}

/// An Azure Container Registry's grants.
pub(crate) struct Acr {
    pub(crate) http: reqwest::Client,
    /// The registry's host (its token service's `service`).
    pub(crate) registry: String,
    /// Where it is reached (`https://<host>`).
    pub(crate) base: String,
    /// The service principal (application id and secret), or a registry token.
    pub(crate) credential: Credential,
}

/// When a JSON Web Token says it ends (`exp`), read without checking its signature: only the
/// grant's own end is taken from it.
fn token_end(token: &str) -> Option<OffsetDateTime> {
    let payload = token.split('.').nth(1)?;
    let bytes = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(payload.trim_end_matches('='))
        .ok()?;
    let claims: Value = serde_json::from_slice(&bytes).ok()?;
    OffsetDateTime::from_unix_timestamp(claims["exp"].as_i64()?).ok()
}

#[async_trait]
impl Grants for Acr {
    async fn grant(
        &self,
        scopes: &[RepoScope],
        ttl: Duration,
    ) -> Result<RegistryGrant, RegistryError> {
        let now = OffsetDateTime::now_utc();
        let mut query = vec![("service", self.registry.clone())];
        for scope in scopes {
            query.push(("scope", scope.token_scope()));
        }
        let response = self
            .http
            .get(format!("{}/oauth2/token", self.base))
            .query(&query)
            .basic_auth(&self.credential.username, Some(&self.credential.secret))
            .send()
            .await
            .map_err(|e| not_reached("the registry's token service", e))?;
        let status = response.status();
        let body = answer(response).await;
        if status.is_client_error() {
            return Err(RegistryError::Denied(format!(
                "the registry refused its service principal ({status})"
            )));
        }
        let Some(token) = body["access_token"]
            .as_str()
            .or_else(|| body["token"].as_str())
            .filter(|_| status.is_success())
        else {
            return Err(RegistryError::Unavailable(format!(
                "the registry's token service answered {status}"
            )));
        };
        // The token's own `exp`, else `expires_in`, else the token protocol's default: a minute.
        let until = token_end(token).unwrap_or_else(|| {
            now + time::Duration::seconds(body["expires_in"].as_i64().unwrap_or(60))
        });
        let until = Some(until);
        Ok(RegistryGrant {
            registry: self.registry.clone(),
            username: self.credential.username.clone(),
            secret: GrantSecret::Token(token.to_owned()),
            scopes: scopes.to_vec(),
            expires_at: ends(now, ttl, until),
        })
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    use axum::Router;
    use axum::extract::{Query, State};
    use axum::http::{HeaderMap, StatusCode};
    use axum::response::{IntoResponse, Response};
    use axum::routing::{get, post};
    use base64::Engine as _;
    use ever_one_crypto::sigv4;
    use ever_one_image_registry_api::{Credential, GrantSecret, RegistryError, RepoScope};
    use ever_one_oci::Grants as _;
    use serde_json::{Value, json};
    use time::OffsetDateTime;

    use super::{AccountKey, Acr, Ecr, Gar, ecr_api, token_end};

    async fn serve(router: Router) -> String {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        format!("http://127.0.0.1:{}", address.port())
    }

    fn header(headers: &HeaderMap, name: &str) -> String {
        headers
            .get(name)
            .and_then(|v| v.to_str().ok())
            .unwrap_or_default()
            .to_owned()
    }

    fn scopes() -> Vec<RepoScope> {
        vec![RepoScope::push("acme/web")]
    }

    #[test]
    fn an_ecr_host_names_its_region_and_api() {
        assert_eq!(
            ecr_api("123456789012.dkr.ecr.eu-west-1.amazonaws.com"),
            Some((
                "eu-west-1".into(),
                "https://api.ecr.eu-west-1.amazonaws.com".into()
            ))
        );
        assert_eq!(
            ecr_api("123456789012.dkr.ecr.cn-north-1.amazonaws.com.cn"),
            Some((
                "cn-north-1".into(),
                "https://api.ecr.cn-north-1.amazonaws.com.cn".into()
            ))
        );
        for other in [
            "12345.dkr.ecr.eu-west-1.amazonaws.com",
            "123456789012.dkr.ecr..amazonaws.com",
            "123456789012.dkr.ecr.eu-west-1.example.com",
            "123456789012.dkr.ecr.EU.amazonaws.com",
            "ghcr.io",
        ] {
            assert_eq!(ecr_api(other), None, "{other}");
        }
    }

    /// The ECR stand-in: checks the target and the signature (recomputed with the same key),
    /// answers a password for `AWS` that ends in two hours.
    async fn ecr(
        State(seen): State<Arc<Mutex<Vec<String>>>>,
        headers: HeaderMap,
        body: String,
    ) -> Response {
        let date = header(&headers, "x-amz-date");
        let signed = [
            ("content-type".to_owned(), header(&headers, "content-type")),
            ("host".to_owned(), header(&headers, "host")),
            ("x-amz-date".to_owned(), date.clone()),
            ("x-amz-target".to_owned(), header(&headers, "x-amz-target")),
        ];
        let expected = sigv4::Credentials {
            access_key: "AKIAEXAMPLE",
            secret_key: "the-secret-key",
            region: "eu-west-1",
        }
        .authorization_for(
            "ecr",
            &sigv4::Request {
                method: "POST",
                path: "/",
                query: &[],
                headers: &signed,
                payload_sha256: &sigv4::sha256_hex(body.as_bytes()),
            },
            &date,
        );
        seen.lock().unwrap().push(header(&headers, "x-amz-target"));
        if header(&headers, "authorization") != expected {
            return (
                StatusCode::FORBIDDEN,
                axum::Json(json!({ "__type": "InvalidSignatureException" })),
            )
                .into_response();
        }
        let ends = OffsetDateTime::now_utc().unix_timestamp() + 7200;
        #[allow(clippy::cast_precision_loss, reason = "a test timestamp")]
        let ends = ends as f64;
        axum::Json(json!({ "authorizationData": [{
            "authorizationToken": base64::engine::general_purpose::STANDARD.encode("AWS:ecr-password"),
            "expiresAt": ends,
            "proxyEndpoint": "https://123456789012.dkr.ecr.eu-west-1.amazonaws.com",
        }] }))
        .into_response()
    }

    #[tokio::test]
    async fn an_ecr_grant_is_a_password_minted_with_the_access_key() {
        let seen: Arc<Mutex<Vec<String>>> = Arc::default();
        let api = serve(
            Router::new()
                .route("/", post(ecr))
                .with_state(Arc::clone(&seen)),
        )
        .await;
        let grants = |secret: &str| Ecr {
            http: reqwest::Client::new(),
            registry: "123456789012.dkr.ecr.eu-west-1.amazonaws.com".into(),
            region: "eu-west-1".into(),
            api: api.clone(),
            credential: Credential {
                username: "AKIAEXAMPLE".into(),
                secret: secret.into(),
            },
        };
        let before = OffsetDateTime::now_utc();
        let grant = grants("the-secret-key")
            .grant(&scopes(), Duration::from_secs(600))
            .await
            .unwrap();
        assert_eq!(grant.username, "AWS");
        assert_eq!(grant.secret, GrantSecret::Password("ecr-password".into()));
        assert_eq!(
            grant.registry,
            "123456789012.dkr.ecr.eu-west-1.amazonaws.com"
        );
        assert_eq!(grant.scopes, scopes());
        assert!(
            grant.expires_at <= before + time::Duration::seconds(601),
            "as asked"
        );
        assert_eq!(
            seen.lock().unwrap().as_slice(),
            ["AmazonEC2ContainerRegistry_V20150921.GetAuthorizationToken"]
        );
        let refused = grants("another-secret")
            .grant(&scopes(), Duration::from_secs(600))
            .await
            .unwrap_err();
        assert!(
            matches!(&refused, RegistryError::Denied(why) if why.contains("InvalidSignatureException")),
            "{refused}"
        );
    }

    fn rsa_pem() -> String {
        use aws_lc_rs::encoding::AsDer as _;
        let pair = aws_lc_rs::rsa::KeyPair::generate(aws_lc_rs::rsa::KeySize::Rsa2048).unwrap();
        format!(
            "-----BEGIN PRIVATE KEY-----\n{}\n-----END PRIVATE KEY-----\n",
            base64::engine::general_purpose::STANDARD.encode(pair.as_der().unwrap().as_ref())
        )
    }

    #[derive(Clone)]
    struct Google {
        jwk: Value,
        seen: Arc<Mutex<Vec<Value>>>,
    }

    /// A stand-in for the Google token service: checks the assertion's signature and claims.
    async fn google(State(g): State<Google>, body: String) -> Response {
        let form = sigv4::parse_query(&body);
        let field = |name: &str| {
            form.iter()
                .find(|(k, _)| k == name)
                .map(|(_, v)| v.clone())
                .unwrap_or_default()
        };
        let Some(jws) = ever_one_crypto::jws::CompactJws::parse(&field("assertion")) else {
            return StatusCode::BAD_REQUEST.into_response();
        };
        if field("grant_type") != "urn:ietf:params:oauth:grant-type:jwt-bearer"
            || !jws.verified_by(std::slice::from_ref(&g.jwk))
        {
            return StatusCode::BAD_REQUEST.into_response();
        }
        g.seen.lock().unwrap().push(jws.claims.clone());
        axum::Json(json!({ "access_token": "ya29.google-token", "expires_in": 300, "token_type": "Bearer" }))
            .into_response()
    }

    #[tokio::test]
    async fn an_artifact_registry_grant_is_an_access_token_of_the_service_account() {
        let pem = rsa_pem();
        let jwk = ever_one_crypto::RsaSigner::from_pem(&pem)
            .unwrap()
            .public_jwk();
        let seen: Arc<Mutex<Vec<Value>>> = Arc::default();
        let token_url = serve(
            Router::new()
                .route("/token", post(google))
                .with_state(Google {
                    jwk,
                    seen: Arc::clone(&seen),
                }),
        )
        .await;
        let file = json!({
            "type": "service_account",
            "client_email": "builder@acme.iam.gserviceaccount.com",
            "private_key": pem,
            "token_uri": "https://elsewhere.example/token",
        })
        .to_string();
        let key = AccountKey::from_credential(&Credential {
            username: "_json_key_base64".into(),
            secret: base64::engine::general_purpose::STANDARD.encode(&file),
        })
        .unwrap();
        let grants = Gar {
            http: reqwest::Client::new(),
            registry: "europe-docker.pkg.dev".into(),
            token_url: format!("{token_url}/token"),
            key,
        };
        let before = OffsetDateTime::now_utc();
        let grant = grants
            .grant(&scopes(), Duration::from_secs(3600))
            .await
            .unwrap();
        assert_eq!(grant.username, "oauth2accesstoken");
        assert_eq!(
            grant.secret,
            GrantSecret::Password("ya29.google-token".into())
        );
        assert!(
            grant.expires_at <= before + time::Duration::seconds(301),
            "no longer than the token: {}",
            grant.expires_at
        );
        let claims = seen.lock().unwrap()[0].clone();
        assert_eq!(claims["iss"], "builder@acme.iam.gserviceaccount.com");
        assert_eq!(
            claims["aud"], "https://oauth2.googleapis.com/token",
            "never the key file's token_uri"
        );
        assert_eq!(
            claims["scope"],
            "https://www.googleapis.com/auth/cloud-platform"
        );
    }

    fn jwt(exp: i64) -> String {
        let part =
            |v: Value| base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(v.to_string());
        format!(
            "{}.{}.signature",
            part(json!({ "alg": "RS256", "typ": "JWT" })),
            part(json!({ "exp": exp, "access": [] }))
        )
    }

    /// The ACR token service stand-in: the service principal by basic authentication, the
    /// scopes asked kept.
    async fn acr(
        State(seen): State<Arc<Mutex<Vec<String>>>>,
        Query(query): Query<Vec<(String, String)>>,
        headers: HeaderMap,
    ) -> Response {
        let expected = format!(
            "Basic {}",
            base64::engine::general_purpose::STANDARD.encode("app-id:sp-secret")
        );
        if header(&headers, "authorization") != expected {
            return StatusCode::UNAUTHORIZED.into_response();
        }
        seen.lock()
            .unwrap()
            .extend(query.iter().map(|(k, v)| format!("{k}={v}")));
        let exp = OffsetDateTime::now_utc().unix_timestamp() + 120;
        axum::Json(json!({ "access_token": jwt(exp) })).into_response()
    }

    #[tokio::test]
    async fn an_acr_grant_is_a_token_of_the_registry_for_exactly_its_scopes() {
        let seen: Arc<Mutex<Vec<String>>> = Arc::default();
        let base = serve(
            Router::new()
                .route("/oauth2/token", get(acr))
                .with_state(Arc::clone(&seen)),
        )
        .await;
        let grants = |secret: &str| Acr {
            http: reqwest::Client::new(),
            registry: "acme.azurecr.io".into(),
            base: base.clone(),
            credential: Credential {
                username: "app-id".into(),
                secret: secret.into(),
            },
        };
        let before = OffsetDateTime::now_utc();
        let grant = grants("sp-secret")
            .grant(&scopes(), Duration::from_secs(3600))
            .await
            .unwrap();
        let GrantSecret::Token(token) = &grant.secret else {
            panic!("a token grant: {grant:?}")
        };
        assert!(token_end(token).is_some());
        assert!(
            grant.expires_at <= before + time::Duration::seconds(121),
            "no longer than the token: {}",
            grant.expires_at
        );
        assert_eq!(
            seen.lock().unwrap().as_slice(),
            [
                "service=acme.azurecr.io",
                "scope=repository:acme/web:pull,push"
            ]
        );
        let refused = grants("wrong")
            .grant(&scopes(), Duration::from_secs(60))
            .await
            .unwrap_err();
        assert!(matches!(refused, RegistryError::Denied(_)), "{refused}");
    }
}
