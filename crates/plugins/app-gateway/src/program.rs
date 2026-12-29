//! The program `app-gateway.publish` (plan section 5, As built). A change signs a gateway's next
//! document in its own transaction and starts this program there; the program tells the gateway
//! that the version waits (`nudge`, through the link of the gateway's form) and waits for the
//! gateway to say it is in force (`confirm`). A gateway that has not within 30 seconds is shown as
//! late (`late_since`) and told again, less often each time, for about an hour; all the while it
//! asks for newer documents by itself, so a nudge that gets lost does no harm. One program per
//! gateway: a newer document's program ends the older one (the newest wins).

use std::time::Duration;

use async_trait::async_trait;
use ever_one_app_gateway_api::{Form, GatewayLinks};
use ever_one_core::{OneError, WorkspaceId};
use ever_one_programs::{
    Flow, OnConflict, Program, Spec, StartOptions, Starter, StepCx, StepError, StepResult,
};
use serde::{Deserialize, Serialize};
use serde_json::json;
use sqlx::PgConnection;

/// The program's kind.
pub const KIND: &str = "app-gateway.publish";

/// Its exclusivity group, per gateway: the newest document's program wins.
const GROUP: &str = "app-gateway.publish";

/// How long a gateway has to say a version is in force after it was told.
pub const CONFIRM_WITHIN: Duration = Duration::from_secs(30);

/// How often `confirm` looks while it waits.
const LOOK_EVERY: Duration = Duration::from_secs(5);

/// The rounds of `nudge` and `confirm` before the program leaves a late gateway to ask by itself.
pub const ROUNDS: u32 = 10;

/// The longest pause between two rounds.
const PAUSE_MOST: Duration = Duration::from_mins(10);

/// A backstop past the last round.
const HARD_DEADLINE: Duration = Duration::from_hours(3);

/// What the program remembers between its steps.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct State {
    /// The gateway (`gtw_…`).
    pub gateway: String,
    /// The version signed for it.
    pub version: u64,
    /// When it was last told (Unix seconds).
    #[serde(default)]
    pub asked_at: Option<i64>,
    /// The rounds that ended late.
    #[serde(default)]
    pub rounds: u32,
    /// When the next round begins (Unix seconds).
    #[serde(default)]
    pub again_at: Option<i64>,
}

impl State {
    /// The program for `version` of `gateway`'s document, not told yet.
    #[must_use]
    pub const fn new(gateway: String, version: u64) -> Self {
        Self {
            gateway,
            version,
            asked_at: None,
            rounds: 0,
            again_at: None,
        }
    }
}

/// A gateway as a step reads it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Seen {
    /// Its form: which link tells it.
    pub form: Form,
    /// The newest version signed for it.
    pub signed: u64,
    /// The newest version it said is in force.
    pub confirmed: u64,
}

/// What a step does.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Next {
    /// The program ends: `confirmed`, `newer` (a newer document's program tells it), `removed`.
    End(&'static str),
    /// Tell the gateway, then look for its confirmation.
    Nudge,
    /// Look again after this long.
    Look(Duration),
    /// The round ended late: mark the gateway late, and begin the next round at this time (Unix
    /// seconds), or none when the rounds are over.
    Late(Option<i64>),
    /// Wait this long, then tell the gateway again.
    Pause(Duration),
}

/// Seconds of `duration`, as Unix times count them.
fn seconds(duration: Duration) -> i64 {
    i64::try_from(duration.as_secs()).unwrap_or(i64::MAX)
}

/// A count of seconds that is above zero, as a duration.
fn duration(seconds: i64) -> Duration {
    Duration::from_secs(u64::try_from(seconds).unwrap_or(0))
}

/// The pause after `rounds` late rounds: 30 seconds, doubled each round, at most ten minutes.
#[must_use]
pub fn pause(rounds: u32) -> Duration {
    let doubled = 1_u32 << rounds.saturating_sub(1).min(16);
    CONFIRM_WITHIN.saturating_mul(doubled).min(PAUSE_MOST)
}

