//! The router (spec 038 / H17 plan §3): a durable consumer of every declared event type. Per
//! event it renders the notice from its `EventSpec`, finds the team's rules that take it, and in
//! one transaction writes the notice, the inbox items of its `in_app` channels, and one delivery
//! (with its `notify.deliver` job) per other channel. The notice's id derives from the event's, so
//! re-processing an event writes nothing (decision 17).
//!
//! Before a notice goes to a channel, noise control judges it under the channel's memory of its
//! dedupe key ([`crate::noise`]): a held notice is logged as a `suppressed` delivery (nothing is
//! written for an `in_app` channel). `notify.acknowledged` acknowledges an open condition, and
//! `notify.settle` reports a flapping key's settled state.
//!
//! A rule's `delivery` decides how a channel gets what goes (decisions 24 and 25): at once, in its
//! digest ([`crate::digest`]), or both; a critical notice never waits for a digest. Quiet hours
//! (a team channel's own, a person's for their email) hold what would go at once until they end,
//! unless it is critical and they let criticals through.
//!
//! A pass of the consumer (up to 128 events) is routed in one transaction: the
//! teams' defaults, rules and channels are read once for the pass, its notices written in one
//! statement, the noise memories of what it judges read and written together. A pass that fails
//! is rolled back and its events routed one at a time, so the failing one is found and retried
//! (or dead-lettered) alone.

use std::collections::{BTreeMap, BTreeSet};
use std::str::FromStr as _;
use std::time::Duration;

use async_trait::async_trait;
use ever_one_core::{AccessScope, AccountId, Event, JobSpec, OneError, WorkspaceId};
use ever_one_db::PgConnection;
use ever_one_notify_api::{
    ACKNOWLEDGED_EVENT, EventFacts, EventSpec, Notice, NoticeState, NotifyChannels, NotifyEvents,
    RenderCx, Severity,
};
use ever_one_plugin_api::{BatchFailure, EventConsumer, JobHandler, JobOutcome};
use ever_one_tenancy::TenancyAuthorizer;
use ever_one_tenancy::roles::Catalog;
use serde_json::{Value, json};
use sqlx::Row as _;

use crate::digest::{self, Cadence, Quiet};
use crate::noise::Memories;
use crate::rules::{self, Match, Preferences, Recipients, Scope, Subject};
use crate::{DELIVER_JOB, Draft, PgPool, noise, pace, upstream, write};

/// The consumer's name: its cursor's key.
pub(crate) const ROUTER: &str = "notifications.router";

/// The router.
pub(crate) struct Router {
    pub(crate) pool: PgPool,
    pub(crate) events: NotifyEvents,
    /// The providers, to know which kinds track conditions.
    pub(crate) channels: NotifyChannels,
    pub(crate) tenancy: TenancyAuthorizer,
    pub(crate) cx: RenderCx,
}

/// The team an event belongs to: its `workspace_id`, else its `team:` topic.
fn workspace_of(event: &Event) -> Option<WorkspaceId> {
    event
        .data
        .get("workspace_id")
        .and_then(Value::as_str)
        .or_else(|| event.topic.strip_prefix("team:"))
        .and_then(|w| WorkspaceId::from_str(w).ok())
}

/// One rule as loaded.
struct Rule {
    scope: Scope,
    matching: Match,
    channels: Vec<String>,
    repeat: Option<Duration>,
    delivery: String,
}

/// A rule row as read; `None` when a column does not decode.
fn rule_of(r: &sqlx::postgres::PgRow) -> Option<Rule> {
    Some(Rule {
        scope: serde_json::from_value(r.try_get("scope").ok()?).unwrap_or_default(),
        matching: serde_json::from_value(r.try_get("match").ok()?).unwrap_or_default(),
        channels: r.try_get("channel_ids").ok()?,
        repeat: r
            .try_get::<Option<i32>, _>("repeat_interval_s")
            .ok()?
            .and_then(|s| u64::try_from(s).ok())
            .map(Duration::from_secs),
        delivery: r.try_get("delivery").ok()?,
    })
}

/// A channel as a pass reads it: what [`Channel`] holds but what its rules say of it.
struct Stored {
    workspace: String,
    kind: String,
    config: Value,
    quiet_hours: Option<Value>,
    digest_at: Option<Value>,
    /// An email channel with a confirmed fixed address.
    addresses: bool,
}

/// A channel row as read, by id; `None` when a column does not decode.
fn stored_of(r: &sqlx::postgres::PgRow) -> Option<(String, Stored)> {
    Some((
        r.try_get("id").ok()?,
        Stored {
            workspace: r.try_get("workspace_id").ok()?,
            kind: r.try_get("kind").ok()?,
            config: r.try_get("config").ok()?,
            quiet_hours: r.try_get("quiet_hours").ok()?,
            digest_at: r.try_get("digest").ok()?,
            addresses: r.try_get("addresses").ok()?,
        },
    ))
}

/// What a router pass reads once for all its events: its teams' enabled rules and
/// their channels that are not disabled; each team's members, once a people channel needs them;
/// and the noise memories of the channels and keys it judges. The deliveries it makes that may be
/// grouped wait in `pending` for its end, which decides them together.
#[derive(Default)]
struct Pass {
    rules: BTreeMap<String, Vec<Rule>>,
    channels: BTreeMap<String, Stored>,
    members: BTreeMap<String, Vec<Member>>,
    memories: Memories,
    pending: Vec<pace::Pending>,
}

impl Pass {
    /// Reads the rules and channels of `teams`: two statements for the pass.
    async fn read(tx: &mut PgConnection, teams: &[String]) -> Result<Self, OneError> {
        let mut pass = Self::default();
        if teams.is_empty() {
            return Ok(pass);
        }
        let rows = sqlx::query(
            "SELECT workspace_id, scope, match, channel_ids, repeat_interval_s, delivery
               FROM p_notifications.rules WHERE workspace_id = ANY($1) AND enabled",
        )
        .bind(teams)
        .fetch_all(&mut *tx)
        .await
        .map_err(upstream)?;
        for row in &rows {
            if let (Ok(team), Some(rule)) = (row.try_get::<String, _>("workspace_id"), rule_of(row))
            {
                pass.rules.entry(team).or_default().push(rule);
            }
        }
        let rows = sqlx::query(
            "SELECT c.id, c.workspace_id, c.kind, c.config, c.quiet_hours, c.digest,
                    EXISTS (SELECT 1 FROM p_notifications.email_addresses a
                             WHERE a.channel_id = c.id AND a.confirmed_at IS NOT NULL) AS addresses
               FROM p_notifications.channels c
              WHERE c.workspace_id = ANY($1) AND c.state <> 'disabled'",
        )
        .bind(teams)
        .fetch_all(&mut *tx)
        .await
        .map_err(upstream)?;
        pass.channels = rows.iter().filter_map(stored_of).collect();
        Ok(pass)
    }

    /// The enabled rules of `team`.
    fn rules_of(&self, team: &str) -> &[Rule] {
        self.rules.get(team).map_or(&[], Vec::as_slice)
    }
}

