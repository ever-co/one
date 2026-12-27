//! Domain actions — the assistant's tools, `/v1/actions`, MCP and the CLI (`0 domains`).

use std::sync::Arc;

use async_trait::async_trait;
use ever_one_core::OneError;
use ever_one_plugin_api::actions::required_str;
use ever_one_plugin_api::{Action, ActionContext, Scoping};
use serde_json::{Value, json};

use crate::Deps;
use crate::ops::{self, Actor};

fn actor(cx: &ActionContext) -> Result<Actor, OneError> {
    Ok(Actor {
        principal: cx.principal.clone(),
        account: cx
            .principal
            .account()
            .ok_or_else(|| OneError::forbidden("sign in required"))?,
        workspace: cx.workspace,
    })
}

fn projects(input: &Value) -> Result<Vec<String>, OneError> {
    input
        .get("projects")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect()
        })
        .ok_or_else(|| OneError::invalid("`projects` is a list of project slugs"))
}

macro_rules! action {
    ($ty:ident, $name:literal, $desc:literal, $perm:literal, $destructive:literal, $schema:expr, |$deps:ident, $cx:ident, $input:ident| $body:block $(, $scoping:ident)?) => {
        pub(crate) struct $ty(pub(crate) Deps);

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
            $(
                fn scoping(&self) -> Scoping {
                    Scoping::$scoping
                }
            )?
            async fn run(&self, $cx: &ActionContext, $input: Value) -> Result<Value, OneError> {
                let $deps = &self.0;
                $body
            }
        }
    };
}

action!(
    List,
    "domains.list",
    "List the team's domains, their verification status and the projects they are attached to.",
    "domains:read",
    false,
    json!({ "type": "object", "properties": {}, "additionalProperties": false }),
    |deps, cx, _input| {
        let all = {
            let mut conn = deps.pool.acquire().await.map_err(ops::pg)?;
            ops::list(&mut conn, cx.workspace).await?
        };
        Ok(json!(
            ops::visible(deps, &cx.principal, cx.workspace, all).await?
        ))
    },
    Filtered
);

action!(
    Add,
    "domains.add",
    "Add a domain the team already owns; returns the DNS record that proves control.",
    "domains:write",
    false,
    json!({ "type": "object", "properties": {
        "name": { "type": "string" },
        "method": { "type": "string", "enum": ["dns-txt", "dns-cname"] }
    }, "required": ["name"], "additionalProperties": false }),
    |deps, cx, input| {
        let d = ops::add(
            deps,
            &actor(cx)?,
            required_str(&input, "name")?,
            input.get("method").and_then(Value::as_str),
        )
        .await?;
        Ok(json!(d))
    }
);

action!(
    Verify,
    "domains.verify",
    "Check a domain's DNS record now.",
    "domains:write",
    false,
    json!({ "type": "object", "properties": { "name": { "type": "string" } }, "required": ["name"], "additionalProperties": false }),
    |deps, cx, input| {
        Ok(json!(
            ops::verify(
                deps,
                &cx.principal,
                cx.workspace,
                required_str(&input, "name")?
            )
            .await?
        ))
    }
);

action!(
    SetTls,
    "domains.set-tls",
    "Set how a domain's hosts are served: `acme` (the default), or `upstream-terminated` behind a proxy (HTTP on 80 from its `trusted` ranges only; without them, the ranges of the proxy verification found in front of the name).",
    "domains:write",
    false,
    json!({ "type": "object", "properties": {
        "name": { "type": "string" },
        "mode": { "type": "string", "enum": ["acme", "upstream-terminated"] },
        "trusted": { "type": "array", "items": { "type": "string" }, "maxItems": 100 }
    }, "required": ["name", "mode"], "additionalProperties": false }),
    |deps, cx, input| {
        let trusted = match input.get("trusted") {
            None | Some(serde_json::Value::Null) => None,
            Some(v) => Some(
                serde_json::from_value::<Vec<String>>(v.clone())
                    .map_err(|_| OneError::invalid("`trusted` is a list of CIDRs"))?,
            ),
        };
        Ok(json!(
            ops::set_tls(
                deps,
                &actor(cx)?,
                required_str(&input, "name")?,
                required_str(&input, "mode")?,
                trusted,
            )
            .await?
        ))
    }
);

