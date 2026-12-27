//! A team's channels and rules as people and programs manage them (spec 038 / H17): the
//! functions behind the `notifications.channels.*` and `notifications.rules.*` actions and the
//! `/v1/notifications/channels` and `/rules` routes, so every surface writes the same audit row
//! and `notifications-admin:<workspace>` event. A credential is split from a channel's input by its
//! kind and sealed (decision 5), and read back masked; a fixed email address hears nothing until
//! it is confirmed by the link it is sent.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::time::Instant;

use ever_one_core::{AccountId, OneError, PendingEvent, Principal, Sealing as _, WorkspaceId};
use ever_one_crypto::Sealer;
use ever_one_db::OutboxWriter;
use ever_one_mail_api::{MailTransports, Message, TransportOverride};
use ever_one_notify_api::{NotifyChannels, RenderCx, ResolvedConfig};
use serde::Deserialize;
use serde_json::{Map, Value, json};

use crate::deliver::{email_of, secret_aad};
use crate::{PgConnection, PgPool, digest, rules, secrets, upstream, via};

/// Managing a team's channels, rules and delivery log (spec §3.7 item 27: admins and owners).
pub(crate) const MANAGE: &str = "notifications:manage";

/// At most this many fixed addresses on one email channel.
const ADDRESSES_MAX: usize = 20;

/// The kinds a person or a team does not create here: a browser subscribes itself.
const NOT_CREATED: [&str; 1] = [crate::webpush::KIND];

/// What managing needs, set at init.
#[derive(Clone)]
pub(crate) struct Manage {
    pub(crate) pool: PgPool,
    pub(crate) channels: NotifyChannels,
    pub(crate) mail: Option<MailTransports>,
    pub(crate) sealer: Arc<Sealer>,
    pub(crate) cx: RenderCx,
    /// What each member holds, for the recipient preview.
    pub(crate) tenancy: ever_one_tenancy::TenancyAuthorizer,
}

/// A new channel.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ChannelInput {
    kind: String,
    name: String,
    #[serde(default)]
    config: Map<String, Value>,
    /// The kind's secret fields, kept apart from `config` (where they may also be given).
    #[serde(default)]
    secrets: Map<String, Value>,
    #[serde(default)]
    quiet_hours: Option<Value>,
    #[serde(default)]
    digest: Option<Value>,
    /// An email channel's fixed addresses, each sent a confirmation link.
    #[serde(default)]
    addresses: Vec<String>,
}

/// Present, possibly `null` (to clear), or absent (unchanged).
fn present<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Option<Value>, D::Error> {
    Value::deserialize(d).map(Some)
}

/// A change to a channel: what is given replaces what was. A secret left out of `config`, or
/// given back masked (`…1234`), stays as it was.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ChannelPatch {
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    config: Option<Map<String, Value>>,
    #[serde(default)]
    secrets: Option<Map<String, Value>>,
    #[serde(default, deserialize_with = "present")]
    quiet_hours: Option<Value>,
    #[serde(default, deserialize_with = "present")]
    digest: Option<Value>,
    #[serde(default)]
    addresses: Option<Vec<String>>,
}

/// A new rule.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct RuleInput {
    name: String,
    #[serde(default)]
    scope: Map<String, Value>,
    #[serde(default, rename = "match")]
    matching: Map<String, Value>,
    channel_ids: Vec<String>,
    #[serde(default)]
    delivery: Option<String>,
    #[serde(default)]
    repeat_interval_s: Option<i32>,
    #[serde(default)]
    enabled: Option<bool>,
}

/// A change to a rule: what is given replaces what was.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct RulePatch {
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    scope: Option<Map<String, Value>>,
    #[serde(default, rename = "match")]
    matching: Option<Map<String, Value>>,
    #[serde(default)]
    channel_ids: Option<Vec<String>>,
    #[serde(default)]
    delivery: Option<String>,
    #[serde(default, deserialize_with = "present")]
    repeat_interval_s: Option<Value>,
    #[serde(default)]
    enabled: Option<bool>,
}

fn invalid(why: impl Into<String>) -> OneError {
    OneError::invalid(why.into())
}

/// Reads a JSON input as `T`, refusing unknown fields by name.
pub(crate) fn input<T: serde::de::DeserializeOwned>(value: Value) -> Result<T, OneError> {
    serde_json::from_value(value).map_err(|e| invalid(e.to_string()))
}

fn name_of(raw: &str) -> Result<String, OneError> {
    let name = raw.trim();
    if name.is_empty() || name.chars().count() > 100 {
        return Err(invalid("a name is 1 to 100 characters"));
    }
    Ok(name.to_owned())
}

/// A fixed address's shape: one `@`, no spaces, at most 254 characters, lowercased.
fn address_of(raw: &str) -> Result<String, OneError> {
    let address = raw.trim().to_ascii_lowercase();
    let shaped = address.len() <= 254
        && !address.contains(char::is_whitespace)
        && address
            .split_once('@')
            .is_some_and(|(local, domain)| !local.is_empty() && domain.contains('.'));
    if shaped {
        Ok(address)
    } else {
        Err(invalid(format!("`{raw}` is not an email address")))
    }
}

/// Fixed addresses as given: each checked, lowercased, once.
fn addresses_of(list: &[String]) -> Result<Vec<String>, OneError> {
    Ok(list
        .iter()
        .map(|a| address_of(a))
        .collect::<Result<BTreeSet<_>, _>>()?
        .into_iter()
        .collect())
}

/// The secret fields of `kind`, as its credentials sit in `config`: a provider's top-level
/// fields, an email channel's in its `via`.
fn split(
    provider: Option<&dyn ever_one_notify_api::NotifyChannel>,
    config: &mut Map<String, Value>,
) -> Result<BTreeMap<String, String>, OneError> {
    let (fields, holder): (&[&str], Option<&mut Map<String, Value>>) = match provider {
        Some(p) => (p.secret_fields(), Some(config)),
        None => (
            &via::SECRET_FIELDS,
            config.get_mut("via").and_then(Value::as_object_mut),
        ),
    };
    let mut secrets = BTreeMap::new();
    let Some(holder) = holder else {
        return Ok(secrets);
    };
    for field in fields {
        match holder.remove(*field) {
            None => {}
            Some(Value::String(text)) => {
                secrets.insert((*field).to_owned(), text);
            }
            Some(_) => return Err(invalid(format!("`{field}` is a string"))),
        }
    }
    Ok(secrets)
}

/// Puts `secrets`, masked, back where [`split`] took them from: what a read shows.
fn masked_into(kind: &str, config: &mut Value, secrets: &BTreeMap<String, String>) {
    let holder = if kind == "email" {
        config.get_mut("via").and_then(Value::as_object_mut)
    } else {
        config.as_object_mut()
    };
    if let Some(holder) = holder {
        for (field, value) in secrets {
            holder.insert(field.clone(), Value::String(secrets::mask(value)));
        }
    }
}

