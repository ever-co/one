//! Workspace defaults (rule R45): the render kit, deploy target and visibility a team's projects
//! start from. They are tokens only and admin-gated (`projects:manage`). Git is canonical: they
//! live in the team registry's `ever.yml` under `defaults` (Zero's workspace schema), are written
//! there on change and on every sync, and are read back when the registry moves.
//!
//! **Precedence everywhere: project → workspace → built-in.** [`effective`] answers with the
//! value and where it came from, so every page can show the source.

use ever_one_core::{OneError, WorkspaceId};
use ever_one_registry::Node;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sqlx::{PgConnection, Row};

use crate::Deps;
use crate::ops::{self, Actor};
use crate::store::{self, Project};

/// The built-in render kit: Zero's own default renderer.
pub(crate) const BUILT_IN_RENDERER: &str = "solid";
/// The built-in deploy target: Ever One's managed runtime (`0 deploy`, R150).
pub(crate) const BUILT_IN_DEPLOY_TARGET: &str = "ever";
/// The built-in visibility for a new repository.
pub(crate) const BUILT_IN_VISIBILITY: &str = "private";

/// A team's defaults; `None` means "not set here, fall through".
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub(crate) struct Defaults {
    #[serde(default)]
    pub(crate) renderer: Option<String>,
    #[serde(default)]
    pub(crate) deploy_target: Option<String>,
    #[serde(default)]
    pub(crate) visibility: Option<String>,
}

/// One effective value and where it came from.
#[derive(Debug, Clone, Serialize)]
pub(crate) struct Sourced {
    pub(crate) value: String,
    /// `project`, `workspace` or `built-in`.
    pub(crate) source: &'static str,
}

fn pick(project: Option<&str>, workspace: Option<&str>, built_in: &str) -> Sourced {
    match (project, workspace) {
        (Some(v), _) => Sourced {
            value: v.to_owned(),
            source: "project",
        },
        (None, Some(v)) => Sourced {
            value: v.to_owned(),
            source: "workspace",
        },
        (None, None) => Sourced {
            value: built_in.to_owned(),
            source: "built-in",
        },
    }
}

/// The project's effective render kit and deploy target, with their sources.
pub(crate) fn effective(p: &Project, d: &Defaults) -> Value {
    json!({
        "renderer": pick(p.renderer.as_deref(), d.renderer.as_deref(), BUILT_IN_RENDERER),
        "deployTarget": pick(
            p.deploy_target.as_deref(),
            d.deploy_target.as_deref(),
            BUILT_IN_DEPLOY_TARGET,
        ),
    })
}

/// The visibility a new project gets when its creator names none.
pub(crate) fn visibility(d: &Defaults) -> String {
    d.visibility
        .clone()
        .unwrap_or_else(|| BUILT_IN_VISIBILITY.to_owned())
}

pub(crate) async fn get(
    conn: &mut PgConnection,
    workspace: WorkspaceId,
) -> Result<Defaults, OneError> {
    let row = sqlx::query(
        "SELECT renderer, deploy_target, visibility FROM p_projects.workspace_defaults
          WHERE workspace_id = $1",
    )
    .bind(workspace.to_string())
    .fetch_optional(&mut *conn)
    .await
    .map_err(store::pg)?;
    Ok(match row {
        Some(r) => Defaults {
            renderer: r.try_get("renderer").map_err(store::pg)?,
            deploy_target: r.try_get("deploy_target").map_err(store::pg)?,
            visibility: r.try_get("visibility").map_err(store::pg)?,
        },
        None => Defaults::default(),
    })
}

async fn put(
    conn: &mut PgConnection,
    workspace: WorkspaceId,
    d: &Defaults,
) -> Result<(), OneError> {
    sqlx::query(
        "INSERT INTO p_projects.workspace_defaults (workspace_id, renderer, deploy_target, visibility)
         VALUES ($1, $2, $3, $4)
         ON CONFLICT (workspace_id) DO UPDATE SET renderer = EXCLUDED.renderer,
             deploy_target = EXCLUDED.deploy_target, visibility = EXCLUDED.visibility,
             updated_at = now()",
    )
    .bind(workspace.to_string())
    .bind(&d.renderer)
    .bind(&d.deploy_target)
    .bind(&d.visibility)
    .execute(&mut *conn)
    .await
    .map_err(store::pg)?;
    Ok(())
}

