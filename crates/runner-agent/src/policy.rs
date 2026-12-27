//! The node's agent policy (spec 025 / H04): One pushes the effective policy (`policy.apply`) when
//! it changes and when the hash this node reports at `hello` is not the one One resolves. The node
//! keeps it in its state directory (`policy.json`, so it holds across restarts and while offline),
//! reports its hash at `hello`, and reads it. Until One has pushed one, the node runs by One's
//! built-in policy.

use std::path::{Path, PathBuf};
use std::sync::{Arc, PoisonError, RwLock};

use async_trait::async_trait;
use ever_one_node_proto::command::{Command, ErrorCode, Outcome};
use ever_one_node_proto::policy::{EffectivePolicy, PolicyApply};
use serde_json::json;

use crate::link::CommandHandler;

/// The policy this node holds.
#[derive(Debug, Default)]
pub struct Policy {
    path: Option<PathBuf>,
    held: RwLock<Option<PolicyApply>>,
}

impl Policy {
    /// The policy kept under `state_dir` (none kept: One's built-in one until One pushes one).
    #[must_use]
    pub fn at(state_dir: Option<&Path>) -> Self {
        let path = state_dir.map(|d| d.join("policy.json"));
        let held = path
            .as_ref()
            .and_then(|p| std::fs::read(p).ok())
            .and_then(|bytes| serde_json::from_slice::<PolicyApply>(&bytes).ok())
            .filter(|p| p.policy.hash() == p.hash);
        Self {
            path,
            held: RwLock::new(held),
        }
    }

    /// What the node runs by.
    #[must_use]
    pub fn current(&self) -> EffectivePolicy {
        self.held
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .as_ref()
            .map(|p| p.policy.clone())
            .unwrap_or_default()
    }

    /// The hash of the policy One pushed, reported at `hello`; `None` before One pushed one.
    #[must_use]
    pub fn hash(&self) -> Option<String> {
        self.held
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .as_ref()
            .map(|p| p.hash.clone())
    }

    /// Keeps `applied` (on disk first, so a crash keeps the old or the new one whole).
    ///
    /// # Errors
    /// The policy could not be written.
    pub fn keep(&self, applied: PolicyApply) -> Result<(), String> {
        if let Some(path) = &self.path {
            if let Some(dir) = path.parent() {
                std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
            }
            let tmp = path.with_extension("tmp");
            std::fs::write(&tmp, serde_json::to_vec(&applied).unwrap_or_default())
                .map_err(|e| e.to_string())?;
            std::fs::rename(&tmp, path).map_err(|e| e.to_string())?;
        }
        *self.held.write().unwrap_or_else(PoisonError::into_inner) = Some(applied);
        Ok(())
    }
}

/// `policy.apply`: payload [`PolicyApply`], answer `{ "applied": <hash> }`.
pub struct PolicyApplyHandler(pub Arc<Policy>);

#[async_trait]
impl CommandHandler for PolicyApplyHandler {
    async fn handle(&self, command: &Command) -> Outcome {
        let Ok(applied) = serde_json::from_value::<PolicyApply>(command.payload.clone()) else {
            return Outcome::error(ErrorCode::INVALID, "the payload is a policy and its hash");
        };
        if applied.policy.hash() != applied.hash {
            return Outcome::error(
                ErrorCode::INVALID,
                "the policy's hash is not the policy's: it was changed on the way",
            );
        }
        let hash = applied.hash.clone();
        match self.0.keep(applied) {
            Ok(()) => Outcome::Ok {
                value: json!({ "applied": hash }),
            },
            Err(e) => Outcome::error(
                ErrorCode::FAILED,
                format!("the policy could not be kept: {e}"),
            ),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use ever_one_node_proto::command::{Command, Outcome};
    use ever_one_node_proto::policy::{EffectivePolicy, PolicyApply};

    use super::{Policy, PolicyApplyHandler};
    use crate::link::CommandHandler as _;

    fn command(payload: serde_json::Value) -> Command {
        Command {
            id: "cmd_1".into(),
            key: "k".into(),
            name: ever_one_node_proto::command::POLICY_APPLY.into(),
            payload,
            expires_at_ms: None,
            principal: None,
            plan: None,
            sig: None,
        }
    }

    /// A pushed policy is kept across restarts and its hash is what the node reports; one whose
    /// hash does not match it is refused.
    #[tokio::test]
    async fn a_pushed_policy_is_kept_and_reported() {
        let dir = std::env::temp_dir().join(format!("one-policy-{}", ulid::Ulid::new()));
        let policy = Arc::new(Policy::at(Some(&dir)));
        assert_eq!(policy.hash(), None, "nothing pushed yet");
        assert_eq!(policy.current(), EffectivePolicy::default());
        let pushed = EffectivePolicy {
            read_only: true,
            discovery_period_s: 3600,
            ..EffectivePolicy::default()
        };
        let applied = PolicyApply {
            hash: pushed.hash(),
            policy: pushed.clone(),
        };
        let handler = PolicyApplyHandler(policy.clone());
        let answer = handler
            .handle(&command(serde_json::to_value(&applied).unwrap()))
            .await;
        assert!(matches!(answer, Outcome::Ok { .. }), "{answer:?}");
        assert_eq!(policy.hash().as_deref(), Some(pushed.hash().as_str()));
        // After a restart the node holds it still.
        let again = Policy::at(Some(&dir));
        assert_eq!(again.current(), pushed);

        let mut tampered = serde_json::to_value(&applied).unwrap();
        tampered["policy"]["read_only"] = false.into();
        let refused = handler.handle(&command(tampered)).await;
        assert!(matches!(refused, Outcome::Error { .. }), "{refused:?}");
        assert!(policy.current().read_only, "the kept policy is unchanged");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
