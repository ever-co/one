//! Source actions (spec 029 / H08 decision 29) — the assistant's tools, `/v1/actions`
//! (`ever-one sources …`), MCP, and the routes under `/v1/sources`.

use std::sync::Arc;

use async_trait::async_trait;
use ever_one_core::OneError;
use ever_one_plugin_api::actions::required_str;
use ever_one_plugin_api::{Action, ActionContext};
use ever_one_vcs_api::source::TREE_LIMIT_MAX;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};

use crate::Deps;
use crate::connections::{self, host_error, repo_ref};
use crate::ops::Actor;

pub(crate) fn actor(cx: &ActionContext) -> Actor {
    Actor {
        principal: cx.principal.clone(),
        account: cx.principal.account(),
        workspace: cx.workspace,
    }
}

fn parse<T: DeserializeOwned>(input: Value) -> Result<T, OneError> {
    serde_json::from_value(input).map_err(|e| OneError::invalid(format!("invalid-input: {e}")))
}

fn to_json<T: serde::Serialize>(value: &T) -> Result<Value, OneError> {
    serde_json::to_value(value).map_err(OneError::internal)
}

fn page_of(input: &Value) -> u32 {
    input
        .get("page")
        .and_then(Value::as_u64)
        .and_then(|p| u32::try_from(p).ok())
        .unwrap_or(1)
        .max(1)
}

macro_rules! action {
    ($ty:ident, $name:literal, $desc:literal, $perm:literal, $destructive:literal, $schema:expr, |$deps:ident, $cx:ident, $input:ident| $body:expr $(, object = |$sd:ident, $scx:ident, $sin:ident| $scope:expr)? $(, shown_once = [$($shown:literal),+ $(,)?])?) => {
        pub(crate) struct $ty(pub(crate) Option<Deps>);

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
                fn shown_once(&self) -> &'static [&'static str] {
                    &[$($shown),+]
                }
            )?
            $(
                fn scoping(&self) -> ever_one_plugin_api::Scoping {
                    ever_one_plugin_api::Scoping::Object
                }
                async fn object_scope(
                    &self,
                    $scx: &ActionContext,
                    $sin: &Value,
                ) -> Result<ever_one_core::AccessScope, OneError> {
                    let $sd = self.0.as_ref().ok_or_else(|| {
                        OneError::NotConfigured("the sources plugin is not started".into())
                    })?;
                    $scope
                }
            )?
            async fn run(&self, $cx: &ActionContext, $input: Value) -> Result<Value, OneError> {
                let $deps = self.0.as_ref().ok_or_else(|| {
                    OneError::NotConfigured("the sources plugin is not started".into())
                })?;
                $body
            }
        }
    };
}

fn connection_prop() -> Value {
    json!({ "type": "string", "description": "The connection's id (con_…)", "pattern": "^con_[0-9A-HJKMNP-TV-Z]{26}$" })
}

fn repo_prop() -> Value {
    json!({ "type": "string", "minLength": 3, "maxLength": 512, "description": "owner/name (GitLab groups nest)" })
}

action!(
    ListConnections,
    "sources.connections",
    "List the workspace's connections to Git hosts (host, kind, label, status; never a credential).",
    "sources:read",
    false,
    json!({ "type": "object", "properties": {}, "additionalProperties": false }),
    |deps, cx, _input| to_json(&connections::list(deps, &actor(cx)).await?)
);

