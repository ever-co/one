//! The SSH bootstrap's surfaces (spec 025 / H04 decisions 4–6): set how One reaches a server
//! over SSH (and its key), read it back with the last validation report, forget the key, and
//! start the bootstrap program. Each is one action (REST, CLI `ever-one call`, MCP); the console
//! wizard chains them.

use std::sync::Arc;

use async_trait::async_trait;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::{Json, Router};
use ever_one_core::{OneError, PendingEvent};
use ever_one_db::OutboxWriter;
use ever_one_http_api::{ApiResult, CurrentPrincipal};
use ever_one_plugin_api::{Action, ActionContext};
use serde_json::{Map, Value, json};
use sqlx::Row as _;

use crate::bootstrap::{Baseline, ServersBootstrap, State as BootstrapState};
use crate::ssh::Target;
use crate::{Deps, pg, targets};

pub(crate) fn started(deps: Option<&Deps>) -> Result<&Deps, OneError> {
    deps.ok_or_else(|| OneError::NotConfigured("the compute plugin is not started".into()))
}

pub(crate) fn text<'a>(input: &'a Value, key: &str) -> Option<&'a str> {
    input
        .get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|v| !v.is_empty())
}

/// A host is an IPv4 or IPv6 address or a DNS name; nothing else reaches the SSH client.
fn valid_host(host: &str) -> bool {
    if host.parse::<std::net::IpAddr>().is_ok() {
        return true;
    }
    !host.is_empty()
        && host.len() <= 253
        && host.split('.').all(|label| {
            !label.is_empty()
                && label.len() <= 63
                && !label.starts_with('-')
                && !label.ends_with('-')
                && label.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')
        })
}

/// A login user: what `useradd` accepts.
fn valid_user(user: &str) -> bool {
    !user.is_empty()
        && user.len() <= 32
        && user
            .chars()
            .next()
            .is_some_and(|c| c.is_ascii_lowercase() || c == '_')
        && user
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_' || c == '-')
}

/// A pinned host key as `ssh-keygen -l` prints it.
fn valid_fingerprint(fingerprint: &str) -> bool {
    fingerprint.strip_prefix("SHA256:").is_some_and(|b| {
        (40..=50).contains(&b.len())
            && b.chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '+' || c == '/')
    })
}

fn target_of(input: &Value) -> Result<Target, OneError> {
    let host = text(input, "host").ok_or_else(|| OneError::invalid("`host` is required"))?;
    if !valid_host(host) {
        return Err(OneError::invalid(
            "`host` is an IPv4 or IPv6 address or a DNS name",
        ));
    }
    let port = match input.get("port") {
        None | Some(Value::Null) => 22,
        Some(p) => p
            .as_u64()
            .and_then(|p| u16::try_from(p).ok())
            .filter(|p| *p > 0)
            .ok_or_else(|| OneError::invalid("`port` is 1 to 65535"))?,
    };
    let user = text(input, "user").unwrap_or("root");
    if !valid_user(user) {
        return Err(OneError::invalid(
            "`user` is a login name (lower-case letters, digits, `_` and `-`)",
        ));
    }
    let jump = match input.get("jump") {
        None | Some(Value::Null) => None,
        Some(j) if j.get("jump").is_some_and(|v| !v.is_null()) => {
            return Err(OneError::invalid("one jump host at most"));
        }
        Some(j) => Some(Box::new(target_of(j)?)),
    };
    Ok(Target {
        host: host.to_owned(),
        port,
        user: user.to_owned(),
        jump,
    })
}

/// The server, when it is the workspace's and alive.
pub(crate) async fn owned(deps: &Deps, cx: &ActionContext, server: &str) -> Result<(), OneError> {
    let found = sqlx::query(
        "SELECT 1 FROM p_compute.servers
          WHERE id = $1 AND workspace_id = $2 AND deleted_at IS NULL",
    )
    .bind(server)
    .bind(cx.workspace.to_string())
    .fetch_optional(&deps.pool)
    .await
    .map_err(pg)?;
    found
        .map(|_| ())
        .ok_or_else(|| OneError::not_found(format!("server {server}")))
}