/// Puts `secrets` where `kind` keeps its secret fields in a configuration (an email channel's in
/// its `via`), for [`split`] to take out again: an action keeps them apart from `config`, so
/// they are `writeOnly` there.
fn with_secrets(
    kind: &str,
    mut config: Map<String, Value>,
    secrets: Map<String, Value>,
) -> Result<Map<String, Value>, OneError> {
    if secrets.is_empty() {
        return Ok(config);
    }
    let holder = if kind == "email" {
        config
            .get_mut("via")
            .and_then(Value::as_object_mut)
            .ok_or_else(|| invalid("an email channel's secrets belong to its `via`"))?
    } else {
        &mut config
    };
    holder.extend(secrets);
    Ok(config)
}

/// A channel's configuration without its credentials.
type Config = Map<String, Value>;

/// A channel's credentials, by field.
type Credentials = BTreeMap<String, String>;

/// A channel's new configuration and credentials: a secret left out, or given back as a read
/// showed it (`…1234`), stays as it was; an email channel that stops naming a server drops its
/// credential.
fn changed_config(
    kind: &str,
    provider: Option<&dyn ever_one_notify_api::NotifyChannel>,
    mut config: Map<String, Value>,
    old: &BTreeMap<String, String>,
) -> Result<(Config, Credentials), OneError> {
    let given = split(provider, &mut config)?;
    let fields: &[&str] = provider.map_or(&via::SECRET_FIELDS[..], |p| p.secret_fields());
    let mut secrets = BTreeMap::new();
    for field in fields {
        let value = match given.get(*field) {
            Some(v) if !v.starts_with('…') => Some(v),
            _ => old.get(*field),
        };
        if let Some(v) = value {
            secrets.insert((*field).to_owned(), v.clone());
        }
    }
    if kind == "email" && !config.contains_key("via") {
        secrets.clear();
    }
    Ok((config, secrets))
}

/// A token for a confirmation link, and the hash it is kept as.
fn confirmation_token() -> Result<(String, String), OneError> {
    let token = ever_one_crypto::random_key()
        .map_err(|e| OneError::internal(e.to_string()))?
        .replace('+', "-")
        .replace('/', "_")
        .trim_end_matches('=')
        .to_owned();
    let hash = ever_one_crypto::sigv4::sha256_hex(token.as_bytes());
    Ok((token, hash))
}

impl Manage {
    /// The audit row and the `notifications-admin:<workspace>` event of a change.
    async fn changed(
        tx: &mut PgConnection,
        principal: &Principal,
        workspace: WorkspaceId,
        action: &str,
        target: &str,
        data: Value,
    ) -> Result<(), OneError> {
        ever_one_audit::record(
            &mut *tx,
            &ever_one_audit::Entry::new(principal, action)
                .in_workspace(workspace)
                .target(target.to_owned())
                .data(data),
        )
        .await
        .map_err(OneError::from)?;
        OutboxWriter::append(
            &mut *tx,
            &PendingEvent::new(
                format!("notifications-admin:{workspace}"),
                "notifications.changed",
                json!({ "id": target.split_once(':').map_or(target, |(_, id)| id) }),
            ),
        )
        .await
        .map(|_| ())
        .map_err(OneError::from)
    }

    /// Checks a channel's kind, configuration, credentials and settings as they will be stored.
    fn check_channel(
        &self,
        kind: &str,
        config: &Map<String, Value>,
        secrets: &BTreeMap<String, String>,
        (quiet_hours, digest_at): (Option<&Value>, Option<&Value>),
        addresses: &[String],
    ) -> Result<(), OneError> {
        match kind {
            "in_app" | "email" => {
                let recipients = config.get("recipients").cloned().unwrap_or(json!({}));
                serde_json::from_value::<rules::Recipients>(recipients)
                    .map_err(|e| invalid(format!("`recipients`: {e}")))?;
                let known = if kind == "email" {
                    &["recipients", "via"][..]
                } else {
                    &["recipients"][..]
                };
                if let Some(other) = config.keys().find(|k| !known.contains(&k.as_str())) {
                    return Err(invalid(format!("`{other}` is not a field of `{kind}`")));
                }
            }
            _ => {}
        }
        if kind != "email" && !addresses.is_empty() {
            return Err(invalid("only an email channel has fixed addresses"));
        }
        if addresses.len() > ADDRESSES_MAX {
            return Err(invalid(format!("at most {ADDRESSES_MAX} fixed addresses")));
        }
        if let Some(via) = config.get("via") {
            let transport = via
                .get("transport")
                .and_then(Value::as_str)
                .ok_or_else(|| invalid("`via.transport` is `smtp` or `resend`"))?;
            let factory = self
                .mail
                .as_ref()
                .and_then(|m| m.factory(transport))
                .ok_or_else(|| {
                    invalid(format!(
                        "this installation has no `{transport}` transport for a team's own server"
                    ))
                })?;
            let mut full = via.as_object().cloned().unwrap_or_default();
            full.remove("transport");
            for (k, v) in secrets {
                full.insert(k.clone(), Value::String(v.clone()));
            }
            factory
                .check(&Value::Object(full))
                .map_err(|e| invalid(format!("`via`: {e}")))?;
        }
        if let Some(provider) = self.channels.get(kind) {
            provider
                .validate(&ResolvedConfig {
                    config: Value::Object(config.clone()),
                    secrets: secrets.clone(),
                })
                .map_err(invalid)?;
        }
        if let Some(q) = quiet_hours.filter(|v| !v.is_null()) {
            digest::check_quiet(q).map_err(invalid)?;
        }
        if let Some(d) = digest_at.filter(|v| !v.is_null()) {
            digest::check_digest(d).map_err(invalid)?;
        }
        Ok(())
    }

    fn known_kind(&self, kind: &str) -> Result<(), OneError> {
        let known = matches!(kind, "in_app" | "email")
            || (self.channels.get(kind).is_some() && !NOT_CREATED.contains(&kind));
        if known {
            Ok(())
        } else {
            let mut kinds: Vec<&str> = self
                .channels
                .kinds()
                .into_iter()
                .filter(|k| !NOT_CREATED.contains(k))
                .collect();
            kinds.extend(["email", "in_app"]);
            kinds.sort_unstable();
            Err(invalid(format!(
                "`{kind}` is not a channel kind here: {}",
                kinds.join(", ")
            )))
        }
    }