action!(
    Connect,
    "sources.connect",
    "Link a Git host to the workspace: an app installation (installation), an access token (token), a user and password (basic), an SSH key the platform generates for a Git server (ssh_key: add the public key it answers to the server), the workspace's OAuth application on a Gitea or Forgejo instance (oauth_app: then a person authorizes it with sources.authorize) or public repositories only (none). The host must prove the link; an SSH server's host key is pinned on this first contact.",
    "sources:manage",
    false,
    json!({ "type": "object", "properties": {
        "host": { "type": "string", "minLength": 1, "maxLength": 32, "description": "The Git host provider (github, gitlab, …)" },
        "kind": { "type": "string", "enum": ["installation", "token", "basic", "ssh_key", "oauth_app", "none"] },
        "client_id": { "type": "string", "maxLength": 200, "description": "oauth_app: the application's client id" },
        "client_secret": { "type": "string", "maxLength": 4096, "writeOnly": true, "description": "oauth_app: the application's client secret; stored sealed, never shown again" },
        "label": { "type": "string", "maxLength": 200 },
        "installation": { "type": "string", "maxLength": 64, "description": "The app installation's id (kind installation)" },
        "app": { "type": "string", "maxLength": 40, "description": "kind installation: the workspace's own App it belongs to (happ_…; the platform's App when absent)" },
        "token": { "type": "string", "maxLength": 4096, "writeOnly": true, "description": "The access token (kind token); stored sealed, never shown again" },
        "user": { "type": "string", "maxLength": 200 },
        "password": { "type": "string", "maxLength": 4096, "writeOnly": true },
        "base_url": { "type": "string", "maxLength": 300, "description": "A self-managed instance's address" },
        "internal_url": { "type": "string", "maxLength": 300, "description": "The address builders on a private network clone through" },
        "host_key": { "type": "string", "maxLength": 1000, "description": "ssh_key: the server's host key you checked (SHA256:… or an ssh-ed25519 line); taken on first contact when absent" },
        "request_key": crate::request_keys::schema()
    }, "required": ["host", "kind"], "additionalProperties": false }),
    |deps, cx, input| to_json(&connections::connect(deps, &actor(cx), parse(input)?).await?)
);

action!(
    ConnectPublic,
    "sources.connect_public",
    "Make sure the workspace can read public repositories of a Git host: answers its public connection (kind none: no credential, public repositories only), made when it has none. Two calls at once make one. Needs no credential, so a member may (deploying a public repository).",
    "sources:write",
    false,
    json!({ "type": "object", "properties": {
        "host": { "type": "string", "minLength": 1, "maxLength": 32, "description": "The Git host provider (github, gitlab, …)" },
        "request_key": crate::request_keys::schema()
    }, "required": ["host"], "additionalProperties": false }),
    |deps, cx, input| {
        let (row, reused) = connections::connect_public(
            deps,
            &actor(cx),
            required_str(&input, "host")?,
            input
                .get("request_key")
                .and_then(Value::as_str)
                .map(str::to_owned),
        )
        .await?;
        let mut out = to_json(&row)?;
        out["reused"] = json!(reused);
        Ok(out)
    }
);

action!(
    Disconnect,
    "sources.disconnect",
    "Unlink a connection no resource source uses; its sealed credential is erased.",
    "sources:manage",
    true,
    json!({ "type": "object", "properties": { "connection": connection_prop() },
            "required": ["connection"], "additionalProperties": false }),
    |deps, cx, input| {
        let row =
            connections::disconnect(deps, &actor(cx), required_str(&input, "connection")?).await?;
        Ok(json!({ "deleted": row.id, "host": row.host, "label": row.label }))
    }
);

action!(
    AcceptHostKey,
    "sources.accept_host_key",
    "Accept the new SSH host key of a connection's server, after checking its fingerprint with the server's administrator: until then every read and poll through the connection is refused (host-key-changed).",
    "sources:manage",
    false,
    json!({ "type": "object", "properties": {
        "connection": connection_prop(),
        "fingerprint": { "type": "string", "minLength": 8, "maxLength": 100, "description": "The fingerprint you checked (SHA256:…)" }
    }, "required": ["connection", "fingerprint"], "additionalProperties": false }),
    |deps, cx, input| to_json(
        &connections::accept_host_key(
            deps,
            &actor(cx),
            required_str(&input, "connection")?,
            required_str(&input, "fingerprint")?
        )
        .await?
    )
);

action!(
    Authorize,
    "sources.authorize",
    "Start authorizing an oauth_app connection's application: answers the host's page (url) for the person to open in a browser, signed in to this workspace; the host sends them back to redirect_uri (register it with the application), and the connection works from then on. Also reconnects a connection whose grant the host stopped renewing.",
    "sources:manage",
    false,
    json!({ "type": "object", "properties": {
        "connection": connection_prop(),
        "redirect": { "type": "string", "maxLength": 500, "description": "A path of this installation to land on afterwards (the connections page by default)" }
    }, "required": ["connection"], "additionalProperties": false }),
    |deps, cx, input| crate::oauth::authorize(
        deps,
        &actor(cx),
        required_str(&input, "connection")?,
        input.get("redirect").and_then(Value::as_str)
    )
    .await
);

