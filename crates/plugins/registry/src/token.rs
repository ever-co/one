//! The built-in registry's token server (spec 032 decision 27, A-H11-11): `GET
//! /v1/registry/token`, the distribution token protocol.
//!
//! A person signs in with a personal API key as the password (`docker login`). The token names
//! the asked repositories of the key's workspace that the key's role allows: pull for
//! `registry:read`, pull and push for `registry:push`. Any other repository is left out (the
//! protocol's answer: a token with fewer actions, not a refusal). Tokens are RS256, signed with
//! the installation's token key (config `token_key`, else `ONE_REGISTRY_TOKEN_KEY`), and valid 5
//! minutes.

use std::sync::Arc;
use std::time::Duration;

use ever_one_core::WorkspaceId;
use ever_one_crypto::RsaSigner;
use ever_one_image_registry_api::reference::check_repository;
use ever_one_image_registry_api::{
    GrantSecret, MAX_GRANT_TTL, RegistryError, RegistryGrant, RepoScope, ScopeAction, TokenMinter,
    repository_for,
};
use serde_json::{Value, json};
use time::OffsetDateTime;

/// How long a person's token is valid.
pub(crate) const TTL: Duration = Duration::from_mins(5);

/// `iat` and `nbf` are set this far back, so a registry whose clock is a little behind One's
/// accepts a fresh token.
const SKEW: Duration = Duration::from_secs(30);

/// The tokens' issuer (`iss`).
pub(crate) const ISSUER: &str = "ever-one";

/// At most this many scopes are read from one request.
pub(crate) const MAX_SCOPES: usize = 16;

/// What a person may do in their workspace's repositories.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Role {
    /// `registry:push`: pull and push.
    Push,
    /// `registry:read`: pull.
    Read,
    /// Neither.
    None,
}

impl Role {
    fn allows(self, action: ScopeAction) -> bool {
        match self {
            Self::Push => matches!(action, ScopeAction::Pull | ScopeAction::Push),
            Self::Read => action == ScopeAction::Pull,
            Self::None => false,
        }
    }
}

/// One scope of the request: `repository:<name>:<actions>` (`*` is every action). Any other
/// type (`registry:catalog:*`), an invalid name or no known action is `None`.
pub(crate) fn parse_scope(raw: &str) -> Option<RepoScope> {
    let (name, actions) = raw.strip_prefix("repository:")?.rsplit_once(':')?;
    check_repository(name).ok()?;
    let mut known = Vec::new();
    for action in actions.split(',').map(str::trim) {
        match action {
            "pull" => known.push(ScopeAction::Pull),
            "push" => known.push(ScopeAction::Push),
            "delete" => known.push(ScopeAction::Delete),
            "*" => known.extend([ScopeAction::Pull, ScopeAction::Push, ScopeAction::Delete]),
            _ => {}
        }
    }
    (!known.is_empty()).then(|| RepoScope::new(name, &known))
}

/// The repository prefix of `workspace` in the built-in registry: `[<namespace>/]<workspace>/`.
pub(crate) fn workspace_prefix(namespace: Option<&str>, workspace: WorkspaceId) -> String {
    let probe = repository_for(namespace, workspace, "x");
    probe.strip_suffix('x').unwrap_or(&probe).to_owned()
}

/// What `role` gets of `asked`: only a repository right under `prefix` (one resource's), only the
/// actions the role allows; `None` when nothing is left.
pub(crate) fn granted(asked: &RepoScope, prefix: &str, role: Role) -> Option<RepoScope> {
    let resource = asked.repository.strip_prefix(prefix)?;
    if resource.is_empty() || resource.contains('/') {
        return None;
    }
    let actions: Vec<ScopeAction> = asked
        .actions
        .iter()
        .copied()
        .filter(|a| role.allows(*a))
        .collect();
    (!actions.is_empty()).then(|| RepoScope::new(asked.repository.clone(), &actions))
}

/// The token's claims: `sub` is the account, `aud` the registry's service name, `access` the
/// granted scopes; valid [`TTL`].
pub(crate) fn claims(
    subject: &str,
    service: &str,
    access: &[RepoScope],
    now: OffsetDateTime,
    jti: &str,
) -> Value {
    claims_for(subject, service, access, now, jti, TTL)
}