/// One event of a pass, as the router takes it.
enum Step<'a> {
    /// `notify.acknowledged`.
    Acknowledge(&'a Event, WorkspaceId),
    /// A notice to route.
    Route(WorkspaceId, Box<Notice>, Subject),
}

/// One channel as loaded.
struct Channel {
    id: String,
    kind: String,
    config: Value,
    /// The shortest repeat interval of the rules that send to it, when one sets it.
    repeat: Option<Duration>,
    /// Whether a rule sends to it at once (`immediate` or `both`).
    now: bool,
    /// Whether a rule puts its notices in its digest (`digest` or `both`).
    digest: bool,
    /// A team channel's own quiet hours.
    quiet_hours: Option<Value>,
    /// A team channel's digest time (`{cadence, at, timezone}`; hourly when unset).
    digest_at: Option<Value>,
    /// An email channel with a confirmed fixed address, which hears what the channel sends now
    /// whoever else it reaches.
    addresses: bool,
}

/// The channels the rules that take a notice send to, with what those rules say of each.
#[derive(Default)]
struct Wanted {
    ids: BTreeSet<String>,
    /// The shortest repeat interval a rule sets per channel.
    repeats: BTreeMap<String, Duration>,
    /// Per channel: whether a rule sends at once, and whether one puts it in the digest.
    modes: BTreeMap<String, (bool, bool)>,
}

impl Wanted {
    /// Adds `rule`'s channels, only those in `only` when given.
    fn add(&mut self, rule: &Rule, only: Option<&BTreeSet<String>>) {
        for channel in rule
            .channels
            .iter()
            .filter(|c| only.is_none_or(|o| o.contains(*c)))
        {
            self.ids.insert(channel.clone());
            let mode = self.modes.entry(channel.clone()).or_default();
            mode.0 |= rule.delivery != "digest";
            mode.1 |= rule.delivery != "immediate";
            if let Some(every) = rule.repeat {
                self.repeats
                    .entry(channel.clone())
                    .and_modify(|e| *e = (*e).min(every))
                    .or_insert(every);
            }
        }
    }
}

/// A person's quiet hours, time zone and digest time.
struct Personal {
    quiet_hours: Option<Value>,
    timezone: String,
    digest: Value,
}

/// The notice of `event`, when its type is declared and its declaration does not keep it quiet
/// (`EventSpec::quiet_when`, spec 080: a place's first scan tells nobody).
fn notice_of(
    events: &NotifyEvents,
    cx: &RenderCx,
    event: &Event,
    workspace: WorkspaceId,
) -> Option<Notice> {
    let spec = events.get(event.event_type.as_str())?;
    if spec.quiet(&event.data) {
        return None;
    }
    let opener = events.opener_of(event.event_type.as_str());
    let mut notice = Notice::from_event(
        &spec,
        opener.as_ref(),
        EventFacts {
            event_id: &event.id.to_string(),
            event_type: event.event_type.as_str(),
            data: &event.data,
            workspace: &workspace.to_string(),
            occurred_at: event.ts,
        },
        cx,
    );
    // What it stands for besides its own type, within its own category only.
    let (covers, refused) = rules::covered(spec.category, &event.data, |t| {
        events.get(t).map(|s| s.category)
    });
    if !refused.is_empty() {
        tracing::warn!(
            event_type = %event.event_type,
            ?refused,
            "an event covers types outside its own category: they are ignored"
        );
    }
    notice.covers = covers;
    Some(notice)
}

/// What a member must be able to read to receive `notice` (decision 12): each permission with the
/// scope it is checked on. The project the notice is about needs `projects:read` there; a
/// declaration's `read_permission` (spec 080) is needed across the team. A notice with neither
/// reaches every member its channel names.
fn reads(spec: Option<&EventSpec>, notice: &Notice) -> Vec<(&'static str, AccessScope)> {
    let mut reads = Vec::new();
    if let Some(project) = &notice.project {
        reads.push(("projects:read", AccessScope::project(project.clone())));
    }
    if let Some(permission) = spec.and_then(|s| s.read_permission) {
        reads.push((permission, AccessScope::default()));
    }
    reads
}

/// How one of a member's reads is answered.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Read {
    /// The member's role holds the token: yes, without loading anything.
    Held,
    /// The role lacks it and no role binding may grant it (`discovery:read`): no, without loading
    /// anything.
    Denied,
    /// The role lacks it and a role binding may grant it on the scope: the member's bindings
    /// decide.
    Bindings,
}

/// Answers `permission` from a member's role tokens where they settle it: exactly what
/// `account_reaches` would answer before it loads the member's bindings.
fn by_role(catalog: &Catalog, tokens: &BTreeSet<String>, permission: &str) -> Read {
    if tokens.contains(permission) {
        Read::Held
    } else if catalog.level_of(permission).is_none() {
        Read::Denied
    } else {
        Read::Bindings
    }
}

/// One member of the team as a notice's audience.
#[derive(Clone)]
struct Member {
    id: AccountId,
    account: String,
    role: String,
    tokens: BTreeSet<String>,
    /// Whether the member may read the notice's subject, once asked.
    may_read: Option<bool>,
}

/// The team's members and their tokens, loaded once per notice and shared by its channels.
struct Audience {
    members: Vec<Member>,
    reads: Vec<(&'static str, AccessScope)>,
}

impl Router {
    /// The notice of `event`, when its type is declared and it is not quiet.
    fn notice(&self, event: &Event, workspace: WorkspaceId) -> Option<Notice> {
        notice_of(&self.events, &self.cx, event, workspace)
    }

    /// The team's members and what each holds, for every channel of the notice: one membership
    /// query and one permission lookup per member, once per team in a pass (`known`).
    async fn audience(
        &self,
        conn: &mut PgConnection,
        known: &mut BTreeMap<String, Vec<Member>>,
        workspace: WorkspaceId,
        notice: &Notice,
    ) -> Result<Audience, OneError> {
        let team = workspace.to_string();
        if !known.contains_key(&team) {
            let rows: Vec<(String, String)> = sqlx::query_as(
                "SELECT account_id, role FROM one_memberships WHERE workspace_id = $1",
            )
            .bind(&team)
            .fetch_all(&mut *conn)
            .await
            .map_err(upstream)?;
            let mut members = Vec::with_capacity(rows.len());
            for (account, role) in rows {
                let Ok(id) = AccountId::from_str(&account) else {
                    continue;
                };
                let Some(tokens) = self.tenancy.permissions_of(workspace, id).await? else {
                    continue;
                };
                members.push(Member {
                    id,
                    account,
                    role,
                    tokens,
                    may_read: None,
                });
            }
            known.insert(team.clone(), members);
        }
        Ok(Audience {
            members: known.get(&team).cloned().unwrap_or_default(),
            reads: reads(self.events.get(&notice.event_type).as_ref(), notice),
        })
    }

