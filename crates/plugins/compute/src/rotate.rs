//! `compute.servers_ssh_rotate` (spec 025 / H04 decision 5a): rotates a server's SSH
//! key with two slots, so a failed rotation never locks One out. Install the new key with the
//! old one, log in with the new one, only then remove the old one and swap the slots. If the
//! test login fails, the new key's slot is dropped and the old key keeps working.

use std::time::Duration;

use async_trait::async_trait;
use ever_one_programs::{CANCEL, Flow, Program, SignalSpec, Spec, StepCx, StepError, StepResult};
use serde::{Deserialize, Serialize};
use serde_json::json;

use crate::ssh::{self, Pin, Target, scripts};

/// The program's kind.
pub(crate) const KIND: &str = "compute.servers_ssh_rotate";
const SIGNALS: &[SignalSpec] = &[SignalSpec::new(CANCEL, "compute:manage")];

/// What the rotation remembers (never a key: both slots are sealed on the server row).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct State {
    pub(crate) server: String,
    pub(crate) target: Target,
    pub(crate) host_key: String,
}

/// The program.
pub(crate) struct ServersSshRotate(pub(crate) crate::Deps);

fn ssh_error(e: ssh::SshError) -> StepError {
    if e.transient() {
        StepError::transient(e)
    } else {
        StepError::permanent(e)
    }
}

impl ServersSshRotate {
    async fn run_with(
        &self,
        key: &ssh::Key,
        state: &State,
        command: &'static str,
        stdin: &[u8],
    ) -> Result<ssh::Output, StepError> {
        let mut session = self
            .0
            .ssh
            .connect(&state.target, key, &Pin::Expect(state.host_key.clone()))
            .await
            .map_err(ssh_error)?;
        let out = session
            .exec(command, stdin, Duration::from_secs(30))
            .await
            .map_err(ssh_error);
        session.close().await;
        out
    }
}

#[async_trait]
impl Program for ServersSshRotate {
    const KIND: &'static str = KIND;
    type State = State;

    fn spec(&self) -> Spec {
        Spec {
            start: "prepare",
            group: Some("server-lifecycle"),
            signals: SIGNALS,
            on_fail: Some("discard"),
            on_cancel: Some("discard"),
            max_attempts: 5,
            hard_deadline: Some(Duration::from_hours(1)),
            ..Spec::DEFAULT
        }
    }

    async fn step(&self, cx: &mut StepCx<'_>, state: &mut State) -> StepResult {
        let deps = &self.0;
        match cx.label() {
            // A new key in the second slot (a retry reuses the one already there).
            "prepare" => {
                if crate::ssh_keys::open_next(deps, &state.server)
                    .await
                    .map_err(StepError::transient)?
                    .is_none()
                {
                    let (private, public) =
                        crate::ssh_keys::generate(&format!("ever-one {}", state.server))
                            .map_err(StepError::permanent)?;
                    crate::ssh_keys::store_next(deps, &state.server, &private, &public)
                        .await
                        .map_err(StepError::transient)?;
                }
                Ok(Flow::next("add"))
            }
            // Logged in with the old key: the new key's line goes into authorized_keys.
            "add" => {
                let old = crate::ssh_keys::open(deps, &state.server)
                    .await
                    .map_err(StepError::transient)?
                    .ok_or_else(|| StepError::permanent("the server has no active SSH key"))?;
                let (_, public) = crate::ssh_keys::open_next(deps, &state.server)
                    .await
                    .map_err(StepError::transient)?
                    .ok_or_else(|| StepError::permanent("the new key is gone"))?;
                let out = self
                    .run_with(
                        &old,
                        state,
                        scripts::ADD_KEY,
                        format!("{public}\n").as_bytes(),
                    )
                    .await?;
                if !out.ok() {
                    return Err(StepError::transient("the host did not take the new key"));
                }
                Ok(Flow::next("test"))
            }
            // The new key must log in before the old one is touched.
            "test" => {
                let (new, _) = crate::ssh_keys::open_next(deps, &state.server)
                    .await
                    .map_err(StepError::transient)?
                    .ok_or_else(|| StepError::permanent("the new key is gone"))?;
                let out = self
                    .run_with(&new, state, scripts::SH, b"exit 0\n")
                    .await
                    .map_err(|e| {
                        StepError::permanent(format!(
                            "the new key does not log in ({}); the old key is kept",
                            e.message()
                        ))
                    })?;
                if !out.ok() {
                    return Err(StepError::permanent(
                        "the new key's login did not work; the old key is kept",
                    ));
                }
                Ok(Flow::next("remove_old"))
            }
            "remove_old" => {
                let (new, _) = crate::ssh_keys::open_next(deps, &state.server)
                    .await
                    .map_err(StepError::transient)?
                    .ok_or_else(|| StepError::permanent("the new key is gone"))?;
                let old_public = crate::ssh_keys::public(deps, &state.server)
                    .await
                    .map_err(StepError::transient)?
                    .unwrap_or_default();
                if !old_public.is_empty() {
                    let out = self
                        .run_with(
                            &new,
                            state,
                            scripts::REMOVE_KEY,
                            format!("{old_public}\n").as_bytes(),
                        )
                        .await?;
                    if !out.ok() {
                        return Err(StepError::transient("the host did not drop the old key"));
                    }
                }
                Ok(Flow::next("swap"))
            }
            "swap" => {
                crate::ssh_keys::promote_next(deps, &state.server)
                    .await
                    .map_err(StepError::transient)?;
                Flow::done(&json!({ "server": state.server, "rotated": true }))
            }
            // Compensation: the old key stays; the half-made new one is dropped.
            "discard" => {
                crate::ssh_keys::discard_next(deps, &state.server)
                    .await
                    .map_err(StepError::transient)?;
                Flow::done(&json!({ "server": state.server, "rotated": false }))
            }
            other => Err(StepError::permanent(format!(
                "{KIND} has no step `{other}`"
            ))),
        }
    }
}