    /// Queues a confirmation link for each of `addresses` (installation mail, not the team's own
    /// server: the link is the installation's) and stores its hash.
    async fn invite(
        &self,
        tx: &mut PgConnection,
        channel: &str,
        name: &str,
        addresses: &[String],
    ) -> Result<(), OneError> {
        for address in addresses {
            let (token, hash) = confirmation_token()?;
            sqlx::query(
                "INSERT INTO p_notifications.email_addresses (channel_id, address, token_hash)
                 VALUES ($1, $2, $3)",
            )
            .bind(channel)
            .bind(address)
            .bind(&hash)
            .execute(&mut *tx)
            .await
            .map_err(upstream)?;
            let link = format!(
                "{}/v1/notifications/email/confirm?token={token}",
                self.cx.console_url
            );
            let instance = &self.cx.instance_name;
            let message = Message {
                to: address.clone(),
                subject: format!("Confirm notifications from {instance}"),
                html: format!(
                    "<p>A team on {} asked to send its notifications \"{}\" to this address.</p>\
                     <p><a href=\"{}\">Confirm</a> within 7 days to receive them. If you did not \
                     expect this, ignore this email: nothing is sent unless you confirm.</p>",
                    ever_one_notify_api::render::escape_html(instance),
                    ever_one_notify_api::render::escape_html(name),
                    ever_one_notify_api::render::escape_html(&link),
                ),
                text: format!(
                    "A team on {instance} asked to send its notifications \"{name}\" to this \
                     address.\n\nConfirm within 7 days to receive them: {link}\n\nIf you did not \
                     expect this, ignore this email: nothing is sent unless you confirm.\n"
                ),
                tag: Some("notice.confirm-address".into()),
                ..Message::default()
            };
            let job = message.sealed_job(self.sealer.as_ref())?;
            ever_one_db::enqueue_job(&mut *tx, &job)
                .await
                .map_err(OneError::from)?;
        }
        Ok(())
    }

    /// A channel's configuration and credentials after a change: what was, unless the change gives
    /// a configuration or secrets ([`with_secrets`], [`changed_config`]).
    fn patched(
        &self,
        kind: &str,
        (old_config, old_secrets): (Value, &Credentials),
        config: Option<Config>,
        given: Option<Config>,
    ) -> Result<(Config, Credentials), OneError> {
        let old_config = old_config.as_object().cloned().unwrap_or_default();
        if config.is_none() && given.is_none() {
            return Ok((old_config, old_secrets.clone()));
        }
        let provider = self.channels.get(kind);
        let config = with_secrets(
            kind,
            config.unwrap_or(old_config),
            given.unwrap_or_default(),
        )?;
        changed_config(kind, provider.as_deref(), config, old_secrets)
    }

    /// Forgets the addresses taken off a channel and invites those added to it: how many of each.
    async fn sync_addresses(
        &self,
        tx: &mut PgConnection,
        (id, name): (&str, &str),
        current: &[String],
        wanted: &[String],
    ) -> Result<(usize, usize), OneError> {
        let removed: Vec<&String> = current.iter().filter(|a| !wanted.contains(a)).collect();
        sqlx::query(
            "DELETE FROM p_notifications.email_addresses WHERE channel_id = $1 AND address = ANY($2)",
        )
        .bind(id)
        .bind(&removed)
        .execute(&mut *tx)
        .await
        .map_err(upstream)?;
        let added: Vec<String> = wanted
            .iter()
            .filter(|a| !current.contains(a))
            .cloned()
            .collect();
        self.invite(tx, id, name, &added).await?;
        Ok((added.len(), removed.len()))
    }

    /// The kinds a team may add, each with its configuration's schema and its secret fields (the
    /// console's channel form): the providers on this installation but a browser, and the
    /// people channels.
    pub(crate) fn kinds(&self) -> Vec<Value> {
        let people = json!({
            "type": "object",
            "properties": {
                "recipients": {
                    "type": "object",
                    "description": "Who hears it: roles, a permission, the actor, or every member who may see the subject.",
                },
            },
        });
        let mut email = people.clone();
        email["properties"]["via"] = json!({
            "type": "object",
            "description": "The team's own server or account: {transport: smtp|resend, from}.",
        });
        let mut out: Vec<Value> = self
            .channels
            .kinds()
            .into_iter()
            .filter(|k| !NOT_CREATED.contains(k))
            .filter_map(|k| {
                self.channels.get(k).map(|p| {
                    json!({ "kind": k, "secret_fields": p.secret_fields(),
                            "config_schema": p.config_schema() })
                })
            })
            .collect();
        out.push(
            json!({ "kind": "email", "secret_fields": via::SECRET_FIELDS,
                         "config_schema": email }),
        );
        out.push(json!({ "kind": "in_app", "secret_fields": [], "config_schema": people }));
        out.sort_by(|a, b| a["kind"].as_str().cmp(&b["kind"].as_str()));
        out
    }

    /// A team's channels, credentials masked, with their fixed addresses.
    pub(crate) async fn channels(&self, workspace: WorkspaceId) -> Result<Vec<Value>, OneError> {
        self.views(workspace, None).await
    }

    async fn views(
        &self,
        workspace: WorkspaceId,
        only: Option<&str>,
    ) -> Result<Vec<Value>, OneError> {
        type Row = (
            String,
            String,
            String,
            Value,
            Option<String>,
            Option<Value>,
            Option<Value>,
            String,
            Option<String>,
            Option<String>,
            String,
        );
        let rows: Vec<Row> = sqlx::query_as(
            "SELECT id, kind, name, config, secret_sealed, quiet_hours, digest, state,
                    failing_since::text, disabled_reason, updated_at::text
               FROM p_notifications.channels
              WHERE workspace_id = $1 AND ($2::text IS NULL OR id = $2)
              ORDER BY created_at, id",
        )
        .bind(workspace.to_string())
        .bind(only)
        .fetch_all(&self.pool)
        .await
        .map_err(upstream)?;
        let ids: Vec<&str> = rows.iter().map(|r| r.0.as_str()).collect();
        let addresses: Vec<(String, String, bool)> = sqlx::query_as(
            "SELECT channel_id, address, confirmed_at IS NOT NULL
               FROM p_notifications.email_addresses WHERE channel_id = ANY($1)
              ORDER BY address",
        )
        .bind(&ids)
        .fetch_all(&self.pool)
        .await
        .map_err(upstream)?;
        let mut out = Vec::with_capacity(rows.len());
        for (id, kind, name, mut config, sealed, quiet, digest_at, state, failing, why, at) in rows
        {
            if let Some(sealed) = sealed {
                let plain = self.sealer.open_text(&sealed, &secret_aad(&id))?;
                let secrets: BTreeMap<String, String> =
                    serde_json::from_str(&plain).map_err(|e| OneError::internal(e.to_string()))?;
                masked_into(&kind, &mut config, &secrets);
            }
            let own: Vec<Value> = addresses
                .iter()
                .filter(|(c, _, _)| *c == id)
                .map(|(_, a, confirmed)| json!({ "address": a, "confirmed": confirmed }))
                .collect();
            out.push(json!({
                "id": id, "kind": kind, "name": name, "config": config,
                "quiet_hours": quiet, "digest": digest_at, "state": state,
                "failing_since": failing, "disabled_reason": why, "updated_at": at,
                "addresses": own,
            }));
        }
        Ok(out)
    }