    /// Whether `member` may read what the notice is about (decision 12), asked once per notice.
    async fn may_read(
        &self,
        workspace: WorkspaceId,
        reads: &[(&'static str, AccessScope)],
        member: &mut Member,
    ) -> Result<bool, OneError> {
        if let Some(known) = member.may_read {
            return Ok(known);
        }
        let mut may = true;
        for (permission, scope) in reads {
            let held = match by_role(self.tenancy.catalog(), &member.tokens, permission) {
                Read::Held => true,
                Read::Denied => false,
                Read::Bindings => {
                    self.tenancy
                        .account_reaches(workspace, member.id, permission, scope)
                        .await?
                }
            };
            if !held {
                may = false;
                break;
            }
        }
        member.may_read = Some(may);
        Ok(may)
    }

    /// The members `recipients` names who may read the notice's subject.
    async fn people(
        &self,
        audience: &mut Audience,
        workspace: WorkspaceId,
        recipients: &Recipients,
        notice: &Notice,
    ) -> Result<Vec<AccountId>, OneError> {
        let mut out = Vec::new();
        for member in &mut audience.members {
            let named = recipients.members_with_access
                || recipients.roles.contains(&member.role)
                || recipients
                    .permission
                    .as_ref()
                    .is_some_and(|p| member.tokens.contains(p))
                || (recipients.actor && notice.actor.as_deref() == Some(member.account.as_str()));
            if named && self.may_read(workspace, &audience.reads, member).await? {
                out.push(member.id);
            }
        }
        Ok(out)
    }

    async fn preferences(
        conn: &mut PgConnection,
        accounts: &[AccountId],
    ) -> Result<BTreeMap<String, Preferences>, OneError> {
        let ids: Vec<String> = accounts.iter().map(ToString::to_string).collect();
        let rows = sqlx::query(
            "SELECT account_id, per_event, muted_projects FROM p_notifications.preferences
              WHERE account_id = ANY($1)",
        )
        .bind(&ids)
        .fetch_all(&mut *conn)
        .await
        .map_err(upstream)?;
        Ok(rows
            .iter()
            .filter_map(|r| {
                let account: String = r.try_get("account_id").ok()?;
                let per_event: Value = r.try_get("per_event").ok()?;
                let muted: Vec<String> = r.try_get("muted_projects").ok()?;
                Some((
                    account,
                    Preferences {
                        per_event: serde_json::from_value(per_event).unwrap_or_default(),
                        muted_projects: muted,
                    },
                ))
            })
            .collect())
    }

    /// Writes the notice; `false` when it was already there (decision 17).
    async fn record(
        tx: &mut PgConnection,
        workspace: WorkspaceId,
        notice: &Notice,
    ) -> Result<bool, OneError> {
        let inserted = sqlx::query(
            "INSERT INTO p_notifications.notices
                 (id, workspace_id, event_type, category, severity, subject, body, dedupe_key,
                  group_key, state, occurred_at)
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11)
             ON CONFLICT (id) DO NOTHING",
        )
        .bind(&notice.id)
        .bind(workspace.to_string())
        .bind(&notice.event_type)
        .bind(&notice.category)
        .bind(notice.severity.as_str())
        .bind(subject_of(notice))
        .bind(serde_json::to_value(notice).map_err(OneError::internal)?)
        .bind(&notice.dedupe_key)
        .bind(&notice.group_key)
        .bind(notice.state.as_str())
        .bind(notice.occurred_at)
        .execute(&mut *tx)
        .await
        .map_err(upstream)?;
        Ok(inserted.rows_affected() == 1)
    }

    /// Writes a pass's notices in one statement; the ids of those that were not there yet
    /// (decision 17: re-processing an event writes nothing).
    async fn record_all(
        tx: &mut PgConnection,
        notices: &[(WorkspaceId, &Notice)],
    ) -> Result<BTreeSet<String>, OneError> {
        if notices.is_empty() {
            return Ok(BTreeSet::new());
        }
        let mut rows = NoticeRows::default();
        for (workspace, notice) in notices {
            rows.id.push(notice.id.clone());
            rows.workspace.push(workspace.to_string());
            rows.event_type.push(notice.event_type.clone());
            rows.category.push(notice.category.clone());
            rows.severity.push(notice.severity.as_str().to_owned());
            rows.subject.push(subject_of(notice));
            rows.body
                .push(serde_json::to_value(notice).map_err(OneError::internal)?);
            rows.dedupe_key.push(notice.dedupe_key.clone());
            rows.group_key.push(notice.group_key.clone());
            rows.state.push(notice.state.as_str().to_owned());
            rows.occurred_at.push(notice.occurred_at);
        }
        let fresh: Vec<String> = sqlx::query_scalar(
            "INSERT INTO p_notifications.notices
                 (id, workspace_id, event_type, category, severity, subject, body, dedupe_key,
                  group_key, state, occurred_at)
             SELECT * FROM unnest($1::text[], $2::text[], $3::text[], $4::text[], $5::text[],
                                  $6::jsonb[], $7::jsonb[], $8::text[], $9::text[], $10::text[],
                                  $11::timestamptz[])
             ON CONFLICT (id) DO NOTHING
             RETURNING id",
        )
        .bind(rows.id)
        .bind(rows.workspace)
        .bind(rows.event_type)
        .bind(rows.category)
        .bind(rows.severity)
        .bind(rows.subject)
        .bind(rows.body)
        .bind(rows.dedupe_key)
        .bind(rows.group_key)
        .bind(rows.state)
        .bind(rows.occurred_at)
        .fetch_all(&mut *tx)
        .await
        .map_err(upstream)?;
        Ok(fresh.into_iter().collect())
    }

    /// The channels of every team rule that takes the notice, once each, that are not disabled,
    /// with the shortest repeat interval those rules set: from what the pass read.
    async fn channels(
        tx: &mut PgConnection,
        pass: &Pass,
        workspace: WorkspaceId,
        notice: &Notice,
        subject: &Subject,
    ) -> Result<Vec<Channel>, OneError> {
        let team = workspace.to_string();
        let mut taking = Vec::new();
        let mut floored = Vec::new();
        for rule in pass
            .rules_of(&team)
            .iter()
            .filter(|r| rules::in_scope(&r.scope, notice, subject))
        {
            if rules::matches(&rule.matching, notice, None) {
                taking.push(rule);
            } else if rules::matches_past_floor(&rule.matching, notice) {
                floored.push(rule);
            }
        }
        let announced = Self::announced(tx, &pass.memories, notice, &floored).await?;
        let mut wanted = Wanted::default();
        for rule in taking {
            wanted.add(rule, None);
        }
        for rule in floored {
            wanted.add(rule, Some(&announced));
        }
        Ok(wanted
            .ids
            .iter()
            .filter_map(|id| {
                let stored = pass.channels.get(id).filter(|c| c.workspace == team)?;
                let (now, digest) = wanted.modes.get(id).copied().unwrap_or((true, false));
                Some(Channel {
                    id: id.clone(),
                    kind: stored.kind.clone(),
                    config: stored.config.clone(),
                    repeat: wanted.repeats.get(id).copied(),
                    now,
                    digest,
                    quiet_hours: stored.quiet_hours.clone(),
                    digest_at: stored.digest_at.clone(),
                    addresses: stored.addresses,
                })
            })
            .collect())
    }

    /// The channels of `rules` that were last sent `notice`'s condition open: from the
    /// pass's memories where it holds them (they may not be written yet), else from the table.
    async fn announced(
        tx: &mut PgConnection,
        memories: &Memories,
        notice: &Notice,
        rules: &[&Rule],
    ) -> Result<BTreeSet<String>, OneError> {
        let mut found = BTreeSet::new();
        let mut ask = Vec::new();
        for id in rules.iter().flat_map(|r| r.channels.iter()) {
            match memories.open_on(id, &notice.dedupe_key) {
                Some(true) => {
                    found.insert(id.clone());
                }
                Some(false) => {}
                None => ask.push(id.clone()),
            }
        }
        if ask.is_empty() {
            return Ok(found);
        }
        let more: Vec<String> = sqlx::query_scalar(
            "SELECT channel_id FROM p_notifications.throttle
              WHERE channel_id = ANY($1) AND dedupe_key = $2 AND last_state = 'open'",
        )
        .bind(ask)
        .bind(&notice.dedupe_key)
        .fetch_all(&mut *tx)
        .await
        .map_err(upstream)?;
        found.extend(more);
        Ok(found)
    }

    /// Whether channels of `kind` track conditions themselves (a paging service).
    fn tracks(&self, kind: &str) -> bool {
        self.channels
            .get(kind)
            .is_some_and(|provider| provider.tracks_conditions())
    }

    /// A channel by id, unless it is disabled.
    async fn channel(tx: &mut PgConnection, id: &str) -> Result<Option<Channel>, OneError> {
        let row: Option<(String, String, Value, Option<Value>, bool)> = sqlx::query_as(
            "SELECT c.id, c.kind, c.config, c.quiet_hours,
                    EXISTS (SELECT 1 FROM p_notifications.email_addresses a
                             WHERE a.channel_id = c.id AND a.confirmed_at IS NOT NULL)
               FROM p_notifications.channels c
              WHERE c.id = $1 AND c.state <> 'disabled'",
        )
        .bind(id)
        .fetch_optional(&mut *tx)
        .await
        .map_err(upstream)?;
        Ok(
            row.map(|(id, kind, config, quiet_hours, addresses)| Channel {
                id,
                kind,
                config,
                repeat: None,
                now: true,
                digest: false,
                quiet_hours,
                digest_at: None,
                addresses,
            }),
        )
    }

    /// The quiet hours, time zones and digest times of `accounts` (the defaults for those who
    /// set none: no quiet hours, UTC, daily at 08:00).
    async fn personal(
        conn: &mut PgConnection,
        accounts: &[AccountId],
    ) -> Result<BTreeMap<String, Personal>, OneError> {
        let ids: Vec<String> = accounts.iter().map(ToString::to_string).collect();
        let rows: Vec<(String, Option<Value>, String, Value)> = sqlx::query_as(
            "SELECT account_id, quiet_hours, timezone, digest FROM p_notifications.preferences
              WHERE account_id = ANY($1)",
        )
        .bind(&ids)
        .fetch_all(&mut *conn)
        .await
        .map_err(upstream)?;
        Ok(rows
            .into_iter()
            .map(|(account, quiet_hours, timezone, digest)| {
                (
                    account,
                    Personal {
                        quiet_hours,
                        timezone,
                        digest,
                    },
                )
            })
            .collect())
    }

    /// An email channel's people: those it reaches now, by one delivery; the rest of the notice's
    /// way to each person (their quiet hours' catch-up, their digest) as digest items.
    async fn to_inboxes_by_email(
        tx: &mut PgConnection,
        workspace: WorkspaceId,
        notice: &Notice,
        channel: &Channel,
        reached: &[AccountId],
    ) -> Result<(), OneError> {
        let (now, digest) = modes_of(channel, notice);
        let personal = Self::personal(tx, reached).await?;
        let default_digest = json!({ "cadence": "daily", "at": "08:00" });
        let mut to = Vec::new();
        for account in reached.iter().map(ToString::to_string) {
            let mine = personal.get(&account);
            let zone = mine.map(|p| p.timezone.as_str());
            if now {
                let quiet = mine.and_then(|p| Quiet::of(p.quiet_hours.as_ref(), zone));
                match quiet.and_then(|q| q.holds(notice)) {
                    Some(end) => digest::hold(tx, &channel.id, &account, &notice.id, end).await?,
                    None => to.push(account.clone()),
                }
            }
            if digest {
                let at = mine.map_or(&default_digest, |p| &p.digest);
                if let Some(due) = Cadence::of(Some(at), zone).next_after(notice.occurred_at) {
                    digest::hold(tx, &channel.id, &account, &notice.id, due).await?;
                }
            }
        }
        // The channel's confirmed fixed addresses: what it sends now, with no person's hours or
        // digest.
        let fixed = now && channel.addresses;
        if !to.is_empty() || fixed {
            deliver(
                tx,
                notice,
                &channel.id,
                workspace,
                json!({ "recipients": to, "fixed": fixed }),
                None,
            )
            .await?;
        }
        Ok(())
    }

    /// A team channel that is not a people channel: a delivery now, unless its quiet hours hold
    /// it (then it is `held` until they end); and an item in its digest when a rule says so. A
    /// channel that tracks conditions (`tracks`, a paging service) gets a delivery now whatever
    /// its rules and hours say: its service decides whom to page and when.
    async fn to_team_channel(
        tx: &mut PgConnection,
        pending: &mut Vec<pace::Pending>,
        workspace: WorkspaceId,
        notice: &Notice,
        channel: &Channel,
        tracks: bool,
    ) -> Result<(), OneError> {
        if tracks {
            return deliver(tx, notice, &channel.id, workspace, json!({}), None).await;
        }
        let (now, digest) = modes_of(channel, notice);
        if now {
            match Quiet::of(channel.quiet_hours.as_ref(), None).and_then(|q| q.holds(notice)) {
                Some(end) => {
                    held(tx, notice, &channel.id, workspace).await?;
                    digest::hold(tx, &channel.id, "", &notice.id, end).await?;
                }
                None => {
                    deliver(tx, notice, &channel.id, workspace, json!({}), Some(pending)).await?;
                }
            }
        }
        if digest {
            let setting = channel.digest_at.as_ref();
            let zone = setting
                .and_then(|s| s.get("timezone"))
                .and_then(Value::as_str);
            if let Some(due) = Cadence::of(setting, zone).next_after(notice.occurred_at) {
                held(tx, notice, &channel.id, workspace).await?;
                digest::hold(tx, &channel.id, "", &notice.id, due).await?;
            }
        }
        Ok(())
    }

    /// A people channel (`in_app`, `email`): the members it names who may read the subject and
    /// whose preferences let it through, in their inbox or by one delivery for their email.
    async fn to_people(
        &self,
        tx: &mut PgConnection,
        pending: &mut Vec<pace::Pending>,
        audience: &mut Audience,
        workspace: WorkspaceId,
        notice: &Notice,
        channel: &Channel,
    ) -> Result<(), OneError> {
        let recipients: Recipients = channel
            .config
            .get("recipients")
            .cloned()
            .map(serde_json::from_value)
            .transpose()
            .map_err(|e| OneError::internal(e.to_string()))?
            .unwrap_or_default();
        let people = self
            .people(audience, workspace, &recipients, notice)
            .await?;
        let prefs = Self::preferences(tx, &people).await?;
        let in_app = channel.kind == "in_app";
        let reached: Vec<AccountId> = people
            .into_iter()
            .filter(|a| {
                let p = prefs.get(&a.to_string()).cloned().unwrap_or_default();
                let allowed = rules::allowed(&p, notice);
                if in_app {
                    allowed.in_app
                } else {
                    allowed.email
                }
            })
            .collect();
        // An email channel's confirmed fixed addresses hear it when no member does.
        if reached.is_empty() && (in_app || !channel.addresses) {
            return Ok(());
        }
        if in_app {
            let pushed: Vec<AccountId> = reached
                .iter()
                .filter(|a| {
                    let p = prefs.get(&a.to_string()).cloned().unwrap_or_default();
                    rules::allowed(&p, notice).push
                })
                .copied()
                .collect();
            let drafts: Vec<Draft> = reached
                .into_iter()
                .map(|account| Draft {
                    account,
                    workspace: Some(workspace),
                    kind: notice.event_type.clone(),
                    title: notice.title.clone(),
                    body: (!notice.summary.is_empty()).then(|| notice.summary.clone()),
                    href: notice
                        .links
                        .first()
                        .and_then(|l| l.url.strip_prefix(&self.cx.console_url).map(str::to_owned)),
                })
                .collect();
            write(tx, &notice.id, &drafts).await?;
            Self::to_devices(tx, pending, workspace, notice, channel, &pushed).await?;
        } else {
            Self::to_inboxes_by_email(tx, workspace, notice, channel, &reached).await?;
        }
        Ok(())
    }

    /// The browsers of the people a notice just reached in their inbox (`pushed`: those whose
    /// preferences let it on their devices), when the rule sends it now: each device whose floor
    /// it meets, unless its person's quiet hours hold it (it is not pushed later: the inbox and
    /// the catch-up email have it). One delivery per device.
    async fn to_devices(
        tx: &mut PgConnection,
        pending: &mut Vec<pace::Pending>,
        workspace: WorkspaceId,
        notice: &Notice,
        channel: &Channel,
        pushed: &[AccountId],
    ) -> Result<(), OneError> {
        if pushed.is_empty() || !modes_of(channel, notice).0 {
            return Ok(());
        }
        let ids: Vec<String> = pushed.iter().map(ToString::to_string).collect();
        let devices: Vec<(String, String, Option<String>)> = sqlx::query_as(
            "SELECT id, account_id, config->>'min_severity' FROM p_notifications.channels
              WHERE kind = $1 AND account_id = ANY($2) AND state <> 'disabled'
              ORDER BY id",
        )
        .bind(crate::webpush::KIND)
        .bind(&ids)
        .fetch_all(&mut *tx)
        .await
        .map_err(upstream)?;
        let devices: Vec<_> = devices
            .into_iter()
            .filter(|(_, _, floor)| notice.severity >= crate::webpush::floor_of(floor.as_deref()))
            .collect();
        if devices.is_empty() {
            return Ok(());
        }
        let personal = Self::personal(tx, pushed).await?;
        for (device, account, _) in devices {
            let mine = personal.get(&account);
            let zone = mine.map(|p| p.timezone.as_str());
            let quiet = mine.and_then(|p| Quiet::of(p.quiet_hours.as_ref(), zone));
            if quiet.and_then(|q| q.holds(notice)).is_some() {
                continue;
            }
            deliver(
                tx,
                notice,
                &device,
                workspace,
                json!({}),
                Some(&mut *pending),
            )
            .await?;
        }
        Ok(())
    }

    /// Sends `notice` to one channel: its people's inbox or email, or a delivery. The team's
    /// audience is loaded at the first people channel and shared by the rest; its
    /// members once per team in a pass (`pass.members`). A delivery that may be grouped waits in
    /// `pass.pending` for the pass's end.
    async fn send_to(
        &self,
        tx: &mut PgConnection,
        pass: &mut Pass,
        audience: &mut Option<Audience>,
        workspace: WorkspaceId,
        notice: &Notice,
        channel: &Channel,
    ) -> Result<(), OneError> {
        match channel.kind.as_str() {
            "in_app" | "email" => {
                if audience.is_none() {
                    *audience = Some(
                        self.audience(tx, &mut pass.members, workspace, notice)
                            .await?,
                    );
                }
                match audience.as_mut() {
                    Some(audience) => {
                        self.to_people(tx, &mut pass.pending, audience, workspace, notice, channel)
                            .await
                    }
                    None => Ok(()),
                }
            }
            _ => {
                let tracks = self.tracks(&channel.kind);
                Self::to_team_channel(tx, &mut pass.pending, workspace, notice, channel, tracks)
                    .await
            }
        }
    }

    /// Whether `notice` repeats a condition (it opens or resolves one, or names the fields its
    /// repeats are told apart by). Others (`member.joined`) are not repeats of one another.
    fn repeatable(&self, notice: &Notice) -> bool {
        notice.state != NoticeState::None
            || self
                .events
                .get(&notice.event_type)
                .is_some_and(|spec| !spec.dedupe_by.is_empty())
    }

    /// Routes one notice the pass recorded, within the pass's transaction.
    async fn route(
        &self,
        tx: &mut PgConnection,
        pass: &mut Pass,
        workspace: WorkspaceId,
        notice: &Notice,
        subject: &Subject,
    ) -> Result<(), OneError> {
        let repeatable = self.repeatable(notice);
        let mut audience: Option<Audience> = None;
        for channel in Self::channels(tx, pass, workspace, notice, subject).await? {
            if repeatable {
                let every = channel
                    .repeat
                    .unwrap_or_else(|| noise::default_repeat(&notice.event_type));
                let held = pass
                    .memories
                    .judge(
                        tx,
                        &channel.id,
                        &notice.dedupe_key,
                        &notice.id,
                        notice.state,
                        notice.occurred_at,
                        every,
                    )
                    .await?;
                if let Some(why) = held {
                    if channel.kind != "in_app" {
                        held_back(tx, notice, &channel.id, workspace, why).await?;
                    }
                    continue;
                }
            }
            self.send_to(tx, pass, &mut audience, workspace, notice, &channel)
                .await?;
        }
        Ok(())
    }

    /// Routes a pass's events in order, in one transaction: the teams' defaults, rules and
    /// channels once, the notices in one statement, and the noise memories of what the pass
    /// judges read together (and written together at its end).
    async fn route_pass(&self, events: &[Event]) -> Result<(), OneError> {
        let mut steps = Vec::new();
        for event in events {
            let Some(workspace) = workspace_of(event) else {
                continue;
            };
            if event.event_type.as_str() == ACKNOWLEDGED_EVENT {
                steps.push(Step::Acknowledge(event, workspace));
            } else if let Some(notice) = self.notice(event, workspace) {
                steps.push(Step::Route(
                    workspace,
                    Box::new(notice),
                    Subject::of(&event.data),
                ));
            }
        }
        if steps.is_empty() {
            return Ok(());
        }
        let routed: Vec<(WorkspaceId, &Notice)> = steps
            .iter()
            .filter_map(|step| match step {
                Step::Route(workspace, notice, _) => Some((*workspace, notice.as_ref())),
                Step::Acknowledge(..) => None,
            })
            .collect();
        let teams: Vec<String> = routed
            .iter()
            .map(|(workspace, _)| workspace.to_string())
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect();
        let mut tx = self.pool.begin().await.map_err(upstream)?;
        crate::defaults::ensure_all(&mut tx, &teams).await?;
        let mut pass = Pass::read(&mut tx, &teams).await?;
        let fresh = Self::record_all(&mut tx, &routed).await?;
        // The memories the pass judges by: every channel of a rule that takes a repeatable notice.
        let mut pairs = BTreeSet::new();
        for step in &steps {
            let Step::Route(workspace, notice, subject) = step else {
                continue;
            };
            if !fresh.contains(&notice.id) || !self.repeatable(notice) {
                continue;
            }
            for rule in pass.rules_of(&workspace.to_string()).iter().filter(|r| {
                rules::in_scope(&r.scope, notice, subject)
                    && rules::matches(&r.matching, notice, None)
            }) {
                pairs.extend(
                    rule.channels
                        .iter()
                        .map(|c| (c.clone(), notice.dedupe_key.clone())),
                );
            }
        }
        pass.memories
            .read(&mut tx, pairs.into_iter().collect())
            .await?;
        for step in &steps {
            match step {
                Step::Acknowledge(event, workspace) => {
                    self.acknowledge(&mut tx, &mut pass.memories, event, *workspace)
                        .await?;
                }
                Step::Route(workspace, notice, subject) => {
                    if fresh.contains(&notice.id) {
                        self.route(&mut tx, &mut pass, *workspace, notice, subject)
                            .await?;
                    }
                }
            }
        }
        pass.memories.flush(&mut tx).await?;
        queue(&mut tx, &pass.pending).await?;
        tx.commit().await.map_err(upstream)
    }

    /// `notify.acknowledged`: the dedupe key of the condition it names, on every channel; a
    /// channel that tracks conditions is sent the acknowledgement. The pass's memories are
    /// written first and those of the key forgotten after: the statement changes their rows.
    async fn acknowledge(
        &self,
        tx: &mut PgConnection,
        memories: &mut Memories,
        event: &Event,
        workspace: WorkspaceId,
    ) -> Result<(), OneError> {
        let Some(condition) = event.data.get("event_type").and_then(Value::as_str) else {
            return Ok(());
        };
        let Some(spec) = self.events.get(condition) else {
            return Ok(());
        };
        let notice = Notice::from_event(
            &spec,
            None,
            EventFacts {
                event_id: &event.id.to_string(),
                event_type: condition,
                data: &event.data,
                workspace: &workspace.to_string(),
                occurred_at: event.ts,
            },
            &self.cx,
        );
        memories.flush(tx).await?;
        let acknowledged = noise::acknowledge(tx, &notice.dedupe_key).await?;
        memories.forget(&notice.dedupe_key);
        self.tell_trackers(tx, workspace, &notice, &acknowledged)
            .await
    }

    /// Sends the acknowledgement `ack` (its id is the acknowledging event's) to the channels among
    /// `acknowledged` that track conditions: the condition's last notice to that channel, as a
    /// notice of type `notify.acknowledged` at the acknowledgement's time.
    async fn tell_trackers(
        &self,
        tx: &mut PgConnection,
        workspace: WorkspaceId,
        ack: &Notice,
        acknowledged: &[(String, Option<String>)],
    ) -> Result<(), OneError> {
        for (channel, seen) in acknowledged {
            let Some(seen) = seen else { continue };
            let Some(channel) = Self::channel(tx, channel).await? else {
                continue;
            };
            if !self.tracks(&channel.kind) {
                continue;
            }
            let body: Option<Value> =
                sqlx::query_scalar("SELECT body FROM p_notifications.notices WHERE id = $1")
                    .bind(seen)
                    .fetch_optional(&mut *tx)
                    .await
                    .map_err(upstream)?;
            let Some(body) = body else { continue };
            let mut told: Notice =
                serde_json::from_value(body).map_err(|e| OneError::internal(e.to_string()))?;
            told.id.clone_from(&ack.id);
            ACKNOWLEDGED_EVENT.clone_into(&mut told.event_type);
            told.occurred_at = ack.occurred_at;
            Self::record(tx, workspace, &told).await?;
            deliver(tx, &told, &channel.id, workspace, json!({}), None).await?;
        }
        Ok(())
    }

    /// `notify.settle`: ends `channel`'s silence on a flapping `key` once it is stable, and sends
    /// the state it settled in when that is not the one last sent.
    pub(crate) async fn settle(&self, channel: &str, key: &str) -> Result<(), OneError> {
        let mut tx = self.pool.begin().await.map_err(upstream)?;
        if let Some(id) = noise::settle(&mut tx, channel, key).await? {
            let found: Option<(Value, String)> = sqlx::query_as(
                "SELECT body, workspace_id FROM p_notifications.notices WHERE id = $1",
            )
            .bind(&id)
            .fetch_optional(&mut *tx)
            .await
            .map_err(upstream)?;
            let channel = Self::channel(&mut tx, channel).await?;
            if let (Some((body, workspace)), Some(channel)) = (found, channel) {
                let notice: Notice =
                    serde_json::from_value(body).map_err(|e| OneError::internal(e.to_string()))?;
                let workspace = WorkspaceId::from_str(&workspace)
                    .map_err(|e| OneError::internal(e.to_string()))?;
                let mut pass = Pass::default();
                self.send_to(&mut tx, &mut pass, &mut None, workspace, &notice, &channel)
                    .await?;
                queue(&mut tx, &pass.pending).await?;
            }
        }
        tx.commit().await.map_err(upstream)
    }
}

/// What a notice is about, as `notices.subject` keeps it.
fn subject_of(notice: &Notice) -> Value {
    json!({ "project": notice.project, "environment": notice.environment,
            "resource": notice.resource, "actor": notice.actor })
}

/// The columns of a pass's notices.
#[derive(Default)]
struct NoticeRows {
    id: Vec<String>,
    workspace: Vec<String>,
    event_type: Vec<String>,
    category: Vec<String>,
    severity: Vec<String>,
    subject: Vec<Value>,
    body: Vec<Value>,
    dedupe_key: Vec<String>,
    group_key: Vec<String>,
    state: Vec<String>,
    occurred_at: Vec<time::OffsetDateTime>,
}

/// Whether `notice` goes to `channel` at once and whether into its digest: as its rules say, but
/// a critical notice goes at once and never waits for a digest (decision 24).
fn modes_of(channel: &Channel, notice: &Notice) -> (bool, bool) {
    if notice.severity == Severity::Critical {
        (true, false)
    } else {
        (channel.now, channel.digest)
    }
}

/// A delivery waiting for a digest or for quiet hours to end (`held`; the digest job sends it).
async fn held(
    tx: &mut PgConnection,
    notice: &Notice,
    channel: &str,
    workspace: WorkspaceId,
) -> Result<(), OneError> {
    sqlx::query(
        "INSERT INTO p_notifications.deliveries (id, notice_id, channel_id, workspace_id, status)
         VALUES ($1, $2, $3, $4, 'held') ON CONFLICT (notice_id, channel_id) DO NOTHING",
    )
    .bind(format!(
        "dlv_{}",
        ulid::Ulid::new().to_string().to_lowercase()
    ))
    .bind(&notice.id)
    .bind(channel)
    .bind(workspace.to_string())
    .execute(&mut *tx)
    .await
    .map_err(upstream)?;
    Ok(())
}

/// A notice noise control held for a channel, in the delivery log as `suppressed`.
async fn held_back(
    tx: &mut PgConnection,
    notice: &Notice,
    channel: &str,
    workspace: WorkspaceId,
    why: &str,
) -> Result<(), OneError> {
    sqlx::query(
        "INSERT INTO p_notifications.deliveries
             (id, notice_id, channel_id, workspace_id, status, suppressed_reason)
         VALUES ($1, $2, $3, $4, 'suppressed', $5) ON CONFLICT (notice_id, channel_id) DO NOTHING",
    )
    .bind(format!(
        "dlv_{}",
        ulid::Ulid::new().to_string().to_lowercase()
    ))
    .bind(&notice.id)
    .bind(channel)
    .bind(workspace.to_string())
    .bind(why)
    .execute(&mut *tx)
    .await
    .map_err(upstream)?;
    Ok(())
}

/// A delivery of `notice` to a channel, and its job; nothing when one exists (decision 17), unless
/// it was held while its key flapped (`notify.settle` sends it then). With `pending` (a team
/// channel's or a device's delivery: one that may be grouped), it waits there for the pass's end
/// instead, which decides its grouping with the pass's others and queues a job for those that go
/// alone ([`queue`]). Without (an email delivery, or one to a channel that tracks
/// conditions), its job is queued now: it is never grouped.
async fn deliver(
    tx: &mut PgConnection,
    notice: &Notice,
    channel: &str,
    workspace: WorkspaceId,
    extra: Value,
    pending: Option<&mut Vec<pace::Pending>>,
) -> Result<(), OneError> {
    let id: Option<String> = sqlx::query_scalar(
        "INSERT INTO p_notifications.deliveries (id, notice_id, channel_id, workspace_id, addressed)
         VALUES ($1, $2, $3, $4, $6)
         ON CONFLICT (notice_id, channel_id) DO UPDATE
            SET status = 'pending', suppressed_reason = NULL, next_attempt_at = now(),
                addressed = EXCLUDED.addressed
          WHERE p_notifications.deliveries.status = 'suppressed'
            AND p_notifications.deliveries.suppressed_reason = $5
         RETURNING id",
    )
    .bind(format!(
        "dlv_{}",
        ulid::Ulid::new().to_string().to_lowercase()
    ))
    .bind(&notice.id)
    .bind(channel)
    .bind(workspace.to_string())
    .bind(noise::FLAPPING)
    // Whom it addresses, kept with it for a replay.
    .bind(&extra)
    .fetch_optional(&mut *tx)
    .await
    .map_err(upstream)?;
    let Some(id) = id else {
        return Ok(());
    };
    if let Some(pending) = pending {
        pending.push(pace::Pending {
            delivery: id,
            channel: channel.to_owned(),
            group_key: notice.group_key.clone(),
        });
        return Ok(());
    }
    let mut payload = json!({ "delivery": id });
    if let (Some(map), Value::Object(more)) = (payload.as_object_mut(), extra) {
        map.extend(more);
    }
    go_now(tx, payload).await
}

/// Decides the grouping of the deliveries a pass made that may be grouped, together
/// ([`pace::decide`]), and queues a job for each that goes alone. A grouped one gets no job: its
/// window's or burst's message sends it. Its deliver job asks again, so one that a
/// later-routed, earlier sibling joins is grouped then.
async fn queue(tx: &mut PgConnection, pending: &[pace::Pending]) -> Result<(), OneError> {
    for delivery in pace::decide(tx, pending).await? {
        go_now(tx, json!({ "delivery": delivery })).await?;
    }
    Ok(())
}

/// Queues a delivery's job, due now, not "at once": a job without a time is claimed before every
/// timed one, so a backlog of deliveries would keep the due group and digest jobs waiting.
async fn go_now(tx: &mut PgConnection, payload: Value) -> Result<(), OneError> {
    ever_one_db::enqueue_job(
        tx,
        &JobSpec::at(DELIVER_JOB, payload, time::OffsetDateTime::now_utc()),
    )
    .await
    .map_err(OneError::from)?;
    Ok(())
}

/// `notify.settle` (decision 23): a flapping key's settled state.
pub(crate) struct Settle(pub(crate) Router);

#[async_trait]
impl JobHandler for Settle {
    fn kind(&self) -> &'static str {
        noise::SETTLE_JOB
    }

