//! The steps themselves, written once. The two databases understand the same SQL here; what differs is how a
//! step begins and how a row is held until it ends, and the macro at the end gives both.

use std::collections::HashSet;

use ever_one_app_gateway_core::{
    Answered, AuditLine, Handoff, Hash, KeptPolicy, Key, KeyTable, Millis, Part, Refusal, Refusals,
    Session, SessionKind, StoreOp, Who,
};
use serde::Serialize;
use serde::de::DeserializeOwned;
use sqlx::{Acquire as _, Row as _};

use super::StoreError;
use crate::link::{ControlKey, REPORTS_KEPT};
use crate::vault::{Vault, place_of_control, place_of_key};

type Did<T> = Result<T, StoreError>;

/// Times and counters fit for longer than anybody will ask.
fn number(value: u64, table: &'static str) -> Did<i64> {
    i64::try_from(value).map_err(|_| StoreError::Form(table))
}

fn count(value: i64, table: &'static str) -> Did<u64> {
    u64::try_from(value).map_err(|_| StoreError::Form(table))
}

fn hash(bytes: &[u8], table: &'static str) -> Did<Hash> {
    let bytes = bytes.try_into().map_err(|_| StoreError::Form(table))?;
    Ok(Hash(bytes))
}

/// A value as JSON. Words such as `signing` come out without their quotes.
fn text(value: &impl Serialize, table: &'static str) -> Did<String> {
    match serde_json::to_value(value) {
        Ok(serde_json::Value::String(word)) => Ok(word),
        Ok(value) => Ok(value.to_string()),
        Err(_) => Err(StoreError::Form(table)),
    }
}

fn value<T: DeserializeOwned>(text: &str, table: &'static str) -> Did<T> {
    serde_json::from_str(text).map_err(|_| StoreError::Form(table))
}

fn word<T: DeserializeOwned>(text: String, table: &'static str) -> Did<T> {
    let word = serde_json::Value::String(text);
    serde_json::from_value(word).map_err(|_| StoreError::Form(table))
}

/// Whether a step only looks. It needs no lock then.
const fn only_looks(op: &StoreOp) -> bool {
    matches!(
        op,
        StoreOp::SessionGet { .. }
            | StoreOp::LocalAdmin { .. }
            | StoreOp::RecoveryNotices
            | StoreOp::KeysGet
            | StoreOp::PolicyGet { .. }
            | StoreOp::PolicyRefusals
    )
}