/// [`claims`], valid `ttl`.
fn claims_for(
    subject: &str,
    service: &str,
    access: &[RepoScope],
    now: OffsetDateTime,
    jti: &str,
    ttl: Duration,
) -> Value {
    let issued = now - SKEW;
    let access: Vec<Value> = access
        .iter()
        .map(|s| {
            json!({
                "type": "repository",
                "name": s.repository,
                "actions": s.actions.iter().map(|a| a.as_str()).collect::<Vec<_>>(),
            })
        })
        .collect();
    json!({
        "iss": ISSUER,
        "sub": subject,
        "aud": service,
        "iat": issued.unix_timestamp(),
        "nbf": issued.unix_timestamp(),
        "exp": (now + ttl).unix_timestamp(),
        "jti": jti,
        "access": access,
    })
}

/// The built-in registry's grants for builders, agents and mirroring (the
/// [`RegistryTokens`](ever_one_image_registry_api::RegistryTokens) slot): tokens signed with the
/// token key, as people's are, for exactly the scopes asked, living as long as asked up to
/// [`MAX_GRANT_TTL`]: a build pushes with its grant when it ends.
pub(crate) struct Minter(pub(crate) Arc<RsaSigner>);

impl TokenMinter for Minter {
    fn mint(
        &self,
        service: &str,
        subject: &str,
        scopes: &[RepoScope],
        ttl: Duration,
    ) -> Result<RegistryGrant, RegistryError> {
        let now = OffsetDateTime::now_utc();
        let ttl = ttl.min(MAX_GRANT_TTL);
        let jti = ever_one_resources_api::ids::new_id("tok");
        let claims = claims_for(subject, service, scopes, now, &jti, ttl);
        let token = self
            .0
            .jwt(&claims)
            .map_err(|e| RegistryError::Failed(format!("signing a registry token: {e}")))?;
        Ok(RegistryGrant {
            registry: service.to_owned(),
            username: subject.to_owned(),
            secret: GrantSecret::Token(token),
            scopes: scopes.to_vec(),
            expires_at: now + ttl,
        })
    }
}

#[cfg(test)]
mod tests {
    use ever_one_core::WorkspaceId;
    use ever_one_image_registry_api::{RepoScope, ScopeAction};
    use time::OffsetDateTime;

    use super::{Role, claims, granted, parse_scope, workspace_prefix};

    fn ws() -> WorkspaceId {
        "01J8ZQ4V0R6YJ5Q3K2M1N0P9AB".parse().unwrap()
    }

    #[test]
    fn scopes_are_read_as_the_protocol_writes_them() {
        assert_eq!(
            parse_scope("repository:acme/web:pull,push"),
            Some(RepoScope::push("acme/web"))
        );
        assert_eq!(
            parse_scope("repository:acme/web:*").unwrap().actions,
            [ScopeAction::Pull, ScopeAction::Push, ScopeAction::Delete]
        );
        assert_eq!(
            parse_scope("repository:acme/web:pull,teleport"),
            Some(RepoScope::pull("acme/web"))
        );
        for refused in [
            "registry:catalog:*",
            "repository:acme/web",
            "repository:Acme/Web:pull",
            "repository::pull",
            "repository:acme/web:teleport",
        ] {
            assert_eq!(parse_scope(refused), None, "{refused}");
        }
    }

