//! Who is acting.
//!
//! Every action carries a [`Principal`]. Authorisation (`authorize(principal, workspace,
//! permission)`, in the tenancy tier) and the audit log both read it, so it names enough to answer
//! "who did this, and on whose behalf" without a second lookup.

use serde::{Deserialize, Serialize};

use crate::ids::{AccountId, SessionId, WorkspaceId};

/// The actor behind a request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
#[non_exhaustive]
pub enum Principal {
    /// Nobody is signed in.
    Anonymous,
    /// A signed-in person, in a browser session that reaches their whole account.
    Account {
        /// Their account.
        account: AccountId,
        /// The session that authenticated this request.
        session: SessionId,
    },
    /// A person in a browser session that a team's own identity provider created (spec 011, I4):
    /// it acts in that one team only, and no account-level surface admits it.
    WorkspaceSession {
        /// Their account.
        account: AccountId,
        /// The session that authenticated this request.
        session: SessionId,
        /// The only workspace the session may act in.
        workspace: WorkspaceId,
    },
    /// An API key (CLI, CI, the `0` framework). Always scoped to one workspace.
    ApiKey {
        /// The account that owns the key and answers for what it does.
        account: AccountId,
        /// The only workspace the key may act in.
        workspace: WorkspaceId,
        /// The key's id, for scope narrowing and the audit log.
        key: String,
        /// Approved from a team's single sign-on session ([`Principal::team_sso`]).
        #[serde(default, skip_serializing_if = "core::ops::Not::not")]
        team_sso: bool,
    },
    /// The embedded assistant, acting on behalf of a signed-in account. Recorded distinctly so
    /// the audit log can say an action was taken by the assistant (spec 001, D9).
    Assistant {
        /// The account the assistant acts for; every permission check uses this account.
        on_behalf_of: AccountId,
        /// Asked from a team's single sign-on session ([`Principal::team_sso`]).
        #[serde(default, skip_serializing_if = "core::ops::Not::not")]
        team_sso: bool,
    },
    /// A run of a saved workflow (spec 082 / H61), acting with the rights of the person who last
    /// saved the workflow, never more, and only in the workflow's workspace. Recorded distinctly
    /// so the audit log names the workflow, the run and the step that acted.
    ///
    /// **Nobody is present**: [`Principal::started_by_person`] is `false`, so work that only runs
    /// as someone who asked for it (a build with the person's job identity and Git token, spec
    /// 009) gets no identity. The saver's limits travel with the run: the sign-in it was saved
    /// from ([`Principal::team_sso`], `sign_in_method`) and the permissions held then
    /// (`permissions`), which the authoriser intersects with the account's current role.
    Workflow {
        /// The account that last saved the workflow; every permission check uses this account.
        on_behalf_of: AccountId,
        /// The workflow's workspace: the only one a run may act in.
        workspace: WorkspaceId,
        /// The workflow (`wfl_…`).
        workflow: String,
        /// The run (`wfr_…`).
        run: String,
        /// The step that acts, when one does.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        step: Option<String>,
        /// The workflow was saved from a team's single sign-on session (or a key approved from
        /// one): the run is held to what such a session may reach ([`Principal::team_sso`]).
        #[serde(default, skip_serializing_if = "core::ops::Not::not")]
        team_sso: bool,
        /// The sign-in method the saver had satisfied when saving (as an API key records it,
        /// spec 011 D9). A team that requires another method refuses the run.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        sign_in_method: Option<String>,
        /// The permissions the saver held when saving (a key's scopes already applied). The run
        /// holds at most these, and at most what the account's role grants now.
        #[serde(default)]
        permissions: Vec<String>,
    },
    /// The platform itself: the worker, the reconciler, a scheduled job.
    System,
}

impl Principal {
    /// The account that answers for this action, if any.
    #[must_use]
    pub const fn account(&self) -> Option<AccountId> {
        match self {
            Self::Account { account, .. }
            | Self::WorkspaceSession { account, .. }
            | Self::ApiKey { account, .. } => Some(*account),
            Self::Assistant { on_behalf_of, .. } | Self::Workflow { on_behalf_of, .. } => {
                Some(*on_behalf_of)
            }
            Self::Anonymous | Self::System => None,
        }
    }

    /// Whether a person (directly or through a delegate) is behind this action.
    #[must_use]
    pub const fn is_signed_in(&self) -> bool {
        self.account().is_some()
    }

