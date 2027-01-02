//! The pre-flight check `domains` owns (spec 083 / H62 plan §3): `domain.verifiable`. A
//! deploy that names its own host needs it bound to the app's route (`domains.bind`), which takes
//! only a domain the workspace has verified and a host no other route answers (decisions 5 and
//! 6), and the host answers only once its DNS points at the servers. The check says each
//! before anything is created.
//!
//! Read as the person who asks: without `domains:read` it says nothing, and when that cannot be
//! told (the store failed) the check is unavailable. It never says whether another workspace
//! holds or binds the host: a host this workspace has not added and one it has added but not
//! verified get the same words, and a host another route answers is said naming nobody
//! (A-H06-4). Both are warnings while the deploy flow does not bind the domain itself.

use std::sync::Arc;

use async_trait::async_trait;
use ever_one_core::{Authorizer, OneError};
use ever_one_preflight_api::{Finding, Level, Next, PreflightCheck, PreflightInput};
use serde_json::Value;
use sqlx::PgPool;

use crate::ops::{Held, held, pg};

/// The check's id.
const CHECK: &str = "domain.verifiable";

/// What the findings are about: the plan's domain field.
const SUBJECT: &str = "domain";

/// The level of the findings that the domain cannot be bound (`domain.unverified`,
/// `domain.bound_elsewhere`): a warning while the deploy flow does not bind the domain
/// itself, since its deploy answers on the generated host either way. Once the flow binds it,
/// they become blockers.
const UNBINDABLE: Level = Level::Warning;

/// `domain.verifiable`.
pub(crate) struct DomainVerifiable {
    pub(crate) pool: PgPool,
    /// Whether the person who asks reads domains (the workspace's tenancy).
    pub(crate) authorizer: Arc<dyn Authorizer>,
}

/// What the workspace holds of a host, as the check reads it.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Facts {
    /// Not a domain it has verified, nor below a wildcard it has verified: it has not added the
    /// host, or has not verified it (another workspace may hold it; that is never said).
    NotHeld,
    /// Held, but the host already answers a route (`/`), of this workspace or another.
    Bound,
    /// Held and free: where its name pointed at its last check (`None` until checked, and always
    /// for a host held through a wildcard), and whether its TLS ends at a trusted proxy in front.
    Free {
        pointing: Option<Value>,
        upstream_terminated: bool,
    },
}

/// The host a deploy names, as a binding keeps it; `None` for a generated one.
fn host_of(input: &PreflightInput) -> Option<String> {
    input
        .domain
        .as_ref()
        .and_then(|d| d.host.as_deref())
        .map(|h| h.trim().to_ascii_lowercase())
        .filter(|h| !h.is_empty())
}

/// The findings of `facts`. No text quotes what the domain row holds (its addresses, its proxy):
/// only what the person does next.
pub(crate) fn findings(facts: &Facts) -> Vec<Finding> {
    let found = match facts {
        Facts::NotHeld => Finding::new(
            CHECK,
            "domain.unverified",
            UNBINDABLE,
            SUBJECT,
            "The domain is not one this workspace has verified: add it (`domains.add`), set the \
             record it shows and check it (`domains.verify`), then plan again; or deploy on the \
             generated host (domain `generated`).",
        )
        .with_next(Next::VerifyDomain),
        Facts::Bound => Finding::new(
            CHECK,
            "domain.bound_elsewhere",
            UNBINDABLE,
            SUBJECT,
            "The domain already answers a route: unbind it there first (`domains.unbind`), or \
             deploy on another host or the generated one.",
        ),
        Facts::Free {
            pointing,
            upstream_terminated,
        } => {
            let state = pointing
                .as_ref()
                .and_then(|p| p.get("state"))
                .and_then(Value::as_str);
            let (code, fix) = match state {
                Some("none") => (
                    "dns.missing",
                    "The domain had no A or AAAA record at its last check: point it at the \
                     servers that run the app and check it again (`domains.verify`). The app \
                     answers on its generated host until then.",
                ),
                Some("elsewhere") => (
                    "dns.elsewhere",
                    "The domain pointed at other addresses than the servers that run the app at \
                     its last check: point it at theirs (the domain's page lists them) and check \
                     it again (`domains.verify`). The app answers on its generated host until \
                     then.",
                ),
                Some("proxied") if !upstream_terminated => (
                    "dns.proxied",
                    "The domain pointed at a proxy at its last check, so the servers cannot \
                     obtain its certificate: serve it behind the proxy (`domains.set-tls` with \
                     mode `upstream-terminated`), or turn the proxy off for this name and check \
                     it again (`domains.verify`).",
                ),
                _ => return Vec::new(),
            };
            Finding::warning(CHECK, code, SUBJECT, fix).with_next(Next::VerifyDomain)
        }
    };
    vec![found]
}

