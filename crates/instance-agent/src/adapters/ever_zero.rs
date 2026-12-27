//! The `ever-zero` adapter, reserved (IA §6.10; spec 016 decision 26): Ever Zero agents join when
//! they are ready. The slot exists so nothing else changes then; until its adapter ships every call
//! answers `Unsupported("ever-zero")` and the image carries no harness for it.

use async_trait::async_trait;
use ever_one_instance_proto::routes::RuntimeKind;

use super::{
    AdapterCapabilities, AdapterError, AdapterHealth, AttachMode, CompatStatus, EventStream,
    HealthCheck, InstallReport, MessageDelivery, MidRunMessages, ReleaseCtx, RunHandle, RunId,
    RunMessage, RuntimeAdapter, SandboxKind, SessionAttach, StopMode, StopOutcome, TaskSpec,
};

static CAPABILITIES: AdapterCapabilities = AdapterCapabilities {
    streaming_events: false,
    mid_run_messages: MidRunMessages::ResumeOnly,
    resume: false,
    pre_tool_policy: false,
    mcp: false,
    native_skills: false,
    sandbox: SandboxKind::VmUser,
    interactive_takeover: false,
    providers: &[],
};

const WHAT: &str = "ever-zero";

/// The reserved adapter.
#[derive(Debug, Default, Clone, Copy)]
pub struct EverZeroAdapter;

#[async_trait]
impl RuntimeAdapter for EverZeroAdapter {
    fn kind(&self) -> RuntimeKind {
        RuntimeKind::EverZero
    }

    fn capabilities(&self) -> &AdapterCapabilities {
        &CAPABILITIES
    }

    async fn install(&self, _release: &ReleaseCtx) -> Result<InstallReport, AdapterError> {
        Err(AdapterError::Unsupported(WHAT))
    }

    async fn start_task(&self, _spec: TaskSpec) -> Result<RunHandle, AdapterError> {
        Err(AdapterError::Unsupported(WHAT))
    }

    async fn send_message(
        &self,
        _run: &RunId,
        _msg: RunMessage,
    ) -> Result<MessageDelivery, AdapterError> {
        Err(AdapterError::Unsupported(WHAT))
    }

    fn stream_events(&self, _run: &RunId) -> Result<EventStream, AdapterError> {
        Err(AdapterError::Unsupported(WHAT))
    }

    async fn attach_session(
        &self,
        _run: &RunId,
        _mode: AttachMode,
    ) -> Result<SessionAttach, AdapterError> {
        Err(AdapterError::Unsupported(WHAT))
    }

    async fn stop(&self, _run: &RunId, _mode: StopMode) -> Result<StopOutcome, AdapterError> {
        Err(AdapterError::Unsupported(WHAT))
    }

    async fn health(&self) -> AdapterHealth {
        AdapterHealth {
            ok: false,
            version: String::new(),
            compat: CompatStatus::Unsupported,
            detail: vec![HealthCheck {
                name: "reserved".into(),
                ok: false,
                detail: "Ever Zero agents join when their adapter ships (IA §6.10)".into(),
            }],
        }
    }
}

#[cfg(test)]
mod tests {
    use super::EverZeroAdapter;
    use crate::adapters::{AdapterError, RuntimeAdapter as _};

    #[tokio::test]
    async fn every_call_is_unsupported() {
        let a = EverZeroAdapter;
        assert!(matches!(
            a.install(&crate::adapters::ReleaseCtx::default()).await,
            Err(AdapterError::Unsupported("ever-zero"))
        ));
        assert!(matches!(
            a.stream_events(&"r".to_owned()),
            Err(AdapterError::Unsupported("ever-zero"))
        ));
        assert!(!a.health().await.ok);
    }
}
