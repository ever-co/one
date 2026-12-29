//! The identity token an app gets with each request (S2 section 4).

use serde::Serialize;

use crate::Core;
use crate::flow::{Flow, Go};
use crate::io::Millis;
use crate::policy::App;
use crate::session::Session;
use crate::text::{Hash, b64};

/// How long a token is good for, in seconds.
const GOOD_FOR_S: u64 = 120;
/// How long one token serves the same session and app.
const REUSED: Millis = 30_000;
const MOST: usize = 10_000;

/// A token that may be sent again.
pub(crate) struct Token {
    text: String,
    made_at: Millis,
    pub(crate) key: String,
}

/// What a token was made for. The roles belong to it: they can change with the policy, and within one when
/// a grant ends.
#[derive(PartialEq, Eq, Hash)]
pub(crate) struct TokenFor {
    pub(crate) session: Option<Hash>,
    app: String,
    environment: String,
    roles: Vec<String>,
}

#[derive(Serialize)]
struct Header<'a> {
    alg: &'a str,
    typ: &'a str,
    kid: &'a str,
}

#[derive(Serialize)]
struct Claims<'a> {
    iss: String,
    aud: String,
    sub: &'a str,
    kind: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    release: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    email: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    email_verified: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    name: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    picture: Option<&'a str>,
    roles: &'a [String],
    wks: &'a str,
    env: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    sid: Option<&'a str>,
    iat: u64,
    nbf: u64,
    exp: u64,
    jti: String,
}

impl Core {
    /// The token for this request: of a person with their roles, or of `nobody`.
    pub(crate) fn identity(
        &mut self,
        flow: &Flow,
        app: &App,
        who: Option<(&Session, &[String])>,
        preview: Option<&(crate::Person, Vec<String>)>,
    ) -> Go<String> {
        if let crate::Event::Probe(order) = &flow.event {
            let Some((release, expires)) = order.service_release() else {
                return Err(crate::pages::Code::NoAccess.into());
            };
            let key = self.signing_key(flow)?;
            let now = flow.now / 1000;
            let claims = Claims {
                iss: self.origin(&self.settings.home),
                aud: format!("app:{}:{}", app.id, app.environment),
                sub: "svc_probe",
                kind: "service",
                release: Some(&release),
                email: None,
                email_verified: None,
                name: None,
                picture: None,
                roles: &["user".to_owned()],
                wks: &self.settings.workspace,
                env: &app.environment,
                sid: None,
                iat: now,
                nbf: now,
                exp: expires,
                jti: flow.random("jti").to_string(),
            };
            return token(flow, &key, &claims);
        }
        let wanted = TokenFor {
            session: who.map(|(session, _)| session.hash),
            app: app.id.clone(),
            environment: app.environment.clone(),
            roles: who.map_or_else(Vec::new, |(_, roles)| roles.to_vec()),
        };
        let key = self.signing_key(flow)?;
        if preview.is_none()
            && let Some(token) = self.tokens.get(&wanted)
            && flow.now.saturating_sub(token.made_at) < REUSED
            && self.keys.holds(&token.key)
        {
            return Ok(token.text.clone());
        }
        let now = flow.now.div_euclid(1000);
        let person = who
            .map(|(session, _)| &session.person)
            .or_else(|| preview.map(|(person, _)| person));
        let email = person.and_then(|p| p.email.as_deref());
        let claims = Claims {
            iss: self.origin(&self.settings.home),
            aud: format!("app:{}:{}", app.id, app.environment),
            sub: person.map_or("nobody", |p| &p.id),
            kind: if person.is_some() { "person" } else { "nobody" },
            release: None,
            email,
            email_verified: email.and(person).map(|p| p.email_verified),
            name: person.and_then(|p| p.name.as_deref()),
            picture: person.and_then(|p| p.picture.as_deref()),
            roles: who
                .map(|(_, roles)| roles)
                .or_else(|| preview.map(|(_, roles)| roles.as_slice()))
                .unwrap_or_default(),
            wks: &self.settings.workspace,
            env: &app.environment,
            sid: who.map(|(session, _)| session.sid.as_str()),
            iat: now,
            nbf: now,
            exp: now.saturating_add(GOOD_FOR_S),
            jti: flow.random("jti").to_string(),
        };
        let text = token(flow, &key, &claims)?;
        // A test person has no session. Never cache their token under the visitor key.
        if preview.is_some() {
            return Ok(text);
        }
        if self.tokens.len() >= MOST {
            self.tokens.clear();
        }
        self.tokens.insert(
            wanted,
            Token {
                text: text.clone(),
                made_at: flow.now,
                key,
            },
        );
        Ok(text)
    }
}

fn token(flow: &Flow, key: &str, claims: &Claims<'_>) -> Go<String> {
    let header = Header {
        alg: "ES256",
        typ: "ever-identity+jwt",
        kid: key,
    };
    let part = |json: serde_json::Result<Vec<u8>>| {
        json.map(|json| b64(&json))
            .map_err(|_| crate::pages::Code::Fault)
    };
    let unsigned = format!(
        "{}.{}",
        part(serde_json::to_vec(&header))?,
        part(serde_json::to_vec(claims))?
    );
    Ok(format!("{unsigned}.{}", b64(flow.sign(key, &unsigned)?)))
}