impl DomainVerifiable {
    /// What the workspace of `input` holds of `host`.
    async fn facts(&self, input: &PreflightInput, host: &str) -> Result<Facts, OneError> {
        let mut conn = self.pool.acquire().await.map_err(pg)?;
        let id = match held(&mut conn, input.workspace, host).await? {
            Held::Verified(id) => id,
            Held::Unverified | Held::Missing => return Ok(Facts::NotHeld),
        };
        let bound: Option<(String,)> =
            sqlx::query_as("SELECT id FROM p_domains.bindings WHERE host = $1 AND path = '/'")
                .bind(host)
                .fetch_optional(&mut *conn)
                .await
                .map_err(pg)?;
        if bound.is_some() {
            return Ok(Facts::Bound);
        }
        // The domain that covers the host: the host itself, or the wildcard above it, which has
        // no pointing of its own.
        let (name, pointing, tls_mode): (String, Option<Value>, String) =
            sqlx::query_as("SELECT name, pointing, tls_mode FROM p_domains.domains WHERE id = $1")
                .bind(&id)
                .fetch_one(&mut *conn)
                .await
                .map_err(pg)?;
        Ok(Facts::Free {
            pointing: pointing.filter(|_| name == host),
            upstream_terminated: tls_mode == "upstream-terminated",
        })
    }
}

