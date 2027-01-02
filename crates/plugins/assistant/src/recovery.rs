//! What keeps a confirmation from being lost once it is claimed: the values its calls issue
//! after its request is gone wait for the person's next read ([`Parked`]), a running
//! confirmation renews its lease ([`renew`]) up to a ceiling, and the sweep hands back a
//! conversation whose confirmation's lease aged ([`Sweep`]): its task is gone (the process stopped
//! between the claim and the hand-back, or every try of the hand-back failed), its renewals all
//! failed for `swept_after_secs` (the database refusing them, say), or it ran past the ceiling and
//! may still be running.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use ever_one_core::{AccountId, OneError, PendingEvent};
use ever_one_db::OutboxWriter;
use ever_one_model_gateway_api::{ChatMessage, Role};
use ever_one_plugin_api::{JobHandler, JobOutcome};
use serde_json::{Value, json};

use super::{
    Conversation, DECLINED, Deps, NO_ANSWER, ShownOnce, StoredMessage, append, history, pg,
};

/// The sweep's job.
pub(crate) const SWEEP_JOB: &str = "assistant.sweep";
/// How long values whose confirmation's request was gone wait for the person's next read.
const PARKED_FOR: Duration = Duration::from_mins(15);

/// A conversation whose confirmation's lease aged (its task gone, its renewals failing, or past
/// `max_run_secs`), as SQL on `c` (`p_assistant.conversations`):
/// it waits for a confirmation, no message newer than the last one claimed waits for one (an
/// older one left waiting is an orphan), and its lease (renewed every
/// `lease_every_secs` while its task runs, for `max_run_secs` at most, and by each step) is older
/// than `$1` seconds (the `swept_after_secs` setting).
macro_rules! stuck {
    () => {
        "c.state = 'awaiting_confirmation'
         AND c.updated_at < now() - make_interval(secs => $1)
         AND NOT EXISTS (
             SELECT 1 FROM p_assistant.messages w
              WHERE w.conversation_id = c.id AND w.status = 'awaiting_confirmation'
                AND w.seq > (SELECT coalesce(max(k.seq), 0) FROM p_assistant.messages k
                              WHERE k.conversation_id = c.id
                                AND k.status IN ('confirmed', 'declined')))"
    };
}

/// What the sweep says in a conversation it hands back.
pub(crate) const SWEPT: &str = "Something went wrong after the confirmation: it did not finish \
                                in time and may still be running, so check what it did before \
                                doing it again";
/// What the sweep answers a confirmed call left without an answer, to an action that shows values
/// once: the label of the values, which the console's advice for a value not copied looks for.
pub(crate) const NO_ANSWER_SHOWN: &str = "no answer was kept for this call: it may have run, so \
                                          check before doing it again; a value it showed once \
                                          was [issued, not kept here]";

/// Values shown once whose confirmation's request was gone when its task answered them (the
/// person reloaded, a proxy stopped waiting). They wait, in this process's memory only and for
/// [`PARKED_FOR`] at most, for the next read of their conversation by the person whose it is,
/// which takes them, once. Like the confirmation's answer, they are never stored, published or
/// logged. A server of several processes keeps them in the one that ran the confirmation.
#[derive(Clone, Default)]
pub(crate) struct Parked(Arc<Mutex<HashMap<String, Waiting>>>);

/// Values waiting for the person whose conversation they belong to.
struct Waiting {
    account: AccountId,
    until: Instant,
    shown: Vec<ShownOnce>,
}

impl Parked {
    /// What waits, the expired dropped.
    fn waiting(&self) -> MutexGuard<'_, HashMap<String, Waiting>> {
        let mut all = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        let now = Instant::now();
        all.retain(|_, w| w.until > now);
        all
    }

    /// Keeps `shown` for the next read of `c` by its person.
    pub(crate) fn park(&self, c: &Conversation, shown: Vec<ShownOnce>) {
        let until = Instant::now() + PARKED_FOR;
        self.waiting()
            .entry(c.id.clone())
            .or_insert_with(|| Waiting {
                account: c.account,
                until,
                shown: Vec::new(),
            })
            .shown
            .extend(shown);
    }

    /// The values waiting in `conversation` for `account`, taken: a second call gets none.
    pub(crate) fn take(&self, conversation: &str, account: AccountId) -> Vec<ShownOnce> {
        let mut all = self.waiting();
        if all.get(conversation).is_some_and(|w| w.account == account) {
            all.remove(conversation).map_or_default(|w| w.shown)
        } else {
            Vec::new()
        }
    }

    /// Drops what waits in `conversation` (it is deleted).
    pub(crate) fn forget(&self, conversation: &str) {
        self.waiting().remove(conversation);
    }
}