async fn changed(
    tx: &mut sqlx::PgConnection,
    cx: &ActionContext,
    action: &str,
    server: &str,
    data: Value,
) -> Result<(), OneError> {
    ever_one_audit::record(
        &mut *tx,
        &ever_one_audit::Entry::new(&cx.principal, action)
            .in_workspace(cx.workspace)
            .target(format!("server:{server}"))
            .data(data),
    )
    .await
    .map_err(OneError::from)?;
    OutboxWriter::append(
        &mut *tx,
        &PendingEvent::new(
            format!("compute:{}", cx.workspace),
            "compute.servers_changed",
            json!({ "id": server }),
        ),
    )
    .await
    .map_err(OneError::from)?;
    Ok(())
}

/// `compute.servers.ssh.set`: where and as whom One connects, the expected host key, the key.
async fn set(deps: &Deps, cx: &ActionContext, input: &Value) -> Result<Value, OneError> {
    let server = text(input, "server").ok_or_else(|| OneError::invalid("`server` is required"))?;
    owned(deps, cx, server).await?;
    let target = target_of(input)?;
    let host_key = text(input, "host_key");
    if let Some(fp) = host_key
        && !valid_fingerprint(fp)
    {
        return Err(OneError::invalid(
            "`host_key` is a fingerprint as `ssh-keygen -l` prints it (`SHA256:…`)",
        ));
    }
    let baseline: Baseline = match input.get("baseline") {
        None | Some(Value::Null) => Baseline::default(),
        Some(b) => serde_json::from_value(b.clone())
            .map_err(|e| OneError::invalid(format!("`baseline`: {e}")))?,
    };
    let keep_key = input
        .get("keep_key")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    // The key: uploaded, or generated here (the person adds its public line to the host).
    let (private, public, generated) = if let Some(uploaded) = text(input, "private_key") {
        let public = crate::ssh_keys::public_of(uploaded)?;
        (zeroize::Zeroizing::new(uploaded.to_owned()), public, false)
    } else {
        let (private, public) = crate::ssh_keys::generate(&format!("ever-one {server}"))?;
        (private, public, true)
    };
    let mut ssh = serde_json::to_value(&target).map_err(OneError::internal)?;
    if let Some(map) = ssh.as_object_mut() {
        if let Some(fp) = host_key {
            map.insert("host_key".into(), Value::String(fp.to_owned()));
        }
        map.insert("keep_key".into(), Value::Bool(keep_key));
        map.insert(
            "baseline".into(),
            serde_json::to_value(baseline).map_err(OneError::internal)?,
        );
    }
    let mut tx = deps.pool.begin().await.map_err(pg)?;
    sqlx::query("UPDATE p_compute.servers SET ssh = $2, ssh_report = NULL WHERE id = $1")
        .bind(server)
        .bind(&ssh)
        .execute(&mut *tx)
        .await
        .map_err(pg)?;
    // The data the audit keeps: where, never the key.
    changed(
        &mut tx,
        cx,
        "compute.servers_ssh_set",
        server,
        json!({ "host": target.host, "port": target.port, "user": target.user,
                "jump": target.jump.is_some(), "generated_key": generated }),
    )
    .await?;
    tx.commit().await.map_err(pg)?;
    crate::ssh_keys::store(deps, server, &private, &public, generated).await?;
    Ok(json!({
        "server": server,
        "public_key": public,
        "generated": generated,
        "next": if generated {
            "add the public key to the login user's ~/.ssh/authorized_keys on the host, then start the bootstrap"
        } else {
            "start the bootstrap"
        },
    }))
}