action!(
    Attach,
    "domains.attach",
    "Attach a verified domain to one or more projects (by slug).",
    "domains:write",
    false,
    json!({ "type": "object", "properties": {
        "name": { "type": "string" },
        "projects": { "type": "array", "items": { "type": "string" } }
    }, "required": ["name", "projects"], "additionalProperties": false }),
    |deps, cx, input| {
        let mirrored = ops::attach(
            deps,
            &actor(cx)?,
            required_str(&input, "name")?,
            &projects(&input)?,
        )
        .await?;
        Ok(json!({ "mirrored": mirrored }))
    }
);

action!(
    Detach,
    "domains.detach",
    "Detach a domain from projects (by slug); the sites stop answering on it.",
    "domains:write",
    true,
    json!({ "type": "object", "properties": {
        "name": { "type": "string" },
        "projects": { "type": "array", "items": { "type": "string" } }
    }, "required": ["name", "projects"], "additionalProperties": false }),
    |deps, cx, input| {
        let mirrored = ops::detach(
            deps,
            &actor(cx)?,
            required_str(&input, "name")?,
            &projects(&input)?,
        )
        .await?;
        Ok(json!({ "mirrored": mirrored }))
    }
);

action!(
    Remove,
    "domains.remove",
    "Remove a domain from the team (it must be detached from every project first).",
    "domains:write",
    true,
    json!({ "type": "object", "properties": { "name": { "type": "string" } }, "required": ["name"], "additionalProperties": false }),
    |deps, cx, input| {
        let name = required_str(&input, "name")?;
        ops::remove(deps, &actor(cx)?, name).await?;
        Ok(json!({ "removed": name }))
    }
);

action!(
    Bind,
    "domains.bind",
    "Bind a verified domain to a resource route, so the servers running the resource answer it (one host and path per route in the whole installation).",
    "domains:write",
    false,
    json!({ "type": "object", "properties": {
        "name": { "type": "string", "description": "The verified domain." },
        "resource": { "type": "string", "description": "The resource (res_…)." },
        "environment": { "type": "string", "description": "The environment (env_…)." },
        "route": { "type": "string", "description": "The route's name in the resource's spec." },
        "path": { "type": "string", "description": "The path prefix (/)." }
    }, "required": ["name", "resource", "environment", "route"], "additionalProperties": false }),
    |deps, cx, input| {
        let by = cx
            .principal
            .account()
            .map(|a| a.to_string())
            .unwrap_or_default();
        let bound = crate::names::bind(
            &deps.pool,
            deps.specs.as_ref(),
            cx.workspace,
            &by,
            &crate::names::BindRequest {
                host: required_str(&input, "name")?,
                path: input.get("path").and_then(Value::as_str).unwrap_or("/"),
                environment: required_str(&input, "environment")?,
                resource: required_str(&input, "resource")?,
                route: required_str(&input, "route")?,
            },
        )
        .await?;
        Ok(json!(bound))
    }
);

action!(
    Unbind,
    "domains.unbind",
    "Remove a domain's binding from a resource route.",
    "domains:write",
    true,
    json!({ "type": "object", "properties": { "binding": { "type": "string" } }, "required": ["binding"], "additionalProperties": false }),
    |deps, cx, input| {
        crate::names::unbind(&deps.pool, cx.workspace, required_str(&input, "binding")?).await?;
        Ok(json!({ "unbound": true }))
    }
);

action!(
    CertificateUpload,
    "domains.certificate-upload",
    "Upload a certificate for a verified domain of the team: its chain and key in PEM. Its servers use it instead of an ACME certificate.",
    "domains:write",
    false,
    json!({ "type": "object", "properties": {
        "host": { "type": "string", "description": "The verified domain it is for." },
        "chain_pem": { "type": "string", "description": "The certificate and its intermediates (PEM)." },
        "key_pem": { "type": "string", "writeOnly": true, "description": "The certificate's private key (PEM, PKCS#8 or EC)." }
    }, "required": ["host", "chain_pem", "key_pem"], "additionalProperties": false }),
    |deps, cx, input| {
        Ok(json!(
            crate::uploads::upload(
                deps,
                &actor(cx)?,
                required_str(&input, "host")?,
                required_str(&input, "chain_pem")?,
                required_str(&input, "key_pem")?,
            )
            .await?
        ))
    }
);

action!(
    CertificateRemove,
    "domains.certificate-remove",
    "Remove the certificate uploaded for a domain: its servers go back to ACME certificates.",
    "domains:write",
    true,
    json!({ "type": "object", "properties": { "host": { "type": "string" } }, "required": ["host"], "additionalProperties": false }),
    |deps, cx, input| {
        let host = required_str(&input, "host")?;
        crate::uploads::remove(deps, &actor(cx)?, host).await?;
        Ok(json!({ "removed": host }))
    }
);