fn token_ok(t: &str) -> bool {
    !t.is_empty()
        && t.len() <= 64
        && t.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'@' | b'/'))
}

/// Tokens only (R45), and a visibility Zero accepts.
fn check(d: &Defaults) -> Result<(), OneError> {
    for t in [&d.renderer, &d.deploy_target].into_iter().flatten() {
        if !token_ok(t) {
            return Err(OneError::invalid(
                "defaults are short tokens (e.g. `solid`, `ever`), not configuration",
            ));
        }
    }
    if let Some(v) = &d.visibility
        && v != "public"
        && v != "private"
    {
        return Err(OneError::invalid("visibility is `public` or `private`"));
    }
    Ok(())
}

/// The patch that makes the registry's `defaults` say exactly `d`: an unset key is removed (a
/// `null` patch), not left as it was; nothing set at all removes the block.
pub(crate) fn patch(d: &Defaults) -> Node {
    if *d == Defaults::default() {
        return Node::Null;
    }
    let value = |v: &Option<String>| v.as_deref().map_or(Node::Null, Node::str);
    Node::Map(vec![
        ("deployTarget".to_owned(), value(&d.deploy_target)),
        ("visibility".to_owned(), value(&d.visibility)),
        ("renderer".to_owned(), value(&d.renderer)),
    ])
}

/// The `defaults` block of the registry's `ever.yml` (Zero's keys), or `None` when nothing is set.
pub(crate) fn node(d: &Defaults) -> Option<Node> {
    let mut entries = Vec::new();
    if let Some(v) = &d.deploy_target {
        entries.push(("deployTarget".to_owned(), Node::str(v)));
    }
    if let Some(v) = &d.visibility {
        entries.push(("visibility".to_owned(), Node::str(v)));
    }
    if let Some(v) = &d.renderer {
        entries.push(("renderer".to_owned(), Node::str(v)));
    }
    (!entries.is_empty()).then_some(Node::Map(entries))
}

/// The defaults a valid registry `ever.yml` declares (Git wins on read-back, R9).
pub(crate) fn from_workspace_file(file: &Node) -> Option<Defaults> {
    if !ever_one_registry::validate_workspace(file).is_empty() {
        return None;
    }
    let text = |d: &Node, k: &str| match d.get(k) {
        Some(Node::Str(s)) => Some(s.clone()),
        _ => None,
    };
    Some(match file.get("defaults") {
        Some(d) => Defaults {
            renderer: text(d, "renderer"),
            deploy_target: text(d, "deployTarget"),
            visibility: text(d, "visibility"),
        },
        None => Defaults::default(),
    })
}

/// Mirrors what Git says (Git wins, R9), judged by a read that started at `read_at`: defaults saved
/// after that are newer than this read and are kept. On a registry's `first` read-back (it was
/// just connected) Git only fills what is unset here, so defaults set before the connect survive;
/// the sync that follows writes the result. `true` when something changed.
pub(crate) async fn mirror(
    conn: &mut PgConnection,
    workspace: WorkspaceId,
    from_git: &Defaults,
    read_at: time::OffsetDateTime,
    first: bool,
) -> Result<bool, OneError> {
    let saved_at: Option<time::OffsetDateTime> = sqlx::query_scalar(
        "SELECT updated_at FROM p_projects.workspace_defaults WHERE workspace_id = $1",
    )
    .bind(workspace.to_string())
    .fetch_optional(&mut *conn)
    .await
    .map_err(store::pg)?;
    if saved_at.is_some_and(|at| at >= read_at) {
        return Ok(false);
    }
    let here = get(conn, workspace).await?;
    let wanted = if first {
        Defaults {
            renderer: here.renderer.clone().or_else(|| from_git.renderer.clone()),
            deploy_target: here
                .deploy_target
                .clone()
                .or_else(|| from_git.deploy_target.clone()),
            visibility: here
                .visibility
                .clone()
                .or_else(|| from_git.visibility.clone()),
        }
    } else {
        from_git.clone()
    };
    if here == wanted {
        return Ok(false);
    }
    put(conn, workspace, &wanted).await?;
    Ok(true)
}