/// `compute.servers.ssh.get`: the SSH settings (no secret), the public key, the last report and,
/// for a user who is not root, the sudoers drop-in the bootstrap needs.
async fn get(deps: &Deps, cx: &ActionContext, input: &Value) -> Result<Value, OneError> {
    let server = text(input, "server").ok_or_else(|| OneError::invalid("`server` is required"))?;
    owned(deps, cx, server).await?;
    let row = sqlx::query(
        "SELECT ssh, ssh_key_public, ssh_key_generated, ssh_report,
                ssh_key_sealed IS NOT NULL AS has_key
           FROM p_compute.servers WHERE id = $1",
    )
    .bind(server)
    .fetch_one(&deps.pool)
    .await
    .map_err(pg)?;
    let ssh: Option<Value> = row.try_get("ssh").map_err(pg)?;
    let user = ssh
        .as_ref()
        .and_then(|s| s.get("user"))
        .and_then(Value::as_str)
        .unwrap_or("root")
        .to_owned();
    Ok(json!({
        "server": server,
        "ssh": ssh,
        "has_key": row.try_get::<bool, _>("has_key").map_err(pg)?,
        "public_key": row.try_get::<Option<String>, _>("ssh_key_public").map_err(pg)?,
        "generated_key": row.try_get::<bool, _>("ssh_key_generated").map_err(pg)?,
        "report": row.try_get::<Option<Value>, _>("ssh_report").map_err(pg)?,
        "sudoers": (user != "root").then(|| crate::ssh::scripts::sudoers(&user)),
    }))
}

/// The server's row, locked until the caller's transaction ends: a key is forgotten and a
/// bootstrap started one after the other, never across each other.
async fn lock_server(
    tx: &mut sqlx::PgConnection,
    cx: &ActionContext,
    server: &str,
) -> Result<(), OneError> {
    let found = sqlx::query(
        "SELECT 1 FROM p_compute.servers
          WHERE id = $1 AND workspace_id = $2 AND deleted_at IS NULL FOR UPDATE",
    )
    .bind(server)
    .bind(cx.workspace.to_string())
    .fetch_optional(&mut *tx)
    .await
    .map_err(pg)?;
    found
        .map(|_| ())
        .ok_or_else(|| OneError::not_found(format!("server {server}")))
}

/// The programs that open a server's stored key, and what each is called in a refusal: a
/// bootstrap's later steps connect with it, the last one after the agent linked, and a key rotation
/// logs in with it.
const KEY_USERS: &[(&str, &str)] = &[
    (crate::bootstrap::KIND, "bootstrap"),
    (crate::rotate::KIND, "key rotation"),
];

/// `compute.servers.ssh.forget_key`: One no longer holds a key for the server. Refused with a
/// conflict (409, worth asking again) while a program that opens the key ([`KEY_USERS`]) runs or
/// waits for the server, however it was started; the refusal names the program and how to end it
/// (`programs.cancel`). The server's row is locked first, as the start of
/// each of those programs locks it, so one starts either before the check (and is seen) or after
/// the key is gone (and is refused for want of one).
async fn forget_key(deps: &Deps, cx: &ActionContext, input: &Value) -> Result<Value, OneError> {
    let server = text(input, "server").ok_or_else(|| OneError::invalid("`server` is required"))?;
    owned(deps, cx, server).await?;
    let mut tx = deps.pool.begin().await.map_err(pg)?;
    lock_server(&mut tx, cx, server).await?;
    if let Some(programs) = deps.programs.as_ref() {
        for (kind, what) in KEY_USERS {
            if let Some(running) = programs
                .active_of(&mut tx, cx.workspace, kind, server)
                .await?
            {
                let id = running.id.as_str();
                return Err(OneError::Conflict(format!(
                    "server {server}'s {what} ({id}) is {} and may still connect with its key: forget the key once it has ended, or end it first with programs.cancel (POST /v1/programs/{id}/signal/cancel)",
                    running.status.as_str()
                )));
            }
        }
    }
    crate::ssh_keys::forget_in(&mut tx, server).await?;
    changed(
        &mut tx,
        cx,
        "compute.servers_ssh_key_forgotten",
        server,
        json!({}),
    )
    .await?;
    tx.commit().await.map_err(pg)?;
    Ok(json!({ "server": server, "has_key": false }))
}

