//! OpenID Connect against a team's own identity provider (spec 011 D10, D11): discovery that
//! checks the issuer, an authorize URL with a nonce and PKCE, the code exchange with the
//! configured client authentication, and the ID token's claims checked one by one.
//!
//! Every call goes through the public-only client (`ever_one_outbound::public`): the issuer and
//! every endpoint it names are customer input. The ID token arrives straight from the token
//! endpoint over TLS, so its claims are validated and its signature is not (OIDC Core §3.1.3.7(6);
//! the keys would come from the same issuer-controlled host). People see coarse reasons only.

use std::fmt;

use base64::Engine as _;
use base64::engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD};
use ever_one_outbound::public::{self, PublicError};
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// The most an issuer's discovery document, token answer or userinfo may weigh.
pub const MAX_ANSWER: usize = 64 * 1024;

/// Why an OIDC step was refused, in words a person can act on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OidcError {
    /// The call itself failed (unreachable, private address, timed out, redirected, too large).
    Fetch(PublicError),
    /// The discovery document names another issuer than the one configured.
    IssuerMismatch,
    /// Not a usable discovery document (or an endpoint in it is not an https URL).
    NotDiscovery,
    /// The issuer does not offer PKCE with S256.
    NoPkce,
    /// The token endpoint refused the code (or answered without an ID token).
    CodeRefused,
    /// The ID token (or userinfo) failed a check; the reason code goes to the security log.
    BadToken(&'static str),
}

impl fmt::Display for OidcError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Fetch(e) => write!(f, "the identity provider could not be reached: {e}"),
            Self::IssuerMismatch => {
                f.write_str("the identity provider says it is a different issuer")
            }
            Self::NotDiscovery => f.write_str(
                "the issuer URL does not serve a valid OpenID Connect discovery document",
            ),
            Self::NoPkce => f.write_str("the identity provider does not support PKCE (S256)"),
            Self::CodeRefused => f.write_str("the identity provider refused the sign-in"),
            Self::BadToken(_) => f.write_str("the identity provider's answer did not check out"),
        }
    }
}

impl std::error::Error for OidcError {}

impl From<PublicError> for OidcError {
    fn from(e: PublicError) -> Self {
        Self::Fetch(e)
    }
}

/// What discovery found: the endpoints and what the issuer supports.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Metadata {
    /// The issuer, exactly as configured (and as the document names itself).
    pub issuer: String,
    /// Where the browser goes.
    pub authorization_endpoint: String,
    /// Where the code is exchanged.
    pub token_endpoint: String,
    /// Where the address is read when the ID token has none.
    pub userinfo_endpoint: Option<String>,
    /// The ID token algorithms it signs with (`none` never counts).
    pub signing_algs: Vec<String>,
    /// RFC 9207: the issuer adds `iss` to its authorization response.
    pub iss_param_supported: bool,
}

/// Reads and checks a discovery document (OIDC Discovery §4.3): it must name `issuer` exactly,
/// its endpoints must pass the public URL rules, and PKCE must be S256 when it says what it offers.
///
/// # Errors
/// [`OidcError`] with a coarse reason.
pub async fn discover(
    http: &reqwest::Client,
    issuer: &str,
    loopback: bool,
    allow_private: bool,
) -> Result<Metadata, OidcError> {
    public::check_url(issuer, loopback, allow_private)?;
    let url = format!(
        "{}/.well-known/openid-configuration",
        issuer.trim_end_matches('/')
    );
    let response = http
        .get(&url)
        .header(reqwest::header::ACCEPT, "application/json")
        .send()
        .await
        .map_err(|e| public::reason(&e))?;
    if !response.status().is_success() && !response.status().is_redirection() {
        return Err(OidcError::NotDiscovery);
    }
    let body = public::read_capped(response, MAX_ANSWER).await?;
    metadata_from(issuer, &body, loopback, allow_private)
}

