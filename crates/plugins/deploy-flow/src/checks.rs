//! The deploy flow's own pre-flight checks (spec 083 plan §3), registered into the
//! `PreflightChecks` slot beside those of the plugins that own the other data:
//!
//! - `variables.required`: a required variable with no value source is a blocker, one per name;
//! - `permissions`: each action the plan would run needs its permission for the person who asks
//!   (create runs every step as them), and so does what the flow's program checks itself (its own
//!   reads; placement of what it creates, on the plan's target or
//!   the environment's default); a missing one is a blocker naming what it is for and
//!   the token.

use std::collections::BTreeSet;
use std::sync::Arc;

use async_trait::async_trait;
use ever_one_core::{OneError, Principal, WorkspaceId};
use ever_one_deploy_api::pipeline::{Builds, DeployRequests};
use ever_one_plugin_api::ActionRegistry;
use ever_one_preflight_api::{Finding, Next, PreflightCheck, PreflightInput};
use ever_one_tenancy::{Answers, TenancyAuthorizer};

/// `variables.required`.
pub(crate) struct VariablesRequired;

#[async_trait]
impl PreflightCheck for VariablesRequired {
    fn id(&self) -> &'static str {
        "variables.required"
    }

    fn applies(&self, input: &PreflightInput) -> bool {
        !input.variables.is_empty()
    }

    async fn check(&self, input: &PreflightInput) -> Result<Vec<Finding>, OneError> {
        Ok(input
            .variables
            .iter()
            .filter(|v| v.required && !v.has_value)
            .map(|v| {
                Finding::blocker(
                    self.id(),
                    "variable.required_empty",
                    &v.name,
                    format!(
                        "`{}` is required and has no value: give one, or have it generated.",
                        v.name
                    ),
                )
                .with_next(Next::SetVariable)
            })
            .collect())
    }
}

/// What the `permissions` check asks of tenancy ([`TenancyAuthorizer`]), as a trait so a test can
/// answer in its place.
#[async_trait]
pub(crate) trait Grants: Send + Sync {
    /// Whether `principal` holds each of `tokens` in `workspace`, in their order, in one round of
    /// lookups ([`TenancyAuthorizer::authorize_each`]). `Err` is an answer for every token alike.
    /// The answers are tenancy's own [`Answers`], whose `#[must_use]` reaches the check that asks.
    async fn each(
        &self,
        principal: &Principal,
        workspace: WorkspaceId,
        tokens: &[&str],
    ) -> Result<Answers, OneError>;
}

#[async_trait]
impl Grants for TenancyAuthorizer {
    async fn each(
        &self,
        principal: &Principal,
        workspace: WorkspaceId,
        tokens: &[&str],
    ) -> Result<Answers, OneError> {
        self.authorize_each(principal, workspace, tokens).await
    }
}

/// `permissions`.
pub(crate) struct Permissions {
    pub(crate) actions: ActionRegistry,
    pub(crate) grants: Arc<dyn Grants>,
}