/// `compute.servers.bootstrap`: starts `compute.servers_bootstrap` for the server.
async fn bootstrap(deps: &Deps, cx: &ActionContext, input: &Value) -> Result<Value, OneError> {
    let server = text(input, "server").ok_or_else(|| OneError::invalid("`server` is required"))?;
    owned(deps, cx, server).await?;
    let Some(programs) = deps.programs.as_ref() else {
        return Err(OneError::NotConfigured(
            "durable programs are not composed in this installation".into(),
        ));
    };
    // The key is read under the server's lock, which a forget takes too (see `forget_key`).
    let mut tx = deps.pool.begin().await.map_err(pg)?;
    lock_server(&mut tx, cx, server).await?;
    let (target, host_key, keep_key, baseline, generated) = {
        let row = sqlx::query(
            "SELECT ssh, ssh_key_generated, ssh_key_sealed IS NOT NULL AS has_key
               FROM p_compute.servers WHERE id = $1",
        )
        .bind(server)
        .fetch_one(&mut *tx)
        .await
        .map_err(pg)?;
        let ssh: Option<Value> = row.try_get("ssh").map_err(pg)?;
        let Some(ssh) = ssh else {
            return Err(OneError::invalid(
                "set how One reaches the server first (`compute.servers.ssh.set`)",
            ));
        };
        if !row.try_get::<bool, _>("has_key").map_err(pg)? {
            return Err(OneError::invalid("the server has no SSH key"));
        }
        let target: Target = serde_json::from_value(ssh.clone()).map_err(OneError::internal)?;
        let baseline: Baseline = ssh
            .get("baseline")
            .cloned()
            .and_then(|b| serde_json::from_value(b).ok())
            .unwrap_or_default();
        (
            target,
            ssh.get("host_key")
                .and_then(Value::as_str)
                .map(str::to_owned),
            ssh.get("keep_key")
                .and_then(Value::as_bool)
                .unwrap_or(false),
            baseline,
            row.try_get::<bool, _>("ssh_key_generated").map_err(pg)?,
        )
    };
    let state = BootstrapState {
        server: server.to_owned(),
        target,
        host_key,
        generated_key: generated,
        keep_key,
        baseline,
        report: None,
        log: Vec::new(),
    };
    let started = programs
        .start::<ServersBootstrap>(
            &mut tx,
            Some(server),
            &state,
            ever_one_programs::StartOptions {
                workspace: Some(cx.workspace),
                created_by: cx.principal.account().map(|a| a.to_string()),
                on_conflict: None,
            },
        )
        .await?;
    changed(
        &mut tx,
        cx,
        "compute.servers_bootstrap_started",
        server,
        json!({ "program": started.id.as_str(), "queued": started.queued }),
    )
    .await?;
    tx.commit().await.map_err(pg)?;
    Ok(json!({ "server": server, "program": started.id.as_str(), "queued": started.queued }))
}