/// The checks of [`discover`] on a document already read.
///
/// # Errors
/// [`OidcError`] with a coarse reason.
pub fn metadata_from(
    issuer: &str,
    body: &[u8],
    loopback: bool,
    allow_private: bool,
) -> Result<Metadata, OidcError> {
    let doc: Value = serde_json::from_slice(body).map_err(|_| OidcError::NotDiscovery)?;
    let text = |k: &str| doc.get(k).and_then(Value::as_str);
    if text("issuer") != Some(issuer) {
        return Err(OidcError::IssuerMismatch);
    }
    let endpoint = |k: &str| -> Result<String, OidcError> {
        let raw = text(k).ok_or(OidcError::NotDiscovery)?;
        public::check_url(raw, loopback, allow_private).map_err(|_| OidcError::NotDiscovery)?;
        Ok(raw.to_owned())
    };
    let authorization_endpoint = endpoint("authorization_endpoint")?;
    let token_endpoint = endpoint("token_endpoint")?;
    let userinfo_endpoint = match text("userinfo_endpoint") {
        Some(_) => Some(endpoint("userinfo_endpoint")?),
        None => None,
    };
    if let Some(methods) = doc
        .get("code_challenge_methods_supported")
        .and_then(Value::as_array)
        && !methods.iter().any(|m| m.as_str() == Some("S256"))
    {
        return Err(OidcError::NoPkce);
    }
    let signing_algs = doc
        .get("id_token_signing_alg_values_supported")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(Value::as_str)
                .filter(|alg| !alg.eq_ignore_ascii_case("none"))
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default();
    Ok(Metadata {
        issuer: issuer.to_owned(),
        authorization_endpoint,
        token_endpoint,
        userinfo_endpoint,
        signing_algs,
        iss_param_supported: doc
            .get("authorization_response_iss_parameter_supported")
            .and_then(Value::as_bool)
            .unwrap_or(false),
    })
}

/// What the authorize URL carries.
#[derive(Debug, Clone, Copy)]
pub struct Authorize<'a> {
    /// The client id at the issuer.
    pub client_id: &'a str,
    /// This config's own callback.
    pub redirect_uri: &'a str,
    /// The flow's state (its hash is stored).
    pub state: &'a str,
    /// The nonce the ID token must echo.
    pub nonce: &'a str,
    /// The PKCE S256 challenge.
    pub challenge: &'a str,
    /// An address the person typed, to skip the identity provider's account picker.
    pub login_hint: Option<&'a str>,
}

/// The URL the browser is sent to: code flow, `openid email profile`, state, nonce and PKCE.
#[must_use]
pub fn authorize_url(meta: &Metadata, a: &Authorize<'_>) -> String {
    let Ok(mut url) = url::Url::parse(&meta.authorization_endpoint) else {
        return meta.authorization_endpoint.clone();
    };
    {
        let mut q = url.query_pairs_mut();
        q.append_pair("response_type", "code")
            .append_pair("client_id", a.client_id)
            .append_pair("redirect_uri", a.redirect_uri)
            .append_pair("scope", "openid email profile")
            .append_pair("state", a.state)
            .append_pair("nonce", a.nonce)
            .append_pair("code_challenge", a.challenge)
            .append_pair("code_challenge_method", "S256");
        if let Some(hint) = a.login_hint {
            q.append_pair("login_hint", hint);
        }
    }
    url.into()
}

