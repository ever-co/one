//! A driver's ops, run in the database's process through its target's `exec` (spec 035 / H14
//! decision 2).
//!
//! Each op's environment references are resolved here, just in time, and written on the exec's
//! standard input ahead of the op's script as the driver's preamble lines (psql's `\setenv`),
//! until the target's `exec` carries an environment itself (H04 decision 12). So:
//! - a value is written only if it has a password's shape (decision 17: 40 letters and digits),
//!   which needs no quoting; anything else is refused (`op_secret_shape`);
//! - the client's argv, which the driver gives, never carries a value;
//! - a failed op's output is kept only after every value it resolved is redacted from it, and
//!   only its end, cut so that no part of a value can stay at either edge;
//! - the exec has no terminal and no rendezvous: a session H18 would never record.

use std::collections::BTreeMap;
use std::time::Duration;

use ever_one_core::OneError;
use ever_one_database_engine_api::{DbSpec, EngineOp, Problem};
use ever_one_deploy_api::workload_target::{
    ExecInput, ExecOutput, ExecRequest, Subject, TargetCx, TargetDirectory, TargetError, TargetRow,
    WorkloadTarget, WorkloadTargets,
};
use ever_one_op_secrets::{kept, password_shaped};
use ever_one_secrets_api::SecretValue;
use ever_one_secrets_api::config::ConfigResolver;

/// How long one op may run.
const OP_DEADLINE: Duration = Duration::from_secs(300);

/// How much of a failed op's output is read, at most.
const OUTPUT_READ: usize = 1 << 20;

/// Why ops did not run through. Every text is redacted.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum OpFailure {
    /// Try again later: the database is not running, a value is not written yet.
    Transient(String),
    /// Never runs as it is: a value of another shape, an op the driver cannot run so, a failed op.
    Refused(String),
}

impl std::fmt::Display for OpFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Transient(why) | Self::Refused(why) => f.write_str(why),
        }
    }
}

/// Whether `name` is an environment variable's name: capitals, digits and `_`, not a digit first.
fn env_name(name: &str) -> bool {
    name.bytes()
        .next()
        .is_some_and(|b| b.is_ascii_uppercase() || b == b'_')
        && name
            .bytes()
            .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'_')
}

/// The values an op resolved, as the redactor takes them.
fn exposed(values: &[SecretValue]) -> Vec<&str> {
    values.iter().map(SecretValue::expose).collect()
}

fn problems(problems: &[Problem]) -> String {
    problems
        .iter()
        .map(|p| format!("{}: {}", p.pointer, p.message))
        .collect::<Vec<_>>()
        .join("; ")
}

/// Runs ops in a database's process.
#[derive(Clone)]
pub(crate) struct Runner {
    pub(crate) targets: WorkloadTargets,
    pub(crate) directory: TargetDirectory,
    pub(crate) config: ConfigResolver,
}

impl Runner {
    /// Runs `ops` of the database `spec` in order, in its process on `target` for `subject`,
    /// stopping at the first that fails.
    ///
    /// # Errors
    /// The first op's failure, redacted.
    pub(crate) async fn run(
        &self,
        target: &str,
        subject: &Subject,
        spec: &DbSpec,
        ops: &[EngineOp],
    ) -> Result<(), OpFailure> {
        self.run_with(target, subject, spec, ops, &BTreeMap::new())
            .await
    }