/// `compute.servers.ssh.rotate`: starts `compute.servers_ssh_rotate` (two key slots).
async fn rotate(deps: &Deps, cx: &ActionContext, input: &Value) -> Result<Value, OneError> {
    let server = text(input, "server").ok_or_else(|| OneError::invalid("`server` is required"))?;
    owned(deps, cx, server).await?;
    let Some(programs) = deps.programs.as_ref() else {
        return Err(OneError::NotConfigured(
            "durable programs are not composed in this installation".into(),
        ));
    };
    let Some((target, Some(host_key))) = crate::ssh_keys::target(deps, server).await? else {
        return Err(OneError::invalid(
            "the server has no pinned host key yet: run the bootstrap (or pin one) first",
        ));
    };
    // The key is looked for under the server's lock, which a forget takes too (see `forget_key`).
    let mut tx = deps.pool.begin().await.map_err(pg)?;
    lock_server(&mut tx, cx, server).await?;
    let has_key: bool = sqlx::query_scalar(
        "SELECT ssh_key_public IS NOT NULL FROM p_compute.servers WHERE id = $1",
    )
    .bind(server)
    .fetch_one(&mut *tx)
    .await
    .map_err(pg)?;
    if !has_key {
        return Err(OneError::invalid("the server has no SSH key to rotate"));
    }
    let state = crate::rotate::State {
        server: server.to_owned(),
        target,
        host_key,
    };
    let started = programs
        .start::<crate::rotate::ServersSshRotate>(
            &mut tx,
            Some(server),
            &state,
            ever_one_programs::StartOptions {
                workspace: Some(cx.workspace),
                created_by: cx.principal.account().map(|a| a.to_string()),
                on_conflict: None,
            },
        )
        .await?;
    changed(
        &mut tx,
        cx,
        "compute.servers_ssh_rotation_started",
        server,
        json!({ "program": started.id.as_str() }),
    )
    .await?;
    tx.commit().await.map_err(pg)?;
    Ok(json!({ "server": server, "program": started.id.as_str(), "queued": started.queued }))
}

pub(crate) fn server_schema(extra: &Value) -> Value {
    let mut properties = Map::new();
    properties.insert(
        "server".into(),
        json!({ "type": "string", "description": "The server's id (srv_…)" }),
    );
    if let Some(more) = extra.as_object() {
        properties.extend(more.clone());
    }
    json!({ "type": "object", "properties": properties, "required": ["server"],
            "additionalProperties": false })
}

fn target_properties() -> Value {
    json!({
        "host": { "type": "string", "description": "An IPv4 or IPv6 address or a DNS name" },
        "port": { "type": "integer", "minimum": 1, "maximum": 65535, "description": "The SSH port (22)" },
        "user": { "type": "string", "description": "The login user (`root`, or a user with passwordless `sudo`)" }
    })
}

macro_rules! action {
    ($ty:ident, $name:literal, $desc:literal, $perm:literal, $destructive:literal, $schema:expr, $run:ident) => {
        struct $ty(Option<Deps>);

        #[async_trait]
        impl Action for $ty {
            fn name(&self) -> &'static str {
                $name
            }
            fn description(&self) -> &'static str {
                $desc
            }
            fn input_schema(&self) -> Value {
                $schema
            }
            fn permission(&self) -> &'static str {
                $perm
            }
            fn destructive(&self) -> bool {
                $destructive
            }
            async fn run(&self, cx: &ActionContext, input: Value) -> Result<Value, OneError> {
                $run(started(self.0.as_ref())?, cx, &input).await
            }
        }
    };
}

action!(
    SetSsh,
    "compute.servers.ssh.set",
    "Set how Ever One reaches a server over SSH for its bootstrap: host, port, user, one optional jump host, the expected host key, and the key (uploaded, or generated: then add the returned public key to the host). The key is sealed and never shown again.",
    "compute:manage",
    false,
    server_schema(&{
        let mut p = target_properties();
        if let Some(map) = p.as_object_mut() {
            map.insert("jump".into(), json!({ "type": ["object", "null"], "properties": target_properties(),
                "required": ["host"], "additionalProperties": false, "description": "One jump host, reached first with the same key" }));
            map.insert("host_key".into(), json!({ "type": "string", "description": "The expected host key fingerprint (`SHA256:…`); without one the first connection pins what the host presents" }));
            map.insert("private_key".into(), json!({ "type": "string", "writeOnly": true, "description": "An Ed25519 or ECDSA private key in OpenSSH format, without a passphrase; leave out to have one generated" }));
            map.insert("keep_key".into(), json!({ "type": "boolean", "description": "Keep a generated key after the agent enrolled (for SSH repair); removed by default" }));
            map.insert("baseline".into(), json!({ "type": "object", "properties": {
                "security_updates": { "type": "boolean" }, "metadata_cutoff": { "type": "boolean" },
                "firewall": { "type": "boolean" }, "time_sync": { "type": "boolean" } },
                "additionalProperties": false, "description": "Host baseline items, each on by default" }));
        }
        p
    }),
    set
);

