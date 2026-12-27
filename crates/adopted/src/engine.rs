//! [`EngineThings`]: containers and Compose stacks, acted on through the engine's API.
//!
//! | Verb | Container `<name>` | Stack (Compose project `<name>`) |
//! |---|---|---|
//! | `status` | `GET /containers/<name>/json` → state, since, detail | every member's state, combined |
//! | `logs` | `GET /containers/<id>/logs?stdout=1&stderr=1&tail=<n>&timestamps=1` | each member's last lines, prefixed with its service |
//! | `start` | `POST /containers/<id>/start` | each member, by name |
//! | `stop` | `POST /containers/<id>/stop?t=10` | each member, in reverse name order |
//! | `restart` | `POST /containers/<id>/restart?t=10` | each member, by name |
//!
//! **Exactly the named object.** The engine answers `/containers/<x>/…` for a full id, an exact
//! name, *or any unique prefix of an id*; so a container is first looked up by its name, the
//! answer must carry exactly that name, and every later request names it by the full id that
//! answer gave. A stack's members are the containers labelled `com.docker.compose.project=<name>`
//! that are not one-off runs (`com.docker.compose.oneoff=False`), each acted on by its full id.
//!
//! Never acted on: a container Ever One manages (label `ever.managed=true`) and the container the
//! agent itself runs in. After an act the state is read back. Nothing is created, removed or
//! reconfigured, and no command runs inside a container.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use async_trait::async_trait;
use ever_one_discovery_api::adopt::{MAX_LOG_BYTES, MAX_LOG_LINES, log_lines};
use ever_one_discovery_api::{
    ActAnswer, ActError, Alias, InPlace, Item, LogsAnswer, MemberState, State, StatusAnswer, Verb,
    kinds,
};
use serde_json::{Value, json};

use crate::http::{Engine, EngineError, Reply, SocketEngine, percent_encode};
use crate::own;

/// The id of the probe that finds containers and stacks (the engine probe's own id).
pub const ENGINE_PROBE: &str = "engine";

/// The verbs the engine carries out on a container or a stack.
const VERBS: &[Verb] = &[
    Verb::Status,
    Verb::Logs,
    Verb::Start,
    Verb::Stop,
    Verb::Restart,
];

/// The label the engine's Compose tool puts on every container of a project.
pub const PROJECT_LABEL: &str = "com.docker.compose.project";

/// The label Compose puts on a container of a one-off run (`compose run`): `True` or `False`.
pub const ONEOFF_LABEL: &str = "com.docker.compose.oneoff";

/// The label on everything Ever One itself created.
pub const MANAGED_LABEL: &str = "ever.managed";

/// The label naming a container's Compose service.
const SERVICE_LABEL: &str = "com.docker.compose.service";

/// The longest container or project name.
const MAX_NAME: usize = 255;

/// The least time that must be left before the command's deadline to act on one more member of
/// a stack (stopping one waits up to ten seconds for it).
pub const MEMBER_TIME: Duration = Duration::from_secs(15);

/// What a member that was not acted on because time ran out reports.
pub const NOT_ATTEMPTED: &str = "not attempted: the command's time ran out";

/// Whether `name` is a container name in the engine's own grammar (`[a-zA-Z0-9][a-zA-Z0-9_.-]+`:
/// at least two and at most 255 characters). Compose project names are a subset. Only such a
/// name goes into a request path.
#[must_use]
pub fn valid_name(name: &str) -> bool {
    let mut bytes = name.bytes();
    (2..=MAX_NAME).contains(&name.len())
        && bytes.next().is_some_and(|b| b.is_ascii_alphanumeric())
        && bytes.all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'-'))
}

/// Containers and Compose stacks, through the container engine's API.
#[derive(Clone)]
pub struct EngineThings {
    engine: Arc<dyn Engine>,
    /// The ids (or id prefixes) of the container the agent runs in.
    own: Vec<String>,
}

impl std::fmt::Debug for EngineThings {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("EngineThings")
            .field("own", &self.own)
            .finish_non_exhaustive()
    }
}

impl EngineThings {
    /// The provider over `engine`, knowing the agent's own container when it runs in one.
    #[must_use]
    pub fn new(engine: Arc<dyn Engine>) -> Self {
        Self {
            engine,
            own: own::own_container_ids(),
        }
    }

    /// The provider over the engine behind the socket at `socket`.
    #[must_use]
    pub fn at(socket: impl Into<PathBuf>) -> Self {
        Self::new(Arc::new(SocketEngine::new(socket)))
    }

    /// The same provider taking the container `ids` (or id prefixes) for the agent's own.
    #[must_use]
    pub fn with_own(mut self, ids: Vec<String>) -> Self {
        self.own = ids;
        self
    }
}

#[async_trait]
impl InPlace for EngineThings {
    fn kinds(&self) -> Vec<&'static str> {
        vec![kinds::CONTAINER, kinds::STACK]
    }

    fn verbs(&self, kind: &str) -> Vec<Verb> {
        if kind == kinds::CONTAINER || kind == kinds::STACK {
            VERBS.to_vec()
        } else {
            Vec::new()
        }
    }

    /// The engine probe finds the containers and, from their labels, the stacks.
    fn probes(&self) -> Vec<&'static str> {
        vec![ENGINE_PROBE]
    }

    fn admit(&self, alias: &Alias, item: &Item) -> Result<(), String> {
        if !valid_name(&alias.native) {
            return Err("not a name the engine gives a container or a project".to_owned());
        }
        let id = item
            .attrs
            .get("id")
            .and_then(Value::as_str)
            .unwrap_or_default();
        if alias.kind == kinds::CONTAINER && own::is_own(id, &self.own) {
            return Err("the container this agent runs in".to_owned());
        }
        Ok(())
    }

    async fn act(
        &self,
        alias: &Alias,
        verb: Verb,
        args: &Value,
        deadline: Option<Instant>,
    ) -> Result<Value, ActError> {
        let stack = match alias.kind.as_str() {
            kinds::CONTAINER => false,
            kinds::STACK => true,
            other => return Err(ActError::Unsupported(format!("the engine has no {other}"))),
        };
        if !VERBS.contains(&verb) {
            return Err(ActError::Unsupported(self.unsupported(&alias.kind, verb)));
        }
        let name = alias.native.as_str();
        if !valid_name(name) {
            return Err(ActError::Refused(format!(
                "the adopted name is not a {} name",
                if stack {
                    "Compose project"
                } else {
                    "container"
                }
            )));
        }
        let answer = match (stack, verb) {
            (false, Verb::Status) => json!(status_of(&self.find(name).await?.inspect)),
            (false, Verb::Logs) => {
                let lines = log_lines(args)?;
                let found = self.find(name).await?;
                json!(LogsAnswer::tail(
                    self.container_log(&found.id, lines).await?,
                    lines
                ))
            }
            (false, _) => {
                let found = self.find(name).await?;
                self.container_act(&found.id, verb).await?;
                json!(ActAnswer {
                    state: self.state_by_id(&found.id).await,
                    members: Vec::new(),
                })
            }
            (true, Verb::Status) => json!(combined(&self.members(name).await?)),
            (true, Verb::Logs) => json!(self.stack_logs(name, log_lines(args)?).await?),
            (true, _) => json!(self.stack_act(name, verb, deadline).await?),
        };
        Ok(answer)
    }
}