    /// [`Self::run`], where a reference that pins no stored value is one of `given` by its name:
    /// a value only this call holds (a temporary login's password, decision 20), shape-checked
    /// and redacted as any other.
    ///
    /// # Errors
    /// The first op's failure, redacted.
    pub(crate) async fn run_with(
        &self,
        target: &str,
        subject: &Subject,
        spec: &DbSpec,
        ops: &[EngineOp],
        given: &BTreeMap<String, SecretValue>,
    ) -> Result<(), OpFailure> {
        let driver = crate::drivers().get(&spec.engine).ok_or_else(|| {
            OpFailure::Refused(format!("no driver of `{}` is installed here", spec.engine))
        })?;
        let row = self
            .directory
            .resolve(target)
            .await
            .map_err(|e| OpFailure::Transient(format!("the target `{target}`: {e}")))?
            .ok_or_else(|| OpFailure::Refused(format!("the target `{target}` is gone")))?;
        let adapter = self.targets.get(row.kind).ok_or_else(|| {
            OpFailure::Refused(format!(
                "no adapter runs `{:?}` targets here, so `{target}`'s ops cannot run",
                row.kind
            ))
        })?;
        for (i, op) in ops.iter().enumerate() {
            let at = format!("op {} of {}", i + 1, ops.len());
            let exec = driver
                .op_exec(spec, op)
                .map_err(|p| OpFailure::Refused(format!("{at}: {}", problems(&p))))?;
            let mut values = Vec::new();
            let mut input = String::new();
            for (name, reference) in op.env_refs() {
                if !env_name(name) {
                    return Err(OpFailure::Refused(format!(
                        "{at}: `{name}` is not an environment variable's name"
                    )));
                }
                let value = match given.get(&reference.name) {
                    Some(value) if reference.pinned.is_empty() => value.clone(),
                    _ => self.value(subject, name, reference, &at).await?,
                };
                if !password_shaped(value.expose()) {
                    return Err(OpFailure::Refused(format!(
                        "op_secret_shape: {at}: the value of `{name}` (`{}`) is not a password's shape (40 letters and digits), the only shape an op's session is given (spec 035 / H14)",
                        reference.name
                    )));
                }
                input.push_str(&exec.preamble.line(name, value.expose()));
                values.push(value);
            }
            input.push_str(&exec.script);
            let request = ExecRequest {
                process: exec.process.clone(),
                command: exec.argv.clone(),
                ..ExecRequest::default()
            };
            let ran = tokio::time::timeout(
                OP_DEADLINE,
                exchange(adapter.as_ref(), &row, subject, request, input.into_bytes()),
            )
            .await;
            match ran {
                Err(_) => {
                    return Err(OpFailure::Transient(format!(
                        "{at} did not end within {} s",
                        OP_DEADLINE.as_secs()
                    )));
                }
                Ok(Err(TargetError::Unsupported(what))) => {
                    return Err(OpFailure::Refused(format!(
                        "{at}: the target cannot run it ({what})"
                    )));
                }
                Ok(Err(e)) => {
                    let why = kept(&e.to_string(), false, &exposed(&values));
                    return Err(OpFailure::Transient(format!("{at}: {why}")));
                }
                Ok(Ok(Exchanged { code: 0, .. })) => {}
                Ok(Ok(Exchanged {
                    code,
                    output,
                    truncated,
                })) => {
                    return Err(OpFailure::Refused(format!(
                        "{at} exited {code}: {}",
                        kept(&output, truncated, &exposed(&values))
                    )));
                }
            }
        }
        Ok(())
    }

    /// The value of `reference`, read now; a value not written yet waits (the credentials are
    /// made by a consumer).
    async fn value(
        &self,
        subject: &Subject,
        name: &str,
        reference: &ever_one_deploy_api::workload::SecretRef,
        at: &str,
    ) -> Result<SecretValue, OpFailure> {
        self.config
            .materialize(subject.workspace, &reference.pinned)
            .await
            .map_err(|e| match e {
                OneError::NotFound(_) => OpFailure::Transient(format!(
                    "{at}: the value of `{name}` (`{}`) is not written yet",
                    reference.name
                )),
                OneError::NotConfigured(_) | OneError::Forbidden(_) | OneError::Invalid(_) => {
                    OpFailure::Refused(format!(
                        "{at}: the value of `{name}` (`{}`) does not resolve",
                        reference.name
                    ))
                }
                _ => OpFailure::Transient(format!(
                    "{at}: the value of `{name}` (`{}`) could not be read now",
                    reference.name
                )),
            })
    }
}

/// What an op's session ended with.
struct Exchanged {
    code: i32,
    output: String,
    truncated: bool,
}

/// One session: `input` on standard input, closed, then the output until the command ends.
async fn exchange(
    adapter: &dyn WorkloadTarget,
    row: &TargetRow,
    subject: &Subject,
    request: ExecRequest,
    input: Vec<u8>,
) -> Result<Exchanged, TargetError> {
    let mut session = adapter
        .exec(&TargetCx::new(), row, subject, request)
        .await?;
    session.send(ExecInput::Stdin(input)).await?;
    session.send(ExecInput::Close).await?;
    let mut output = Vec::new();
    let mut truncated = false;
    while let Some(frame) = session.next().await {
        match frame {
            ExecOutput::Stdout(bytes) | ExecOutput::Stderr(bytes) => {
                let room = OUTPUT_READ.saturating_sub(output.len());
                truncated |= bytes.len() > room;
                output.extend_from_slice(&bytes[..bytes.len().min(room)]);
            }
            ExecOutput::Exit(code) => {
                return Ok(Exchanged {
                    code,
                    output: String::from_utf8_lossy(&output).into_owned(),
                    truncated,
                });
            }
        }
    }
    Err(TargetError::Transient(
        "the session ended before its command did".into(),
    ))
}

#[cfg(test)]
mod tests {
    use super::env_name;

    /// A name is an environment variable's (the value's shape and the redactor are
    /// `ever-one-op-secrets`'s, tested there).
    #[test]
    fn a_name_is_an_environment_variables() {
        assert!(env_name("PW") && env_name("APP_B") && !env_name("pw") && !env_name("1X"));
        assert!(!env_name("PW\n\\! rm") && !env_name(""));
    }
}