action!(
    GetSsh,
    "compute.servers.ssh.get",
    "Show how Ever One reaches a server over SSH (never the key), its public key, the last validation report, and for a user who is not root the sudoers drop-in the bootstrap needs.",
    "compute:read",
    false,
    server_schema(&json!({})),
    get
);

action!(
    ForgetSshKey,
    "compute.servers.ssh.forget_key",
    "Make Ever One forget a server's SSH key (both slots). The host keeps whatever its authorized_keys holds. Refused with a conflict (409) while a bootstrap of the server runs or waits, since it still connects with the key: ask again once it has ended.",
    "compute:manage",
    true,
    server_schema(&json!({})),
    forget_key
);

action!(
    Bootstrap,
    "compute.servers.bootstrap",
    "Start the bootstrap of a server over SSH: connect (pinning the host key), validate the host, wait for a confirmation when the report warns, install the engine and the agent, wait for it to link, remove the generated key. Returns the program to follow; `programs.signal wake` confirms a warning.",
    "compute:manage",
    false,
    server_schema(&json!({})),
    bootstrap
);

action!(
    RotateSshKey,
    "compute.servers.ssh.rotate",
    "Rotate a server's SSH key with two slots: a new key is installed with the old one, logs in, and only then is the old key removed. A rotation whose test login fails keeps the old key working.",
    "compute:manage",
    false,
    server_schema(&json!({})),
    rotate
);

action!(
    RevokeServer,
    "compute.servers.revoke",
    "Revoke a server's node: its open link closes now, and it can never link or get a node certificate again (remove the server and add it anew to bring the machine back).",
    "compute:manage",
    true,
    server_schema(&json!({})),
    revoke
);

async fn revoke(deps: &Deps, cx: &ActionContext, input: &Value) -> Result<Value, OneError> {
    crate::identity::revoke(deps, cx, input).await
}

action!(
    UninstallAgent,
    "compute.servers.uninstall",
    "Uninstall a server's node agent over its link (decision 16): `dry_run` answers the plan and changes nothing. Workloads keep running unless `workloads` is `delete`. The agent removes what it and its installer recorded, then itself; the server stays listed until you remove it.",
    "compute:manage",
    true,
    server_schema(&json!({
        "workloads": { "type": "string", "enum": ["keep", "delete"], "description": "Keep the workloads running (default) or delete them" },
        "dry_run": { "type": "boolean", "description": "Answer the plan only" },
        "request": { "type": "string", "description": "An id of your own: asking again with it reads the same uninstall's state" }
    })),
    uninstall
);

