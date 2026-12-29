//! Send a separate signed history. An HTTP receipt only saves resending
//! bytes in this process. The gateway's durable decisions stay exactly as
//! they were until the core accepts a signed policy.

use ever_app_policy::Taken;
use ever_one_app_gateway_api::LocalChange;
use ever_one_app_gateway_api::changes::{BATCH_MAX, Batch, Effect, Entry};
use ever_one_app_gateway_core::{Change, Intervention, KeptPolicy, LINK_PATH};
use serde_json::{Value, json};

use super::{ANSWER_WITHIN, Link, LinkError};

fn marker(row: &Change) -> LocalChange {
    LocalChange {
        number: row.change.number,
        id: row.change.id.clone(),
    }
}

/// Project only the exact attributes in the protocol.
fn entry(row: &Change) -> Result<Entry, LinkError> {
    let effect = match (&row.change.takes, &row.intervention) {
        (Some(Taken::Person { person }), None) => Effect::Remove {
            person: person.clone(),
        },
        (Some(Taken::App { app, environment }), None) => Effect::Close {
            app: app.clone(),
            environment: environment.clone(),
        },
        (None, Some(Intervention::Pause { person })) => Effect::Pause {
            person: person.clone(),
        },
        (None, Some(Intervention::Resume { person })) => Effect::Resume {
            person: person.clone(),
        },
        (None, Some(Intervention::EndSessions { person })) => Effect::EndSessions {
            person: person.clone(),
        },
        _ => return Err(LinkError::History),
    };
    Ok(Entry {
        change: marker(row),
        who: row.who.clone(),
        at: row.at,
        effect,
    })
}

fn start(policy: &KeptPolicy, sent: Option<&LocalChange>) -> Result<usize, LinkError> {
    if policy.local.changes_unknown {
        return Err(LinkError::History);
    }
    let history = &policy.local.changes;
    let known = |n: u64, id: &str| {
        let i = usize::try_from(n).ok()?;
        history
            .get(i.checked_sub(1)?)
            .filter(|item| item.change.number == n && item.change.id == id)
            .map(|_| i)
    };
    let acknowledged = match policy.in_force.local_seen.as_ref() {
        Some(seen) => known(seen.number, &seen.id).ok_or(LinkError::History)?,
        None => 0,
    };
    let delivered = sent.and_then(|m| known(m.number, &m.id)).unwrap_or(0);
    Ok(acknowledged.max(delivered))
}

/// Reports may identify an activity and its marker, never a person,
/// environment, path or other caller input. They confer no authority.
fn activity(history: &[Change], unknown: bool) -> Vec<Value> {
    let mut recent = Vec::new();
    if unknown {
        recent.push(json!({"code": "local_changes_unknown"}));
    }
    for row in history.iter().rev().take(BATCH_MAX).rev() {
        if !ever_one_app_gateway_api::changes::valid_marker(&marker(row)) {
            continue;
        }
        let action = match entry(row).map(|e| e.effect) {
            Ok(Effect::Remove { .. }) => "person.remove",
            Ok(Effect::Close { .. }) => "app.close",
            Ok(Effect::Pause { .. }) => "person.pause",
            Ok(Effect::Resume { .. }) => "person.resume",
            Ok(Effect::EndSessions { .. }) => "person.end_sessions",
            Err(_) => "local",
        };
        recent.push(json!({"number": row.change.number, "id":row.change.id, "action": action}));
    }
    recent
}

async fn deliver(link: &Link, sent: &mut Option<LocalChange>) -> Result<(), LinkError> {
    let Some(policy) = link.shell.for_delivery().await? else {
        return Ok(());
    };
    let history = &policy.local.changes;
    let first = start(&policy, sent.as_ref());
    if policy.in_force.gateway != link.gateway {
        return Err(LinkError::History);
    }
    {
        let next = activity(history, first.is_err());
        let mut last = link
            .recent_changes
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if *last != next {
            *last = next;
            link.changed.notify_one();
        }
    }
    let first = first?;
    let mut after = first
        .checked_sub(1)
        .and_then(|i| history.get(i))
        .map(marker);
    let pending = history.get(first..).ok_or(LinkError::History)?;
    // Bound a catch-up round. New local writes also wake the next round.
    for slice in pending.chunks(BATCH_MAX).take(8) {
        let batch = Batch {
            gateway: link.gateway.clone(),
            workspace: policy.in_force.workspace.clone(),
            after,
            entries: slice.iter().map(entry).collect::<Result<_, _>>()?,
        };
        if !batch.valid_for(&link.gateway) {
            return Err(LinkError::History);
        }
        let bytes = serde_json::to_vec(&batch).map_err(|_| LinkError::History)?;
        let (status, _) = link
            .ask(
                "POST",
                &format!("{LINK_PATH}changes"),
                bytes,
                1024,
                ANSWER_WITHIN,
            )
            .await?;
        if status != 204 {
            if status == 409 {
                *sent = None;
            }
            return Err(LinkError::Http(format!("local changes answered {status}")));
        }
        after = batch.entries.last().map(|one| one.change.clone());
        sent.clone_from(&after);
    }
    Ok(())
}

pub(super) async fn send(link: &Link) {
    let mut every = tokio::time::interval(link.settings.report_every);
    every.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut sent = None;
    loop {
        tokio::select! {
            _ = every.tick() => {}
            () = link.shell.local_write() => {},
        }
        if let Err(error) = deliver(link, &mut sent).await {
            tracing::warn!(%error, "local changes stay in force and will be retried");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ever_app_policy::LocalChange as Record;

    fn pause() -> Change {
        Change {
            change: Record {
                number: 1,
                id: "lch_000000000000000000000001".into(),
                takes: None,
            },
            at: 123,
            who: "per_local".into(),
            intervention: Some(Intervention::Pause {
                person: "per_paused".into(),
            }),
        }
    }

    #[test]
    fn only_a_dedicated_batch_can_name_a_person() {
        let row = pause();
        assert!(entry(&row).unwrap().valid());
        let shown = activity(&[row], true);
        assert_eq!(
            shown,
            vec![
                json!({"code": "local_changes_unknown"}),
                json!({"number": 1, "id":"lch_000000000000000000000001","action":"person.pause"})
            ]
        );
    }

    #[test]
    fn ambiguous_or_free_form_local_changes_are_never_sent() {
        let mut row = pause();
        row.change.id = "someone@example.org".into();
        assert!(activity(&[row], false).is_empty());
        let mut row = pause();
        row.who = "someone@example.org".into();
        assert!(!entry(&row).unwrap().valid());
        row.change.takes = Some(Taken::Person {
            person: "per_another".into(),
        });
        assert!(matches!(entry(&row), Err(LinkError::History)));
        row.intervention = None;
        row.change.takes = None;
        assert!(matches!(entry(&row), Err(LinkError::History)));
    }
}