fn app_prop() -> Value {
    json!({ "type": "string", "description": "The App's id (happ_…)", "pattern": "^happ_[0-9A-HJKMNP-TV-Z]{26}$" })
}

action!(
    AppRegister,
    "sources.app_register",
    "Register the workspace's own App on a Git host (GitHub: github.com or a GitHub Enterprise Server at web_base) through the host's manifest flow, for organizations that will not install the platform's App: answers the form a browser posts to the host (post_url, with manifest as its `manifest` field), signed in to this workspace; the host sends the person back and the App's secrets are kept sealed.",
    "sources:manage",
    false,
    json!({ "type": "object", "properties": {
        "host": { "type": "string", "minLength": 1, "maxLength": 32, "description": "The Git host provider (github)" },
        "name": { "type": "string", "maxLength": 34, "description": "The App's name on the host (unique there)" },
        "web_base": { "type": "string", "maxLength": 300, "description": "A GitHub Enterprise Server's address" },
        "organization": { "type": "string", "maxLength": 39, "description": "The organization that will own the App (your own account when absent)" },
        "redirect": { "type": "string", "maxLength": 500, "description": "A path of this installation to land on afterwards" }
    }, "required": ["host"], "additionalProperties": false }),
    |deps, cx, input| crate::apps::register(deps, &actor(cx), parse(input)?).await
);

action!(
    Apps,
    "sources.apps",
    "List the workspace's own Git host Apps (host, name, owner, status, where to install each; never a secret).",
    "sources:read",
    false,
    json!({ "type": "object", "properties": {}, "additionalProperties": false }),
    |deps, cx, _input| crate::apps::list(deps, &actor(cx)).await
);

action!(
    AppRemove,
    "sources.app_remove",
    "Forget one of the workspace's own Apps and erase its secrets; its webhooks are refused from then on (delete it on the host too).",
    "sources:manage",
    true,
    json!({ "type": "object", "properties": { "app": app_prop() },
            "required": ["app"], "additionalProperties": false }),
    |deps, cx, input| crate::apps::remove(deps, &actor(cx), required_str(&input, "app")?).await
);

action!(
    Repos,
    "sources.repos",
    "Search the repositories a connection can read (by name), newest activity first.",
    "sources:read",
    false,
    json!({ "type": "object", "properties": {
        "connection": connection_prop(),
        "query": { "type": "string", "maxLength": 200 },
        "page": { "type": "integer", "minimum": 1, "maximum": 1000 }
    }, "required": ["connection"], "additionalProperties": false }),
    |deps, cx, input| {
        let (_, provider, scx) =
            connections::load(deps, cx.workspace, required_str(&input, "connection")?).await?;
        let query = input
            .get("query")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|q| !q.is_empty());
        to_json(
            &provider
                .source_repos(&scx, query, page_of(&input))
                .await
                .map_err(host_error)?,
        )
    }
);

action!(
    Branches,
    "sources.branches",
    "List a repository's branches with their heads, through a connection.",
    "sources:read",
    false,
    json!({ "type": "object", "properties": { "connection": connection_prop(), "repo": repo_prop() },
            "required": ["connection", "repo"], "additionalProperties": false }),
    |deps, cx, input| {
        let (row, provider, scx) =
            connections::load(deps, cx.workspace, required_str(&input, "connection")?).await?;
        let repo = repo_ref(&row.host, required_str(&input, "repo")?)?;
        to_json(
            &provider
                .source_branches(&scx, &repo)
                .await
                .map_err(host_error)?,
        )
    }
);

action!(
    Tags,
    "sources.tags",
    "List a repository's tags with their commits, newest first, through a connection.",
    "sources:read",
    false,
    json!({ "type": "object", "properties": {
        "connection": connection_prop(), "repo": repo_prop(),
        "page": { "type": "integer", "minimum": 1, "maximum": 1000 }
    }, "required": ["connection", "repo"], "additionalProperties": false }),
    |deps, cx, input| {
        let (row, provider, scx) =
            connections::load(deps, cx.workspace, required_str(&input, "connection")?).await?;
        let repo = repo_ref(&row.host, required_str(&input, "repo")?)?;
        to_json(
            &provider
                .tags(&scx, &repo, page_of(&input))
                .await
                .map_err(host_error)?,
        )
    }
);