/// Runs `run` to its end, calling `renew` every `every` while it runs, for `ceiling` at most. The
/// renewals run in a future of their own, polled alongside `run`: a renewal
/// that waits (on a row lock a step of `run` holds, say) never stops `run` from being polled, so
/// the step goes on, lets the lock go, and the renewal ends. Past `ceiling` nothing is renewed
/// (`past_ceiling` is called once) and `run` goes on alone: a run that never ends then lets its
/// lease age, and the sweep hands its conversation back.
pub(crate) async fn while_renewing<T, R>(
    run: impl Future<Output = T>,
    every: Duration,
    ceiling: Duration,
    renew: impl FnMut() -> R,
    past_ceiling: impl FnOnce(),
) -> T
where
    R: Future<Output = ()>,
{
    let mut run = std::pin::pin!(run);
    // `run` first: a run that ends on the wake the ceiling passes is done, and
    // nothing says it ran past the ceiling.
    tokio::select! {
        biased;
        done = &mut run => return done,
        () = renewing(every, ceiling, renew) => past_ceiling(),
    }
    run.await
}

/// Calls `renew` every `every`, until `ceiling` has passed.
async fn renewing<R>(every: Duration, ceiling: Duration, mut renew: impl FnMut() -> R)
where
    R: Future<Output = ()>,
{
    let until = tokio::time::Instant::now() + ceiling;
    loop {
        tokio::time::sleep(every).await;
        if tokio::time::Instant::now() >= until {
            return;
        }
        renew().await;
    }
}

/// Renews the lease of the confirmation claimed as message `claimed`, so the sweep does not take
/// it over while its task can renew it, while it still holds its conversation (`still_claimed!`).
/// It never waits: a row a step of the confirmation holds is skipped, as that step renews the
/// lease itself. The lease is the time of the write.
pub(crate) async fn renew(deps: &Deps, conversation: &str, claimed: &str) {
    let renewed = sqlx::query(concat!(
        "UPDATE p_assistant.conversations SET updated_at = clock_timestamp()
          WHERE id = (SELECT c.id FROM p_assistant.conversations c
                       WHERE c.id = $1 AND ",
        still_claimed!(),
        " FOR NO KEY UPDATE SKIP LOCKED)"
    ))
    .bind(conversation)
    .bind(claimed)
    .execute(&deps.pool)
    .await;
    if let Err(error) = renewed {
        tracing::warn!(
            conversation,
            %error,
            "assistant: a running confirmation's lease could not be renewed"
        );
    }
}

/// The sweep: hands back each conversation whose confirmation's lease aged, its task gone, its
/// renewals failing, or past `max_run_secs` (`stuck!`). It never waits on a conversation's row
/// (`hand_back_stuck`), so a worker that runs it goes on to its next job.
pub(crate) struct Sweep(pub(crate) Deps);

#[async_trait]
impl JobHandler for Sweep {
    fn kind(&self) -> &'static str {
        SWEEP_JOB
    }

    async fn run(&self, _payload: Value) -> JobOutcome {
        let stuck: Vec<String> = match sqlx::query_scalar(concat!(
            "SELECT c.id FROM p_assistant.conversations c WHERE ",
            stuck!(),
            " ORDER BY c.updated_at LIMIT 100"
        ))
        .bind(self.0.settings.swept_after().as_secs_f64())
        .fetch_all(&self.0.pool)
        .await
        {
            Ok(stuck) => stuck,
            Err(error) => return JobOutcome::from(pg(error)),
        };
        // One that cannot be handed back now is tried again on the next run; the others go on.
        for id in stuck {
            if let Err(error) = hand_back_stuck(&self.0, &id).await {
                tracing::warn!(
                    conversation = %id,
                    %error,
                    "assistant: the sweep could not hand a conversation back"
                );
            }
        }
        JobOutcome::Done
    }
}