/// A container found by its exact name.
struct Found {
    /// Its full id: every later request names it by this.
    id: String,
    /// The engine's description of it.
    inspect: Value,
}

/// One container of a stack.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Member {
    /// Its full id.
    id: String,
    /// Its name (or its short id when it has no name in the engine's grammar).
    name: String,
    service: Option<String>,
    state: State,
}

impl Member {
    /// What a log line of this member is prefixed with: its service, else its name.
    fn label(&self) -> &str {
        self.service.as_deref().unwrap_or(&self.name)
    }

    fn report(&self, error: Option<String>) -> MemberState {
        MemberState {
            name: self.name.clone(),
            service: self.service.clone(),
            state: self.state,
            error,
        }
    }
}

impl EngineThings {
    async fn get(&self, path: &str) -> Result<Reply, ActError> {
        self.engine.get(path).await.map_err(no_answer)
    }

    /// Refuses a container Ever One manages and the agent's own.
    fn refuse(&self, id: &str, labels: &Value) -> Result<(), ActError> {
        if labels[MANAGED_LABEL].as_str() == Some("true") {
            return Err(ActError::Refused(
                "Ever One manages this container; it is not operated as adopted".to_owned(),
            ));
        }
        if own::is_own(id, &self.own) {
            return Err(ActError::Refused(
                "this is the container the agent runs in".to_owned(),
            ));
        }
        Ok(())
    }

    /// The container whose name is exactly `name`. The engine would also answer with a container
    /// whose id starts with `name`: such an answer is not this container, so it is not found.
    async fn find(&self, name: &str) -> Result<Found, ActError> {
        let reply = self.get(&format!("/containers/{name}/json")).await?;
        match reply.status {
            200 => {}
            404 => return Err(ActError::NotFound),
            _ => return Err(ActError::failed(reply.message())),
        }
        let inspect = reply
            .json()
            .ok_or_else(|| ActError::failed("the engine's answer was not JSON"))?;
        if inspect["Name"].as_str() != Some(format!("/{name}").as_str()) {
            return Err(ActError::NotFound);
        }
        let id = inspect["Id"]
            .as_str()
            .filter(|id| own::full_id(id))
            .ok_or_else(|| ActError::failed("the engine's answer has no container id"))?
            .to_owned();
        self.refuse(&id, &inspect["Config"]["Labels"])?;
        Ok(Found { id, inspect })
    }

    /// The state of the container with the full id `id`, read back after an act.
    async fn state_by_id(&self, id: &str) -> State {
        match self.get(&format!("/containers/{id}/json")).await {
            Ok(reply) if reply.status == 200 => reply
                .json()
                .map_or(State::Unknown, |inspect| status_of(&inspect).state),
            _ => State::Unknown,
        }
    }

    /// The last `lines` lines of the log of the container with the full id `id`, oldest first.
    async fn container_log(&self, id: &str, lines: usize) -> Result<Vec<String>, ActError> {
        let reply = self
            .get(&format!(
                "/containers/{id}/logs?stdout=1&stderr=1&tail={lines}&timestamps=1"
            ))
            .await?;
        match reply.status {
            200 => Ok(log_lines_of(&reply)),
            404 => Err(ActError::NotFound),
            _ => Err(ActError::failed(reply.message())),
        }
    }

    /// Asks the engine to `verb` the container with the full id `id`.
    async fn container_act(&self, id: &str, verb: Verb) -> Result<(), ActError> {
        let path = match verb {
            Verb::Start => format!("/containers/{id}/start"),
            Verb::Stop => format!("/containers/{id}/stop?t=10"),
            Verb::Restart => format!("/containers/{id}/restart?t=10"),
            other => {
                return Err(ActError::Unsupported(
                    self.unsupported(kinds::CONTAINER, other),
                ));
            }
        };
        let reply = self.engine.post(&path).await.map_err(no_answer)?;
        match reply.status {
            // 304: it already was in the state asked for.
            200..=299 | 304 => Ok(()),
            404 => Err(ActError::NotFound),
            _ => Err(ActError::failed(reply.message())),
        }
    }

    /// The containers of the Compose project `project` that the Compose tool itself would start
    /// and stop (not one-off runs), without Ever One's and the agent's own, sorted by name. A
    /// project without such containers is not at this place.
    async fn members(&self, project: &str) -> Result<Vec<Member>, ActError> {
        let filters = json!({
            "label": [format!("{PROJECT_LABEL}={project}"), format!("{ONEOFF_LABEL}=False")]
        })
        .to_string();
        let reply = self
            .get(&format!(
                "/containers/json?all=1&filters={}",
                percent_encode(&filters)
            ))
            .await?;
        if reply.status != 200 {
            return Err(ActError::failed(reply.message()));
        }
        let listed = reply
            .json()
            .ok_or_else(|| ActError::failed("the engine's answer was not JSON"))?;
        let mut members: Vec<Member> = listed
            .as_array()
            .map(Vec::as_slice)
            .unwrap_or_default()
            .iter()
            // The filter is the engine's; it is checked here too.
            .filter(|entry| {
                let labels = &entry["Labels"];
                labels[PROJECT_LABEL].as_str() == Some(project)
                    && labels[ONEOFF_LABEL].as_str() != Some("True")
                    && labels[MANAGED_LABEL].as_str() != Some("true")
            })
            .filter_map(member_of)
            .filter(|member| !own::is_own(&member.id, &self.own))
            .collect();
        if members.is_empty() {
            return Err(ActError::NotFound);
        }
        members.sort_by(|a, b| a.name.cmp(&b.name));
        members.dedup_by(|a, b| a.id == b.id);
        Ok(members)
    }