    async fn run(&self, payload: Value) -> JobOutcome {
        let (Some(channel), Some(key)) = (
            payload.get("channel").and_then(Value::as_str),
            payload.get("key").and_then(Value::as_str),
        ) else {
            return JobOutcome::Done;
        };
        match self.0.settle(channel, key).await {
            Ok(()) => JobOutcome::Done,
            Err(e) => JobOutcome::Retry(e.to_string()),
        }
    }
}

#[async_trait]
impl EventConsumer for Router {
    fn name(&self) -> &'static str {
        ROUTER
    }

    fn wants(&self, event_type: &str) -> bool {
        event_type == ACKNOWLEDGED_EVENT || self.events.contains(event_type)
    }

    /// The catalogue's event types and the acknowledgement: during a rolling upgrade, a router of
    /// an older build stops before a type only this one declares, and this one routes it (spec 056
    /// decision 28a).
    fn declares(&self) -> Option<Vec<String>> {
        let mut types: Vec<String> = self
            .events
            .all()
            .iter()
            .map(|s| s.event_type.to_owned())
            .collect();
        types.push(ACKNOWLEDGED_EVENT.to_owned());
        Some(types)
    }

    async fn handle(&self, event: &Event) -> Result<(), OneError> {
        self.route_pass(std::slice::from_ref(event)).await
    }