    #[test]
    fn a_person_gets_only_their_workspaces_repositories_as_their_role_allows() {
        let prefix = workspace_prefix(None, ws());
        assert_eq!(prefix, "01j8zq4v0r6yj5q3k2m1n0p9ab/");
        assert_eq!(
            workspace_prefix(Some("/Acme/"), ws()),
            "acme/01j8zq4v0r6yj5q3k2m1n0p9ab/"
        );
        let own = format!("{prefix}web");
        let every = RepoScope::new(
            own.clone(),
            &[ScopeAction::Pull, ScopeAction::Push, ScopeAction::Delete],
        );
        assert_eq!(
            granted(&every, &prefix, Role::Push),
            Some(RepoScope::push(own.clone())),
            "never delete"
        );
        assert_eq!(
            granted(&every, &prefix, Role::Read),
            Some(RepoScope::pull(own.clone()))
        );
        assert_eq!(granted(&every, &prefix, Role::None), None);
        assert_eq!(
            granted(
                &RepoScope::new(own, &[ScopeAction::Push]),
                &prefix,
                Role::Read
            ),
            None,
            "a reader asking push only gets nothing"
        );
        for other in [
            "01j8zq4v0r6yj5q3k2m1n0p9zz/web",
            "01j8zq4v0r6yj5q3k2m1n0p9ab",
            "01j8zq4v0r6yj5q3k2m1n0p9ab/web/deeper",
            "acme/01j8zq4v0r6yj5q3k2m1n0p9ab/web",
        ] {
            assert_eq!(
                granted(&RepoScope::push(other), &prefix, Role::Push),
                None,
                "{other}"
            );
        }
    }

    #[test]
    fn a_minted_grant_is_a_signed_token_for_exactly_its_scopes() {
        use ever_one_image_registry_api::{GrantSecret, TokenMinter as _};
        let pem = {
            use aws_lc_rs::encoding::AsDer as _;
            use base64::Engine as _;
            let pair = aws_lc_rs::rsa::KeyPair::generate(aws_lc_rs::rsa::KeySize::Rsa2048).unwrap();
            format!(
                "-----BEGIN PRIVATE KEY-----\n{}\n-----END PRIVATE KEY-----\n",
                base64::engine::general_purpose::STANDARD.encode(pair.as_der().unwrap().as_ref())
            )
        };
        let signer = std::sync::Arc::new(ever_one_crypto::RsaSigner::from_pem(&pem).unwrap());
        let minter = super::Minter(signer.clone());
        let scopes = [RepoScope::push("ws/web")];
        let before = OffsetDateTime::now_utc();
        let grant = minter
            .mint(
                "registry.test",
                "builder",
                &scopes,
                std::time::Duration::from_hours(2),
            )
            .unwrap();
        assert_eq!(grant.registry, "registry.test");
        assert_eq!(grant.scopes, scopes);
        assert!(
            grant.expires_at <= before + time::Duration::seconds(3601),
            "at most an hour"
        );
        assert!(
            grant.expires_at >= before + time::Duration::seconds(3599),
            "as long as asked"
        );
        let GrantSecret::Token(token) = &grant.secret else {
            panic!("a token grant")
        };
        let jws = ever_one_crypto::jws::CompactJws::parse(token).unwrap();
        assert!(jws.verified_by(&[signer.public_jwk()]));
        assert_eq!(jws.claims["aud"], "registry.test");
        assert_eq!(jws.claims["sub"], "builder");
        assert_eq!(
            jws.claims["access"],
            serde_json::json!([{ "type": "repository", "name": "ws/web", "actions": ["pull", "push"] }])
        );
        let short = minter
            .mint(
                "registry.test",
                "builder",
                &scopes,
                std::time::Duration::from_secs(1),
            )
            .unwrap();
        assert!(short.expires_at <= OffsetDateTime::now_utc() + time::Duration::seconds(2));
    }

    #[test]
    fn a_token_lives_five_minutes_and_names_what_it_grants() {
        let now = OffsetDateTime::from_unix_timestamp(1_800_000_000).unwrap();
        let c = claims(
            "acc_1",
            "registry.example.com",
            &[RepoScope::push("a/b")],
            now,
            "tok_1",
        );
        assert_eq!(c["exp"], 1_800_000_300);
        assert_eq!(c["iat"], 1_799_999_970);
        assert_eq!(c["nbf"], c["iat"]);
        assert_eq!(c["aud"], "registry.example.com");
        assert_eq!(c["sub"], "acc_1");
        assert_eq!(c["iss"], "ever-one");
        assert_eq!(c["jti"], "tok_1");
        assert_eq!(
            c["access"],
            serde_json::json!([{ "type": "repository", "name": "a/b", "actions": ["pull", "push"] }])
        );
    }
}