    async fn stack_logs(&self, project: &str, lines: usize) -> Result<LogsAnswer, ActError> {
        let members = self.members(project).await?;
        // Each member gets an equal share of the answer's bounds before its lines join the rest.
        let count = members.len();
        let share = (MAX_LOG_LINES / count).clamp(1, lines);
        let bytes = MAX_LOG_BYTES / count;
        let mut answer = LogsAnswer {
            lines: Vec::new(),
            truncated: share < lines,
        };
        for member in &members {
            let part = match self.container_log(&member.id, share).await {
                Ok(lines) => LogsAnswer::tail_within(
                    lines
                        .into_iter()
                        .map(|line| format!("{} | {line}", member.label())),
                    share,
                    bytes,
                ),
                Err(e) => LogsAnswer::tail_within(
                    [format!(
                        "{} | (the log could not be read: {})",
                        member.label(),
                        describe(&e)
                    )],
                    1,
                    bytes,
                ),
            };
            answer.truncated |= part.truncated;
            answer.lines.extend(part.lines);
        }
        Ok(answer)
    }

    /// `verb` on every member in turn (`stop` in reverse name order), then the states read back.
    /// A member is only started on with at least [`MEMBER_TIME`] left before `deadline`; the
    /// ones after it report [`NOT_ATTEMPTED`].
    async fn stack_act(
        &self,
        project: &str,
        verb: Verb,
        deadline: Option<Instant>,
    ) -> Result<ActAnswer, ActError> {
        let mut members = self.members(project).await?;
        if verb == Verb::Stop {
            members.reverse();
        }
        let mut errors = Vec::with_capacity(members.len());
        let mut out_of_time = false;
        for member in &members {
            out_of_time |= deadline
                .is_some_and(|at| at.saturating_duration_since(Instant::now()) < MEMBER_TIME);
            if out_of_time {
                errors.push(Some(NOT_ATTEMPTED.to_owned()));
                continue;
            }
            errors.push(
                self.container_act(&member.id, verb)
                    .await
                    .err()
                    .map(|e| describe(&e)),
            );
        }
        let after = self.members(project).await.unwrap_or_default();
        let reports: Vec<MemberState> = members
            .iter()
            .zip(errors)
            .map(|(member, error)| {
                let now = after
                    .iter()
                    .find(|other| other.id == member.id)
                    .map_or(State::Unknown, |other| other.state);
                MemberState {
                    state: now,
                    ..member.report(error)
                }
            })
            .collect();
        let failed = reports.iter().filter(|r| r.error.is_some()).count();
        if failed > 0 {
            return Err(ActError::Failed {
                message: format!(
                    "{failed} of {} members could not {}",
                    reports.len(),
                    verb.as_str()
                ),
                output_tail: reports
                    .iter()
                    .map(|r| match &r.error {
                        Some(error) => format!("{}: {error}", r.name),
                        None => format!("{}: ok", r.name),
                    })
                    .collect(),
            });
        }
        let state = if after.is_empty() {
            State::Unknown
        } else {
            combined(&after).state
        };
        Ok(ActAnswer {
            state,
            members: reports,
        })
    }
}

/// An engine that gave no answer, as an [`ActError`].
fn no_answer(error: EngineError) -> ActError {
    match error {
        EngineError::NoEngine => ActError::Unsupported(error.to_string()),
        other => ActError::failed(other.to_string()),
    }
}

/// An [`ActError`] in a few words, for one member's line.
fn describe(error: &ActError) -> String {
    match error {
        ActError::NotFound => "not found".to_owned(),
        ActError::Failed { message, .. } => message.clone(),
        other => other.to_string(),
    }
}

/// The engine's word for a container's state, as a [`State`] (the inventory's own mapping).
fn engine_state(status: &str) -> State {
    match status {
        "running" => State::Running,
        "exited" | "created" | "paused" | "stopped" | "configured" => State::Stopped,
        "restarting" | "dead" => State::Failed,
        _ => State::Unknown,
    }
}

/// A short text the engine reported, made safe to show: no user-info, at most `limit`
/// characters, no control characters.
fn short(text: &str, limit: usize) -> Option<String> {
    let clean: String = ever_one_discovery_api::redact::url(text.trim())
        .chars()
        .filter(|c| !c.is_control())
        .take(limit)
        .collect();
    (!clean.is_empty()).then_some(clean)
}

/// The `status` answer from a container's description.
fn status_of(inspect: &Value) -> StatusAnswer {
    let raw = &inspect["State"];
    let word = raw["Status"].as_str().unwrap_or_default();
    let state = engine_state(word);
    let since_field = if state == State::Running {
        "StartedAt"
    } else {
        "FinishedAt"
    };
    // The engine says `0001-01-01T00:00:00Z` for "never".
    let since = raw[since_field]
        .as_str()
        .filter(|at| !at.starts_with("0001-"))
        .and_then(|at| short(at, 64));
    let mut detail = Vec::new();
    if !matches!(word, "running" | "exited") && !word.is_empty() {
        detail.push(format!(
            "the engine says {}",
            short(word, 32).unwrap_or_default()
        ));
    }
    if word == "exited"
        && let Some(code) = raw["ExitCode"].as_i64()
    {
        detail.push(format!("exit code {code}"));
    }
    if let Some(health) = raw["Health"]["Status"].as_str().and_then(|h| short(h, 32)) {
        detail.push(format!("health: {health}"));
    }
    if let Some(error) = raw["Error"].as_str().and_then(|e| short(e, 300)) {
        detail.push(error);
    }
    StatusAnswer {
        state,
        since,
        detail: (!detail.is_empty()).then(|| detail.join("; ")),
        members: Vec::new(),
    }
}

/// A container of the engine's list as a [`Member`]: it needs a full id (requests name it by
/// that); its name is shown when it is one the engine's grammar allows, else its short id.
fn member_of(entry: &Value) -> Option<Member> {
    let id = entry["Id"].as_str().filter(|id| own::full_id(id))?;
    let name = entry["Names"]
        .as_array()
        .and_then(|names| names.first())
        .and_then(Value::as_str)
        .map(|name| name.trim_start_matches('/'))
        .filter(|name| valid_name(name))
        .unwrap_or(&id[..12]);
    Some(Member {
        id: id.to_owned(),
        name: name.to_owned(),
        service: entry["Labels"][SERVICE_LABEL]
            .as_str()
            .and_then(|service| short(service, 128)),
        state: engine_state(entry["State"].as_str().unwrap_or_default()),
    })
}