/// Sends `agent.uninstall` and waits for its answer (the agent runs it as a task: the same key
/// is asked again until it ends, at most 60 s; after that the answer is the task's state).
async fn uninstall(deps: &Deps, cx: &ActionContext, input: &Value) -> Result<Value, OneError> {
    use ever_one_node_proto::{Answer, CommandError, CommandRequest, NodeDispatcher as _};
    let server = text(input, "server").ok_or_else(|| OneError::invalid("`server` is required"))?;
    owned(deps, cx, server).await?;
    let workloads = text(input, "workloads").unwrap_or("keep");
    if !matches!(workloads, "keep" | "delete") {
        return Err(OneError::invalid("`workloads` is `keep` or `delete`"));
    }
    let dry_run = input
        .get("dry_run")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let request = match text(input, "request") {
        Some(r) if r.len() <= 64 && r.chars().all(|c| c.is_ascii_alphanumeric() || c == '-') => {
            r.to_owned()
        }
        Some(_) => return Err(OneError::invalid("`request` is up to 64 of `A-Za-z0-9-`")),
        None => ulid::Ulid::new().to_string().to_lowercase(),
    };
    let key = format!(
        "uninstall:{server}:{workloads}:{}:{request}",
        if dry_run { "plan" } else { "run" }
    );
    let payload = json!({ "workloads": workloads, "dry_run": dry_run });
    if !dry_run {
        let mut tx = deps.pool.begin().await.map_err(pg)?;
        ever_one_audit::record(
            &mut tx,
            &ever_one_audit::Entry::new(&cx.principal, "compute.servers_uninstall_requested")
                .in_workspace(cx.workspace)
                .target(format!("server:{server}"))
                .data(json!({ "workloads": workloads, "request": request })),
        )
        .await
        .map_err(OneError::from)?;
        tx.commit().await.map_err(pg)?;
    }
    let dispatcher = crate::link::Dispatcher(deps.links.clone());
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(60);
    loop {
        let mut ask = CommandRequest::new(
            ever_one_node_proto::command::AGENT_UNINSTALL,
            payload.clone(),
            &key,
        );
        ask.principal = cx.principal.account().map(|a| a.to_string());
        match dispatcher.send(server, ask).await {
            Ok(Answer::Done { value, .. }) => {
                return Ok(json!({ "server": server, "request": request, "result": value }));
            }
            Ok(Answer::Running(task)) if tokio::time::Instant::now() < deadline => {
                let _ = task;
                tokio::time::sleep(std::time::Duration::from_millis(500)).await;
            }
            Ok(Answer::Running(task)) => {
                return Ok(json!({ "server": server, "request": request, "task": task }));
            }
            Err(CommandError::Unreachable(_)) => {
                return Err(OneError::Conflict(
                    "the server's agent is not linked: start it, or remove the agent on the host"
                        .into(),
                ));
            }
            Err(CommandError::Unsupported(_)) => {
                return Err(OneError::Conflict(
                    "the server's agent is older than `agent.uninstall`: update it first".into(),
                ));
            }
            Err(e) => return Err(OneError::Conflict(e.to_string())),
        }
    }
}

/// The SSH actions.
pub(crate) fn actions(deps: Option<&Deps>) -> Vec<Arc<dyn Action>> {
    vec![
        Arc::new(SetSsh(deps.cloned())),
        Arc::new(GetSsh(deps.cloned())),
        Arc::new(ForgetSshKey(deps.cloned())),
        Arc::new(Bootstrap(deps.cloned())),
        Arc::new(RotateSshKey(deps.cloned())),
        Arc::new(RevokeServer(deps.cloned())),
        Arc::new(UninstallAgent(deps.cloned())),
    ]
}

fn with_server(body: Value, server: String) -> Value {
    let mut input = match body {
        Value::Object(map) => map,
        _ => Map::new(),
    };
    input.insert("server".into(), Value::String(server));
    Value::Object(input)
}

async fn set_route(
    State(h): State<targets::Http>,
    CurrentPrincipal(p): CurrentPrincipal,
    Path(server): Path<String>,
    Json(body): Json<Value>,
) -> ApiResult<Json<Value>> {
    h.run(&p, "compute.servers.ssh.set", with_server(body, server))
        .await
        .map(Json)
}

async fn get_route(
    State(h): State<targets::Http>,
    CurrentPrincipal(p): CurrentPrincipal,
    Path(server): Path<String>,
) -> ApiResult<Json<Value>> {
    h.run(
        &p,
        "compute.servers.ssh.get",
        with_server(json!({}), server),
    )
    .await
    .map(Json)
}

async fn forget_route(
    State(h): State<targets::Http>,
    CurrentPrincipal(p): CurrentPrincipal,
    Path(server): Path<String>,
) -> ApiResult<Json<Value>> {
    h.run(
        &p,
        "compute.servers.ssh.forget_key",
        with_server(json!({}), server),
    )
    .await
    .map(Json)
}

async fn revoke_route(
    State(h): State<targets::Http>,
    CurrentPrincipal(p): CurrentPrincipal,
    Path(server): Path<String>,
) -> ApiResult<Json<Value>> {
    h.run(&p, "compute.servers.revoke", with_server(json!({}), server))
        .await
        .map(Json)
}