/// What the step `label` does for `state`, with the gateway as `seen` (none: removed) at `now`
/// (Unix seconds).
#[must_use]
pub fn decide(label: &str, state: &State, seen: Option<Seen>, now: i64) -> Next {
    let Some(seen) = seen else {
        return Next::End("removed");
    };
    if seen.confirmed >= state.version {
        return Next::End("confirmed");
    }
    if seen.signed > state.version {
        return Next::End("newer");
    }
    match label {
        "confirm" => {
            let left = state.asked_at.unwrap_or(now) + seconds(CONFIRM_WITHIN) - now;
            if left > 0 {
                return Next::Look(duration(left.min(seconds(LOOK_EVERY))));
            }
            let rounds = state.rounds + 1;
            Next::Late((rounds < ROUNDS).then(|| now + seconds(pause(rounds))))
        }
        "again" => match state.again_at {
            Some(at) if at > now => Next::Pause(duration(at - now)),
            _ => Next::Nudge,
        },
        _ => Next::Nudge,
    }
}

/// The gateway `gateway`, unless it is removed.
async fn look(conn: &mut PgConnection, gateway: &str) -> Result<Option<Seen>, StepError> {
    let row: Option<(String, i64, i64)> = sqlx::query_as(
        "SELECT form, policy_version, confirmed_version FROM p_app_gateway.gateways
         WHERE id = $1 AND removed_at IS NULL",
    )
    .bind(gateway)
    .fetch_optional(conn)
    .await?;
    let Some((form, signed, confirmed)) = row else {
        return Ok(None);
    };
    let form = match form.as_str() {
        "server" => Form::Server,
        "worker" => Form::Worker,
        other => {
            return Err(StepError::permanent(format!(
                "the gateway {gateway} has the form {other}"
            )));
        }
    };
    Ok(Some(Seen {
        form,
        signed: u64::try_from(signed).unwrap_or(0),
        confirmed: u64::try_from(confirmed).unwrap_or(0),
    }))
}

/// Marks `gateway` late, unless it confirmed `version` meanwhile; a gateway late already stays
/// late since it first was.
async fn late(conn: &mut PgConnection, gateway: &str, version: u64) -> Result<(), StepError> {
    sqlx::query(
        "UPDATE p_app_gateway.gateways SET late_since = COALESCE(late_since, now())
         WHERE id = $1 AND confirmed_version < $2 AND removed_at IS NULL",
    )
    .bind(gateway)
    .bind(i64::try_from(version).unwrap_or(i64::MAX))
    .execute(conn)
    .await?;
    Ok(())
}

/// `gateway` is no longer late once it confirmed the newest version signed for it.
async fn on_time(conn: &mut PgConnection, gateway: &str) -> Result<(), StepError> {
    sqlx::query(
        "UPDATE p_app_gateway.gateways SET late_since = NULL
         WHERE id = $1 AND confirmed_version >= policy_version",
    )
    .bind(gateway)
    .execute(conn)
    .await?;
    Ok(())
}

/// How the program for `state` ended.
fn outcome(state: &State, how: &str) -> serde_json::Value {
    json!({ "gateway": state.gateway, "version": state.version, "ended": how })
}

/// Starts the program for each gateway in `signed` (with its version), in the change's
/// transaction `conn`, for `workspace`.
///
/// # Errors
/// The engine's.
pub async fn start(
    starter: &Starter,
    conn: &mut PgConnection,
    workspace: WorkspaceId,
    signed: &[(String, u64)],
) -> Result<(), OneError> {
    for (gateway, version) in signed {
        let state = State::new(gateway.clone(), *version);
        let options = StartOptions {
            workspace: Some(workspace),
            created_by: Some("system".to_owned()),
            on_conflict: None,
        };
        starter
            .start::<Publish>(&mut *conn, Some(gateway.as_str()), &state, options)
            .await?;
    }
    Ok(())
}

/// The program, with the links that tell the gateways (none: no link is installed yet, and the
/// gateways only ask by themselves).
pub struct Publish {
    links: Option<GatewayLinks>,
}

impl Publish {
    /// The program, telling the gateways through `links`.
    #[must_use]
    pub const fn new(links: Option<GatewayLinks>) -> Self {
        Self { links }
    }
}

#[async_trait]
impl Program for Publish {
    const KIND: &'static str = KIND;
    type State = State;

    fn spec(&self) -> Spec {
        Spec {
            start: "nudge",
            group: Some(GROUP),
            on_conflict: OnConflict::Supersede,
            hard_deadline: Some(HARD_DEADLINE),
            ..Spec::DEFAULT
        }
    }