#[async_trait]
impl PreflightCheck for DomainVerifiable {
    fn id(&self) -> &'static str {
        CHECK
    }

    fn applies(&self, input: &PreflightInput) -> bool {
        host_of(input).is_some()
    }

    async fn check(&self, input: &PreflightInput) -> Result<Vec<Finding>, OneError> {
        let Some(host) = host_of(input) else {
            return Ok(Vec::new());
        };
        match self
            .authorizer
            .authorize(&input.principal, input.workspace, "domains:read")
            .await
        {
            Ok(()) => {}
            // Not one who reads domains here, or not a member: nothing to say.
            Err(OneError::Forbidden(_) | OneError::NotFound(_)) => return Ok(Vec::new()),
            // Not known (the store failed): the slot reports the check unavailable, by code,
            // never as if there were nothing to say.
            Err(e) => return Err(e),
        }
        Ok(findings(&self.facts(input, &host).await?))
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use async_trait::async_trait;
    use ever_one_core::{Authorizer, OneError, Principal, WorkspaceId};
    use ever_one_preflight_api::{
        CHECK_UNAVAILABLE, DomainWant, Level, Next, PreflightChecks, PreflightInput, has_blocker,
    };
    use serde_json::json;
    use sqlx::PgPool;

    use super::{DomainVerifiable, Facts, findings};

    fn codes(facts: &Facts) -> Vec<(String, Level, Option<Next>)> {
        findings(facts)
            .into_iter()
            .map(|f| (f.code, f.level, f.next))
            .collect()
    }

    fn free(state: &str, upstream_terminated: bool) -> Facts {
        Facts::Free {
            pointing: Some(json!({ "state": state, "hint": "a hint" })),
            upstream_terminated,
        }
    }

    /// A host the workspace does not hold is said with one text whether it was never added here or
    /// added and not verified: it never says that another workspace holds it.
    #[test]
    fn a_host_the_workspace_does_not_hold_is_one_text() {
        let found = findings(&Facts::NotHeld);
        assert_eq!(
            codes(&Facts::NotHeld),
            [(
                "domain.unverified".to_owned(),
                Level::Warning,
                Some(Next::VerifyDomain)
            )]
        );
        assert_eq!(found[0].subject, "domain");
        assert_eq!(found[0].check, "domain.verifiable");
        for part in ["domains.add", "domains.verify", "generated"] {
            assert!(found[0].fix.contains(part), "{part}: {}", found[0].fix);
        }
        for said in ["another", "other team", "other workspace", "taken"] {
            assert!(!found[0].fix.contains(said), "{said}: {}", found[0].fix);
        }
    }

    /// A held host that already answers a route is said naming nobody (A-H06-4).
    #[test]
    fn a_host_that_answers_a_route_names_nobody() {
        let found = findings(&Facts::Bound);
        assert_eq!(
            codes(&Facts::Bound),
            [("domain.bound_elsewhere".to_owned(), Level::Warning, None)]
        );
        assert!(found[0].fix.contains("domains.unbind"), "{}", found[0].fix);
        assert!(!found[0].fix.contains("res_"), "{}", found[0].fix);
    }

    /// While the deploy flow does not bind the domain itself, a domain it could not bind is a
    /// warning and never stops the plan, which deploys on the generated host either way. Once the
    /// flow binds it, both become blockers and this test flips.
    #[test]
    fn a_domain_the_flow_cannot_bind_warns_until_the_flow_binds_it() {
        for facts in [Facts::NotHeld, Facts::Bound] {
            let found = findings(&facts);
            assert_eq!(found.len(), 1, "{facts:?}");
            assert_eq!(found[0].level, Level::Warning, "{facts:?}");
            assert!(!has_blocker(&found), "{facts:?}");
        }
    }

    /// An authoriser that gives every question the same answer.
    struct Answering(fn() -> Result<(), OneError>);

    #[async_trait]
    impl Authorizer for Answering {
        async fn authorize(&self, _: &Principal, _: WorkspaceId, _: &str) -> Result<(), OneError> {
            (self.0)()
        }
    }

    /// The findings of the check alone, run through the slot as `answer` authorises.
    async fn run_with(answer: fn() -> Result<(), OneError>) -> Vec<(String, String)> {
        let checks = PreflightChecks::new();
        checks.register(Arc::new(DomainVerifiable {
            // Never reached: each answer below comes before any read.
            pool: PgPool::connect_lazy("postgres://unused@127.0.0.1:9/unused").unwrap(),
            authorizer: Arc::new(Answering(answer)),
        }));
        let mut input = PreflightInput::new(WorkspaceId::new(), Principal::Anonymous);
        input.domain = Some(DomainWant {
            host: Some("shop.example.com".to_owned()),
        });
        checks
            .run(&input)
            .await
            .into_iter()
            .map(|f| (f.check, f.code))
            .collect()
    }

    /// When it is not known whether the person reads domains (the store
    /// failed), the check says it could not answer (`check_unavailable`, by code), rather than
    /// nothing, which reads as "nothing to say". A person who does not read domains here, or is
    /// not a member, still gets nothing.
    #[tokio::test]
    async fn an_authoriser_that_fails_makes_the_check_unavailable() {
        assert_eq!(
            run_with(|| Err(OneError::Upstream {
                service: "postgres".to_owned(),
                message: "the store did not answer".to_owned(),
            }))
            .await,
            [("domain.verifiable".to_owned(), CHECK_UNAVAILABLE.to_owned())]
        );
        assert_eq!(
            run_with(|| Err(OneError::forbidden("no"))).await,
            [] as [(String, String); 0]
        );
        assert_eq!(
            run_with(|| Err(OneError::not_found("workspace"))).await,
            [] as [(String, String); 0]
        );
    }

    /// Where the name points is a warning each, never a blocker: the app answers on its
    /// generated host until DNS points at the servers. A proxy in front of a domain whose TLS ends
    /// there already is what the person chose; a served name, a name not checked yet and a host
    /// held through a wildcard say nothing.
    #[test]
    fn where_the_name_points_is_a_warning() {
        for (state, code) in [
            ("none", "dns.missing"),
            ("elsewhere", "dns.elsewhere"),
            ("proxied", "dns.proxied"),
        ] {
            assert_eq!(
                codes(&free(state, false)),
                [(code.to_owned(), Level::Warning, Some(Next::VerifyDomain))],
                "{state}"
            );
            let found = findings(&free(state, false));
            assert_eq!(found[0].subject, "domain", "{state}");
            assert!(
                !found[0].fix.contains("a hint"),
                "{state}: {}",
                found[0].fix
            );
        }
        assert!(
            findings(&free("proxied", false))[0]
                .fix
                .contains("upstream-terminated")
        );
        for facts in [
            free("proxied", true),
            free("served", false),
            free("served", true),
            Facts::Free {
                pointing: None,
                upstream_terminated: false,
            },
        ] {
            assert!(findings(&facts).is_empty(), "{facts:?}");
        }
    }
}