action!(
    Certificates,
    "domains.certificates",
    "List the team's certificates: uploaded ones and those its servers obtained, by host, with when each ends.",
    "domains:read",
    false,
    json!({ "type": "object", "properties": {}, "additionalProperties": false }),
    |deps, cx, _input| {
        let all = crate::kept::list(&deps.pool, cx.workspace).await?;
        Ok(json!(all))
    }
);

action!(
    Bindings,
    "domains.bindings",
    "List the team's domain bindings to resource routes, of one resource when given.",
    "domains:read",
    false,
    json!({ "type": "object", "properties": { "resource": { "type": "string" } }, "additionalProperties": false }),
    |deps, cx, input| {
        Ok(json!(
            crate::names::bindings(
                &deps.pool,
                cx.workspace,
                input.get("resource").and_then(Value::as_str)
            )
            .await?
        ))
    }
);

action!(
    Routes,
    "domains.routes",
    "Show a resource's routes and the hosts each answers on servers: its generated host, the verified domains bound to it, and the hosts its spec names that are not served (with why).",
    "domains:read",
    false,
    json!({ "type": "object", "properties": { "resource": { "type": "string" } }, "required": ["resource"], "additionalProperties": false }),
    |deps, cx, input| {
        Ok(json!(
            crate::names::routes(deps, cx.workspace, required_str(&input, "resource")?).await?
        ))
    }
);

action!(
    Hsts,
    "domains.hsts",
    "Turn HSTS on or off for a domain: its hosts (and a wildcard's hosts) answer Strict-Transport-Security for a year, so browsers keep to HTTPS; the servers follow without a deploy.",
    "domains:write",
    false,
    json!({ "type": "object", "properties": {
        "name": { "type": "string", "description": "The domain." },
        "on": { "type": "boolean" }
    }, "required": ["name", "on"], "additionalProperties": false }),
    |deps, cx, input| {
        let on = input
            .get("on")
            .and_then(Value::as_bool)
            .ok_or_else(|| OneError::invalid("`on` is true or false"))?;
        Ok(json!(
            ops::set_hsts(deps, &actor(cx)?, required_str(&input, "name")?, on).await?
        ))
    }
);

action!(
    Redirect,
    "domains.redirect",
    "Set a domain's www/apex redirect: to-www sends every request to the domain's name on to www.<name>, to-apex sends www.<apex> on to the apex (a 308 with the same path), none serves the name as bound; the servers follow without a deploy.",
    "domains:write",
    false,
    json!({ "type": "object", "properties": {
        "name": { "type": "string", "description": "The domain." },
        "mode": { "type": "string", "enum": ["none", "to-www", "to-apex"] }
    }, "required": ["name", "mode"], "additionalProperties": false }),
    |deps, cx, input| {
        Ok(json!(
            ops::set_redirect(
                deps,
                &actor(cx)?,
                required_str(&input, "name")?,
                required_str(&input, "mode")?
            )
            .await?
        ))
    }
);

action!(
    MaintenanceFlag,
    "domains.maintenance",
    "Turn a resource's maintenance page on or off: while on, its routes (or the one named) answer every path but their public ones with a 503 maintenance page, without reaching the app; the servers follow without a deploy.",
    "domains:write",
    true,
    json!({ "type": "object", "properties": {
        "resource": { "type": "string", "description": "The resource (res_…)." },
        "route": { "type": "string", "description": "One route's name; every route of the resource when left out." },
        "on": { "type": "boolean", "description": "true shows the maintenance page, false takes it down." },
        "message": { "type": "string", "description": "One line for visitors (500 characters at most)." }
    }, "required": ["resource", "on"], "additionalProperties": false }),
    |deps, cx, input| {
        let on = input
            .get("on")
            .and_then(Value::as_bool)
            .ok_or_else(|| OneError::invalid("`on` is true or false"))?;
        crate::flags::set(
            deps,
            &actor(cx)?,
            &crate::flags::SetFlag {
                resource: required_str(&input, "resource")?,
                route: input.get("route").and_then(Value::as_str),
                on,
                message: input.get("message").and_then(Value::as_str),
            },
        )
        .await
    }
);