/// A group's status: `running` when every member runs, `stopped` when none runs and none
/// failed, `failed` when one failed, `running` with "n of m running" in between.
fn combined(members: &[Member]) -> StatusAnswer {
    let total = members.len();
    let running = members.iter().filter(|m| m.state == State::Running).count();
    let failed = members.iter().any(|m| m.state == State::Failed);
    let state = if failed {
        State::Failed
    } else if running == 0 {
        State::Stopped
    } else {
        State::Running
    };
    StatusAnswer {
        state,
        since: None,
        detail: Some(format!("{running} of {total} running")),
        members: members.iter().map(|m| m.report(None)).collect(),
    }
}

/// The text lines of a log answer. A container without a terminal sends its log in frames (an
/// 8-byte header: the stream, three zero bytes, the payload's length in big-endian); a container
/// with one sends plain text. The engine says which by its content type since API 1.42; older
/// engines are told apart by the first header.
pub(crate) fn log_lines_of(reply: &Reply) -> Vec<String> {
    let framed = match reply.content_type.as_deref() {
        Some(kind) if kind.contains("multiplexed-stream") => true,
        _ => looks_framed(&reply.body),
    };
    let bytes = if framed {
        unframe(&reply.body)
    } else {
        reply.body.clone()
    };
    let text = String::from_utf8_lossy(&bytes);
    let mut lines: Vec<String> = text.split('\n').map(str::to_owned).collect();
    if lines.last().is_some_and(String::is_empty) {
        lines.pop();
    }
    lines
}

/// Whether `body` starts with a frame header: stream 0, 1 or 2, then three zero bytes.
fn looks_framed(body: &[u8]) -> bool {
    body.len() >= 8 && body[0] <= 2 && body[1..4] == [0, 0, 0]
}