    /// One of a team's channels, as [`Manage::channels`] shows it.
    pub(crate) async fn channel(
        &self,
        workspace: WorkspaceId,
        id: &str,
    ) -> Result<Value, OneError> {
        self.views(workspace, Some(id))
            .await?
            .into_iter()
            .next()
            .ok_or_else(|| OneError::not_found("channel"))
    }

    /// Creates a team channel.
    pub(crate) async fn create_channel(
        &self,
        principal: &Principal,
        workspace: WorkspaceId,
        input: ChannelInput,
    ) -> Result<Value, OneError> {
        let name = name_of(&input.name)?;
        self.known_kind(&input.kind)?;
        let provider = self.channels.get(&input.kind);
        let mut config = with_secrets(&input.kind, input.config, input.secrets)?;
        let secrets = split(provider.as_deref(), &mut config)?;
        let addresses = addresses_of(&input.addresses)?;
        self.check_channel(
            &input.kind,
            &config,
            &secrets,
            (input.quiet_hours.as_ref(), input.digest.as_ref()),
            &addresses,
        )?;
        let id = format!("nch_{}", ulid::Ulid::new().to_string().to_lowercase());
        let mut tx = self.pool.begin().await.map_err(upstream)?;
        sqlx::query(
            "INSERT INTO p_notifications.channels
                 (id, workspace_id, kind, name, config, quiet_hours, digest, created_by)
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8)",
        )
        .bind(&id)
        .bind(workspace.to_string())
        .bind(&input.kind)
        .bind(&name)
        .bind(Value::Object(config))
        .bind(input.quiet_hours.filter(|v| !v.is_null()))
        .bind(input.digest.filter(|v| !v.is_null()))
        .bind(principal.account().map(|a| a.to_string()))
        .execute(&mut *tx)
        .await
        .map_err(upstream)?;
        secrets::store(&mut tx, self.sealer.as_ref(), &id, &secrets).await?;
        self.invite(&mut tx, &id, &name, &addresses).await?;
        Self::changed(
            &mut tx,
            principal,
            workspace,
            "notifications.channel.created",
            &format!("channel:{id}"),
            json!({ "kind": input.kind, "name": name, "addresses": addresses.len() }),
        )
        .await?;
        tx.commit().await.map_err(upstream)?;
        self.channel(workspace, &id).await
    }

    /// Changes a team channel.
    pub(crate) async fn update_channel(
        &self,
        principal: &Principal,
        workspace: WorkspaceId,
        id: &str,
        patch: ChannelPatch,
    ) -> Result<Value, OneError> {
        type Row = (
            String,
            String,
            Value,
            Option<String>,
            Option<Value>,
            Option<Value>,
        );
        let mut tx = self.pool.begin().await.map_err(upstream)?;
        let row: Option<Row> = sqlx::query_as(
            "SELECT kind, name, config, secret_sealed, quiet_hours, digest
                   FROM p_notifications.channels
                  WHERE id = $1 AND workspace_id = $2 FOR UPDATE",
        )
        .bind(id)
        .bind(workspace.to_string())
        .fetch_optional(&mut *tx)
        .await
        .map_err(upstream)?;
        let Some((kind, old_name, old_config, sealed, old_quiet, old_digest)) = row else {
            return Err(OneError::not_found("channel"));
        };
        let old_secrets: BTreeMap<String, String> = match &sealed {
            Some(sealed) => {
                let plain = self.sealer.open_text(sealed, &secret_aad(id))?;
                serde_json::from_str(&plain).map_err(|e| OneError::internal(e.to_string()))?
            }
            None => BTreeMap::new(),
        };
        let (config, secrets) = self.patched(
            &kind,
            (old_config, &old_secrets),
            patch.config,
            patch.secrets,
        )?;
        let name = match &patch.name {
            Some(n) => name_of(n)?,
            None => old_name,
        };
        let quiet = patch
            .quiet_hours
            .map_or(old_quiet, |v| (!v.is_null()).then_some(v));
        let digest_at = patch
            .digest
            .map_or(old_digest, |v| (!v.is_null()).then_some(v));
        let current: Vec<String> = sqlx::query_scalar(
            "SELECT address FROM p_notifications.email_addresses WHERE channel_id = $1",
        )
        .bind(id)
        .fetch_all(&mut *tx)
        .await
        .map_err(upstream)?;
        let wanted: Vec<String> = match &patch.addresses {
            Some(list) => addresses_of(list)?,
            None => current.clone(),
        };
        self.check_channel(
            &kind,
            &config,
            &secrets,
            (quiet.as_ref(), digest_at.as_ref()),
            &wanted,
        )?;
        sqlx::query(
            "UPDATE p_notifications.channels
                SET name = $3, config = $4, quiet_hours = $5, digest = $6, updated_at = now()
              WHERE id = $1 AND workspace_id = $2",
        )
        .bind(id)
        .bind(workspace.to_string())
        .bind(&name)
        .bind(Value::Object(config))
        .bind(quiet)
        .bind(digest_at)
        .execute(&mut *tx)
        .await
        .map_err(upstream)?;
        secrets::store(&mut tx, self.sealer.as_ref(), id, &secrets).await?;
        let (added, removed) = self
            .sync_addresses(&mut tx, (id, &name), &current, &wanted)
            .await?;
        Self::changed(
            &mut tx,
            principal,
            workspace,
            "notifications.channel.updated",
            &format!("channel:{id}"),
            json!({ "added": added, "removed": removed,
                    "credential_changed": secrets != old_secrets }),
        )
        .await?;
        tx.commit().await.map_err(upstream)?;
        self.channel(workspace, id).await
    }

    /// Deletes a team channel, and takes it out of every rule.
    pub(crate) async fn delete_channel(
        &self,
        principal: &Principal,
        workspace: WorkspaceId,
        id: &str,
    ) -> Result<(), OneError> {
        let mut tx = self.pool.begin().await.map_err(upstream)?;
        let deleted =
            sqlx::query("DELETE FROM p_notifications.channels WHERE id = $1 AND workspace_id = $2")
                .bind(id)
                .bind(workspace.to_string())
                .execute(&mut *tx)
                .await
                .map_err(upstream)?;
        if deleted.rows_affected() == 0 {
            return Err(OneError::not_found("channel"));
        }
        sqlx::query(
            "UPDATE p_notifications.rules SET channel_ids = array_remove(channel_ids, $1),
                    updated_at = now()
              WHERE workspace_id = $2 AND $1 = ANY(channel_ids)",
        )
        .bind(id)
        .bind(workspace.to_string())
        .execute(&mut *tx)
        .await
        .map_err(upstream)?;
        Self::changed(
            &mut tx,
            principal,
            workspace,
            "notifications.channel.deleted",
            &format!("channel:{id}"),
            json!({}),
        )
        .await?;
        tx.commit().await.map_err(upstream)
    }

    /// Turns a team channel on (active again, whatever failed before) or off.
    pub(crate) async fn enable_channel(
        &self,
        principal: &Principal,
        workspace: WorkspaceId,
        id: &str,
        enabled: bool,
    ) -> Result<Value, OneError> {
        let mut tx = self.pool.begin().await.map_err(upstream)?;
        let who = principal
            .account()
            .map_or_else(|| "an API key".to_owned(), |a| a.to_string());
        let changed = sqlx::query(
            "UPDATE p_notifications.channels
                SET state = CASE WHEN $3 THEN 'active' ELSE 'disabled' END,
                    failing_since = NULL,
                    disabled_reason = CASE WHEN $3 THEN NULL ELSE 'turned off by ' || $4 END,
                    updated_at = now()
              WHERE id = $1 AND workspace_id = $2",
        )
        .bind(id)
        .bind(workspace.to_string())
        .bind(enabled)
        .bind(&who)
        .execute(&mut *tx)
        .await
        .map_err(upstream)?;
        if changed.rows_affected() == 0 {
            return Err(OneError::not_found("channel"));
        }
        Self::changed(
            &mut tx,
            principal,
            workspace,
            if enabled {
                "notifications.channel.enabled"
            } else {
                "notifications.channel.disabled"
            },
            &format!("channel:{id}"),
            json!({}),
        )
        .await?;
        tx.commit().await.map_err(upstream)?;
        self.channel(workspace, id).await
    }

    /// Sends a sample notice (of `event_type`, else a failed deployment) through the channel's
    /// real path and answers what its service said (spec §3.4 item 16): an email to the
    /// person testing, through the team's own server when it names one.
    pub(crate) async fn test_channel(
        &self,
        principal: &Principal,
        workspace: WorkspaceId,
        id: &str,
        event_type: Option<&str>,
    ) -> Result<Value, OneError> {
        let row: Option<(String, Value, Option<String>)> = sqlx::query_as(
            "SELECT kind, config, secret_sealed FROM p_notifications.channels
              WHERE id = $1 AND workspace_id = $2",
        )
        .bind(id)
        .bind(workspace.to_string())
        .fetch_optional(&self.pool)
        .await
        .map_err(upstream)?;
        let Some((kind, config, sealed)) = row else {
            return Err(OneError::not_found("channel"));
        };
        let samples = ever_one_notify_api::conformance::samples();
        let mut notice = match event_type {
            Some(t) => samples
                .into_iter()
                .find(|n| n.event_type == t)
                .ok_or_else(|| invalid(format!("no sample of `{t}`")))?,
            None => samples
                .into_iter()
                .find(|n| n.event_type == "deployment.failed")
                .ok_or_else(|| OneError::internal("no sample notice"))?,
        };
        notice.id = format!("ntc_test_{}", ulid::Ulid::new().to_string().to_lowercase());
        notice.workspace = workspace.to_string();
        notice.title = format!("Test: {}", notice.title);
        let started = Instant::now();
        let outcome: Result<Option<u16>, String> = match kind.as_str() {
            "in_app" => Ok(None),
            "email" => self.test_email(principal, id, &config, &notice).await?,
            _ => {
                let provider = self
                    .channels
                    .get(&kind)
                    .ok_or_else(|| invalid(format!("no provider of `{kind}` here")))?;
                let secrets: BTreeMap<String, String> = match sealed {
                    Some(s) => {
                        let plain = self.sealer.open_text(&s, &secret_aad(id))?;
                        serde_json::from_str(&plain)
                            .map_err(|e| OneError::internal(e.to_string()))?
                    }
                    None => BTreeMap::new(),
                };
                let resolved = ResolvedConfig { config, secrets };
                let payload = provider.render(&notice, &self.cx);
                provider
                    .send(&payload, &resolved, &notice.id)
                    .await
                    .map(|sent| sent.status)
                    .map_err(|e| e.to_string())
            }
        };
        let latency_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
        let answer = match &outcome {
            Ok(status) => json!({ "ok": true, "status": status, "latency_ms": latency_ms }),
            Err(error) => json!({ "ok": false, "error": error, "latency_ms": latency_ms }),
        };
        let mut tx = self.pool.begin().await.map_err(upstream)?;
        Self::changed(
            &mut tx,
            principal,
            workspace,
            "notifications.channel.tested",
            &format!("channel:{id}"),
            json!({ "ok": outcome.is_ok(), "event_type": notice.event_type }),
        )
        .await?;
        tx.commit().await.map_err(upstream)?;
        Ok(answer)
    }

    /// A test email to the person testing: sent now through the team's own server when the
    /// channel names one (its answer is the test's), else queued for the installation's mail.
    async fn test_email(
        &self,
        principal: &Principal,
        channel: &str,
        config: &Value,
        notice: &ever_one_notify_api::Notice,
    ) -> Result<Result<Option<u16>, String>, OneError> {
        let account: AccountId = principal
            .account()
            .ok_or_else(|| invalid("a test email goes to the person testing: sign in"))?;
        let to: Option<String> =
            sqlx::query_scalar("SELECT email FROM one_emails WHERE account_id = $1 AND is_primary")
                .bind(account.to_string())
                .fetch_optional(&self.pool)
                .await
                .map_err(upstream)?;
        let to = to.ok_or_else(|| invalid("you have no primary email address"))?;
        let mut message = email_of(notice, &to, &self.cx);
        message.via = via::of(channel, config);
        let Some(over): Option<&TransportOverride> = message.via.as_ref() else {
            let job = message.sealed_job(self.sealer.as_ref())?;
            let mut conn = self.pool.acquire().await.map_err(upstream)?;
            ever_one_db::enqueue_job(&mut conn, &job)
                .await
                .map_err(OneError::from)?;
            return Ok(Ok(None));
        };
        let Some(mail) = &self.mail else {
            return Ok(Err("this installation sends no mail".into()));
        };
        Ok(match mail.via(over).await {
            Ok(transport) => transport
                .send(&message)
                .await
                .map(|()| None)
                .map_err(|e| e.to_string()),
            Err(e) => Err(e.to_string()),
        })
    }

    /// A team's rules.
    pub(crate) async fn rules(&self, workspace: WorkspaceId) -> Result<Vec<Value>, OneError> {
        self.rule_views(workspace, None).await
    }

    async fn rule_views(
        &self,
        workspace: WorkspaceId,
        only: Option<&str>,
    ) -> Result<Vec<Value>, OneError> {
        type Row = (
            String,
            String,
            Value,
            Value,
            Vec<String>,
            String,
            Option<i32>,
            Option<String>,
            bool,
            String,
        );
        let rows: Vec<Row> = sqlx::query_as(
            "SELECT id, name, scope, match, channel_ids, delivery, repeat_interval_s, builtin,
                    enabled, updated_at::text
               FROM p_notifications.rules
              WHERE workspace_id = $1 AND ($2::text IS NULL OR id = $2)
              ORDER BY builtin NULLS LAST, name, id",
        )
        .bind(workspace.to_string())
        .bind(only)
        .fetch_all(&self.pool)
        .await
        .map_err(upstream)?;
        Ok(rows
            .into_iter()
            .map(
                |(id, name, scope, matching, channels, delivery, repeat, builtin, enabled, at)| {
                    json!({
                        "id": id, "name": name, "scope": scope, "match": matching,
                        "channel_ids": channels, "delivery": delivery,
                        "repeat_interval_s": repeat, "builtin": builtin, "enabled": enabled,
                        "updated_at": at,
                    })
                },
            )
            .collect())
    }

    async fn rule(&self, workspace: WorkspaceId, id: &str) -> Result<Value, OneError> {
        self.rule_views(workspace, Some(id))
            .await?
            .into_iter()
            .next()
            .ok_or_else(|| OneError::not_found("rule"))
    }

    /// Checks a team rule as it will be stored.
    async fn check_rule(
        tx: &mut PgConnection,
        workspace: WorkspaceId,
        scope: &Map<String, Value>,
        matching: &Map<String, Value>,
        channel_ids: &[String],
        (delivery, repeat): (&str, Option<i32>),
    ) -> Result<(), OneError> {
        let unknown = |map: &Map<String, Value>, known: &[&str], what: &str| {
            map.keys()
                .find(|k| !known.contains(&k.as_str()))
                .map(|k| invalid(format!("`{k}` is not a field of a rule's {what}")))
        };
        if let Some(e) = unknown(
            scope,
            &["projects", "environments", "resources", "labels"],
            "scope",
        ) {
            return Err(e);
        }
        if let Some(e) = unknown(matching, &["categories", "events", "min_severity"], "match") {
            return Err(e);
        }
        serde_json::from_value::<rules::Scope>(Value::Object(scope.clone()))
            .map_err(|e| invalid(format!("`scope`: {e}")))?;
        serde_json::from_value::<rules::Match>(Value::Object(matching.clone()))
            .map_err(|e| invalid(format!("`match`: {e}")))?;
        if !matches!(delivery, "immediate" | "digest" | "both") {
            return Err(invalid("`delivery` is `immediate`, `digest` or `both`"));
        }
        if repeat.is_some_and(|r| !(60..=604_800).contains(&r)) {
            return Err(invalid(
                "`repeat_interval_s` is 60 (a minute) to 604800 (a week)",
            ));
        }
        let distinct: BTreeSet<&String> = channel_ids.iter().collect();
        if distinct.is_empty() {
            return Err(invalid("a rule sends to at least one channel"));
        }
        let held: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM p_notifications.channels
              WHERE id = ANY($1) AND workspace_id = $2",
        )
        .bind(distinct.iter().map(|s| s.as_str()).collect::<Vec<_>>())
        .bind(workspace.to_string())
        .fetch_one(&mut *tx)
        .await
        .map_err(upstream)?;
        if usize::try_from(held).unwrap_or(0) != distinct.len() {
            return Err(invalid("a rule sends only to the team's own channels"));
        }
        Ok(())
    }

    /// Creates a team rule.
    pub(crate) async fn create_rule(
        &self,
        principal: &Principal,
        workspace: WorkspaceId,
        input: RuleInput,
    ) -> Result<Value, OneError> {
        let name = name_of(&input.name)?;
        let delivery = input.delivery.unwrap_or_else(|| "immediate".into());
        let mut tx = self.pool.begin().await.map_err(upstream)?;
        Self::check_rule(
            &mut tx,
            workspace,
            &input.scope,
            &input.matching,
            &input.channel_ids,
            (&delivery, input.repeat_interval_s),
        )
        .await?;
        let id = format!("nrl_{}", ulid::Ulid::new().to_string().to_lowercase());
        let channels: Vec<String> = input
            .channel_ids
            .iter()
            .collect::<BTreeSet<_>>()
            .into_iter()
            .cloned()
            .collect();
        sqlx::query(
            "INSERT INTO p_notifications.rules
                 (id, workspace_id, name, scope, match, channel_ids, delivery, repeat_interval_s,
                  enabled, created_by)
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10)",
        )
        .bind(&id)
        .bind(workspace.to_string())
        .bind(&name)
        .bind(Value::Object(input.scope))
        .bind(Value::Object(input.matching))
        .bind(&channels)
        .bind(&delivery)
        .bind(input.repeat_interval_s)
        .bind(input.enabled.unwrap_or(true))
        .bind(principal.account().map(|a| a.to_string()))
        .execute(&mut *tx)
        .await
        .map_err(upstream)?;
        Self::changed(
            &mut tx,
            principal,
            workspace,
            "notifications.rule.created",
            &format!("rule:{id}"),
            json!({ "name": name, "channels": channels.len() }),
        )
        .await?;
        tx.commit().await.map_err(upstream)?;
        self.rule(workspace, &id).await
    }

    /// Changes a team rule (a default one too: it is the team's to edit).
    pub(crate) async fn update_rule(
        &self,
        principal: &Principal,
        workspace: WorkspaceId,
        id: &str,
        patch: RulePatch,
    ) -> Result<Value, OneError> {
        type Row = (String, Value, Value, Vec<String>, String, Option<i32>, bool);
        let mut tx = self.pool.begin().await.map_err(upstream)?;
        let row: Option<Row> = sqlx::query_as(
            "SELECT name, scope, match, channel_ids, delivery, repeat_interval_s, enabled
               FROM p_notifications.rules WHERE id = $1 AND workspace_id = $2 FOR UPDATE",
        )
        .bind(id)
        .bind(workspace.to_string())
        .fetch_optional(&mut *tx)
        .await
        .map_err(upstream)?;
        let Some((name, scope, matching, channels, delivery, repeat, enabled)) = row else {
            return Err(OneError::not_found("rule"));
        };
        let name = match &patch.name {
            Some(n) => name_of(n)?,
            None => name,
        };
        let scope = patch
            .scope
            .unwrap_or_else(|| scope.as_object().cloned().unwrap_or_default());
        let matching = patch
            .matching
            .unwrap_or_else(|| matching.as_object().cloned().unwrap_or_default());
        let channels = patch.channel_ids.unwrap_or(channels);
        let delivery = patch.delivery.unwrap_or(delivery);
        let repeat = match patch.repeat_interval_s {
            None => repeat,
            Some(Value::Null) => None,
            Some(v) => Some(
                v.as_i64()
                    .and_then(|n| i32::try_from(n).ok())
                    .ok_or_else(|| invalid("`repeat_interval_s` is a number of seconds"))?,
            ),
        };
        let enabled = patch.enabled.unwrap_or(enabled);
        Self::check_rule(
            &mut tx,
            workspace,
            &scope,
            &matching,
            &channels,
            (&delivery, repeat),
        )
        .await?;
        let channels: Vec<String> = channels
            .iter()
            .collect::<BTreeSet<_>>()
            .into_iter()
            .cloned()
            .collect();
        sqlx::query(
            "UPDATE p_notifications.rules
                SET name = $3, scope = $4, match = $5, channel_ids = $6, delivery = $7,
                    repeat_interval_s = $8, enabled = $9, updated_at = now()
              WHERE id = $1 AND workspace_id = $2",
        )
        .bind(id)
        .bind(workspace.to_string())
        .bind(&name)
        .bind(Value::Object(scope))
        .bind(Value::Object(matching))
        .bind(&channels)
        .bind(&delivery)
        .bind(repeat)
        .bind(enabled)
        .execute(&mut *tx)
        .await
        .map_err(upstream)?;
        Self::changed(
            &mut tx,
            principal,
            workspace,
            "notifications.rule.updated",
            &format!("rule:{id}"),
            json!({ "enabled": enabled }),
        )
        .await?;
        tx.commit().await.map_err(upstream)?;
        self.rule(workspace, id).await
    }

    /// Deletes a team rule. A default one deleted is not made again (decision 15).
    pub(crate) async fn delete_rule(
        &self,
        principal: &Principal,
        workspace: WorkspaceId,
        id: &str,
    ) -> Result<(), OneError> {
        let mut tx = self.pool.begin().await.map_err(upstream)?;
        let deleted =
            sqlx::query("DELETE FROM p_notifications.rules WHERE id = $1 AND workspace_id = $2")
                .bind(id)
                .bind(workspace.to_string())
                .execute(&mut *tx)
                .await
                .map_err(upstream)?;
        if deleted.rows_affected() == 0 {
            return Err(OneError::not_found("rule"));
        }
        Self::changed(
            &mut tx,
            principal,
            workspace,
            "notifications.rule.deleted",
            &format!("rule:{id}"),
            json!({}),
        )
        .await?;
        tx.commit().await.map_err(upstream)
    }
}