macro_rules! steps {
    (
        $module:ident: $database:ty,
        looks: $looks:literal,
        writes: $writes:literal,
        held: $held:literal $(,)?
    ) => {
        pub(super) mod $module {
            use super::*;

            type Connection = <$database as sqlx::Database>::Connection;
            type Row = <$database as sqlx::Database>::Row;

            /// Does the step and writes the audit, or nothing of both.
            pub(in crate::store) async fn run(
                pool: &sqlx::Pool<$database>,
                op: &StoreOp,
                audit: &[AuditLine],
            ) -> Did<Answered> {
                let looks = only_looks(op) && audit.is_empty();
                let begin = if looks { $looks } else { $writes };
                let mut open = pool.begin_with(begin).await?;
                // Only local changes have this target. Do not let a signed
                // workspace administrator disable the enrolled server owner.
                if let StoreOp::PolicyPut{policy,..}=op
                    && let Some(target)=policy.local.changes.last().and_then(|last|last.target(audit))
                    && sqlx::query("SELECT 1 FROM gtw_enrollment WHERE one=1 AND person=$1")
                        .bind(target).fetch_optional(&mut *open).await?.is_some()
                {
                    open.rollback().await?;
                    return Ok(Answered::Protected);
                }
                let answer = step(&mut open, op).await?;
                if matches!(answer, Answered::Stale) {
                    open.rollback().await?;
                    return Ok(answer);
                }
                for line in audit {
                    write_line(&mut open, line).await?;
                }
                open.commit().await?;
                Ok(answer)
            }

            async fn enrollment(on:&mut Connection,op:&StoreOp)->Did<Answered>{
                match op {
                    StoreOp::RecoveryNotices=>{
                        let sql="SELECT at,action FROM gtw_audit WHERE action IN ('admin.recover.code','admin.recover.host') \
                            ORDER BY number DESC LIMIT 32";
                        let rows=sqlx::query_as::<_,(i64,String)>(sql).fetch_all(on).await?;
                        let events=rows.into_iter().map(|(at,action)| Ok((count(at,"gtw_audit")?,action))).collect::<Did<Vec<_>>>()?;
                        Ok(Answered::RecoveryNotices(events))
                    }
                    StoreOp::RecoveryLookup{hash,at}=>{
                        let now=number(*at,"gtw_enrollment")?;
                        let since=now.saturating_sub(900_000);
                        let guard="UPDATE gtw_enrollment SET recovery_since=CASE WHEN recovery_since IS NULL OR recovery_since<=$1 THEN $2 ELSE recovery_since END, \
                            recovery_attempts=CASE WHEN recovery_since IS NULL OR recovery_since<=$1 THEN 1 ELSE recovery_attempts+1 END \
                            WHERE one=1 AND person IS NOT NULL AND (recovery_since IS NULL OR recovery_since<=$1 OR recovery_attempts<5)";
                        if sqlx::query(guard).bind(since).bind(now).execute(&mut *on).await?.rows_affected()!=1 {
                            return Ok(Answered::RecoveryLimited)
                        }
                        let sql="SELECT r.person FROM gtw_recovery r JOIN gtw_enrollment e ON e.person=r.person \
                            WHERE r.hash=$1 AND r.used_at IS NULL";
                        let person=sqlx::query_scalar(sql).bind(&hash.0[..]).fetch_optional(on).await?;
                        Ok(Answered::Recovery(person))
                    }
                    StoreOp::RecoveryUse{hash,session,revision}=>{
                        if session.kind!=SessionKind::Home || session.person.source!="local-admin" {
                            return Ok(Answered::Stale)
                        }
                        let sql="UPDATE gtw_recovery SET used_at=$1 WHERE hash=$2 AND used_at IS NULL AND person=$3 \
                            AND EXISTS (SELECT 1 FROM gtw_enrollment WHERE person=$3) \
                            AND EXISTS (SELECT 1 FROM gtw_policy WHERE one=1 AND revision=$4)";
                        let changed=sqlx::query(sql).bind(number(session.signed_in_at,"gtw_recovery")?).bind(&hash.0[..])
                            .bind(&session.person.id).bind(number(*revision,"gtw_policy")?).execute(&mut *on).await?;
                        if changed.rows_affected()!=1{return Ok(Answered::Stale)}
                        end_sessions(&mut *on,&Who::Person(session.person.id.clone())).await?;
                        put_session(on,session,None).await
                    }
                    StoreOp::LocalAdmin { hash } => {
                        let sql = "SELECT 1 FROM gtw_enrollment a JOIN gtw_sessions s ON s.person=a.person \
                                   WHERE s.hash=$1 AND s.kind='home'";
                        Ok(done(sqlx::query(sql).bind(&hash.0[..]).fetch_optional(on).await?.is_some()))
                    }
                    StoreOp::FirstClaim { claim, session, revision } => {
                        if session.kind != SessionKind::Home || session.person.source != "local-admin" {
                            return Ok(Answered::Stale);
                        }
                        let sql = "UPDATE gtw_enrollment SET person=$1, consumed=$2, offer=NULL, expires=NULL \
                                   WHERE one=1 AND person IS NULL AND offer=$3 AND expires>$2 \
                                   AND EXISTS (SELECT 1 FROM gtw_policy WHERE one=1 AND revision=$4)";
                        let changed = sqlx::query(sql)
                            .bind(&session.person.id).bind(number(session.signed_in_at / 1000, "gtw_enrollment")?)
                            .bind(&claim.offer.0[..]).bind(number(*revision, "gtw_policy")?)
                            .execute(&mut *on).await?;
                        if changed.rows_affected() != 1 {
                            return Ok(Answered::Stale);
                        }
                        for hash in &claim.recovery {
                            sqlx::query("INSERT INTO gtw_recovery (hash, person) VALUES ($1, $2)")
                                .bind(&hash.0[..]).bind(&session.person.id).execute(&mut *on).await?;
                        }
                        put_session(on, session, None).await
                    }
                    _=>Err(StoreError::Form("gtw_enrollment")),
                }
            }

            async fn step(on: &mut Connection, op: &StoreOp) -> Did<Answered> {
                match op {
                    StoreOp::SessionGet { hash } => {
                        let sql = "SELECT * FROM gtw_sessions WHERE hash = $1";
                        let row = sqlx::query(sql).bind(&hash.0[..]);
                        let row = row.fetch_optional(on).await?;
                        let session = row.as_ref().map(session).transpose()?;
                        Ok(Answered::Session(session.map(Box::new)))
                    }
                    StoreOp::SessionPut { session, replaces } => {
                        put_session(on, session, replaces.as_ref()).await
                    }
                    StoreOp::RecoveryNotices | StoreOp::RecoveryLookup { .. } | StoreOp::RecoveryUse { .. }
                    | StoreOp::FirstClaim { .. } | StoreOp::LocalAdmin { .. } => enrollment(on, op).await,
                    StoreOp::SessionSeen { hash, at, ends_at } => {
                        let sql =
                            "UPDATE gtw_sessions SET seen_at = $2, ends_at = $3 WHERE hash = $1";
                        let seen = sqlx::query(sql)
                            .bind(&hash.0[..])
                            .bind(number(*at, "gtw_sessions")?)
                            .bind(number(*ends_at, "gtw_sessions")?);
                        Ok(done(seen.execute(on).await?.rows_affected() == 1))
                    }
                    StoreOp::SessionsEnd { who } => {
                        end_sessions(on, who).await?;
                        Ok(Answered::Done)
                    }
                    StoreOp::HandoffPut { handoff } => {
                        let sql = "INSERT INTO gtw_once (hash, kind, bound, ends_at) \
                                   VALUES ($1, 'handoff', $2, $3)";
                        sqlx::query(sql)
                            .bind(&handoff.hash.0[..])
                            .bind(text(handoff, "gtw_once")?)
                            .bind(number(handoff.ends_at, "gtw_once")?)
                            .execute(on)
                            .await?;
                        Ok(Answered::Done)
                    }
                    StoreOp::HandoffTake { hash } => {
                        let sql = "DELETE FROM gtw_once WHERE hash = $1 AND kind = 'handoff' \
                                   RETURNING bound";
                        let bound: Option<String> = sqlx::query_scalar(sql)
                            .bind(&hash.0[..])
                            .fetch_optional(on)
                            .await?;
                        let bound = bound.as_deref();
                        let handoff = bound.map(|bound| value::<Handoff>(bound, "gtw_once"));
                        Ok(Answered::Handoff(handoff.transpose()?.map(Box::new)))
                    }
                    StoreOp::ProbeUse{hash,ends_at,revision}=>{
                        // The policy key may have changed on another replica after
                        // verification. Refuse on drift or a previously used nonce.
                        let sql = "INSERT INTO gtw_once (hash, kind, bound, ends_at) \
                                   SELECT $1, 'probe', '', $2 WHERE \
                                   COALESCE((SELECT revision FROM gtw_policy WHERE one = 1), 0) = $3 \
                                   ON CONFLICT (hash) DO NOTHING";
                        let saved = sqlx::query(sql)
                            .bind(&hash.0[..])
                            .bind(number(*ends_at, "gtw_once")?)
                            .bind(number(*revision, "gtw_policy")?)
                            .execute(on)
                            .await?;
                        Ok(done(saved.rows_affected() == 1))
                    }
                    StoreOp::ProbeAudit => Ok(Answered::Done),
                    StoreOp::KeysGet => Ok(Answered::Keys(keys(on).await?)),
                    StoreOp::KeysPut { was, keys } => put_keys(on, *was, keys).await.map(done),
                    StoreOp::PolicyGet { newer_than } => {
                        Ok(Answered::Policy(policy(on, *newer_than).await?.map(Box::new)))
                    }
                    StoreOp::PolicyPut { was, policy, ends } => {
                        put_policy(on, *was, policy, ends).await.map(done)
                    }
                    StoreOp::PolicyRefused { last } => {
                        let sql = "INSERT INTO gtw_policy_refused \
                                       (one, after, reason, path, at, count) \
                                   VALUES (1, $1, $2, $3, $4, 1) \
                                   ON CONFLICT (one) DO UPDATE SET \
                                       count = CASE WHEN gtw_policy_refused.after = excluded.after \
                                                    THEN gtw_policy_refused.count + 1 ELSE 1 END, \
                                       after = excluded.after, reason = excluded.reason, \
                                       path = excluded.path, at = excluded.at";
                        sqlx::query(sql)
                            .bind(number(last.after, "gtw_policy_refused")?)
                            .bind(&last.reason)
                            .bind(&last.path)
                            .bind(number(last.at, "gtw_policy_refused")?)
                            .execute(on)
                            .await?;
                        Ok(Answered::Done)
                    }
                    StoreOp::PolicyRefusals => {
                        let sql = "SELECT * FROM gtw_policy_refused WHERE one = 1";
                        let row = sqlx::query(sql).fetch_optional(on).await?;
                        Ok(Answered::Refusals(row.as_ref().map(refusals).transpose()?))
                    }
                }
            }

            fn session(row: &Row) -> Did<Session> {
                const TABLE: &str = "gtw_sessions";
                let about: String = row.try_get("about")?;
                Ok(Session {
                    hash: hash(&row.try_get::<Vec<u8>, _>("hash")?, TABLE)?,
                    kind: word(row.try_get("kind")?, TABLE)?,
                    sid: row.try_get("sid")?,
                    host: row.try_get("host")?,
                    person: value(&about, TABLE)?,
                    signed_in_at: count(row.try_get("signed_in_at")?, TABLE)?,
                    seen_at: count(row.try_get("seen_at")?, TABLE)?,
                    ends_at: count(row.try_get("ends_at")?, TABLE)?,
                })
            }

            async fn put_session(
                on: &mut Connection,
                session: &Session,
                replaces: Option<&Hash>,
            ) -> Did<Answered> {
                const TABLE: &str = "gtw_sessions";
                if session.kind == SessionKind::App {
                    // Held until this step ends, so a sign-out comes wholly before it or wholly after it.
                    let home = concat!(
                        "SELECT sid FROM gtw_sessions WHERE sid = $1 AND kind = 'home' ORDER BY hash",
                        $held
                    );
                    let home = sqlx::query(home).bind(&session.sid);
                    if home.fetch_optional(&mut *on).await?.is_none() {
                        return Ok(Answered::Stale);
                    }
                }
                if let Some(old) = replaces {
                    end_sessions(&mut *on, &Who::One(*old)).await?;
                }
                let sql = "INSERT INTO gtw_sessions \
                               (hash, kind, sid, host, person, about, signed_in_at, seen_at, ends_at) \
                           VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9)";
                sqlx::query(sql)
                    .bind(&session.hash.0[..])
                    .bind(text(&session.kind, TABLE)?)
                    .bind(&session.sid)
                    .bind(&session.host)
                    .bind(&session.person.id)
                    .bind(text(&session.person, TABLE)?)
                    .bind(number(session.signed_in_at, TABLE)?)
                    .bind(number(session.seen_at, TABLE)?)
                    .bind(number(session.ends_at, TABLE)?)
                    .execute(on)
                    .await?;
                Ok(Answered::Done)
            }

            async fn end_sessions(on: &mut Connection, who: &Who) -> Did<()> {
                let (hold, end, whose) = match who {
                    Who::One(hash) => {
                        let sql = "DELETE FROM gtw_sessions WHERE hash = $1";
                        sqlx::query(sql).bind(&hash.0[..]).execute(on).await?;
                        return Ok(());
                    }
                    Who::SignIn(sid) => (
                        concat!(
                            "SELECT sid FROM gtw_sessions WHERE sid = $1 AND kind = 'home' ORDER BY hash",
                            $held
                        ),
                        "DELETE FROM gtw_sessions WHERE sid = $1",
                        sid,
                    ),
                    Who::Person(id) => (
                        concat!(
                            "SELECT sid FROM gtw_sessions WHERE person = $1 AND kind = 'home' \
                             ORDER BY hash",
                            $held
                        ),
                        "DELETE FROM gtw_sessions WHERE person = $1",
                        id,
                    ),
                };
                // First the sessions of the home. An app's session that is being written waits here, or this
                // waits for it; either way the second statement sees all there are. The rows are held in one
                // order, so two steps that end sessions of the same person never wait for each other.
                sqlx::query(hold).bind(whose).fetch_all(&mut *on).await?;
                sqlx::query(end).bind(whose).execute(on).await?;
                Ok(())
            }

            async fn keys(on: &mut Connection) -> Did<KeyTable> {
                const TABLE: &str = "gtw_keys";
                let sql = "SELECT number FROM gtw_meta WHERE name = 'keys'";
                let revision: i64 = sqlx::query_scalar(sql).fetch_one(&mut *on).await?;
                let sql = "SELECT * FROM gtw_keys ORDER BY since, id";
                let rows = sqlx::query(sql).fetch_all(on).await?;
                let key = |row: &Row| -> Did<Key> {
                    Ok(Key {
                        id: row.try_get("id")?,
                        x: row.try_get("x")?,
                        y: row.try_get("y")?,
                        sealed: row.try_get("sealed")?,
                        state: word(row.try_get("state")?, TABLE)?,
                        since: count(row.try_get("since")?, TABLE)?,
                    })
                };
                Ok(KeyTable {
                    revision: count(revision, TABLE)?,
                    keys: rows.iter().map(key).collect::<Did<_>>()?,
                })
            }

            async fn put_keys(on: &mut Connection, was: u64, keys: &[Key]) -> Did<bool> {
                const TABLE: &str = "gtw_keys";
                let sql = "UPDATE gtw_meta SET number = number + 1 WHERE name = 'keys' AND number = $1";
                let next = sqlx::query(sql).bind(number(was, TABLE)?);
                if next.execute(&mut *on).await?.rows_affected() != 1 {
                    return Ok(false);
                }
                sqlx::query("DELETE FROM gtw_keys").execute(&mut *on).await?;
                for key in keys {
                    let sql = "INSERT INTO gtw_keys (id, x, y, sealed, state, since) \
                               VALUES ($1, $2, $3, $4, $5, $6)";
                    sqlx::query(sql)
                        .bind(&key.id)
                        .bind(&key.x)
                        .bind(&key.y)
                        .bind(&key.sealed)
                        .bind(text(&key.state, TABLE)?)
                        .bind(number(key.since, TABLE)?)
                        .execute(&mut *on)
                        .await?;
                }
                Ok(true)
            }

            async fn policy(on: &mut Connection, newer_than: u64) -> Did<Option<KeptPolicy>> {
                const TABLE: &str = "gtw_policy";
                let sql = "SELECT kept, parts FROM gtw_policy WHERE one = 1 AND revision > $1";
                let row = sqlx::query(sql).bind(number(newer_than, TABLE)?);
                let Some(row) = row.fetch_optional(&mut *on).await? else {
                    return Ok(None);
                };
                let mut kept: KeptPolicy = value(&row.try_get::<String, _>("kept")?, TABLE)?;
                for digest in value::<Vec<String>>(&row.try_get::<String, _>("parts")?, TABLE)? {
                    let sql = "SELECT bytes FROM gtw_policy_parts WHERE digest = $1";
                    let bytes = sqlx::query_scalar::<_, Vec<u8>>(sql).bind(&digest);
                    // Without one the core cannot read the document, and says so.
                    if let Some(bytes) = bytes.fetch_optional(&mut *on).await? {
                        let bytes = ever_one_app_gateway_core::Bytes(bytes);
                        kept.parts.push(Part { digest, bytes });
                    }
                }
                Ok(Some(kept))
            }

            async fn put_policy(
                on: &mut Connection,
                was: u64,
                policy: &KeptPolicy,
                ends: &[String],
            ) -> Did<bool> {
                const TABLE: &str = "gtw_policy";
                let digests: Vec<&str> = policy.parts.iter().map(|part| &*part.digest).collect();
                let kept = KeptPolicy {
                    parts: Vec::new(),
                    ..policy.clone()
                };
                let sql = if was == 0 {
                    "INSERT INTO gtw_policy (one, revision, version, kept, parts) \
                     SELECT 1, $2, $3, $4, $5 WHERE $1 = 0 ON CONFLICT (one) DO NOTHING"
                } else {
                    "UPDATE gtw_policy SET revision = $2, version = $3, kept = $4, parts = $5 \
                     WHERE one = 1 AND revision = $1"
                };
                let put = sqlx::query(sql)
                    .bind(number(was, TABLE)?)
                    .bind(number(policy.revision, TABLE)?)
                    .bind(number(policy.version, TABLE)?)
                    .bind(text(&kept, TABLE)?)
                    .bind(text(&digests, TABLE)?);
                if put.execute(&mut *on).await?.rows_affected() != 1 {
                    return Ok(false);
                }
                let sql = "SELECT digest FROM gtw_policy_parts";
                let before: Vec<String> = sqlx::query_scalar(sql).fetch_all(&mut *on).await?;
                let before: HashSet<&str> = before.iter().map(String::as_str).collect();
                for part in &policy.parts {
                    if !before.contains(&*part.digest) {
                        let sql = "INSERT INTO gtw_policy_parts (digest, bytes) VALUES ($1, $2) \
                                   ON CONFLICT (digest) DO NOTHING";
                        let put = sqlx::query(sql).bind(&part.digest).bind(&part.bytes.0);
                        put.execute(&mut *on).await?;
                    }
                }
                for gone in before.into_iter().filter(|digest| !digests.contains(digest)) {
                    let sql = "DELETE FROM gtw_policy_parts WHERE digest = $1";
                    sqlx::query(sql).bind(gone).execute(&mut *on).await?;
                }
                // In one order, so that two of these never wait for each other.
                let mut ends: Vec<&String> = ends.iter().collect();
                ends.sort_unstable();
                for person in ends {
                    end_sessions(&mut *on, &Who::Person(person.clone())).await?;
                }
                Ok(true)
            }

            fn refusals(row: &Row) -> Did<Refusals> {
                const TABLE: &str = "gtw_policy_refused";
                Ok(Refusals {
                    last: Refusal {
                        after: count(row.try_get("after")?, TABLE)?,
                        reason: row.try_get("reason")?,
                        path: row.try_get("path")?,
                        at: count(row.try_get("at")?, TABLE)?,
                    },
                    count: count(row.try_get("count")?, TABLE)?,
                })
            }

            async fn write_line(on: &mut Connection, line: &AuditLine) -> Did<()> {
                let sql = "INSERT INTO gtw_audit \
                               (at, request, who, app, action, target, change, admin_by_group) \
                           VALUES ($1, $2, $3, $4, $5, $6, $7, $8)";
                sqlx::query(sql)
                    .bind(number(line.at, "gtw_audit")?)
                    .bind(&line.request)
                    .bind(&line.who)
                    .bind(&line.app)
                    .bind(line.action)
                    .bind(&line.target)
                    .bind(&line.change)
                    .bind(line.admin_by_group)
                    .execute(on)
                    .await?;
                Ok(())
            }

            pub(in crate::store) async fn sweep(
                pool: &sqlx::Pool<$database>,
                now: Millis,
            ) -> Did<u64> {
                let mut open = pool.begin_with($writes).await?;
                let mut gone: u64 = 0;
                for sql in [
                    "DELETE FROM gtw_sessions WHERE ends_at <= $1",
                    "DELETE FROM gtw_once WHERE ends_at <= $1",
                ] {
                    let ended = sqlx::query(sql).bind(number(now, "gtw_sessions")?);
                    let ended = ended.execute(&mut *open).await?.rows_affected();
                    gone = gone.saturating_add(ended);
                }
                open.commit().await?;
                Ok(gone)
            }

            pub(in crate::store) async fn seal_again(
                pool: &sqlx::Pool<$database>,
                vault: &Vault,
            ) -> Did<u64> {
                let mut open = pool.begin_with($writes).await?;
                let on = open.acquire().await?;
                let mut table = keys(&mut *on).await?;
                let mut changed: u64 = 0;
                for key in &mut table.keys {
                    let sealed = str::from_utf8(&key.sealed);
                    let sealed = sealed.map_err(|_| StoreError::Form("gtw_keys"))?;
                    if let Some(again) = vault.seal_again(&place_of_key(&key.id), sealed)? {
                        key.sealed = again.into_bytes();
                        changed = changed.saturating_add(1);
                    }
                }
                // A copy of the program that still has the table of before cannot write it back: the number
                // of the table is a new one.
                if changed > 0 && !put_keys(&mut *on, table.revision, &table.keys).await? {
                    return Err(StoreError::Changed);
                }
                // The control key too (plan section 3, L3): its row has the id, so no copy can take another's.
                let sql = "SELECT id, sealed FROM gtw_control WHERE one = 1";
                if let Some(row) = sqlx::query(sql).fetch_optional(&mut *on).await? {
                    let id: String = row.try_get("id")?;
                    let sealed: Vec<u8> = row.try_get("sealed")?;
                    let sealed = str::from_utf8(&sealed);
                    let sealed = sealed.map_err(|_| StoreError::Form("gtw_control"))?;
                    if let Some(again) = vault.seal_again(&place_of_control(&id), sealed)? {
                        let sql = "UPDATE gtw_control SET sealed = $1 WHERE one = 1 AND id = $2";
                        let put = sqlx::query(sql).bind(again.into_bytes()).bind(&id);
                        put.execute(&mut *on).await?;
                        changed = changed.saturating_add(1);
                    }
                }
                open.commit().await?;
                Ok(changed)
            }

            /// The control key, when the gateway has made one.
            pub(in crate::store) async fn control_key(
                pool: &sqlx::Pool<$database>,
            ) -> Did<Option<ControlKey>> {
                let sql = "SELECT id, x, y, sealed, since FROM gtw_control WHERE one = 1";
                let row = sqlx::query(sql).fetch_optional(pool).await?;
                row.as_ref().map(control).transpose()
            }

            /// Keeps `made` unless there is a control key already, and answers the one that is kept.
            pub(in crate::store) async fn keep_control_key(
                pool: &sqlx::Pool<$database>,
                made: &ControlKey,
            ) -> Did<ControlKey> {
                const TABLE: &str = "gtw_control";
                let mut open = pool.begin_with($writes).await?;
                let sql = "INSERT INTO gtw_control (one, id, x, y, sealed, since) \
                           VALUES (1, $1, $2, $3, $4, $5) ON CONFLICT (one) DO NOTHING";
                sqlx::query(sql)
                    .bind(&made.id)
                    .bind(&made.x)
                    .bind(&made.y)
                    .bind(made.sealed())
                    .bind(number(made.since, TABLE)?)
                    .execute(&mut *open)
                    .await?;
                let sql = "SELECT id, x, y, sealed, since FROM gtw_control WHERE one = 1";
                let row = sqlx::query(sql).fetch_one(&mut *open).await?;
                let kept = control(&row)?;
                open.commit().await?;
                Ok(kept)
            }

            fn control(row: &Row) -> Did<ControlKey> {
                const TABLE: &str = "gtw_control";
                Ok(ControlKey::new(
                    row.try_get("id")?,
                    row.try_get("x")?,
                    row.try_get("y")?,
                    row.try_get("sealed")?,
                    count(row.try_get("since")?, TABLE)?,
                ))
            }

            /// The version of the document in the store.
            pub(in crate::store) async fn policy_version(
                pool: &sqlx::Pool<$database>,
            ) -> Did<Option<u64>> {
                let sql = "SELECT version FROM gtw_policy WHERE one = 1";
                let version: Option<i64> = sqlx::query_scalar(sql).fetch_optional(pool).await?;
                version.map(|version| count(version, "gtw_policy")).transpose()
            }

            /// The next report: a number that was never given, its body, and the reports older than a day out.
            pub(in crate::store) async fn report(
                pool: &sqlx::Pool<$database>,
                at: Millis,
                make: &(dyn Fn(u64) -> String + Sync),
            ) -> Did<(u64, String)> {
                const TABLE: &str = "gtw_reports";
                let mut open = pool.begin_with($writes).await?;
                let sql = "UPDATE gtw_meta SET number = number + 1 WHERE name = 'reports' \
                           RETURNING number";
                let given: i64 = sqlx::query_scalar(sql).fetch_one(&mut *open).await?;
                let body = make(count(given, TABLE)?);
                let sql = "INSERT INTO gtw_reports (number, at, body) VALUES ($1, $2, $3)";
                let put = sqlx::query(sql).bind(given).bind(number(at, TABLE)?).bind(&body);
                put.execute(&mut *open).await?;
                let sql = "DELETE FROM gtw_reports WHERE at < $1";
                let old = number(at.saturating_sub(REPORTS_KEPT), TABLE)?;
                sqlx::query(sql).bind(old).execute(&mut *open).await?;
                open.commit().await?;
                Ok((count(given, TABLE)?, body))
            }
        }
    };
}

const fn done(it_was: bool) -> Answered {
    if it_was {
        Answered::Done
    } else {
        Answered::Stale
    }
}

steps! {
    sqlite: sqlx::Sqlite,
    looks: "BEGIN DEFERRED",
    writes: "BEGIN IMMEDIATE",
    held: "",
}
steps! {
    postgres: sqlx::Postgres,
    // All questions of one step see the same moment.
    looks: "BEGIN ISOLATION LEVEL REPEATABLE READ READ ONLY",
    writes: "BEGIN",
    held: " FOR UPDATE",
}