/// Hands back one conversation, in one transaction, if it is still stuck: a confirmation still
/// running (its lease renewed meanwhile) or one that moved on is left as it is. Each call of the
/// claimed message left without an answer gets one, and the conversation says what went wrong.
/// A conversation whose row is locked is being written to (a step holds it), so it is not stuck:
/// it is skipped, never waited on, and looked at again on the next run.
async fn hand_back_stuck(deps: &Deps, id: &str) -> Result<(), OneError> {
    let mut tx = deps.pool.begin().await.map_err(pg)?;
    let account: Option<String> = sqlx::query_scalar(concat!(
        "UPDATE p_assistant.conversations SET state = 'idle', updated_at = clock_timestamp()
          WHERE id = (SELECT c.id FROM p_assistant.conversations c WHERE c.id = $2 AND ",
        stuck!(),
        " FOR UPDATE SKIP LOCKED)
          RETURNING account_id"
    ))
    .bind(deps.settings.swept_after().as_secs_f64())
    .bind(id)
    .fetch_optional(&mut *tx)
    .await
    .map_err(pg)?;
    let Some(account) = account else {
        return Ok(());
    };
    let messages = history(&mut tx, id).await?;
    let shows_once = |name: &str| {
        deps.actions
            .get(name)
            .is_some_and(|a| !a.shown_once().is_empty())
    };
    for (call, answer) in swept_answers(&messages, &shows_once) {
        append(
            &mut tx,
            id,
            &ChatMessage::tool_result(call, answer),
            "done",
            None,
        )
        .await?;
    }
    append(
        &mut tx,
        id,
        &ChatMessage::text(Role::Assistant, SWEPT),
        "error",
        None,
    )
    .await?;
    OutboxWriter::append(
        &mut tx,
        &PendingEvent::new(
            format!("assistant:{account}"),
            "assistant.updated",
            json!({ "conversation_id": id, "state": "idle" }),
        ),
    )
    .await
    .map_err(OneError::from)?;
    tx.commit().await.map_err(pg)?;
    tracing::warn!(
        conversation = %id,
        "assistant: a confirmation whose lease aged (its task gone, its renewals failing, or past \
         max_run_secs) was handed back"
    );
    Ok(())
}

/// What the sweep answers each call of the last claimed message left without an answer: a
/// declined call as declined; a confirmed one that it may have run, with the label of a value it
/// may have shown once (`shows_once` says which actions show one).
pub(crate) fn swept_answers(
    messages: &[StoredMessage],
    shows_once: &dyn Fn(&str) -> bool,
) -> Vec<(String, &'static str)> {
    let Some(at) = messages.iter().rposition(|m| {
        !m.tool_calls.is_empty() && matches!(m.status.as_str(), "confirmed" | "declined")
    }) else {
        return Vec::new();
    };
    let claimed = &messages[at];
    let answered: Vec<&str> = messages[at + 1..]
        .iter()
        .filter(|m| m.role == Role::Tool)
        .filter_map(|m| m.tool_call_id.as_deref())
        .collect();
    claimed
        .tool_calls
        .iter()
        .filter(|call| !answered.contains(&call.id.as_str()))
        .map(|call| {
            let answer = if claimed.status == "declined" {
                DECLINED
            } else if shows_once(&call.name) {
                NO_ANSWER_SHOWN
            } else {
                NO_ANSWER
            };
            (call.id.clone(), answer)
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;

    use ever_one_model_gateway_api::{Role, ToolCall};
    use serde_json::json;
    use time::OffsetDateTime;

    use super::{NO_ANSWER_SHOWN, StoredMessage, swept_answers, while_renewing};
    use crate::{DECLINED, NO_ANSWER};

    /// A renewal that waits until the confirmation's run makes progress never
    /// stops the run. The renewal waits on the conversation's row lock when a step of the run
    /// holds it at the tick; the step lets it go only once the run is polled again, so a renewal
    /// that kept the run from being polled would wait forever (and the sweep then on it). Here the
    /// run's step is in flight across the first tick, and the renewal waits for it to finish.
    #[tokio::test(start_paused = true)]
    async fn a_renewal_that_waits_on_the_run_never_stops_it() {
        let stepped = Arc::new(tokio::sync::Notify::new());
        let renewals = Arc::new(AtomicUsize::new(0));
        let run = {
            let stepped = stepped.clone();
            async move {
                // The step's reply comes 30 s after the first tick; then it lets the lock go.
                tokio::time::sleep(Duration::from_secs(90)).await;
                stepped.notify_one();
                // The run's next step, and its end.
                tokio::time::sleep(Duration::from_secs(1)).await;
                "done"
            }
        };
        let renew = || {
            let (stepped, renewals) = (stepped.clone(), renewals.clone());
            async move {
                renewals.fetch_add(1, Ordering::SeqCst);
                stepped.notified().await;
            }
        };
        let done = tokio::time::timeout(
            Duration::from_secs(600),
            while_renewing(
                run,
                Duration::from_secs(60),
                Duration::from_mins(15),
                renew,
                || {},
            ),
        )
        .await;
        assert!(
            matches!(done, Ok("done")),
            "the run stopped behind its renewal: {done:?}"
        );
        assert_eq!(
            renewals.load(Ordering::SeqCst),
            1,
            "control: the tick came while the step was in flight"
        );
    }

    /// A run is renewed until its ceiling only, so a confirmed action that
    /// never returns lets its lease age and the sweep hands its conversation back. The run itself
    /// goes on to its end. Control: a run that ends before its ceiling is renewed throughout, and
    /// nothing is said of a ceiling.
    #[tokio::test(start_paused = true)]
    async fn a_run_is_renewed_until_its_ceiling_only() {
        let renewed = |ceiling: u64| async move {
            let (renewals, past) = (AtomicUsize::new(0), AtomicUsize::new(0));
            let done = while_renewing(
                // Between two ticks, so its end never races a tick.
                async {
                    tokio::time::sleep(Duration::from_secs(570)).await;
                    "done"
                },
                Duration::from_secs(60),
                Duration::from_secs(ceiling),
                || {
                    renewals.fetch_add(1, Ordering::SeqCst);
                    std::future::ready(())
                },
                || {
                    past.fetch_add(1, Ordering::SeqCst);
                },
            )
            .await;
            (done, renewals.into_inner(), past.into_inner())
        };
        assert_eq!(
            renewed(180).await,
            ("done", 2, 1),
            "renewed at 60 s and 120 s only"
        );
        assert_eq!(renewed(900).await, ("done", 9, 0), "control");
    }

    /// A run that ends on the very wake its ceiling passes is done, and nothing
    /// says it ran past the ceiling (`run` is polled first). Unbiased, the ceiling won about half
    /// the time; 64 runs. Control: its value is the run's.
    #[tokio::test(start_paused = true)]
    async fn a_run_that_ends_as_its_ceiling_passes_is_not_past_it() {
        let every = Duration::from_mins(1);
        for _ in 0..64 {
            let past = AtomicUsize::new(0);
            let done = while_renewing(
                async {
                    tokio::time::sleep(every).await;
                    "done"
                },
                every,
                every,
                || std::future::ready(()),
                || {
                    past.fetch_add(1, Ordering::SeqCst);
                },
            )
            .await;
            assert_eq!((done, past.into_inner()), ("done", 0));
        }
    }

    fn kept(role: Role, status: &str, calls: &[&str], answers: Option<&str>) -> StoredMessage {
        StoredMessage {
            id: String::new(),
            role,
            content: String::new(),
            tool_calls: calls
                .iter()
                .map(|id| ToolCall {
                    id: (*id).into(),
                    name: if *id == "shows" {
                        "deployments.hooks_rotate".into()
                    } else {
                        "teams.create".into()
                    },
                    arguments: json!({}),
                })
                .collect(),
            tool_call_id: answers.map(Into::into),
            status: status.into(),
            created_at: OffsetDateTime::UNIX_EPOCH,
        }
    }

    /// The sweep answers the calls of the last claimed message that have no answer, and only
    /// those: a confirmed call that it may have run (with the label of a value shown once, for an
    /// action that shows one), a declined one as declined. An older claimed message's calls are
    /// left as they are.
    #[test]
    fn the_sweep_answers_the_calls_left_without_one() {
        let shows = |name: &str| name == "deployments.hooks_rotate";
        let messages = vec![
            kept(Role::Assistant, "confirmed", &["older"], None),
            kept(Role::User, "done", &[], None),
            kept(
                Role::Assistant,
                "confirmed",
                &["kept", "shows", "plain"],
                None,
            ),
            kept(Role::Tool, "done", &[], Some("kept")),
        ];
        assert_eq!(
            swept_answers(&messages, &shows),
            [
                ("shows".to_owned(), NO_ANSWER_SHOWN),
                ("plain".to_owned(), NO_ANSWER)
            ]
        );
        let declined = vec![kept(Role::Assistant, "declined", &["shows"], None)];
        assert_eq!(
            swept_answers(&declined, &shows),
            [("shows".to_owned(), DECLINED)]
        );
        // Nothing claimed, nothing answered.
        let waiting = vec![kept(Role::Assistant, "awaiting_confirmation", &["a"], None)];
        assert_eq!(
            swept_answers(&waiting, &shows),
            Vec::<(String, &str)>::new()
        );
        assert!(NO_ANSWER_SHOWN.starts_with(NO_ANSWER));
        assert!(NO_ANSWER_SHOWN.ends_with(ever_one_plugin_api::actions::SHOWN_ONCE));
    }
}