/// A filter of a team's delivery log.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct LogFilter {
    /// One channel's deliveries.
    #[serde(default)]
    channel: Option<String>,
    /// One status: `pending`, `sent`, `failed`, `suppressed`, `grouped` or `held`.
    #[serde(default)]
    status: Option<String>,
    /// Older than this delivery (`dlv_…`), for the next page.
    #[serde(default)]
    before: Option<String>,
    /// At most this many (1 to 200, 50 by default).
    #[serde(default)]
    limit: Option<i64>,
}

impl Manage {
    /// A team's delivery log, newest first (spec §3.5): each delivery's notice, channel, state,
    /// attempts and the service's last answer.
    pub(crate) async fn deliveries(
        &self,
        workspace: WorkspaceId,
        filter: LogFilter,
    ) -> Result<Vec<Value>, OneError> {
        type Outcome = (
            Option<String>,
            i32,
            Option<i32>,
            Option<String>,
            Option<i32>,
        );
        type Row = (
            String,
            String,
            String,
            Option<String>,
            String,
            String,
            String,
            String,
            Option<String>,
            i32,
            Option<i32>,
            Option<String>,
            Option<i32>,
            String,
        );
        const STATES: [&str; 6] = ["pending", "sent", "failed", "suppressed", "grouped", "held"];
        if let Some(s) = filter.status.as_deref().filter(|s| !STATES.contains(s)) {
            return Err(invalid(format!(
                "`{s}` is not a delivery status: {}",
                STATES.join(", ")
            )));
        }
        let limit = filter.limit.unwrap_or(50);
        if !(1..=200).contains(&limit) {
            return Err(invalid("`limit` is 1 to 200"));
        }
        let rows: Vec<Row> = sqlx::query_as(
            "SELECT d.id, d.notice_id, n.event_type, n.body ->> 'title', d.channel_id, c.name,
                    c.kind, d.status, d.suppressed_reason, d.attempts, d.last_status,
                    d.last_error, d.latency_ms, d.created_at::text
               FROM p_notifications.deliveries d
               JOIN p_notifications.channels c ON c.id = d.channel_id
               JOIN p_notifications.notices n ON n.id = d.notice_id
              WHERE d.workspace_id = $1 AND ($2::text IS NULL OR d.channel_id = $2)
                AND ($3::text IS NULL OR d.status = $3) AND ($4::text IS NULL OR d.id < $4)
              ORDER BY d.id DESC LIMIT $5",
        )
        .bind(workspace.to_string())
        .bind(filter.channel)
        .bind(filter.status)
        .bind(filter.before)
        .bind(limit)
        .fetch_all(&self.pool)
        .await
        .map_err(upstream)?;
        Ok(rows
            .into_iter()
            .map(
                |(id, notice, event, title, channel, name, kind, status, w, a, s, e, l, at)| {
                    let (why, attempts, last_status, last_error, latency): Outcome =
                        (w, a, s, e, l);
                    json!({
                        "id": id, "notice_id": notice, "event_type": event, "title": title,
                        "channel_id": channel, "channel": name, "kind": kind, "status": status,
                        "suppressed_reason": why, "attempts": attempts,
                        "last_status": last_status, "last_error": last_error,
                        "latency_ms": latency, "created_at": at,
                    })
                },
            )
            .collect())
    }