/// The payloads of every frame of `body`, in order; a frame cut short keeps what arrived.
fn unframe(mut body: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(body.len());
    while body.len() >= 8 {
        let size = u32::from_be_bytes([body[4], body[5], body[6], body[7]]);
        let size = usize::try_from(size).unwrap_or(usize::MAX);
        let payload = &body[8..];
        let take = size.min(payload.len());
        out.extend_from_slice(&payload[..take]);
        body = &payload[take..];
    }
    out
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::sync::{Arc, Mutex};
    use std::time::{Duration, Instant};

    use async_trait::async_trait;
    use ever_one_discovery_api::adopt::MAX_LOG_BYTES;
    use ever_one_discovery_api::{
        ActAnswer, ActError, Alias, InPlace, Item, LogsAnswer, State, StatusAnswer, Verb,
    };
    use serde_json::{Value, json};

    use super::{EngineThings, NOT_ATTEMPTED, log_lines_of, valid_name};
    use crate::http::{Engine, EngineError, Reply};

    /// A container the fake engine knows.
    #[derive(Clone)]
    struct Held {
        id: String,
        state: &'static str,
        project: Option<&'static str>,
        service: Option<&'static str>,
        oneoff: bool,
        managed: bool,
        /// Acts on it answer 500.
        broken: bool,
    }

    /// A 64-hex id made from `name`, so a test can name it.
    fn id_for(name: &str) -> String {
        use std::fmt::Write as _;

        let hex = name.bytes().fold(String::new(), |mut hex, b| {
            let _ = write!(hex, "{b:02x}");
            hex
        });
        format!("{hex:0<64}")[..64].to_owned()
    }

    /// An engine in memory that finds a container as the real one does: by its full id, then by
    /// its exact name, then by a unique prefix of its id. It records every request.
    #[derive(Default)]
    struct FakeEngine {
        boxes: Mutex<BTreeMap<String, Held>>,
        logs: BTreeMap<String, (Option<&'static str>, Vec<u8>)>,
        calls: Mutex<Vec<String>>,
        /// How long an act takes.
        post_delay: Duration,
    }

    impl FakeEngine {
        fn with(self, name: &str, state: &'static str) -> Self {
            self.member(name, state, None, None)
        }

        fn member(
            self,
            name: &str,
            state: &'static str,
            project: Option<&'static str>,
            service: Option<&'static str>,
        ) -> Self {
            self.boxes.lock().unwrap().insert(
                name.into(),
                Held {
                    id: id_for(name),
                    state,
                    project,
                    service,
                    oneoff: false,
                    managed: false,
                    broken: false,
                },
            );
            self
        }

        fn change(self, name: &str, change: impl FnOnce(&mut Held)) -> Self {
            change(self.boxes.lock().unwrap().get_mut(name).unwrap());
            self
        }

        fn log(mut self, name: &str, content_type: Option<&'static str>, body: Vec<u8>) -> Self {
            self.logs.insert(name.into(), (content_type, body));
            self
        }

        fn calls(&self) -> Vec<String> {
            self.calls.lock().unwrap().clone()
        }

        fn posts(&self) -> Vec<String> {
            self.calls()
                .into_iter()
                .filter(|c| c.starts_with("POST"))
                .collect()
        }

        fn state(&self, name: &str) -> &'static str {
            self.boxes.lock().unwrap()[name].state
        }

        /// The name of the container the engine would answer for `x`.
        fn resolve(&self, x: &str) -> Option<String> {
            let boxes = self.boxes.lock().unwrap();
            if let Some((name, _)) = boxes.iter().find(|(_, held)| held.id == x) {
                return Some(name.clone());
            }
            if boxes.contains_key(x) {
                return Some(x.to_owned());
            }
            let prefixed: Vec<&String> = boxes
                .iter()
                .filter(|(_, held)| held.id.starts_with(x))
                .map(|(name, _)| name)
                .collect();
            (prefixed.len() == 1).then(|| prefixed[0].clone())
        }
    }

    fn reply(status: u16, body: &Value) -> Reply {
        Reply {
            status,
            content_type: Some("application/json".into()),
            body: serde_json::to_vec(body).unwrap(),
        }
    }

    fn labels(held: &Held) -> Value {
        let mut labels = json!({});
        if let Some(project) = held.project {
            labels["com.docker.compose.project"] = json!(project);
            labels["com.docker.compose.oneoff"] = json!(if held.oneoff { "True" } else { "False" });
        }
        if let Some(service) = held.service {
            labels["com.docker.compose.service"] = json!(service);
        }
        if held.managed {
            labels["ever.managed"] = json!("true");
        }
        labels
    }

    #[async_trait]
    impl Engine for FakeEngine {
        async fn get(&self, path: &str) -> Result<Reply, EngineError> {
            self.calls.lock().unwrap().push(format!("GET {path}"));
            let boxes = self.boxes.lock().unwrap().clone();
            if let Some(query) = path.strip_prefix("/containers/json?all=1&filters=") {
                let only_services = query.contains("com.docker.compose.oneoff%3DFalse");
                let listed: Vec<Value> = boxes
                    .iter()
                    .filter(|(_, held)| {
                        held.project.is_some_and(|p| {
                            query.contains(&format!("com.docker.compose.project%3D{p}%22"))
                        }) && !(only_services && held.oneoff)
                    })
                    .map(|(name, held)| {
                        json!({
                            "Id": held.id,
                            "Names": [format!("/{name}")],
                            "State": held.state,
                            "Labels": labels(held),
                        })
                    })
                    .collect();
                return Ok(reply(200, &Value::Array(listed)));
            }
            let rest = path.strip_prefix("/containers/").unwrap_or_default();
            let (x, what) = rest.split_once('/').unwrap_or_default();
            let Some(name) = self.resolve(x) else {
                return Ok(reply(
                    404,
                    &json!({"message": format!("No such container: {x}")}),
                ));
            };
            let held = &boxes[&name];
            if what == "json" {
                let mut state = json!({
                    "Status": held.state,
                    "StartedAt": "2026-11-13T09:00:00.5Z",
                    "FinishedAt": "2026-11-13T08:00:00Z",
                    "ExitCode": 0,
                });
                if held.state == "exited" {
                    state["ExitCode"] = json!(137);
                }
                return Ok(reply(
                    200,
                    &json!({
                        "Id": held.id,
                        "Name": format!("/{name}"),
                        "State": state,
                        "Config": {"Labels": labels(held)},
                    }),
                ));
            }
            if what.starts_with("logs?") {
                let (content_type, body) = self.logs.get(&name).cloned().unwrap_or_default();
                return Ok(Reply {
                    status: 200,
                    content_type: content_type.map(str::to_owned),
                    body,
                });
            }
            Ok(reply(400, &json!({"message": "unexpected"})))
        }

        async fn post(&self, path: &str) -> Result<Reply, EngineError> {
            self.calls.lock().unwrap().push(format!("POST {path}"));
            if !self.post_delay.is_zero() {
                tokio::time::sleep(self.post_delay).await;
            }
            let rest = path.strip_prefix("/containers/").unwrap_or_default();
            let (x, verb) = rest.split_once('/').unwrap_or_default();
            let Some(name) = self.resolve(x) else {
                return Ok(reply(404, &json!({"message": "No such container"})));
            };
            let mut boxes = self.boxes.lock().unwrap();
            let held = boxes.get_mut(&name).unwrap();
            if held.broken {
                return Ok(reply(
                    500,
                    &json!({"message": "cannot start: mount postgres://app:hunter2@db failed"}),
                ));
            }
            held.state = match verb.split('?').next().unwrap_or_default() {
                "start" | "restart" => "running",
                "stop" => "exited",
                _ => return Ok(reply(400, &json!({"message": "unexpected"}))),
            };
            Ok(Reply {
                status: 204,
                ..Reply::default()
            })
        }
    }

    fn alias(kind: &str, native: &str) -> Alias {
        Alias {
            resource: "res_1".into(),
            kind: kind.into(),
            native: native.into(),
        }
    }

    fn over(engine: &Arc<FakeEngine>) -> EngineThings {
        EngineThings::new(engine.clone()).with_own(Vec::new())
    }

    /// Frames of the engine's multiplexed log stream.
    fn framed(parts: &[(u8, &str)]) -> Vec<u8> {
        let mut out = Vec::new();
        for (stream, text) in parts {
            out.extend_from_slice(&[*stream, 0, 0, 0]);
            out.extend_from_slice(&u32::try_from(text.len()).unwrap().to_be_bytes());
            out.extend_from_slice(text.as_bytes());
        }
        out
    }

    #[test]
    fn only_the_engine_name_grammar_passes() {
        for good in ["shop", "shop-web-1", "ab", "A_b.c-d", "0123abcd"] {
            assert!(valid_name(good), "{good}");
        }
        for bad in [
            "",
            "a",
            "-x",
            "_x",
            ".x",
            "a b",
            "a/b",
            "a?b",
            "a%20",
            "a\r\nX: 1",
            "é",
        ] {
            assert!(!valid_name(bad), "{bad:?}");
        }
        assert!(valid_name(&"a".repeat(255)) && !valid_name(&"a".repeat(256)));
    }

    #[tokio::test]
    async fn a_container_status_reads_state_since_and_detail() {
        let engine = Arc::new(
            FakeEngine::default()
                .with("shop-web", "running")
                .with("shop-old", "exited"),
        );
        let things = over(&engine);
        let answer = things
            .act(
                &alias("container", "shop-web"),
                Verb::Status,
                &Value::Null,
                None,
            )
            .await
            .unwrap();
        let status: StatusAnswer = serde_json::from_value(answer).unwrap();
        assert_eq!(status.state, State::Running);
        assert_eq!(status.since.as_deref(), Some("2026-11-13T09:00:00.5Z"));
        let answer = things
            .act(
                &alias("container", "shop-old"),
                Verb::Status,
                &Value::Null,
                None,
            )
            .await
            .unwrap();
        assert_eq!(
            answer,
            json!({"state": "stopped", "since": "2026-11-13T08:00:00Z", "detail": "exit code 137"})
        );
        assert_eq!(
            things
                .act(
                    &alias("container", "gone"),
                    Verb::Status,
                    &Value::Null,
                    None
                )
                .await,
            Err(ActError::NotFound)
        );
        assert_eq!(
            engine.calls(),
            vec![
                "GET /containers/shop-web/json",
                "GET /containers/shop-old/json",
                "GET /containers/gone/json"
            ]
        );
    }

    #[tokio::test]
    async fn a_removed_name_never_reaches_a_container_whose_id_starts_with_it() {
        // `db41` was adopted, then removed; another container's id starts with `db41`.
        let prefixed = |held: &mut Held| held.id = format!("db41{}", "0".repeat(60));
        let engine = Arc::new(
            FakeEngine::default()
                .with("other", "running")
                .change("other", prefixed),
        );
        assert_eq!(
            engine.resolve("db41").as_deref(),
            Some("other"),
            "as the engine does"
        );
        let things = over(&engine);
        for verb in [Verb::Status, Verb::Logs, Verb::Stop, Verb::Restart] {
            assert_eq!(
                things
                    .act(&alias("container", "db41"), verb, &Value::Null, None)
                    .await,
                Err(ActError::NotFound),
                "{verb:?}"
            );
        }
        assert!(engine.posts().is_empty(), "{:?}", engine.calls());
        assert_eq!(engine.state("other"), "running");
        // Known-good control: a container really named `db41` is acted on, by its full id.
        let engine = Arc::new(
            FakeEngine::default()
                .with("other", "running")
                .change("other", prefixed)
                .with("db41", "running"),
        );
        let stopped = over(&engine)
            .act(&alias("container", "db41"), Verb::Stop, &Value::Null, None)
            .await
            .unwrap();
        assert_eq!(stopped, json!({"state": "stopped"}));
        assert_eq!(
            engine.posts(),
            vec![format!("POST /containers/{}/stop?t=10", id_for("db41"))]
        );
        assert_eq!(engine.state("other"), "running");
    }

    #[test]
    fn both_log_framings_decode_to_lines() {
        let body = framed(&[
            (1, "2026-11-13T10:00:00Z one\n"),
            (2, "2026-11-13T10:00:01Z two "),
            (2, "continued\n"),
            (1, "2026-11-13T10:00:02Z three\n"),
        ]);
        let expected = vec![
            "2026-11-13T10:00:00Z one",
            "2026-11-13T10:00:01Z two continued",
            "2026-11-13T10:00:02Z three",
        ];
        // Said by the content type (API 1.42 and later) …
        let typed = Reply {
            status: 200,
            content_type: Some("application/vnd.docker.multiplexed-stream".into()),
            body: body.clone(),
        };
        assert_eq!(log_lines_of(&typed), expected);
        // … and told apart by the first header on older engines.
        let older = Reply {
            status: 200,
            content_type: Some("application/vnd.docker.raw-stream".into()),
            body,
        };
        assert_eq!(log_lines_of(&older), expected);
        // A container with a terminal sends plain text.
        let tty = Reply {
            status: 200,
            content_type: Some("application/vnd.docker.raw-stream".into()),
            body: b"plain one\r\nplain two\n".to_vec(),
        };
        assert_eq!(log_lines_of(&tty), vec!["plain one\r", "plain two"]);
        // A frame cut short keeps what arrived.
        let mut cut = framed(&[(1, "whole\n"), (1, "half of it")]);
        cut.truncate(cut.len() - 3);
        assert_eq!(
            log_lines_of(&Reply {
                status: 200,
                content_type: None,
                body: cut,
            }),
            vec!["whole", "half of"]
        );
    }

    #[tokio::test]
    async fn container_logs_are_asked_for_by_id_and_tail_and_answered_redacted() {
        let engine = Arc::new(
            FakeEngine::default()
                .with("shop-web", "running")
                .log(
                    "shop-web",
                    Some("application/vnd.docker.multiplexed-stream"),
                    framed(&[(1, "a\n"), (2, "db postgres://app:hunter2@db/x\n")]),
                )
                .with("shop-tty", "running")
                .log("shop-tty", None, b"tty line\n".to_vec()),
        );
        let things = over(&engine);
        let answer = things
            .act(
                &alias("container", "shop-web"),
                Verb::Logs,
                &json!({"lines": 50}),
                None,
            )
            .await
            .unwrap();
        let logs: LogsAnswer = serde_json::from_value(answer).unwrap();
        assert_eq!(logs.lines, vec!["a", "db postgres://***@db/x"]);
        assert!(!logs.truncated);
        let tty: LogsAnswer = serde_json::from_value(
            things
                .act(
                    &alias("container", "shop-tty"),
                    Verb::Logs,
                    &Value::Null,
                    None,
                )
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(tty.lines, vec!["tty line"]);
        assert_eq!(
            engine.calls(),
            vec![
                "GET /containers/shop-web/json".to_owned(),
                format!(
                    "GET /containers/{}/logs?stdout=1&stderr=1&tail=50&timestamps=1",
                    id_for("shop-web")
                ),
                "GET /containers/shop-tty/json".to_owned(),
                format!(
                    "GET /containers/{}/logs?stdout=1&stderr=1&tail=200&timestamps=1",
                    id_for("shop-tty")
                ),
            ]
        );
        assert!(matches!(
            things
                .act(
                    &alias("container", "shop-web"),
                    Verb::Logs,
                    &json!({"lines": 0}),
                    None
                )
                .await,
            Err(ActError::Invalid(_))
        ));
    }

    #[tokio::test]
    async fn start_stop_and_restart_act_by_id_then_read_the_state_back() {
        let engine = Arc::new(FakeEngine::default().with("shop-web", "running"));
        let things = over(&engine);
        let web = alias("container", "shop-web");
        let id = id_for("shop-web");
        let stopped = things
            .act(&web, Verb::Stop, &Value::Null, None)
            .await
            .unwrap();
        assert_eq!(stopped, json!({"state": "stopped"}));
        assert_eq!(engine.state("shop-web"), "exited");
        let started = things
            .act(&web, Verb::Start, &Value::Null, None)
            .await
            .unwrap();
        assert_eq!(started, json!({"state": "running"}));
        let restarted: ActAnswer = serde_json::from_value(
            things
                .act(&web, Verb::Restart, &Value::Null, None)
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(restarted.state, State::Running);
        assert_eq!(
            engine.calls(),
            vec![
                "GET /containers/shop-web/json".to_owned(),
                format!("POST /containers/{id}/stop?t=10"),
                format!("GET /containers/{id}/json"),
                "GET /containers/shop-web/json".to_owned(),
                format!("POST /containers/{id}/start"),
                format!("GET /containers/{id}/json"),
                "GET /containers/shop-web/json".to_owned(),
                format!("POST /containers/{id}/restart?t=10"),
                format!("GET /containers/{id}/json"),
            ]
        );
        // A container that is not there.
        assert_eq!(
            things
                .act(&alias("container", "gone"), Verb::Stop, &Value::Null, None)
                .await,
            Err(ActError::NotFound)
        );
        // A failed act carries the engine's message, redacted.
        let engine = Arc::new(
            FakeEngine::default()
                .with("bad", "exited")
                .change("bad", |held| held.broken = true),
        );
        let Err(ActError::Failed { message, .. }) = over(&engine)
            .act(&alias("container", "bad"), Verb::Start, &Value::Null, None)
            .await
        else {
            panic!("a failure");
        };
        assert!(message.contains("cannot start") && !message.contains("hunter2"));
    }

    #[tokio::test]
    async fn ever_ones_containers_and_the_agents_own_are_never_acted_on() {
        let engine = Arc::new(
            FakeEngine::default()
                .with("ever-web", "running")
                .change("ever-web", |held| held.managed = true)
                .with("agent", "running")
                .with("shop-web", "running"),
        );
        let things = over(&engine).with_own(vec![id_for("agent")[..12].to_owned()]);
        for name in ["ever-web", "agent"] {
            for verb in [Verb::Status, Verb::Logs, Verb::Stop] {
                assert!(
                    matches!(
                        things
                            .act(&alias("container", name), verb, &Value::Null, None)
                            .await,
                        Err(ActError::Refused(_))
                    ),
                    "{name} {verb:?}"
                );
            }
        }
        assert!(engine.posts().is_empty());
        // Control: a person's container is acted on.
        things
            .act(
                &alias("container", "shop-web"),
                Verb::Stop,
                &Value::Null,
                None,
            )
            .await
            .unwrap();
        assert_eq!(engine.posts().len(), 1);
        // An alias for the agent's own container is not admitted; a person's is.
        let mut own = Item::new("container", "agent", "agent");
        own.attrs.insert("id".into(), json!(id_for("agent")));
        assert!(things.admit(&alias("container", "agent"), &own).is_err());
        let mut shop = Item::new("container", "shop-web", "shop-web");
        shop.attrs.insert("id".into(), json!(id_for("shop-web")));
        assert_eq!(things.admit(&alias("container", "shop-web"), &shop), Ok(()));
        assert!(
            things.admit(&alias("container", "x"), &shop).is_err(),
            "a one-letter name"
        );
    }

    #[tokio::test]
    async fn a_name_outside_the_grammar_is_refused_before_any_request() {
        let engine = Arc::new(FakeEngine::default().with("shop-web", "running"));
        let things = over(&engine);
        for name in [
            "../../images/create?fromImage=x",
            "shop web",
            "-x",
            "x/start",
            "d",
        ] {
            for verb in [Verb::Status, Verb::Logs, Verb::Start, Verb::Stop] {
                for kind in ["container", "stack"] {
                    let answer = things
                        .act(&alias(kind, name), verb, &Value::Null, None)
                        .await;
                    assert!(
                        matches!(answer, Err(ActError::Refused(_))),
                        "{kind} {name}: {answer:?}"
                    );
                }
            }
        }
        assert!(engine.calls().is_empty(), "{:?}", engine.calls());
        // Known-good control: a name in the grammar reaches the engine.
        things
            .act(
                &alias("container", "shop-web"),
                Verb::Status,
                &Value::Null,
                None,
            )
            .await
            .unwrap();
        assert_eq!(engine.calls().len(), 1);
        // Verbs the engine does not carry out here are unsupported, also before any request.
        for verb in [Verb::Reload, Verb::Exec, Verb::Backup] {
            assert!(matches!(
                things
                    .act(&alias("container", "shop-web"), verb, &Value::Null, None)
                    .await,
                Err(ActError::Unsupported(_))
            ));
        }
        assert_eq!(engine.calls().len(), 1);
        assert!(matches!(
            things
                .act(
                    &alias("unit", "x.service"),
                    Verb::Status,
                    &Value::Null,
                    None
                )
                .await,
            Err(ActError::Unsupported(_))
        ));
    }

    fn shop() -> FakeEngine {
        FakeEngine::default()
            .member("shop-db-1", "running", Some("shop"), Some("db"))
            .member("shop-web-1", "running", Some("shop"), Some("web"))
            .member("shop-worker-1", "exited", Some("shop"), Some("worker"))
            .member("other-web-1", "running", Some("other"), Some("web"))
            .with("loose", "running")
    }

    #[tokio::test]
    async fn a_stack_is_its_project_members_combined() {
        let engine = Arc::new(shop());
        let things = over(&engine);
        let status: StatusAnswer = serde_json::from_value(
            things
                .act(&alias("stack", "shop"), Verb::Status, &Value::Null, None)
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(status.state, State::Running);
        assert_eq!(status.detail.as_deref(), Some("2 of 3 running"));
        let names: Vec<_> = status.members.iter().map(|m| m.name.as_str()).collect();
        assert_eq!(names, vec!["shop-db-1", "shop-web-1", "shop-worker-1"]);
        assert_eq!(status.members[2].service.as_deref(), Some("worker"));
        assert_eq!(
            things
                .act(&alias("stack", "nothing"), Verb::Status, &Value::Null, None)
                .await,
            Err(ActError::NotFound)
        );
        // The engine was asked for the project's label (one-off runs excluded), nothing else.
        let calls = engine.calls();
        assert_eq!(calls.len(), 2);
        assert!(
            calls[0].starts_with("GET /containers/json?all=1&filters=")
                && calls[0].contains("com.docker.compose.project%3Dshop%22")
                && calls[0].contains("com.docker.compose.oneoff%3DFalse%22"),
            "{calls:?}"
        );
    }

    #[tokio::test]
    async fn a_one_off_run_of_a_stack_is_not_started_with_it() {
        let engine = Arc::new(
            shop()
                .member("shop-db-run-1", "exited", Some("shop"), Some("db"))
                .change("shop-db-run-1", |held| held.oneoff = true),
        );
        let started: ActAnswer = serde_json::from_value(
            over(&engine)
                .act(&alias("stack", "shop"), Verb::Start, &Value::Null, None)
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(started.members.len(), 3);
        assert_eq!(
            engine.state("shop-db-run-1"),
            "exited",
            "the one-off run stays"
        );
        assert_eq!(
            engine.state("shop-worker-1"),
            "running",
            "control: a service starts"
        );
        assert!(
            !engine
                .posts()
                .iter()
                .any(|post| post.contains(&id_for("shop-db-run-1")))
        );
    }

    #[tokio::test]
    async fn stack_logs_prefix_each_line_with_its_service_within_its_share() {
        let engine = Arc::new(
            shop()
                .log("shop-db-1", None, b"ready\n".to_vec())
                .log("shop-web-1", None, framed(&[(1, "GET /\n")]))
                .log("shop-worker-1", None, b"done\n".to_vec()),
        );
        let logs: LogsAnswer = serde_json::from_value(
            over(&engine)
                .act(
                    &alias("stack", "shop"),
                    Verb::Logs,
                    &json!({"lines": 10}),
                    None,
                )
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(
            logs.lines,
            vec!["db | ready", "web | GET /", "worker | done"]
        );
        assert!(!logs.truncated);
        // Asked for more than a fair share of the bound: each member gets its share.
        let _ = over(&engine)
            .act(
                &alias("stack", "shop"),
                Verb::Logs,
                &json!({"lines": 2_000}),
                None,
            )
            .await
            .unwrap();
        let db_logs = format!("/{}/logs?", id_for("shop-db-1"));
        assert!(
            engine
                .calls()
                .iter()
                .any(|call| call.contains(&db_logs) && call.contains("tail=666&")),
            "{:?}",
            engine.calls()
        );
        // Every member keeps its share of the bytes: a large log does not push the others out.
        let big = |tag: &str| {
            use std::fmt::Write as _;

            let mut text = String::new();
            for n in 0..400 {
                let _ = writeln!(text, "{tag} {n:03} {}", "x".repeat(1_000));
            }
            text.into_bytes()
        };
        let engine = Arc::new(
            shop()
                .log("shop-db-1", None, big("db"))
                .log("shop-web-1", None, big("web"))
                .log("shop-worker-1", None, big("worker")),
        );
        let logs: LogsAnswer = serde_json::from_value(
            over(&engine)
                .act(
                    &alias("stack", "shop"),
                    Verb::Logs,
                    &json!({"lines": 2_000}),
                    None,
                )
                .await
                .unwrap(),
        )
        .unwrap();
        let bytes: usize = logs.lines.iter().map(String::len).sum();
        assert!(bytes <= MAX_LOG_BYTES && logs.truncated);
        for service in ["db", "web", "worker"] {
            let newest = format!("{service} | {service} 399 ");
            assert!(
                logs.lines.iter().any(|line| line.starts_with(&newest)),
                "{service}'s newest line is there"
            );
        }
    }

    #[tokio::test]
    async fn a_stack_acts_on_every_member_and_fails_when_one_fails() {
        let engine = Arc::new(shop());
        let things = over(&engine);
        let stopped: ActAnswer = serde_json::from_value(
            things
                .act(&alias("stack", "shop"), Verb::Stop, &Value::Null, None)
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(stopped.state, State::Stopped);
        assert_eq!(
            engine.posts(),
            vec![
                format!("POST /containers/{}/stop?t=10", id_for("shop-worker-1")),
                format!("POST /containers/{}/stop?t=10", id_for("shop-web-1")),
                format!("POST /containers/{}/stop?t=10", id_for("shop-db-1")),
            ],
            "stop runs in reverse name order, by id"
        );
        assert_eq!(engine.state("other-web-1"), "running", "another project");
        assert_eq!(engine.state("loose"), "running", "a loose container");

        // One member fails: the others are still started, and the act fails with a line each.
        let engine = Arc::new(shop().change("shop-web-1", |held| held.broken = true));
        let Err(ActError::Failed {
            message,
            output_tail,
        }) = over(&engine)
            .act(&alias("stack", "shop"), Verb::Start, &Value::Null, None)
            .await
        else {
            panic!("a failure");
        };
        assert_eq!(message, "1 of 3 members could not start");
        assert_eq!(output_tail.len(), 3);
        assert_eq!(output_tail[0], "shop-db-1: ok");
        assert!(output_tail[1].starts_with("shop-web-1: the engine answered 500"));
        assert!(!output_tail[1].contains("hunter2"));
        assert_eq!(output_tail[2], "shop-worker-1: ok");
        assert_eq!(engine.state("shop-worker-1"), "running");
        assert_eq!(engine.posts().len(), 3, "every member was tried");
    }

    #[tokio::test]
    async fn a_stack_stops_early_when_the_commands_time_runs_out_and_says_so() {
        let mut slow = shop();
        slow.post_delay = Duration::from_millis(400);
        let engine = Arc::new(slow);
        // Time for one member (15 s are needed per member), not for two.
        let deadline = Instant::now() + Duration::from_millis(15_200);
        let Err(ActError::Failed {
            message,
            output_tail,
        }) = over(&engine)
            .act(
                &alias("stack", "shop"),
                Verb::Stop,
                &Value::Null,
                Some(deadline),
            )
            .await
        else {
            panic!("a failure");
        };
        assert_eq!(message, "2 of 3 members could not stop");
        assert_eq!(
            output_tail,
            vec![
                "shop-worker-1: ok".to_owned(),
                format!("shop-web-1: {NOT_ATTEMPTED}"),
                format!("shop-db-1: {NOT_ATTEMPTED}"),
            ]
        );
        assert_eq!(engine.posts().len(), 1);
        assert_eq!(engine.state("shop-web-1"), "running", "not touched");
        // Known-good control: with time enough every member is stopped.
        let engine = Arc::new(shop());
        let far = Instant::now() + Duration::from_secs(600);
        over(&engine)
            .act(&alias("stack", "shop"), Verb::Stop, &Value::Null, Some(far))
            .await
            .unwrap();
        assert_eq!(engine.posts().len(), 3);
    }

    /// The real client against a socket that plays an engine: the name looked up, the act by
    /// id, then the state read back.
    #[cfg(unix)]
    #[tokio::test]
    async fn the_socket_client_starts_a_container_on_a_listening_engine() {
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

        let id = id_for("shop");
        let path = std::env::temp_dir().join(format!("ever-one-adopt-{}.sock", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let listener = tokio::net::UnixListener::bind(&path).unwrap();
        let described = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\n\r\n{}",
            json!({"Id": id, "Name": "/shop", "State": {"Status": "exited"}, "Config": {"Labels": {}}})
        );
        // `{"State":{"Status":` is 19 bytes (0x13), `"running"}}` is 11 (0xB).
        let first = "{\"State\":{\"Status\":";
        let second = "\"running\"}}";
        assert_eq!((first.len(), second.len()), (0x13, 0xB));
        let read_back = format!(
            "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n13\r\n{first}\r\nB\r\n{second}\r\n0\r\n\r\n"
        );
        let answers = vec![
            described.into_bytes(),
            b"HTTP/1.1 204 No Content\r\n\r\n".to_vec(),
            read_back.into_bytes(),
        ];
        let server = tokio::spawn(async move {
            let mut heads = Vec::new();
            for answer in answers {
                let (mut stream, _) = listener.accept().await.unwrap();
                let mut head = vec![0_u8; 1024];
                let read = stream.read(&mut head).await.unwrap();
                heads.push(String::from_utf8_lossy(&head[..read]).into_owned());
                stream.write_all(&answer).await.unwrap();
            }
            heads
        });
        let things = EngineThings::at(&path).with_own(Vec::new());
        let answer = things
            .act(&alias("container", "shop"), Verb::Start, &Value::Null, None)
            .await
            .unwrap();
        assert_eq!(answer, json!({"state": "running"}));
        let heads = server.await.unwrap();
        assert!(
            heads[0].starts_with("GET /containers/shop/json HTTP/1.0\r\n"),
            "{heads:?}"
        );
        assert!(
            heads[1].starts_with(&format!("POST /containers/{id}/start HTTP/1.0\r\n")),
            "{heads:?}"
        );
        assert!(heads[1].contains("Content-Length: 0\r\n"));
        assert!(
            heads[2].starts_with(&format!("GET /containers/{id}/json HTTP/1.0\r\n")),
            "{heads:?}"
        );
        let _ = std::fs::remove_file(&path);
    }
}