action!(
    Tree,
    "sources.tree",
    "List a repository's files and directories under a path at a ref (branch, tag or commit), through a connection.",
    "sources:read",
    false,
    json!({ "type": "object", "properties": {
        "connection": connection_prop(), "repo": repo_prop(),
        "ref": { "type": "string", "minLength": 1, "maxLength": 255, "description": "A branch, tag (refs/tags/v1) or commit" },
        "path": { "type": "string", "maxLength": 512 },
        "limit": { "type": "integer", "minimum": 1, "maximum": 20000 }
    }, "required": ["connection", "repo", "ref"], "additionalProperties": false }),
    |deps, cx, input| {
        let (row, provider, scx) =
            connections::load(deps, cx.workspace, required_str(&input, "connection")?).await?;
        let repo = repo_ref(&row.host, required_str(&input, "repo")?)?;
        let git_ref = required_str(&input, "ref")?;
        if ever_one_deploy_api::PreviewRef::parse(git_ref).is_none() {
            return Err(OneError::invalid("invalid-ref: not a ref Git accepts"));
        }
        let path = input
            .get("path")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim_matches('/');
        if path.split('/').any(|s| s == "..") {
            return Err(OneError::invalid(
                "invalid-path: `..` leaves the repository",
            ));
        }
        let limit = input
            .get("limit")
            .and_then(Value::as_u64)
            .and_then(|l| usize::try_from(l).ok())
            .unwrap_or(1000)
            .min(TREE_LIMIT_MAX);
        to_json(
            &provider
                .list_tree(&scx, &repo, git_ref, path, limit)
                .await
                .map_err(host_error)?,
        )
    }
);

action!(
    CheckBinding,
    "sources.check",
    "Show a resource's Git source and its health (last commit seen, last event, connection), checked against the host now.",
    "sources:read",
    false,
    json!({ "type": "object", "properties": {
        "resource": { "type": "string", "description": "The resource's id (res_…)" }
    }, "required": ["resource"], "additionalProperties": false }),
    |deps, cx, input| crate::resolver::check(deps, &actor(cx), required_str(&input, "resource")?)
        .await,
    object = |deps, cx, input| crate::scope::resource(
        deps,
        cx.workspace,
        required_str(input, "resource")?
    )
    .await
);

fn resource_schema() -> Value {
    json!({ "type": "object", "properties": {
        "resource": { "type": "string", "description": "The resource's id (res_…)" }
    }, "required": ["resource"], "additionalProperties": false })
}

action!(
    HookCreate,
    "sources.hook_create",
    "Create a resource's generic webhook: a URL a Git server calls after a push (with the secret as X-Ever-Token, or an X-Ever-Signature-256 HMAC of the body). A valid call only makes the platform look at the repository now. The secret is shown this once.",
    "sources:write",
    false,
    resource_schema(),
    |deps, cx, input| crate::webhooks::create_or_rotate(
        deps,
        &actor(cx),
        required_str(&input, "resource")?,
        false
    )
    .await,
    object = |deps, cx, input| crate::scope::resource(
        deps,
        cx.workspace,
        required_str(input, "resource")?
    )
    .await,
    // The secret answered is issued here and never shown again.
    shown_once = ["/secret"]
);

action!(
    HookRotate,
    "sources.hook_rotate",
    "Replace the secret of a resource's generic webhook (the old one stops working, a block is lifted). The new secret is shown this once.",
    "sources:write",
    true,
    resource_schema(),
    |deps, cx, input| crate::webhooks::create_or_rotate(
        deps,
        &actor(cx),
        required_str(&input, "resource")?,
        true
    )
    .await,
    object = |deps, cx, input| crate::scope::resource(
        deps,
        cx.workspace,
        required_str(input, "resource")?
    )
    .await,
    // The secret answered is issued here and never shown again.
    shown_once = ["/secret"]
);

action!(
    ImageHookCreate,
    "sources.image_hook_create",
    "Give a resource whose source tracks an image a plain webhook URL for its registry: a call makes the watch look at the registry at once (the registry stays the source of truth). The URL carries a fresh token, shown this once; a new one replaces the old.",
    "sources:write",
    true,
    resource_schema(),
    |deps, cx, input| crate::images::hook_create(
        deps,
        &actor(cx),
        required_str(&input, "resource")?
    )
    .await,
    object = |deps, cx, input| crate::scope::resource(
        deps,
        cx.workspace,
        required_str(input, "resource")?
    )
    .await,
    // The URL carries a token issued here and never shown again.
    shown_once = ["/url"]
);