    /// Queues a team's sent, failed or suppressed delivery again from its first attempt
    /// (decision 20's replay).
    pub(crate) async fn replay_delivery(
        &self,
        principal: &Principal,
        workspace: WorkspaceId,
        id: &str,
    ) -> Result<Value, OneError> {
        let ours: bool = sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM p_notifications.deliveries
                             WHERE id = $1 AND workspace_id = $2)",
        )
        .bind(id)
        .bind(workspace.to_string())
        .fetch_one(&self.pool)
        .await
        .map_err(upstream)?;
        if !ours {
            return Err(OneError::not_found("delivery"));
        }
        if !crate::deliver::replay(&self.pool, id).await? {
            return Err(OneError::Conflict(
                "only a sent, failed or suppressed delivery is replayed".into(),
            ));
        }
        let mut tx = self.pool.begin().await.map_err(upstream)?;
        Self::changed(
            &mut tx,
            principal,
            workspace,
            "notifications.delivery.replayed",
            &format!("delivery:{id}"),
            json!({}),
        )
        .await?;
        tx.commit().await.map_err(upstream)?;
        Ok(json!({ "replayed": id }))
    }
}

impl Manage {
    /// Whom each of a team's `channel_ids` reaches, for the rules editor: a people
    /// channel's members by its recipients, with its confirmed fixed addresses; any other channel
    /// is its service's own audience. Before a notice's subject and each person's own settings,
    /// which may still keep a notice off: the preview says so.
    pub(crate) async fn preview(
        &self,
        workspace: WorkspaceId,
        channel_ids: &[String],
    ) -> Result<Vec<Value>, OneError> {
        type Person = (String, String, String, Option<String>);
        let wanted: BTreeSet<&String> = channel_ids.iter().collect();
        let channels: Vec<(String, String, String, Value)> = sqlx::query_as(
            "SELECT id, kind, name, config FROM p_notifications.channels
              WHERE id = ANY($1) AND workspace_id = $2 ORDER BY name, id",
        )
        .bind(wanted.iter().map(|s| s.as_str()).collect::<Vec<_>>())
        .bind(workspace.to_string())
        .fetch_all(&self.pool)
        .await
        .map_err(upstream)?;
        if channels.len() != wanted.len() {
            return Err(invalid("a rule sends only to the team's own channels"));
        }
        let people: Vec<Person> = sqlx::query_as(
            "SELECT m.account_id, m.role, a.name, e.email FROM one_memberships m
               JOIN one_accounts a ON a.id = m.account_id AND a.deleted_at IS NULL
               LEFT JOIN one_emails e ON e.account_id = m.account_id AND e.is_primary
              WHERE m.workspace_id = $1 ORDER BY a.name, m.account_id",
        )
        .bind(workspace.to_string())
        .fetch_all(&self.pool)
        .await
        .map_err(upstream)?;
        let addresses: Vec<(String, String)> = sqlx::query_as(
            "SELECT channel_id, address FROM p_notifications.email_addresses
              WHERE channel_id = ANY($1) AND confirmed_at IS NOT NULL ORDER BY address",
        )
        .bind(channel_ids)
        .fetch_all(&self.pool)
        .await
        .map_err(upstream)?;
        let mut tokens: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
        let mut out = Vec::with_capacity(channels.len());
        for (id, kind, name, config) in channels {
            if kind != "in_app" && kind != "email" {
                out.push(
                    json!({ "channel_id": id, "name": name, "kind": kind, "people": [],
                                 "addresses": [], "actor": false }),
                );
                continue;
            }
            let r: rules::Recipients = config
                .get("recipients")
                .cloned()
                .map(serde_json::from_value)
                .transpose()
                .map_err(|e| OneError::internal(e.to_string()))?
                .unwrap_or_default();
            let mut reached = Vec::new();
            for (account, role, person, email) in &people {
                let mut named = r.members_with_access || r.roles.contains(role);
                if !named && let Some(permission) = &r.permission {
                    if !tokens.contains_key(account) {
                        let held = match account.parse::<AccountId>() {
                            Ok(a) => self
                                .tenancy
                                .permissions_of(workspace, a)
                                .await?
                                .unwrap_or_default(),
                            Err(_) => BTreeSet::new(),
                        };
                        tokens.insert(account.clone(), held);
                    }
                    named = tokens.get(account).is_some_and(|t| t.contains(permission));
                }
                if named {
                    reached.push(json!({ "account_id": account, "name": person,
                                         "email": email, "role": role }));
                }
            }
            let fixed: Vec<&String> = addresses
                .iter()
                .filter(|(c, _)| *c == id)
                .map(|(_, a)| a)
                .collect();
            out.push(
                json!({ "channel_id": id, "name": name, "kind": kind, "people": reached,
                             "addresses": fixed, "actor": r.actor }),
            );
        }
        Ok(out)
    }
}