/// How the client authenticates at the token endpoint.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClientAuth<'a> {
    /// HTTP Basic with the secret (the default).
    Basic(&'a str),
    /// The secret in the form.
    Post(&'a str),
    /// A public client: PKCE only.
    None,
}

/// The token request's `Authorization` header (if any) and form, for `auth` (RFC 6749 §2.3.1:
/// the id and secret are form-encoded before Basic).
#[must_use]
pub fn token_request(
    client_id: &str,
    auth: ClientAuth<'_>,
    code: &str,
    verifier: &str,
    redirect_uri: &str,
) -> (Option<String>, Vec<(String, String)>) {
    let mut form = vec![
        ("grant_type".to_owned(), "authorization_code".to_owned()),
        ("code".to_owned(), code.to_owned()),
        ("redirect_uri".to_owned(), redirect_uri.to_owned()),
        ("code_verifier".to_owned(), verifier.to_owned()),
    ];
    let basic = match auth {
        ClientAuth::Basic(secret) => {
            let enc =
                |s: &str| url::form_urlencoded::byte_serialize(s.as_bytes()).collect::<String>();
            Some(format!(
                "Basic {}",
                STANDARD.encode(format!("{}:{}", enc(client_id), enc(secret)))
            ))
        }
        ClientAuth::Post(secret) => {
            form.push(("client_id".to_owned(), client_id.to_owned()));
            form.push(("client_secret".to_owned(), secret.to_owned()));
            None
        }
        ClientAuth::None => {
            form.push(("client_id".to_owned(), client_id.to_owned()));
            None
        }
    };
    (basic, form)
}

/// What the token endpoint answered.
#[derive(Debug, Clone)]
pub struct TokenSet {
    /// The ID token (compact JWS).
    pub id_token: String,
    /// The access token, for userinfo.
    pub access_token: Option<String>,
}

/// Exchanges the code at the token endpoint with the same redirect URI and the PKCE verifier.
///
/// # Errors
/// [`OidcError::Fetch`], or [`OidcError::CodeRefused`] when it refuses or has no ID token.
pub async fn exchange(
    http: &reqwest::Client,
    meta: &Metadata,
    client_id: &str,
    auth: ClientAuth<'_>,
    code: &str,
    verifier: &str,
    redirect_uri: &str,
) -> Result<TokenSet, OidcError> {
    let (basic, form) = token_request(client_id, auth, code, verifier, redirect_uri);
    let mut request = http
        .post(&meta.token_endpoint)
        .header(reqwest::header::ACCEPT, "application/json")
        .form(&form);
    if let Some(basic) = basic {
        request = request.header(reqwest::header::AUTHORIZATION, basic);
    }
    let response = request.send().await.map_err(|e| public::reason(&e))?;
    let ok = response.status().is_success();
    let body = public::read_capped(response, MAX_ANSWER).await?;
    if !ok {
        return Err(OidcError::CodeRefused);
    }
    let answer: Value = serde_json::from_slice(&body).map_err(|_| OidcError::CodeRefused)?;
    let id_token = answer
        .get("id_token")
        .and_then(Value::as_str)
        .ok_or(OidcError::CodeRefused)?
        .to_owned();
    Ok(TokenSet {
        id_token,
        access_token: answer
            .get("access_token")
            .and_then(Value::as_str)
            .map(str::to_owned),
    })
}

/// The claims of an ID token that matter here.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IdTokenClaims {
    /// The JWS header's `alg`.
    pub alg: String,
    /// Issuer.
    pub iss: String,
    /// Subject: the identity, unique within this config (spec 011 I1).
    pub sub: String,
    /// Audiences.
    pub aud: Vec<String>,
    /// Authorized party.
    pub azp: Option<String>,
    /// Expiry (unix seconds).
    pub exp: i64,
    /// Issued at (unix seconds).
    pub iat: i64,
    /// The nonce echoed back.
    pub nonce: Option<String>,
    /// The address the identity provider asserts.
    pub email: Option<String>,
    /// Whether it says the address is verified.
    pub email_verified: Option<bool>,
    /// A display name.
    pub name: Option<String>,
    /// Every claim as sent, for claims a caller names itself (a groups claim, spec 044 / H23).
    claims: serde_json::Map<String, Value>,
}

fn segment(raw: &str) -> Option<Value> {
    serde_json::from_slice(&URL_SAFE_NO_PAD.decode(raw.trim_end_matches('=')).ok()?).ok()
}

/// `true`, `"true"` (some providers send a string) or nothing.
fn verified(v: Option<&Value>) -> Option<bool> {
    match v? {
        Value::Bool(b) => Some(*b),
        Value::String(s) => Some(s.eq_ignore_ascii_case("true")),
        _ => None,
    }
}