action!(
    DnsConnect,
    "domains.dns-connect",
    "Connect a DNS provider for one zone, so One writes the records it manages there (verification records now); the token needs DNS edit on that zone only and is never shown again.",
    "domains:write",
    false,
    json!({ "type": "object", "properties": {
        "provider": { "type": "string", "description": "The DNS provider." },
        "zone": { "type": "string", "description": "The zone's apex (acme.com)." },
        "token": { "type": "string", "writeOnly": true, "description": "A token that may edit the zone's DNS." }
    }, "required": ["provider", "zone", "token"], "additionalProperties": false }),
    |deps, cx, input| {
        Ok(json!(
            crate::dns::connect(
                deps,
                &actor(cx)?,
                required_str(&input, "provider")?,
                required_str(&input, "zone")?,
                required_str(&input, "token")?,
            )
            .await?
        ))
    }
);
action!(
    DnsProviders,
    "domains.dns-providers",
    "List the team's connected DNS zones and whether each is syncing.",
    "domains:read",
    false,
    json!({ "type": "object", "properties": {}, "additionalProperties": false }),
    |deps, cx, _input| {
        Ok(json!(
            crate::dns::connections(&deps.pool, cx.workspace).await?
        ))
    }
);
action!(
    DnsDisconnect,
    "domains.dns-disconnect",
    "Disconnect a DNS zone: the records One wrote there are removed, others are left alone.",
    "domains:write",
    true,
    json!({ "type": "object", "properties": { "connection": { "type": "string" } }, "required": ["connection"], "additionalProperties": false }),
    |deps, cx, input| {
        let id = required_str(&input, "connection")?;
        let left = crate::dns::disconnect(deps, &actor(cx)?, id).await?;
        Ok(json!({ "disconnected": id, "records_left": left }))
    }
);
action!(
    DnsRecords,
    "domains.dns-records",
    "The records One manages in a connected zone, and what became of each (written, waiting on a conflict, failed).",
    "domains:read",
    false,
    json!({ "type": "object", "properties": { "connection": { "type": "string" } }, "required": ["connection"], "additionalProperties": false }),
    |deps, cx, input| {
        Ok(json!(
            crate::dns::records(
                &deps.pool,
                cx.workspace,
                required_str(&input, "connection")?
            )
            .await?
        ))
    }
);
action!(
    DnsSync,
    "domains.dns-sync",
    "Sync a connected DNS zone now (it also syncs hourly and after each change).",
    "domains:write",
    false,
    json!({ "type": "object", "properties": { "connection": { "type": "string" } }, "required": ["connection"], "additionalProperties": false }),
    |deps, cx, input| {
        let id = required_str(&input, "connection")?;
        crate::dns::records(&deps.pool, cx.workspace, id).await?;
        Ok(json!(crate::dns::sync(deps, id).await?))
    }
);
action!(
    DnsReplace,
    "domains.dns-replace",
    "Confirm replacing a record someone else made that stands in the way of one One manages (recorded in the audit log); the next sync replaces it.",
    "domains:write",
    true,
    json!({ "type": "object", "properties": { "record": { "type": "string" } }, "required": ["record"], "additionalProperties": false }),
    |deps, cx, input| {
        Ok(json!(
            crate::dns::confirm_replace(deps, &actor(cx)?, required_str(&input, "record")?).await?
        ))
    }
);

/// All domain actions.
pub(crate) fn all(deps: &Deps) -> Vec<Arc<dyn Action>> {
    vec![
        Arc::new(List(deps.clone())),
        Arc::new(Add(deps.clone())),
        Arc::new(Verify(deps.clone())),
        Arc::new(SetTls(deps.clone())),
        Arc::new(Attach(deps.clone())),
        Arc::new(Detach(deps.clone())),
        Arc::new(Remove(deps.clone())),
        Arc::new(Bind(deps.clone())),
        Arc::new(Unbind(deps.clone())),
        Arc::new(Bindings(deps.clone())),
        Arc::new(CertificateUpload(deps.clone())),
        Arc::new(CertificateRemove(deps.clone())),
        Arc::new(Certificates(deps.clone())),
        Arc::new(Routes(deps.clone())),
        Arc::new(MaintenanceFlag(deps.clone())),
        Arc::new(Hsts(deps.clone())),
        Arc::new(Redirect(deps.clone())),
        Arc::new(DnsConnect(deps.clone())),
        Arc::new(DnsProviders(deps.clone())),
        Arc::new(DnsDisconnect(deps.clone())),
        Arc::new(DnsRecords(deps.clone())),
        Arc::new(DnsSync(deps.clone())),
        Arc::new(DnsReplace(deps.clone())),
    ]
}