    /// The pass in one transaction. When it fails, nothing of it was written: its events go
    /// one at a time, so the one that fails is retried (or dead-lettered) alone.
    async fn handle_batch(&self, events: &[Event]) -> Result<(), BatchFailure> {
        let Err(error) = self.route_pass(events).await else {
            return Ok(());
        };
        if events.len() > 1 {
            tracing::warn!(%error, events = events.len(), "a router pass failed: routing its events one at a time");
        }
        for (index, event) in events.iter().enumerate() {
            self.handle(event)
                .await
                .map_err(|error| BatchFailure { index, error })?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, reason = "a test")]

    use ever_one_core::{AccessScope, Event, WorkspaceId};
    use ever_one_notify_api::{EventSpec, NotifyEvents, RenderCx, Severity};
    use serde_json::{Value, json};
    use time::OffsetDateTime;

    use ever_one_tenancy::roles::{Catalog, HostingRights};

    use super::{Read, by_role, notice_of, reads};

    /// A declaration with neither of spec 080's fields.
    const PLAIN: EventSpec = EventSpec {
        event_type: "member.joined",
        category: "team",
        default_severity: Severity::Info,
        production_severity: None,
        severity_field: None,
        title: "Someone joined the team as {role}",
        summary: "",
        link: None,
        fields: &[("role", "Role")],
        default_on: true,
        resolved_by: None,
        dedupe_by: &[],
        quiet_when: None,
        read_permission: None,
    };