impl IdTokenClaims {
    /// Reads a compact JWS's header and claims (the signature is not checked: see the module).
    ///
    /// # Errors
    /// [`OidcError::BadToken`] for anything that is not a three-part JWS with JSON claims.
    pub fn parse(token: &str) -> Result<Self, OidcError> {
        let mut parts = token.split('.');
        let (Some(header), Some(payload), Some(_), None) =
            (parts.next(), parts.next(), parts.next(), parts.next())
        else {
            return Err(OidcError::BadToken("malformed"));
        };
        let header = segment(header).ok_or(OidcError::BadToken("malformed"))?;
        let claims = segment(payload).ok_or(OidcError::BadToken("malformed"))?;
        let text = |k: &str| claims.get(k).and_then(Value::as_str).map(str::to_owned);
        let aud = match claims.get("aud") {
            Some(Value::String(a)) => vec![a.clone()],
            Some(Value::Array(a)) => a
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect(),
            _ => Vec::new(),
        };
        Ok(Self {
            alg: header
                .get("alg")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned(),
            iss: text("iss").unwrap_or_default(),
            sub: text("sub").unwrap_or_default(),
            aud,
            azp: text("azp"),
            exp: claims.get("exp").and_then(Value::as_i64).unwrap_or(0),
            iat: claims.get("iat").and_then(Value::as_i64).unwrap_or(0),
            nonce: text("nonce"),
            email: text("email"),
            email_verified: verified(claims.get("email_verified")),
            name: text("name"),
            claims: claims.as_object().cloned().unwrap_or_default(),
        })
    }

    /// One claim as sent, by name.
    #[must_use]
    pub fn claim(&self, name: &str) -> Option<&Value> {
        self.claims.get(name)
    }

    /// The checks of OIDC Core §3.1.3.7: the issuer exactly; `client_id` among the audiences
    /// (and the authorized party when there are several); not expired (60 s of skew), not issued
    /// in the future (5 min); the flow's nonce; an algorithm the issuer signs with, never `none`;
    /// a `sub` of 1 to 255 characters.
    ///
    /// # Errors
    /// [`OidcError::BadToken`] naming the failed check (for the security log only).
    pub fn validate(
        &self,
        meta: &Metadata,
        client_id: &str,
        nonce: &str,
        now: i64,
    ) -> Result<(), OidcError> {
        if self.iss != meta.issuer {
            return Err(OidcError::BadToken("iss"));
        }
        if !self.aud.iter().any(|a| a == client_id) {
            return Err(OidcError::BadToken("aud"));
        }
        if self.aud.len() > 1 && self.azp.as_deref() != Some(client_id) {
            return Err(OidcError::BadToken("azp"));
        }
        if self.exp <= now - 60 {
            return Err(OidcError::BadToken("exp"));
        }
        if self.iat >= now + 300 {
            return Err(OidcError::BadToken("iat"));
        }
        if self.nonce.as_deref() != Some(nonce) {
            return Err(OidcError::BadToken("nonce"));
        }
        if self.alg.is_empty()
            || self.alg.eq_ignore_ascii_case("none")
            || (!meta.signing_algs.is_empty() && !meta.signing_algs.contains(&self.alg))
        {
            return Err(OidcError::BadToken("alg"));
        }
        if self.sub.is_empty() || self.sub.chars().count() > 255 {
            return Err(OidcError::BadToken("sub"));
        }
        Ok(())
    }
}

/// The address from userinfo, which must name the same `sub` (OIDC Core §5.3.2):
/// `(email, email_verified, name)`.
///
/// # Errors
/// [`OidcError`] when it cannot be read or names another subject.
pub async fn userinfo(
    http: &reqwest::Client,
    meta: &Metadata,
    access_token: &str,
    expected_sub: &str,
) -> Result<(Option<String>, Option<bool>, Option<String>), OidcError> {
    let Some(endpoint) = &meta.userinfo_endpoint else {
        return Ok((None, None, None));
    };
    let response = http
        .get(endpoint)
        .bearer_auth(access_token)
        .header(reqwest::header::ACCEPT, "application/json")
        .send()
        .await
        .map_err(|e| public::reason(&e))?;
    let ok = response.status().is_success();
    let body = public::read_capped(response, MAX_ANSWER).await?;
    if !ok {
        return Err(OidcError::BadToken("userinfo"));
    }
    let info: Value = serde_json::from_slice(&body).map_err(|_| OidcError::BadToken("userinfo"))?;
    if info.get("sub").and_then(Value::as_str) != Some(expected_sub) {
        return Err(OidcError::BadToken("userinfo_sub"));
    }
    let text = |k: &str| info.get(k).and_then(Value::as_str).map(str::to_owned);
    Ok((
        text("email"),
        verified(info.get("email_verified")),
        text("name"),
    ))
}

