//! The README the render writes beside each environment's objects: what runs, the configuration
//! and its precedence, and the steps the render cannot do (the pull secret, the Postgres role,
//! the OpenBao path, the sign-in client, DNS and the gate, the Argo CD merge).

use std::collections::BTreeMap;
use std::fmt::Write as _;

use super::manifest::{AppManifest, DatabaseMode, Env, Pooler};
use super::render::{Repo, config_name, pooled_url_key, secret_name, served_hosts};

fn code(text: &str) -> String {
    format!("`{text}`")
}

fn list(items: &[String]) -> String {
    items.join(", ")
}

/// The README of `env`, whose image roles run `images`. Production's names the repositories, not the
/// digests: a release changes a digest in the Deployments, and nothing else.
#[must_use]
#[allow(clippy::too_many_lines, reason = "one document, written top to bottom")]
pub fn readme(app: &AppManifest, env: Env, repo: &Repo, images: &BTreeMap<&str, String>) -> String {
    let ns = app.namespace(env);
    let prod = env == Env::Prod;
    // What the pods run, as the README writes it.
    let image = |role: &str| {
        if prod {
            app.images.get(role).cloned().unwrap_or_default()
        } else {
            images.get(role).cloned().unwrap_or_default()
        }
    };
    let mut out = String::new();
    let _ = writeln!(out, "# {ns}\n");
    let tagged = if prod {
        ". Its images are pinned by digest, and nothing updates them by\n\
         itself: see \"Release\" below"
            .to_owned()
    } else {
        format!(" as `:{env}` (CI also pushes `:sha-<sha>`, which nothing deploys)")
    };
    let _ = writeln!(
        out,
        "**{}** (`{}`, {}) as an Ever One App, environment `{env}`: namespace `{ns}`, built from\n\
         branch `{}`{tagged}.\n",
        app.name,
        app.repo,
        app.license,
        env.branch(),
    );
    let _ = writeln!(
        out,
        "Rendered by `ever-one apps render` (Ever One spec 021) from the app manifest. Change the\n\
         manifest and render again; {}.\n",
        if prod {
            "by hand, change only the image digests"
        } else {
            "do not edit these files by hand"
        }
    );

    // ── what runs ───────────────────────────────────────────────────────────
    let _ = writeln!(out, "## What runs\n");
    let _ = writeln!(out, "| Process | Image | Replicas | Ports | Arguments |");
    let _ = writeln!(out, "|---|---|---|---|---|");
    for process in &app.processes {
        let ports: Vec<String> = process
            .ports
            .iter()
            .map(|p| format!("`{}` {}", p.name, p.port))
            .collect();
        let mut argv = process.command.clone().unwrap_or_default();
        argv.extend(process.args.iter().cloned());
        let _ = writeln!(
            out,
            "| `{}` | `{}` | {} | {} | {} |",
            process.name,
            image(&process.image),
            process.replicas.get(env),
            if ports.is_empty() {
                "none".to_owned()
            } else {
                list(&ports)
            },
            if argv.is_empty() {
                "(the image's)".to_owned()
            } else {
                code(&argv.join(" "))
            },
        );
    }
    let served: Vec<_> = app.served_routes(env).collect();
    if !served.is_empty() {
        let _ = writeln!(out, "\n| Route | Host | Path | To | Notes |");
        let _ = writeln!(out, "|---|---|---|---|---|");
        for (route, host) in &served {
            let mut notes = Vec::new();
            if route.sse {
                notes.push("SSE: proxy buffering off, HTTP/1.1, 3600 s timeouts".to_owned());
            } else {
                notes.push(format!(
                    "body limit {}",
                    route.body_limit.as_deref().unwrap_or("10m")
                ));
            }
            if !route.public_paths.is_empty() {
                let paths: Vec<String> = route.public_paths.iter().map(|p| code(p)).collect();
                notes.push(format!("outside the gate: {}", list(&paths)));
            }
            let _ = writeln!(
                out,
                "| `{}` | `{host}` | `{}` | `{}:{}` | {} |",
                route.name,
                route.path,
                route.process,
                route.port,
                notes.join("; "),
            );
        }
    }
    let planned: Vec<String> = app
        .routes
        .iter()
        .filter(|r| r.planned)
        .map(|r| {
            let hosts: Vec<String> = Env::ALL
                .iter()
                .filter_map(|e| r.host.get(*e).map(|h| format!("{e} `{h}`")))
                .collect();
            format!("`{}` ({})", r.name, list(&hosts))
        })
        .collect();
    if !planned.is_empty() {
        let _ = writeln!(out, "\nPlanned, not rendered yet: {}.", list(&planned));
    }

    // ── release ─────────────────────────────────────────────────────────────
    if prod {
        let deploys: Vec<String> = app
            .processes
            .iter()
            .map(|p| format!("`deploy-{}.json`", p.name))
            .collect();
        let _ = writeln!(
            out,
            "\n## Release\n\n\
             A release is one reviewed commit that changes an image's digest in the Deployment of every\n\
             process that runs it ({}). Edit it there, or render again with\n\
             `--digest <image role>=sha256:<digest>`. A render without `--digest` keeps the digests it finds\n\
             here. The Argo CD Application has no Image Updater annotation, so nothing else moves\n\
             production.\n\n\
             While this folder holds `.argocd-source-{ns}.yaml`, Argo CD applies the digests in it over the\n\
             Deployments': change them in that file and render again, or delete it once the Deployments carry\n\
             the same image references (the pods do not roll).",
            list(&deploys),
        );
    }

    // ── configuration ───────────────────────────────────────────────────────
    let _ = writeln!(out, "\n## Configuration and precedence\n");
    let config = app.env.resolved(env);
    if config.is_empty() {
        let _ = writeln!(out, "No ConfigMap: the manifest sets no configuration.\n");
    } else {
        let _ = writeln!(out, "ConfigMap `{}`:\n", config_name(app));
        let _ = writeln!(out, "| Key | Value |");
        let _ = writeln!(out, "|---|---|");
        for (key, value) in &config {
            let _ = writeln!(out, "| `{key}` | `{value}` |");
        }
        let _ = writeln!(out);
    }
    if let Some(secrets) = &app.secrets {
        let _ = writeln!(
            out,
            "Secret `{}` is an ExternalSecret of every key at the OpenBao path (refresh {}).",
            secret_name(app),
            secrets.refresh.as_deref().unwrap_or("1h"),
        );
    }
    let _ = writeln!(
        out,
        "`envFrom` is `[secretRef, configMapRef]`: on a duplicate key the ConfigMap wins over the\n\
         Secret, and the container's `env` wins over both."
    );
    for process in &app.processes {
        let mut pinned: Vec<String> = process.env.keys().map(|k| code(k)).collect();
        if let (Some(db), Some(key)) = (&app.database, pooled_url_key(app)) {
            pinned.push(format!("`{}` (from `{key}`)", db.url_key()));
        }
        if !pinned.is_empty() {
            let _ = writeln!(out, "Pinned on `{}`: {}.", process.name, list(&pinned));
        }
    }

    // ── hand steps ──────────────────────────────────────────────────────────
    let _ = writeln!(out, "\n## Steps left to do by hand\n");
    let _ = writeln!(
        out,
        "Agree the change with the cluster's operators before applying it.\n"
    );
    let mut step = 0;
    let mut next = || {
        step += 1;
        step
    };
    let images: Vec<String> = app.images.keys().map(|role| code(&image(role))).collect();
    let _ = writeln!(
        out,
        "{}. **Images.** {} must exist{}: the `{}` build of `{}` pushes {} (run the\n   \
         repository's image build for that branch). Until then the pods sit in `ImagePullBackOff`,\n   \
         which is harmless.",
        next(),
        list(&images),
        if prod { " at the pinned digest" } else { "" },
        env.branch(),
        app.repo,
        if prod { "it" } else { "the tag" },
    );
    let _ = writeln!(
        out,
        "{}. **Pull secret `ghcr-pull`** in namespace `{ns}`, with read access to the private images.\n   \
         The first sync creates the namespace (`CreateNamespace=true`); add the secret after it and\n   \
         the pods retry.{}",
        next(),
        if prod {
            ""
        } else {
            " The Image Updater polls with a registry credential of its own, which must\n   \
             read the images too."
        },
    );
    if let Some(db) = &app.database {
        let name = db.name.get(env);
        let owner = db.owner(env);
        match db.mode {
            DatabaseMode::SharedCluster => {
                let _ = writeln!(
                    out,
                    "{}. **Postgres role `{owner}`** on CNPG cluster `{}` (namespace `databases`), before the\n   \
                     `databases` Application is synced (a CNPG `Database` does not create its owner):\n\n   \
                     ```sql\n   \
                     CREATE ROLE {owner} LOGIN NOSUPERUSER NOCREATEDB NOCREATEROLE NOREPLICATION NOBYPASSRLS\n     \
                     CONNECTION LIMIT 20 PASSWORD '<generated>';\n   \
                     ```\n\n   \
                     Then sync `databases` (manual sync, prune off): `apps/databases/database-{ns}.json`\n   \
                     creates database `{name}` owned by `{owner}` (reclaim `retain`). As the owner, the role\n   \
                     creates its own schemas; the password goes only into OpenBao.",
                    next(),
                    db.cluster(),
                );
            }
            DatabaseMode::OwnCluster => {
                let _ = writeln!(
                    out,
                    "{}. **CNPG cluster `{}`** of the app's own, with database `{name}` owned by `{owner}`:\n   \
                     create it by hand (spec 021 renders no `Cluster` yet).",
                    next(),
                    db.cluster(),
                );
            }
        }
    }
    if let Some(secrets) = &app.secrets {
        let _ = writeln!(
            out,
            "{}. **OpenBao KV path `{}`.** Every key there lands in Secret `{}`. Expected:",
            next(),
            secrets.path.get(env),
            secret_name(app),
        );
        for key in &secrets.keys {
            let mut note = String::new();
            if let Some(db) = &app.database
                && db.url_key() == key
            {
                let host = match db.mode {
                    DatabaseMode::SharedCluster => format!("{}-rw.databases.svc", db.cluster()),
                    DatabaseMode::OwnCluster => format!("{}-rw.<namespace>.svc", db.cluster()),
                };
                let _ = write!(
                    note,
                    " = `postgres://{owner}:<password>@{host}:5432/{name}`",
                    owner = db.owner(env),
                    name = db.name.get(env),
                );
                if let Some(pooled) = pooled_url_key(app) {
                    let which = if db.pooler() == Pooler::Transaction {
                        "transaction pooler's (no session advisory locks through it)"
                    } else {
                        "session pooler's"
                    };
                    let _ = write!(
                        note,
                        ".\n     The ExternalSecret derives `{pooled}`, the {which} URL, from it, and the\n     \
                         pods receive that as `{key}`."
                    );
                }
            }
            if let Some(identity) = &app.identity
                && identity.secret_key.as_deref() == Some(key.as_str())
            {
                let _ = write!(
                    note,
                    ": the secret of the Rauthy client `{}`",
                    identity.client_id.get(env)
                );
            }
            let _ = writeln!(out, "   - `{key}`{note}");
        }
    }
    if let Some(identity) = &app.identity {
        let _ = writeln!(
            out,
            "{}. **Rauthy client `{}`** on `{}`, with the redirect URIs:",
            next(),
            identity.client_id.get(env),
            identity.issuer,
        );
        for redirect in &identity.redirects {
            if let Some(host) = app.route(&redirect.route).and_then(|r| r.host.get(env)) {
                let _ = writeln!(out, "   - `https://{host}{}`", redirect.path);
            }
        }
    }
    let hosts: Vec<String> = served_hosts(app, env).into_iter().map(code).collect();
    if !hosts.is_empty() {
        let _ = writeln!(
            out,
            "{}. **Cloudflare** (the operator's DNS settings, not this repository):\n   \
             - DNS: a proxied CNAME to the cluster's tunnel for {}.\n   \
             - An access gate on every one of them, if the operator wants one.",
            next(),
            list(&hosts),
        );
        let mut exempt = Vec::new();
        let mut streams = Vec::new();
        for (route, host) in &served {
            exempt.extend(route.public_paths.iter().map(|p| format!("`{host}{p}*`")));
            if route.sse {
                streams.push(format!("`{host}{}*`", route.path));
            }
        }
        if !exempt.is_empty() {
            let _ = writeln!(
                out,
                "   - Gate exemptions (each carries its own authentication: provider signatures,\n     \
                 short-lived links): {}.",
                list(&exempt)
            );
        }
        if !streams.is_empty() {
            let _ = writeln!(
                out,
                "   - SSE edge rules on {}: cache bypass and compression off (a cache or a\n     \
                 compressor buffers the stream).",
                list(&streams)
            );
        }
    }
    let mut commit = vec![
        format!("`apps/{ns}/`"),
        format!("`argocd/applications/{ns}.json`"),
    ];
    if app
        .database
        .as_ref()
        .is_some_and(|d| d.mode == DatabaseMode::SharedCluster)
    {
        commit.push(format!("`apps/databases/database-{ns}.json`"));
    }
    let _ = writeln!(
        out,
        "{}. **ArgoCD.** Commit {} to the deployment repository ({}).{}",
        next(),
        list(&commit),
        code(&repo.url),
        if prod {
            String::new()
        } else {
            format!(
                " The Image Updater then\n   \
                 writes `.argocd-source-{ns}.yaml` (the digest pin) into the folder: leave that file alone."
            )
        },
    );
    if app
        .database
        .as_ref()
        .is_some_and(|d| d.pooler() == Pooler::Session)
    {
        let _ = writeln!(
            out,
            "\nConnection budget: `pg-pooler-session` limits the connections of each (database, user): keep\n\
             the processes' pools within the operator's limit."
        );
    }
    out
}