#[async_trait]
impl PreflightCheck for Permissions {
    fn id(&self) -> &'static str {
        "permissions"
    }

    fn applies(&self, input: &PreflightInput) -> bool {
        !input.actions.is_empty() || !input.permissions.is_empty()
    }

    async fn check(&self, input: &PreflightInput) -> Result<Vec<Finding>, OneError> {
        let mut asked: BTreeSet<String> = BTreeSet::new();
        let mut wanted: Vec<(String, String)> = input
            .actions
            .iter()
            .filter_map(|name| {
                self.actions
                    .get(name)
                    .map(|a| (name.clone(), a.permission().to_owned()))
            })
            .collect();
        // The deploy's permission and what the flow's program checks itself, each named by what it
        // is for.
        wanted.extend(
            input
                .permissions
                .iter()
                .map(|token| (crate::plan::needed_for(token).to_owned(), token.clone())),
        );
        // Each token once, named by the first thing that needs it.
        wanted.retain(|(_, token)| asked.insert(token.clone()));
        let tokens: Vec<&str> = wanted.iter().map(|(_, token)| token.as_str()).collect();
        // Nothing to ask (every action unknown to the registry, and no permission of the flow's
        // program): nothing is missing, and tenancy is not asked.
        if tokens.is_empty() {
            return Ok(Vec::new());
        }
        // Every token in one round of lookups: one at a time, a busy database ran the check out
        // of its budget (CHECK_TIMEOUT), and the plan lost its blocker.
        let held: Vec<bool> = match self
            .grants
            .each(&input.principal, input.workspace, &tokens)
            .await
        {
            Ok(answers) if answers.len() == tokens.len() => answers
                .into_iter()
                .map(|answer| match answer {
                    Ok(()) => Ok(true),
                    Err(OneError::Forbidden(_) | OneError::NotFound(_)) => Ok(false),
                    Err(e) => Err(e),
                })
                .collect::<Result<_, _>>()?,
            Ok(answers) => {
                return Err(OneError::internal(format!(
                    "tenancy answered {} of {} tokens",
                    answers.len(),
                    tokens.len()
                )));
            }
            // Refused before any token was looked at, as each token alone would be: nobody signed
            // in (`Forbidden`), not a member or bound to another workspace (`NotFound`), a key
            // issued or a workflow saved before the team's sign-in rule (`Forbidden`). Every
            // token is missing.
            Err(OneError::Forbidden(_) | OneError::NotFound(_)) => vec![false; tokens.len()],
            // The team's sign-in method (`SsoRequired`) or second factor
            // (`SecondFactorRequired`), which the person can satisfy, or a storage failure: the
            // check cannot say, as each token alone could not (`check_unavailable`).
            Err(e) => return Err(e),
        };
        Ok(wanted
            .iter()
            .zip(held)
            .filter(|(_, held)| !held)
            .map(|((name, token), _)| {
                Finding::blocker(
                    self.id(),
                    "permission.missing",
                    format!("{name} ({token})"),
                    format!(
                        "Creating this needs `{token}` (for `{name}`): ask an owner of the workspace."
                    ),
                )
            })
            .collect())
    }
}

/// `pipeline.ready` (spec 083): whether the first deploy can run in this installation: the
/// pipeline for an image, and a builder too for a Git kind. A warning, not a blocker: the flow
/// still creates everything else, and its plan says the deploy is skipped and why.
pub(crate) struct PipelineReady {
    pub(crate) deploys: DeployRequests,
    pub(crate) builds: Builds,
}