#[cfg(test)]
mod tests {
    use base64::Engine as _;
    use base64::engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD};
    use serde_json::json;

    use super::{
        Authorize, ClientAuth, IdTokenClaims, Metadata, OidcError, authorize_url, metadata_from,
        token_request,
    };

    const ISSUER: &str = "https://idp.example.com/acme";

    fn meta() -> Metadata {
        metadata_from(
            ISSUER,
            json!({
                "issuer": ISSUER,
                "authorization_endpoint": "https://idp.example.com/acme/authorize",
                "token_endpoint": "https://idp.example.com/acme/token",
                "userinfo_endpoint": "https://idp.example.com/acme/userinfo",
                "id_token_signing_alg_values_supported": ["RS256", "none"],
                "code_challenge_methods_supported": ["S256"],
            })
            .to_string()
            .as_bytes(),
            false,
            false,
        )
        .unwrap()
    }

    fn token(header: &serde_json::Value, claims: &serde_json::Value) -> String {
        let enc = |v: &serde_json::Value| URL_SAFE_NO_PAD.encode(v.to_string());
        format!("{}.{}.sig", enc(header), enc(claims))
    }

    #[test]
    fn discovery_must_name_the_configured_issuer() {
        let m = meta();
        assert_eq!(m.signing_algs, ["RS256"], "`none` never counts");
        let doc = |issuer: &str, token: &str| {
            json!({ "issuer": issuer, "authorization_endpoint": "https://idp.example.com/a",
                    "token_endpoint": token })
            .to_string()
        };
        assert_eq!(
            metadata_from(
                ISSUER,
                doc("https://evil.example.com", "https://idp.example.com/t").as_bytes(),
                false,
                false
            ),
            Err(OidcError::IssuerMismatch)
        );
        assert_eq!(
            metadata_from(
                ISSUER,
                doc(&format!("{ISSUER}/"), "https://idp.example.com/t").as_bytes(),
                false,
                false
            ),
            Err(OidcError::IssuerMismatch),
            "exactly, trailing slash included"
        );
        assert_eq!(
            metadata_from(
                ISSUER,
                doc(ISSUER, "http://idp.example.com/t").as_bytes(),
                false,
                false
            ),
            Err(OidcError::NotDiscovery),
            "every endpoint is https"
        );
        assert_eq!(
            metadata_from(
                ISSUER,
                doc(ISSUER, "https://10.0.0.1/t").as_bytes(),
                false,
                false
            ),
            Err(OidcError::NotDiscovery),
            "and public"
        );
        assert_eq!(
            metadata_from(ISSUER, b"not json", false, false),
            Err(OidcError::NotDiscovery)
        );
        let plain = json!({ "issuer": ISSUER, "authorization_endpoint": "https://idp.example.com/a",
                            "token_endpoint": "https://idp.example.com/t",
                            "code_challenge_methods_supported": ["plain"] });
        assert_eq!(
            metadata_from(ISSUER, plain.to_string().as_bytes(), false, false),
            Err(OidcError::NoPkce)
        );
    }

    #[test]
    fn the_authorize_url_carries_nonce_pkce_and_login_hint() {
        let url = authorize_url(
            &meta(),
            &Authorize {
                client_id: "one",
                redirect_uri: "https://app.example.com/v1/sso-oidc/callback/c1",
                state: "st",
                nonce: "nn",
                challenge: "ch",
                login_hint: Some("ann@acme.com"),
            },
        );
        let parsed = url::Url::parse(&url).unwrap();
        let q: std::collections::BTreeMap<String, String> =
            parsed.query_pairs().into_owned().collect();
        assert_eq!(q["response_type"], "code");
        assert_eq!(q["scope"], "openid email profile");
        assert_eq!(q["state"], "st");
        assert_eq!(q["nonce"], "nn");
        assert_eq!(q["code_challenge"], "ch");
        assert_eq!(q["code_challenge_method"], "S256");
        assert_eq!(q["login_hint"], "ann@acme.com");
        assert_eq!(
            q["redirect_uri"],
            "https://app.example.com/v1/sso-oidc/callback/c1"
        );
    }

    #[test]
    fn client_auth_basic_post_or_none() {
        let (basic, form) = token_request("my id", ClientAuth::Basic("s:cr"), "c", "v", "r");
        assert_eq!(
            basic.as_deref(),
            Some(format!("Basic {}", STANDARD.encode("my+id:s%3Acr")).as_str())
        );
        assert!(!form.iter().any(|(k, _)| k == "client_secret"));
        let (basic, form) = token_request("id", ClientAuth::Post("sec"), "c", "v", "r");
        assert!(basic.is_none());
        assert!(form.contains(&("client_secret".into(), "sec".into())));
        assert!(form.contains(&("client_id".into(), "id".into())));
        let (basic, form) = token_request("id", ClientAuth::None, "c", "v", "r");
        assert!(basic.is_none());
        assert!(!form.iter().any(|(k, _)| k == "client_secret"));
        assert!(form.contains(&("code_verifier".into(), "v".into())));
    }

    #[test]
    fn id_token_claims_iss_aud_azp_exp_iat_nonce() {
        let now = 1_800_000_000;
        let header = json!({ "alg": "RS256" });
        let good = json!({ "iss": ISSUER, "sub": "u1", "aud": "one", "exp": now + 600,
                           "iat": now, "nonce": "n", "email": "ann@acme.com",
                           "email_verified": "true" });
        let claims = IdTokenClaims::parse(&token(&header, &good)).unwrap();
        assert_eq!(claims.validate(&meta(), "one", "n", now), Ok(()));
        assert_eq!(claims.email_verified, Some(true));
        let check = |patch: serde_json::Value| {
            let mut c = good.clone();
            for (k, v) in patch.as_object().unwrap() {
                c[k] = v.clone();
            }
            IdTokenClaims::parse(&token(&header, &c))
                .unwrap()
                .validate(&meta(), "one", "n", now)
        };
        assert_eq!(
            check(json!({ "iss": "https://idp.example.com/other" })),
            Err(OidcError::BadToken("iss"))
        );
        assert_eq!(
            check(json!({ "aud": "another" })),
            Err(OidcError::BadToken("aud"))
        );
        assert_eq!(
            check(json!({ "aud": ["one", "two"] })),
            Err(OidcError::BadToken("azp"))
        );
        assert_eq!(
            check(json!({ "aud": ["one", "two"], "azp": "one" })),
            Ok(())
        );
        assert_eq!(
            check(json!({ "exp": now - 61 })),
            Err(OidcError::BadToken("exp"))
        );
        assert_eq!(
            check(json!({ "iat": now + 301 })),
            Err(OidcError::BadToken("iat"))
        );
        assert_eq!(
            check(json!({ "nonce": "other" })),
            Err(OidcError::BadToken("nonce"))
        );
        assert_eq!(check(json!({ "sub": "" })), Err(OidcError::BadToken("sub")));
        assert_eq!(
            check(json!({ "sub": "x".repeat(256) })),
            Err(OidcError::BadToken("sub"))
        );
        let mut no_nonce = good.clone();
        no_nonce.as_object_mut().unwrap().remove("nonce");
        assert_eq!(
            IdTokenClaims::parse(&token(&header, &no_nonce))
                .unwrap()
                .validate(&meta(), "one", "n", now),
            Err(OidcError::BadToken("nonce"))
        );
    }

    #[test]
    fn alg_none_and_malformed_tokens_are_refused() {
        let now = 1_800_000_000;
        let claims = json!({ "iss": ISSUER, "sub": "u1", "aud": "one", "exp": now + 600,
                             "iat": now, "nonce": "n" });
        for alg in ["none", "NONE", "HS512", ""] {
            let parsed = IdTokenClaims::parse(&token(&json!({ "alg": alg }), &claims)).unwrap();
            assert_eq!(
                parsed.validate(&meta(), "one", "n", now),
                Err(OidcError::BadToken("alg")),
                "{alg}"
            );
        }
        for bad in ["", "a.b", "a.b.c.d", "!!.@@.##"] {
            assert_eq!(
                IdTokenClaims::parse(bad),
                Err(OidcError::BadToken("malformed")),
                "{bad}"
            );
        }
    }
}