    /// Whether a person started this action now: in a session, with their key, or by asking the
    /// assistant. `false` for a workflow run (it acts for its saver, who is not there), the
    /// platform and anonymous requests. Work that only runs as someone who asked for it (a build
    /// with the person's job identity, spec 009) reads this, never [`Principal::account`].
    #[must_use]
    pub const fn started_by_person(&self) -> bool {
        matches!(
            self,
            Self::Account { .. }
                | Self::WorkspaceSession { .. }
                | Self::ApiKey { .. }
                | Self::Assistant { .. }
        )
    }

    /// The browser session behind this request: an account-wide one or a team's SSO one.
    #[must_use]
    pub const fn session(&self) -> Option<SessionId> {
        match self {
            Self::Account { session, .. } | Self::WorkspaceSession { session, .. } => {
                Some(*session)
            }
            _ => None,
        }
    }

    /// Whether this request comes from a browser session (cookies, CSRF), of either kind.
    #[must_use]
    pub const fn is_browser(&self) -> bool {
        self.session().is_some()
    }

    /// Acting from a team's single sign-on session: the session itself, a key approved from one,
    /// the assistant asked in one, or a workflow saved from one. The person's own account-level
    /// credentials (their Git token) stay out of reach of all of these (spec 011 T-b).
    #[must_use]
    pub const fn team_sso(&self) -> bool {
        match self {
            Self::WorkspaceSession { .. } => true,
            Self::ApiKey { team_sso, .. }
            | Self::Assistant { team_sso, .. }
            | Self::Workflow { team_sso, .. } => *team_sso,
            _ => false,
        }
    }

    /// The one workspace a bound principal may act in: an API key's, a team SSO session's, or a
    /// workflow run's. `None` for principals that reach every workspace their account is a member
    /// of.
    #[must_use]
    pub const fn bound_workspace(&self) -> Option<WorkspaceId> {
        match self {
            Self::ApiKey { workspace, .. }
            | Self::WorkspaceSession { workspace, .. }
            | Self::Workflow { workspace, .. } => Some(*workspace),
            _ => None,
        }
    }