fn upload_schema() -> Value {
    json!({ "type": "object", "properties": {
        "upload": { "type": "string", "description": "The upload's id (upl_…)", "pattern": "^upl_[0-9A-HJKMNP-TV-Z]{26}$" }
    }, "required": ["upload"], "additionalProperties": false })
}

action!(
    StartUpload,
    "sources.upload",
    "Start uploading a source archive (.zip, .tar, .tar.gz or .tar.zst) of a declared size for a resource: answers where to PUT it (a presigned storage URL up to 500 MiB, or the platform's own address up to 100 MiB). Once it is validated, set the resource's source to { kind: upload, upload_id }.",
    "sources:write",
    false,
    json!({ "type": "object", "properties": {
        "resource": { "type": "string", "description": "The resource's id (res_…)" },
        "size_bytes": { "type": "integer", "minimum": 1, "maximum": crate::uploads::PRESIGNED_MAX, "description": "The archive's exact size" }
    }, "required": ["resource", "size_bytes"], "additionalProperties": false }),
    |deps, cx, input| {
        let size = input
            .get("size_bytes")
            .and_then(Value::as_u64)
            .ok_or_else(|| OneError::invalid("invalid-input: size_bytes"))?;
        crate::uploads::start(deps, &actor(cx), required_str(&input, "resource")?, size).await
    },
    object = |deps, cx, input| crate::scope::resource(
        deps,
        cx.workspace,
        required_str(input, "resource")?
    )
    .await
);

action!(
    CompleteUpload,
    "sources.upload_complete",
    "Say a presigned upload's bytes are in storage: the archive is checked and normalised (a traversal, an escaping link, a device file, too many entries, too much content or a compression bomb refuses it by name).",
    "sources:write",
    false,
    upload_schema(),
    |deps, cx, input| crate::uploads::complete(deps, &actor(cx), required_str(&input, "upload")?)
        .await,
    object =
        |deps, cx, input| crate::scope::upload(deps, cx.workspace, required_str(input, "upload")?)
            .await
);

action!(
    GetUpload,
    "sources.upload_get",
    "Show an upload: its status (receiving, validating, ready, refused with the reason, expired), size, SHA-256 and entries.",
    "sources:read",
    false,
    upload_schema(),
    |deps, cx, input| crate::uploads::show(deps, cx.workspace, required_str(&input, "upload")?)
        .await,
    object =
        |deps, cx, input| crate::scope::upload(deps, cx.workspace, required_str(input, "upload")?)
            .await
);

action!(
    ListUploads,
    "sources.uploads",
    "List a resource's latest uploads, newest first.",
    "sources:read",
    false,
    resource_schema(),
    |deps, cx, input| crate::uploads::list(deps, cx.workspace, required_str(&input, "resource")?)
        .await,
    object = |deps, cx, input| crate::scope::resource(
        deps,
        cx.workspace,
        required_str(input, "resource")?
    )
    .await
);

/// Every action of the plugin.
pub(crate) fn all(deps: &Deps) -> Vec<Arc<dyn Action>> {
    with(Some(deps))
}

/// The actions' descriptions without a running plugin (the `OpenAPI` document of an unstarted
/// build): running one answers "not started".
pub(crate) fn described() -> Vec<Arc<dyn Action>> {
    with(None)
}

fn with(deps: Option<&Deps>) -> Vec<Arc<dyn Action>> {
    let d = || deps.cloned();
    vec![
        Arc::new(ListConnections(d())),
        Arc::new(Connect(d())),
        Arc::new(ConnectPublic(d())),
        Arc::new(Disconnect(d())),
        Arc::new(AcceptHostKey(d())),
        Arc::new(Authorize(d())),
        Arc::new(AppRegister(d())),
        Arc::new(Apps(d())),
        Arc::new(AppRemove(d())),
        Arc::new(ImageHookCreate(d())),
        Arc::new(Repos(d())),
        Arc::new(Branches(d())),
        Arc::new(Tags(d())),
        Arc::new(Tree(d())),
        Arc::new(CheckBinding(d())),
        Arc::new(HookCreate(d())),
        Arc::new(HookRotate(d())),
        Arc::new(StartUpload(d())),
        Arc::new(CompleteUpload(d())),
        Arc::new(GetUpload(d())),
        Arc::new(ListUploads(d())),
    ]
}