    /// A declaration with both.
    const FOUND: EventSpec = EventSpec {
        event_type: "item.found",
        category: "items",
        default_severity: Severity::Info,
        production_severity: None,
        severity_field: None,
        title: "Found {name}",
        summary: "",
        link: None,
        fields: &[("name", "Name")],
        default_on: false,
        resolved_by: None,
        dedupe_by: &[],
        quiet_when: Some("first_scan"),
        read_permission: Some("items:read"),
    };

    /// A declaration whose events stand for others of its category.
    const SUMMARY: EventSpec = EventSpec {
        event_type: "item.summary",
        category: "items",
        title: "Many items changed",
        fields: &[],
        quiet_when: None,
        read_permission: None,
        ..FOUND
    };

    fn events() -> NotifyEvents {
        let events = NotifyEvents::new();
        events.register(PLAIN).unwrap();
        events.register(FOUND).unwrap();
        events.register(SUMMARY).unwrap();
        events
    }

    /// A notice covers the types its event lists that the catalogue declares in its own category,
    /// and no other.
    #[test]
    fn a_notice_covers_only_types_of_its_own_category() {
        let (events, ws) = (events(), WorkspaceId::new());
        let data = json!({ "covers": ["item.found", "member.joined", "item.nope"] });
        let notice = notice_of(&events, &cx(), &event("item.summary", data), ws).unwrap();
        assert_eq!(notice.covers, vec!["item.found"]);
        let plain = notice_of(
            &events,
            &cx(),
            &event("item.found", json!({ "name": "web" })),
            ws,
        )
        .unwrap();
        assert!(plain.covers.is_empty(), "an event that covers nothing");
    }