async fn uninstall_route(
    State(h): State<targets::Http>,
    CurrentPrincipal(p): CurrentPrincipal,
    Path(server): Path<String>,
    Json(body): Json<Value>,
) -> ApiResult<Json<Value>> {
    h.run(&p, "compute.servers.uninstall", with_server(body, server))
        .await
        .map(Json)
}

async fn rotate_route(
    State(h): State<targets::Http>,
    CurrentPrincipal(p): CurrentPrincipal,
    Path(server): Path<String>,
) -> ApiResult<(StatusCode, Json<Value>)> {
    let out = h
        .run(
            &p,
            "compute.servers.ssh.rotate",
            with_server(json!({}), server),
        )
        .await?;
    Ok((StatusCode::ACCEPTED, Json(out)))
}

async fn bootstrap_route(
    State(h): State<targets::Http>,
    CurrentPrincipal(p): CurrentPrincipal,
    Path(server): Path<String>,
) -> ApiResult<(StatusCode, Json<Value>)> {
    let out = h
        .run(
            &p,
            "compute.servers.bootstrap",
            with_server(json!({}), server),
        )
        .await?;
    Ok((StatusCode::ACCEPTED, Json(out)))
}

/// The SSH routes, to merge into the plugin's router.
pub(crate) fn router(h: targets::Http) -> Router {
    Router::new()
        .route(
            "/servers/{server}/ssh",
            axum::routing::get(get_route).put(set_route),
        )
        .route(
            "/servers/{server}/ssh/key",
            axum::routing::delete(forget_route),
        )
        .route(
            "/servers/{server}/ssh/rotate",
            axum::routing::post(rotate_route),
        )
        .route(
            "/servers/{server}/revoke",
            axum::routing::post(revoke_route),
        )
        .route(
            "/servers/{server}/uninstall",
            axum::routing::post(uninstall_route),
        )
        .route(
            "/servers/{server}/bootstrap",
            axum::routing::post(bootstrap_route),
        )
        .with_state(h)
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::{target_of, valid_fingerprint, valid_host, valid_user};

    #[test]
    fn only_well_formed_values_reach_the_ssh_client() {
        for host in [
            "203.0.113.10",
            "2001:db8::10",
            "node-1.example.com",
            "localhost",
        ] {
            assert!(valid_host(host), "{host}");
        }
        for host in [
            "",
            "a b",
            "$(reboot)",
            "`id`",
            "x;y",
            "-oProxyCommand=sh",
            "a..b",
            "host\nname",
            "'quoted'",
        ] {
            assert!(!valid_host(host), "{host:?}");
        }
        assert!(valid_user("root") && valid_user("deploy_1") && valid_user("ci-bot"));
        for user in ["", "Root", "a b", "$(id)", "-root", "x;y", "'u'"] {
            assert!(!valid_user(user), "{user:?}");
        }
        assert!(valid_fingerprint(
            "SHA256:nThbg6kXUpJWGl7E1IGOCspRomTxdCARLviKw6E5SY8"
        ));
        assert!(!valid_fingerprint("MD5:aa:bb") && !valid_fingerprint("SHA256:$(x)"));
    }

    #[test]
    fn a_target_has_defaults_and_at_most_one_jump() {
        let t = target_of(&json!({ "host": "203.0.113.10" })).unwrap();
        assert_eq!(
            (t.port, t.user.as_str(), t.jump.is_none()),
            (22, "root", true)
        );
        let t = target_of(&json!({ "host": "10.0.0.5", "port": 2222, "user": "deploy",
                                    "jump": { "host": "bastion.example.com" } }))
        .unwrap();
        assert_eq!(t.jump.unwrap().host, "bastion.example.com");
        assert!(
            target_of(&json!({ "host": "a", "jump": { "host": "b", "jump": { "host": "c" } } }))
                .is_err()
        );
        assert!(target_of(&json!({ "host": "a", "port": 0 })).is_err());
        assert!(target_of(&json!({ "host": "a", "port": 70000 })).is_err());
        assert!(target_of(&json!({})).is_err());
    }
}