/// Sets the team's defaults (admin-gated by the route), audited with the previous ones as the
/// undo (R133). With a registry connected, Git is written first (it is canonical, and a read-back
/// would otherwise put the old values back): a save that cannot reach Git fails.
pub(crate) async fn set(
    deps: &Deps,
    actor: &Actor,
    wanted: Defaults,
) -> Result<Defaults, OneError> {
    check(&wanted)?;
    if let Some(t) = crate::registry_io::target(deps, actor.workspace, actor.account).await? {
        // A missing `ever.yml` is created whole (a valid file names its team).
        let handle = {
            let mut conn = deps.pool.acquire().await.map_err(store::pg)?;
            ever_one_tenancy::workspaces::get_for(&mut conn, actor.workspace, actor.account)
                .await
                .map_err(OneError::from)?
                .ok_or_else(|| OneError::not_found("workspace"))?
                .slug
        };
        let mut whole = ever_one_registry::new_workspace(&handle);
        if let (Node::Map(entries), Some(block)) = (&mut whole, node(&wanted)) {
            entries.push(("defaults".to_owned(), block));
        }
        let change = Node::Map(vec![("defaults".to_owned(), patch(&wanted))]);
        crate::registry_io::merge_file(
            &t,
            ever_one_registry::WORKSPACE_FILE,
            &change,
            Some(&whole),
        )
        .await?;
    }
    let mut tx = deps.pool.begin().await.map_err(store::pg)?;
    let before = get(&mut tx, actor.workspace).await?;
    put(&mut tx, actor.workspace, &wanted).await?;
    ever_one_audit::record(
        &mut tx,
        &ever_one_audit::Entry::new(&actor.principal, "workspace.defaults_set")
            .in_workspace(actor.workspace)
            .target("workspace:defaults")
            .data(json!({ "from": before, "to": wanted }))
            .undo(json!({ "method": "PUT", "path": "/v1/projects/defaults", "body": before })),
    )
    .await
    .map_err(OneError::from)?;
    ops::publish(&mut tx, actor.workspace, "registry.updated", json!({})).await?;
    tx.commit().await.map_err(store::pg)?;
    Ok(wanted)
}

#[cfg(test)]
mod tests {
    use super::{Defaults, effective, from_workspace_file, node, visibility};
    use ever_one_registry::Node;

    #[test]
    fn project_then_workspace_then_built_in() {
        let mut d = Defaults::default();
        let p = crate::store::Project::for_tests();
        let e = effective(&p, &d);
        assert_eq!(e["renderer"]["source"], "built-in");
        assert_eq!(e["renderer"]["value"], "solid");
        d.renderer = Some("html".into());
        assert_eq!(effective(&p, &d)["renderer"]["source"], "workspace");
        let mut q = p.clone();
        q.renderer = Some("solid-x".into());
        let e = effective(&q, &d);
        assert_eq!(e["renderer"]["source"], "project");
        assert_eq!(e["renderer"]["value"], "solid-x");
        assert_eq!(visibility(&Defaults::default()), "private");
    }

    #[test]
    fn a_cleared_default_is_removed_from_git() {
        let mut file = Node::Map(vec![
            ("team".to_owned(), Node::str("acme")),
            (
                "defaults".to_owned(),
                node(&Defaults {
                    renderer: Some("kit-html".into()),
                    deploy_target: None,
                    visibility: Some("public".into()),
                })
                .unwrap(),
            ),
        ]);
        let only_visibility = Defaults {
            visibility: Some("public".into()),
            ..Defaults::default()
        };
        ever_one_registry::merge(
            &mut file,
            &Node::Map(vec![(
                "defaults".to_owned(),
                super::patch(&only_visibility),
            )]),
        );
        assert_eq!(from_workspace_file(&file), Some(only_visibility));
        ever_one_registry::merge(
            &mut file,
            &Node::Map(vec![(
                "defaults".to_owned(),
                super::patch(&Defaults::default()),
            )]),
        );
        assert_eq!(from_workspace_file(&file), Some(Defaults::default()));
    }

    #[test]
    fn defaults_round_trip_through_the_workspace_file() {
        let d = Defaults {
            renderer: Some("solid".into()),
            deploy_target: Some("vercel".into()),
            visibility: Some("public".into()),
        };
        let file = Node::Map(vec![
            ("team".to_owned(), Node::str("acme")),
            ("defaults".to_owned(), node(&d).unwrap()),
        ]);
        assert_eq!(from_workspace_file(&file), Some(d));
        let bad = Node::Map(vec![
            ("team".to_owned(), Node::str("acme")),
            ("x".to_owned(), Node::str("y")),
        ]);
        assert_eq!(
            from_workspace_file(&bad),
            None,
            "an invalid file is not applied"
        );
    }
}