#[async_trait]
impl PreflightCheck for PipelineReady {
    fn id(&self) -> &'static str {
        "pipeline.ready"
    }

    fn applies(&self, input: &PreflightInput) -> bool {
        input.kind.is_some()
    }

    async fn check(&self, input: &PreflightInput) -> Result<Vec<Finding>, OneError> {
        let image = input.kind.as_deref() == Some("image");
        let missing = if !self.deploys.is_installed() {
            Some((
                "pipeline.unavailable",
                "No deployment pipeline runs here: the flow creates the app but does not deploy it.",
            ))
        } else if !image && self.builds.builder().is_err() {
            Some((
                "pipeline.no_builder",
                "No builder runs here yet: the flow creates the app from the repository but does not build or deploy it.",
            ))
        } else {
            None
        };
        Ok(missing
            .map(|(code, text)| {
                Finding::warning(
                    self.id(),
                    code,
                    input.kind.as_deref().unwrap_or("app"),
                    text,
                )
            })
            .into_iter()
            .collect())
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    use ever_one_core::{AccountId, OneError, Principal, SessionId, WorkspaceId};
    use ever_one_plugin_api::{Action, ActionContext, ActionRegistry};
    use ever_one_preflight_api::{
        CHECK_UNAVAILABLE, Finding, Next, PreflightCheck, PreflightChecks, PreflightInput,
        VariableWant,
    };
    use ever_one_tenancy::Answers;

    use super::{Grants, Permissions, PipelineReady, VariablesRequired};

    /// Tenancy on a busy server: each call takes a second, and `held` are the tokens it grants.
    struct SlowGrants {
        held: &'static [&'static str],
    }

    #[async_trait::async_trait]
    impl Grants for SlowGrants {
        async fn each(
            &self,
            _: &Principal,
            _: WorkspaceId,
            tokens: &[&str],
        ) -> Result<Answers, OneError> {
            tokio::time::sleep(Duration::from_secs(1)).await;
            Ok(tokens
                .iter()
                .map(|token| {
                    if self.held.contains(token) {
                        Ok(())
                    } else {
                        Err(OneError::forbidden(format!("no `{token}`")))
                    }
                })
                .collect::<Vec<_>>()
                .into())
        }
    }

    /// The `permissions` check answers within its budget however many tokens a plan needs. With
    /// four tokens on a tenancy that takes a second a call, the plan still says which token is
    /// missing, not that the check could not answer in time
    /// ([`ever_one_preflight_api::CHECK_TIMEOUT`], 3 s): asked one token after another, the check
    /// would need 4 s and lose the blocker. On paused time, so the machine's load cannot decide
    /// it.
    #[tokio::test(start_paused = true)]
    async fn the_permissions_check_answers_slow_tokens_within_its_budget() {
        let checks = PreflightChecks::new();
        checks.register(Arc::new(Permissions {
            actions: ActionRegistry::new(),
            grants: Arc::new(SlowGrants {
                held: &["projects:create", "resources:create", "sources:read"],
            }),
        }));
        let mut input = PreflightInput::new(WorkspaceId::new(), Principal::Anonymous);
        input.permissions = [
            "projects:create",
            "resources:create",
            "sources:read",
            "programs:read",
        ]
        .map(str::to_owned)
        .to_vec();
        let found = checks.run(&input).await;
        assert!(
            found.iter().all(|f| f.code != CHECK_UNAVAILABLE),
            "the check ran out of time: {found:?}"
        );
        let missing: Vec<&str> = found
            .iter()
            .filter(|f| f.code == "permission.missing")
            .map(|f| f.subject.as_str())
            .collect();
        assert_eq!(
            missing,
            ["undo, to keep what others deploy (programs:read)"],
            "{found:?}"
        );
        assert!(found.iter().all(Finding::is_blocker), "{found:?}");
    }

    /// What tenancy answers, for [`FixedGrants`].
    type Answer = fn(&[&str]) -> Result<Vec<Result<(), OneError>>, OneError>;

    /// Tenancy answering as `answer` says, and recording what it was asked: who, where, which
    /// tokens.
    struct FixedGrants {
        answer: Answer,
        asked: Mutex<Vec<(Principal, WorkspaceId, Vec<String>)>>,
    }

    impl FixedGrants {
        fn new(answer: Answer) -> Arc<Self> {
            Arc::new(Self {
                answer,
                asked: Mutex::new(Vec::new()),
            })
        }

        fn asked(&self) -> Vec<(Principal, WorkspaceId, Vec<String>)> {
            self.asked
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone()
        }
    }

    #[async_trait::async_trait]
    impl Grants for FixedGrants {
        async fn each(
            &self,
            principal: &Principal,
            workspace: WorkspaceId,
            tokens: &[&str],
        ) -> Result<Answers, OneError> {
            self.asked
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .push((
                    principal.clone(),
                    workspace,
                    tokens.iter().map(|t| (*t).to_owned()).collect(),
                ));
            (self.answer)(tokens).map(Answers::from)
        }
    }

    /// An action of the registry that needs a permission, and is never run here.
    struct Needs(&'static str, &'static str);

    #[async_trait::async_trait]
    impl Action for Needs {
        fn name(&self) -> &'static str {
            self.0
        }

        fn description(&self) -> &'static str {
            "an action the plan would run"
        }

        fn input_schema(&self) -> serde_json::Value {
            serde_json::json!({ "type": "object" })
        }

        fn permission(&self) -> &'static str {
            self.1
        }

        async fn run(
            &self,
            _cx: &ActionContext,
            _input: serde_json::Value,
        ) -> Result<serde_json::Value, OneError> {
            Err(OneError::internal("not run in this test"))
        }
    }

    /// The `permissions` check in the standard slot, asking `grants`, with `actions` known.
    async fn run(
        grants: Arc<FixedGrants>,
        actions: &[Needs],
        input: &PreflightInput,
    ) -> Vec<Finding> {
        let registry = ActionRegistry::new();
        registry.register(
            actions
                .iter()
                .map(|n| Arc::new(Needs(n.0, n.1)) as Arc<dyn Action>),
        );
        let checks = PreflightChecks::new();
        checks.register(Arc::new(Permissions {
            actions: registry,
            grants,
        }));
        checks.run(input).await
    }

    /// A person asking about a token twice and two others, in a workspace.
    fn asking() -> PreflightInput {
        let mut input = PreflightInput::new(
            WorkspaceId::new(),
            Principal::Account {
                account: AccountId::new(),
                session: SessionId::new(),
            },
        );
        input.permissions = [
            "projects:create",
            "programs:read",
            "projects:create",
            "sources:read",
        ]
        .map(str::to_owned)
        .to_vec();
        input
    }

    fn missing(found: &[Finding]) -> Vec<&str> {
        found
            .iter()
            .filter(|f| f.code == "permission.missing")
            .map(|f| f.subject.as_str())
            .collect()
    }

    fn down(what: &str) -> OneError {
        OneError::Upstream {
            service: "postgres".into(),
            message: what.into(),
        }
    }

    /// An answer the check cannot trust fails the check, never
    /// clears it: fewer answers than tokens asked (the rest would be dropped, and their blockers
    /// with them), a storage failure for every token, and one for a single token. The slot shows
    /// each as `check_unavailable`, and no token is said to be held or missing. So do the team's
    /// sign-in method and second factor, which the person can satisfy:
    /// whether they hold each token is not known until they do.
    #[tokio::test]
    async fn an_answer_the_check_cannot_trust_fails_it() {
        let short: Answer = |_| Ok(vec![Ok(())]);
        let all_down: Answer = |_| Err(down("the database is down"));
        let sign_in: Answer = |_| Err(OneError::SsoRequired("sso:cfg_example".into()));
        let second_factor: Answer = |_| Err(OneError::SecondFactorRequired);
        let one_down: Answer = |tokens| {
            Ok(tokens
                .iter()
                .enumerate()
                .map(|(i, _)| {
                    if i == 1 {
                        Err(down("a lookup failed"))
                    } else {
                        Ok(())
                    }
                })
                .collect())
        };
        for (what, answer) in [
            ("short", short),
            ("down", all_down),
            ("one down", one_down),
            ("the sign-in method", sign_in),
            ("the second factor", second_factor),
        ] {
            let found = run(FixedGrants::new(answer), &[], &asking()).await;
            assert_eq!(found.len(), 1, "{what}: {found:?}");
            assert_eq!(
                (found[0].code.as_str(), found[0].check.as_str()),
                (CHECK_UNAVAILABLE, "permissions"),
                "{what}: {found:?}"
            );
        }
    }

    /// Refused before any token is looked at, every token is missing,
    /// once each, in the order asked, each named by the first thing that needs it: not a member
    /// (`NotFound`), and nobody signed in or a key issued before the team's sign-in rule
    /// (`Forbidden`). Tenancy is asked once, about the plan's principal and
    /// workspace, with each token once.
    #[tokio::test]
    async fn a_refusal_before_any_token_makes_each_missing_once() {
        let not_a_member: Answer = |_| Err(OneError::not_found("workspace"));
        let signed_out: Answer = |_| Err(OneError::forbidden("sign in required"));
        for (what, answer) in [("not found", not_a_member), ("forbidden", signed_out)] {
            let grants = FixedGrants::new(answer);
            let input = asking();
            let found = run(grants.clone(), &[], &input).await;
            assert_eq!(
                missing(&found),
                [
                    "the flow's own reads (projects:create)",
                    "undo, to keep what others deploy (programs:read)",
                    "finding the workspace's public connection the flow reuses (sources:read)",
                ],
                "{what}: {found:?}"
            );
            assert!(found.iter().all(Finding::is_blocker), "{what}: {found:?}");
            assert_eq!(
                grants.asked(),
                [(
                    input.principal.clone(),
                    input.workspace,
                    ["projects:create", "programs:read", "sources:read"]
                        .map(str::to_owned)
                        .to_vec()
                )],
                "{what}"
            );
        }
    }

    /// `each` answers with tenancy's [`Answers`], so its `#[must_use]`
    /// reaches the check, the one caller: answers dropped unread are a warning, which CI's
    /// `clippy -D warnings` refuses. This test does not build if `each` answers a plain list.
    #[test]
    fn grants_answer_with_tenancys_must_use_answers() {
        fn answers_with<F: std::future::Future<Output = Result<Answers, OneError>>>(_: &F) {}
        let grants = FixedGrants::new(|_| Ok(Vec::new()));
        let input = asking();
        answers_with(&grants.each(&input.principal, input.workspace, &[]));
    }

    /// Each answer belongs to its own token. A token that an action and
    /// the flow's program both need is asked once and named by the action; refused alone among
    /// held ones, it is the one blocker.
    #[tokio::test]
    async fn each_answer_belongs_to_its_own_token() {
        let grants = FixedGrants::new(|tokens| {
            Ok(tokens
                .iter()
                .map(|t| {
                    if *t == "resources:create" {
                        Err(OneError::forbidden(
                            "your role does not include `resources:create`",
                        ))
                    } else {
                        Ok(())
                    }
                })
                .collect())
        });
        let mut input = asking();
        input.actions = ["projects.create", "resources.create", "nothing.known"]
            .map(str::to_owned)
            .to_vec();
        input.permissions = ["resources:create", "programs:read"]
            .map(str::to_owned)
            .to_vec();
        let found = run(
            grants.clone(),
            &[
                Needs("projects.create", "projects:create"),
                Needs("resources.create", "resources:create"),
            ],
            &input,
        )
        .await;
        assert_eq!(
            missing(&found),
            ["resources.create (resources:create)"],
            "{found:?}"
        );
        assert_eq!(found.len(), 1, "{found:?}");
        let asked = grants.asked();
        assert_eq!(asked.len(), 1, "asked once");
        assert_eq!(
            asked[0].2,
            ["projects:create", "resources:create", "programs:read"]
        );
    }

    /// With no token to ask (an action the registry does not know, and no
    /// permission of the flow's program), tenancy is not asked and nothing is found, so neither a
    /// refusal of the whole call nor a storage failure can become `check_unavailable`.
    #[tokio::test]
    async fn no_token_asks_tenancy_nothing() {
        let grants = FixedGrants::new(|_| Err(down("asked about no token")));
        let mut input = asking();
        input.actions = vec!["nothing.known".to_owned()];
        input.permissions = Vec::new();
        let found = run(grants.clone(), &[], &input).await;
        assert!(found.is_empty(), "{found:?}");
        assert!(grants.asked().is_empty(), "{:?}", grants.asked());
    }

    #[tokio::test]
    async fn a_required_variable_without_a_value_blocks_by_name() {
        let mut input = PreflightInput::new(WorkspaceId::new(), Principal::Anonymous);
        let want = |name: &str, required, has_value| VariableWant {
            name: name.into(),
            required,
            has_value,
        };
        input.variables = vec![
            want("SECRET", true, false),
            want("GIVEN", true, true),
            want("OPTIONAL", false, false),
        ];
        let found = VariablesRequired.check(&input).await.unwrap();
        assert_eq!(found.len(), 1, "{found:?}");
        assert_eq!(found[0].code, "variable.required_empty");
        assert_eq!(found[0].subject, "SECRET");
        assert_eq!(found[0].next, Some(Next::SetVariable));
    }

    struct Requester;

    #[async_trait::async_trait]
    impl ever_one_deploy_api::pipeline::DeployRequester for Requester {
        async fn request(
            &self,
            _order: ever_one_deploy_api::pipeline::DeployOrder,
        ) -> Result<ever_one_deploy_api::pipeline::Requested, ever_one_core::OneError> {
            Err(ever_one_core::OneError::internal("not asked in this test"))
        }
    }

    /// `pipeline.ready` says when the first deploy cannot run here (no pipeline; a Git
    /// kind without a builder); an image with the pipeline installed is ready (the control).
    #[tokio::test]
    async fn the_pipeline_check_says_what_cannot_deploy() {
        let check = PipelineReady {
            deploys: ever_one_deploy_api::pipeline::DeployRequests::new(),
            builds: ever_one_deploy_api::pipeline::Builds::new(),
        };
        let mut input = PreflightInput::new(WorkspaceId::new(), Principal::Anonymous);
        input.kind = Some("app".into());
        let found = check.check(&input).await.unwrap();
        assert_eq!(found[0].code, "pipeline.unavailable");
        check
            .deploys
            .install(std::sync::Arc::new(Requester))
            .unwrap();
        let found = check.check(&input).await.unwrap();
        assert_eq!(found[0].code, "pipeline.no_builder");
        assert!(!found[0].is_blocker());
        input.kind = Some("image".into());
        assert!(
            check.check(&input).await.unwrap().is_empty(),
            "an image needs no builder"
        );
    }
}