    /// For a workflow run: the workflow, the run and the step, as the audit log records them
    /// (`{ "workflow": "wfl_…", "run": "wfr_…", "step": "deploy" }`).
    #[must_use]
    pub fn flow_provenance(&self) -> Option<serde_json::Value> {
        match self {
            Self::Workflow {
                workflow,
                run,
                step,
                ..
            } => Some(serde_json::json!({ "workflow": workflow, "run": run, "step": step })),
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::Principal;
    use crate::ids::{AccountId, SessionId, WorkspaceId};

    #[test]
    fn the_assistant_answers_as_the_account_it_acts_for() {
        let account = AccountId::new();
        assert_eq!(
            Principal::Assistant {
                on_behalf_of: account,
                team_sso: false
            }
            .account(),
            Some(account)
        );
    }

    #[test]
    fn a_workflow_run_answers_as_its_saver_bound_to_its_workspace() {
        let (account, workspace) = (AccountId::new(), WorkspaceId::new());
        let run = Principal::Workflow {
            on_behalf_of: account,
            workspace,
            workflow: "wfl_1".into(),
            run: "wfr_1".into(),
            step: Some("deploy".into()),
            team_sso: false,
            sign_in_method: None,
            permissions: vec!["flows:read".into()],
        };
        assert_eq!(run.account(), Some(account));
        assert_eq!(run.bound_workspace(), Some(workspace));
        assert!(run.is_signed_in() && !run.is_browser() && !run.team_sso());
        // Nobody started it: work that runs only as a person who asked gets no identity.
        assert!(!run.started_by_person());
        assert_eq!(
            run.flow_provenance(),
            Some(serde_json::json!({ "workflow": "wfl_1", "run": "wfr_1", "step": "deploy" }))
        );
        let json = serde_json::to_value(&run).unwrap();
        assert_eq!(json["kind"], "workflow");
        assert_eq!(serde_json::from_value::<Principal>(json).unwrap(), run);
        // Control: other principals carry no workflow provenance.
        assert_eq!(Principal::System.flow_provenance(), None);
        // Saved from a team's SSO session, the run is held to what such a session reaches.
        let from_sso = Principal::Workflow {
            on_behalf_of: account,
            workspace,
            workflow: "wfl_1".into(),
            run: "wfr_1".into(),
            step: None,
            team_sso: true,
            sign_in_method: Some("sso:cfg_1".into()),
            permissions: Vec::new(),
        };
        assert!(from_sso.team_sso());
        let json = serde_json::to_value(&from_sso).unwrap();
        assert_eq!(serde_json::from_value::<Principal>(json).unwrap(), from_sso);
    }

    #[test]
    fn a_person_started_it_only_in_a_session_with_a_key_or_by_asking_the_assistant() {
        let (account, session, workspace) =
            (AccountId::new(), SessionId::new(), WorkspaceId::new());
        for person in [
            Principal::Account { account, session },
            Principal::WorkspaceSession {
                account,
                session,
                workspace,
            },
            Principal::ApiKey {
                account,
                workspace,
                key: "k".into(),
                team_sso: false,
            },
            Principal::Assistant {
                on_behalf_of: account,
                team_sso: false,
            },
        ] {
            assert!(person.started_by_person(), "{person:?}");
        }
        assert!(!Principal::System.started_by_person());
        assert!(!Principal::Anonymous.started_by_person());
    }

    #[test]
    fn anonymous_and_system_have_no_account() {
        assert!(!Principal::Anonymous.is_signed_in());
        assert!(!Principal::System.is_signed_in());
        assert!(
            Principal::Account {
                account: AccountId::new(),
                session: SessionId::new()
            }
            .is_signed_in()
        );
    }

    #[test]
    fn the_wire_form_is_tagged() {
        let json = serde_json::to_value(Principal::System).expect("serialises");
        assert_eq!(json, serde_json::json!({ "kind": "system" }));
        let p = Principal::WorkspaceSession {
            account: AccountId::new(),
            session: SessionId::new(),
            workspace: WorkspaceId::new(),
        };
        let json = serde_json::to_value(&p).expect("serialises");
        assert_eq!(json["kind"], "workspace_session");
        assert_eq!(
            serde_json::from_value::<Principal>(json).expect("parses"),
            p
        );
    }

    #[test]
    fn bound_principals_name_their_workspace() {
        let (account, session, workspace) =
            (AccountId::new(), SessionId::new(), WorkspaceId::new());
        assert_eq!(
            Principal::WorkspaceSession {
                account,
                session,
                workspace
            }
            .bound_workspace(),
            Some(workspace)
        );
        assert_eq!(
            Principal::ApiKey {
                account,
                workspace,
                key: "k".into(),
                team_sso: false
            }
            .bound_workspace(),
            Some(workspace)
        );
        assert_eq!(
            Principal::Account { account, session }.bound_workspace(),
            None
        );
        assert_eq!(Principal::System.bound_workspace(), None);
    }

    #[test]
    fn a_workspace_session_is_a_browser_session() {
        let (account, session, workspace) =
            (AccountId::new(), SessionId::new(), WorkspaceId::new());
        let scoped = Principal::WorkspaceSession {
            account,
            session,
            workspace,
        };
        assert!(scoped.is_browser());
        assert_eq!(scoped.session(), Some(session));
        assert_eq!(scoped.account(), Some(account));
        assert!(Principal::Account { account, session }.is_browser());
        assert!(
            !Principal::ApiKey {
                account,
                workspace,
                key: "k".into(),
                team_sso: false
            }
            .is_browser()
        );
        assert!(
            !Principal::Assistant {
                on_behalf_of: account,
                team_sso: false
            }
            .is_browser()
        );
    }

    #[test]
    fn team_sso_follows_where_the_principal_came_from() {
        let (account, session, workspace) =
            (AccountId::new(), SessionId::new(), WorkspaceId::new());
        assert!(
            Principal::WorkspaceSession {
                account,
                session,
                workspace
            }
            .team_sso()
        );
        assert!(!Principal::Account { account, session }.team_sso());
        let key = |team_sso| Principal::ApiKey {
            account,
            workspace,
            key: "k".into(),
            team_sso,
        };
        assert!(key(true).team_sso() && !key(false).team_sso());
        // The flag is left out of the wire form when false, so older audit rows still read.
        let plain = serde_json::to_value(key(false)).unwrap();
        assert!(plain.get("team_sso").is_none(), "{plain}");
        let back: Principal = serde_json::from_value(plain).unwrap();
        assert_eq!(back, key(false));
        assert!(
            Principal::Assistant {
                on_behalf_of: account,
                team_sso: true
            }
            .team_sso()
        );
    }
}
