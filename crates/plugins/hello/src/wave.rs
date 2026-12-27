//! The reference program (spec 023): how a plugin defines a durable program and starts it from a
//! request. A request handler never acts on the outside world (decision 10a); it starts the
//! program in its own transaction, and the program's steps do the work.
//!
//! `hello.wave` asks a person to wave back (`NeedsHuman`), and ends when they do (`wake`) or when
//! someone cancels it (`cancel`, which runs its `wave_off` compensation).

use async_trait::async_trait;
use ever_one_programs::{
    CANCEL, Flow, Program, SignalSpec, Spec, StepCx, StepError, StepResult, WAKE,
};
use serde::{Deserialize, Serialize};

/// The permission that starts a wave, and answers or cancels one.
pub const WRITE: &str = "hello:write";

/// What a wave remembers. `note` is never published: a program's state stays out of every event
/// and every view (the end-to-end suite plants a value here to prove it).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WaveState {
    /// Who to wave back to.
    pub name: String,
    /// Private to the program.
    #[serde(default)]
    pub note: String,
}

/// `hello.wave`.
#[derive(Debug, Clone, Copy, Default)]
pub struct Wave;

const SIGNALS: &[SignalSpec] = &[SignalSpec::new(CANCEL, WRITE), SignalSpec::new(WAKE, WRITE)];

#[async_trait]
impl Program for Wave {
    const KIND: &'static str = "hello.wave";
    type State = WaveState;

    fn spec(&self) -> Spec {
        Spec {
            signals: SIGNALS,
            on_cancel: Some("wave_off"),
            // Nobody waves back for ever: a day, then it ends (and retention removes it).
            hard_deadline: Some(std::time::Duration::from_hours(24)),
            ..Spec::DEFAULT
        }
    }

    async fn step(&self, cx: &mut StepCx<'_>, state: &mut WaveState) -> StepResult {
        match cx.label() {
            "start" if cx.woken() => Flow::done(&serde_json::json!({ "waved": state.name })),
            "start" => Err(StepError::needs_human(format!(
                "wave back to {}",
                state.name
            ))),
            "wave_off" => Flow::done(&serde_json::json!({ "waved": false })),
            other => Err(StepError::permanent(format!(
                "hello.wave has no step `{other}`"
            ))),
        }
    }
}