    fn cx() -> RenderCx {
        RenderCx {
            instance_name: "Ever One".into(),
            console_url: "https://app.example.test".into(),
        }
    }

    fn event(event_type: &str, data: Value) -> Event {
        Event::new(
            ulid::Ulid::new(),
            1,
            "items:1",
            event_type,
            OffsetDateTime::UNIX_EPOCH,
            data,
        )
    }

    /// Spec 080, `quiet_when`: an event whose declared field is `true` writes no notice; the
    /// same type with it `false` or missing does. The control: a declaration without the field
    /// notifies the very same data, as every event did before.
    #[test]
    fn a_quiet_event_writes_no_notice_and_every_other_notifies_as_before() {
        let (events, ws) = (events(), WorkspaceId::new());
        let notice =
            |event_type: &str, data: Value| notice_of(&events, &cx(), &event(event_type, data), ws);
        assert!(
            notice("item.found", json!({ "name": "web", "first_scan": true })).is_none(),
            "a first look tells nobody"
        );
        let later = notice("item.found", json!({ "name": "web", "first_scan": false })).unwrap();
        assert_eq!(later.title, "Found web");
        assert!(notice("item.found", json!({ "name": "web" })).is_some());
        let plain = notice(
            "member.joined",
            json!({ "role": "viewer", "first_scan": true }),
        );
        assert_eq!(
            plain.map(|n| n.title),
            Some("Someone joined the team as viewer".to_owned()),
            "without `quiet_when` the same data notifies"
        );
        assert!(
            notice("item.unknown", json!({})).is_none(),
            "an undeclared type, as before"
        );
    }