    async fn step(&self, cx: &mut StepCx<'_>, state: &mut State) -> StepResult {
        let now = cx.now().unix_timestamp();
        let label = cx.label().to_owned();
        let seen = look(cx.tx().await?, &state.gateway).await?;
        match decide(&label, state, seen, now) {
            Next::End(how) => {
                if how == "confirmed" {
                    on_time(cx.tx().await?, &state.gateway).await?;
                }
                Flow::done(&outcome(state, how))
            }
            Next::Nudge => {
                let link = seen.and_then(|seen| self.links.as_ref()?.get(seen.form));
                if let Some(link) = link
                    && let Err(error) = link.nudge(&state.gateway, state.version).await
                {
                    tracing::info!(
                        %error,
                        gateway = %state.gateway,
                        "app-gateway: a gateway was not told; it asks by itself"
                    );
                }
                state.asked_at = Some(now);
                Ok(Flow::next("confirm"))
            }
            Next::Look(after) | Next::Pause(after) => Ok(Flow::sleep(cx.now(), after)),
            Next::Late(again) => {
                late(cx.tx().await?, &state.gateway, state.version).await?;
                state.rounds += 1;
                let Some(at) = again else {
                    return Flow::done(&outcome(state, "late"));
                };
                state.again_at = Some(at);
                Ok(Flow::next("again"))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use ever_one_app_gateway_api::Form;

    use super::{CONFIRM_WITHIN, Next, ROUNDS, Seen, State, decide, pause};

    fn seen(signed: u64, confirmed: u64) -> Seen {
        Seen {
            form: Form::Server,
            signed,
            confirmed,
        }
    }

    /// The program ends once the gateway said the version (or a newer one) is in force, once a
    /// newer version was signed (its own program tells it), and once the gateway is removed.
    #[test]
    fn it_ends_confirmed_newer_or_removed() {
        let state = State::new("gtw_1".into(), 4);
        for label in ["nudge", "confirm", "again"] {
            assert_eq!(
                decide(label, &state, Some(seen(4, 4)), 0),
                Next::End("confirmed")
            );
            assert_eq!(
                decide(label, &state, Some(seen(5, 5)), 0),
                Next::End("confirmed")
            );
            assert_eq!(
                decide(label, &state, Some(seen(5, 3)), 0),
                Next::End("newer")
            );
            assert_eq!(decide(label, &state, None, 0), Next::End("removed"));
        }
        assert_eq!(decide("nudge", &state, Some(seen(4, 3)), 0), Next::Nudge);
    }

    /// `confirm` looks every five seconds for 30 seconds after the nudge, then the round is late;
    /// the next round begins after a pause that doubles, at most ten minutes, and after the last
    /// round there is none.
    #[test]
    fn a_round_is_late_after_30_seconds_and_the_pauses_grow() {
        let mut state = State::new("gtw_1".into(), 4);
        state.asked_at = Some(1_000);
        let waiting = Some(seen(4, 3));
        assert_eq!(
            decide("confirm", &state, waiting, 1_000),
            Next::Look(Duration::from_secs(5))
        );
        assert_eq!(
            decide("confirm", &state, waiting, 1_027),
            Next::Look(Duration::from_secs(3))
        );
        assert_eq!(
            decide("confirm", &state, waiting, 1_030),
            Next::Late(Some(1_030 + 30))
        );
        state.rounds = 3;
        assert_eq!(
            decide("confirm", &state, waiting, 1_030),
            Next::Late(Some(1_030 + 240))
        );
        state.rounds = ROUNDS - 1;
        assert_eq!(decide("confirm", &state, waiting, 1_030), Next::Late(None));
        assert_eq!(pause(1), CONFIRM_WITHIN);
        assert_eq!(pause(2), Duration::from_mins(1));
        assert_eq!(pause(5), Duration::from_mins(8));
        assert_eq!(pause(6), Duration::from_mins(10));
        assert_eq!(pause(40), Duration::from_mins(10));
        // `again` waits for its time, then tells the gateway again.
        state.again_at = Some(2_000);
        assert_eq!(
            decide("again", &state, waiting, 1_900),
            Next::Pause(Duration::from_secs(100))
        );
        assert_eq!(decide("again", &state, waiting, 2_000), Next::Nudge);
    }

    /// The state is the engine's JSON, and a state without the later fields still reads.
    #[test]
    fn the_state_reads_back() {
        let state: State =
            serde_json::from_value(serde_json::json!({ "gateway": "gtw_1", "version": 7 }))
                .unwrap();
        assert_eq!(state, State::new("gtw_1".into(), 7));
        let mut told = state.clone();
        told.asked_at = Some(5);
        let back: State = serde_json::from_value(serde_json::to_value(&told).unwrap()).unwrap();
        assert_eq!(back, told);
    }
}