/// Confirms the fixed address a link names, within 7 days of its sending: the address and
/// its channel's name, or `None` for a link that is unknown, used or expired.
///
/// # Errors
/// When the database cannot be reached.
pub(crate) async fn confirm(
    pool: &PgPool,
    token: &str,
) -> Result<Option<(String, String)>, OneError> {
    let hash = ever_one_crypto::sigv4::sha256_hex(token.as_bytes());
    sqlx::query_as(
        "UPDATE p_notifications.email_addresses a
            SET confirmed_at = now(), token_hash = NULL
           FROM p_notifications.channels c
          WHERE a.token_hash = $1 AND a.confirmed_at IS NULL
            AND a.created_at > now() - interval '7 days' AND c.id = a.channel_id
          RETURNING a.address, c.name",
    )
    .bind(hash)
    .fetch_optional(pool)
    .await
    .map_err(upstream)
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, reason = "a test")]
    use serde_json::{Map, Value, json};

    use super::{ChannelPatch, address_of, split};

    #[test]
    fn an_email_channels_credential_is_split_from_its_via() {
        let mut config: Map<String, Value> = serde_json::from_value(json!({
            "recipients": { "roles": ["owner"] },
            "via": { "transport": "smtp", "from": "Ops <ops@x.example>",
                     "url": "smtps://u:p@smtp.x.example" }
        }))
        .unwrap();
        let secrets = split(None, &mut config).unwrap();
        assert_eq!(
            secrets.get("url").map(String::as_str),
            Some("smtps://u:p@smtp.x.example")
        );
        assert!(config["via"].get("url").is_none(), "{config:?}");
        let mut bad: Map<String, Value> =
            serde_json::from_value(json!({ "via": { "api_key": 7 } })).unwrap();
        assert!(split(None, &mut bad).is_err());
    }

    #[test]
    fn secrets_given_apart_go_where_the_kind_keeps_them() {
        let secrets: Map<String, Value> =
            serde_json::from_value(json!({ "url": "https://hooks.example/x" })).unwrap();
        let chat = super::with_secrets("slack", Map::new(), secrets.clone()).unwrap();
        assert_eq!(chat["url"], "https://hooks.example/x");
        let email: Map<String, Value> =
            serde_json::from_value(json!({ "via": { "transport": "smtp" } })).unwrap();
        let email = super::with_secrets("email", email, secrets.clone()).unwrap();
        assert_eq!(email["via"]["url"], "https://hooks.example/x");
        assert!(
            super::with_secrets("email", Map::new(), secrets).is_err(),
            "an email channel's secrets belong to its server"
        );
    }

    #[test]
    fn addresses_and_patches_read_as_written() {
        assert_eq!(
            address_of(" Ops@Shop.Example ").unwrap(),
            "ops@shop.example"
        );
        for bad in ["ops", "@shop.example", "ops@shop", "o ps@shop.example"] {
            assert!(address_of(bad).is_err(), "{bad}");
        }
        let clear: ChannelPatch = serde_json::from_value(json!({ "quiet_hours": null })).unwrap();
        assert_eq!(clear.quiet_hours, Some(Value::Null), "null clears");
        let keep: ChannelPatch = serde_json::from_value(json!({ "name": "x" })).unwrap();
        assert!(keep.quiet_hours.is_none(), "absent keeps");
        assert!(serde_json::from_value::<ChannelPatch>(json!({ "nmae": "x" })).is_err());
    }
}