    /// Spec 080, `read_permission`, and decision 12: a declared permission is one more read a
    /// member needs, on the same path as a project's `projects:read`. The control: a notice
    /// declared without it and about no project needs no read, so it reaches every member its
    /// channel names, as today; a project's notice still needs `projects:read` there.
    #[test]
    fn a_declared_read_permission_is_checked_like_a_projects_read() {
        let (events, ws) = (events(), WorkspaceId::new());
        let needs = |event_type: &str, data: Value| {
            let notice = notice_of(&events, &cx(), &event(event_type, data), ws).unwrap();
            reads(events.get(event_type).as_ref(), &notice)
        };
        assert_eq!(
            needs("item.found", json!({ "name": "web" })),
            vec![("items:read", AccessScope::default())]
        );
        assert_eq!(
            needs("member.joined", json!({ "role": "viewer" })),
            Vec::<(&str, ever_one_core::AccessScope)>::new()
        );
        assert_eq!(
            needs(
                "member.joined",
                json!({ "role": "viewer", "project_id": "prj_1" })
            ),
            vec![("projects:read", AccessScope::project("prj_1"))]
        );
        assert_eq!(
            needs(
                "item.found",
                json!({ "name": "web", "project_id": "prj_1" })
            ),
            vec![
                ("projects:read", AccessScope::project("prj_1")),
                ("items:read", AccessScope::default())
            ]
        );
    }

    /// A read the member's role settles is answered without loading a binding. A
    /// viewer holds `discovery:read` (and `projects:read`) through `*:read`. A guest lacks
    /// `discovery:read` and no role binding may grant it, so the answer is no without a load. Only
    /// a token a binding may grant and the role lacks (`projects:read` for a guest) goes to the
    /// member's bindings.
    #[test]
    fn the_role_settles_a_read_before_any_binding_is_loaded() {
        let catalog =
            Catalog::new(["discovery:read", "projects:read"]).with_hosting([HostingRights {
                tokens: &["projects:read"],
                sensitive_reads: &[],
                extra_verbs: &[],
            }]);
        let (viewer, guest) = (catalog.grants_of("viewer"), catalog.grants_of("guest"));
        assert_eq!(by_role(&catalog, &viewer, "discovery:read"), Read::Held);
        assert_eq!(by_role(&catalog, &viewer, "projects:read"), Read::Held);
        assert_eq!(by_role(&catalog, &guest, "discovery:read"), Read::Denied);
        assert_eq!(by_role(&catalog, &guest, "projects:read"), Read::Bindings);
    }
}
