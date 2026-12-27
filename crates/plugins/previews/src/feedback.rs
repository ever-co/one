//! Pull-request feedback (spec 033 / H12, §3.7 item 20): one commit status and one comment
//! per pull request's preview, coalesced.
//!
//! Every status change of a pull request's group arms one `previews.feedback` job, due at most
//! once per interval (30 s unless the operator says otherwise) after the last write; later
//! changes ride on that job. The job renders the comment and the status from the group as it is
//! then, skips a comment that says nothing new, and publishes `preview.feedback`, which the
//! `sources` plugin writes to the host through the project's binding.
//!
//! The comment holds names, URLs, states and dates only: never a secret, a variable value, a
//! failure's text (only its `code:`) or a log line.

use std::fmt::Write as _;
use std::time::Duration;

use async_trait::async_trait;
use ever_one_core::{JobSpec, OneError, PendingEvent, WorkspaceId};
use ever_one_db::{OutboxWriter, PgConnection};
use ever_one_deploy_api::PreviewRef;
use ever_one_plugin_api::{JobHandler, JobOutcome};
use serde_json::{Value, json};
use sqlx::Row as _;
use time::OffsetDateTime;

use crate::{Deps, store};

/// The job that writes a group's feedback.
pub(crate) const JOB: &str = "previews.feedback";
/// The event the `sources` plugin writes to the host.
pub const EVENT: &str = "preview.feedback";
/// How long after one write the next may follow, by default (spec §3.7: at most once per 30 s).
pub(crate) const DEFAULT_INTERVAL: Duration = Duration::from_secs(30);
/// A claim older than this is taken again: its job was never enqueued, or was lost.
const STALE_CLAIM_S: f64 = 600.0;

/// The interval the operator set (`previews.feedback_interval_s`, 0 to 3600), else the default.
pub(crate) fn interval_of(config: &Value) -> Duration {
    config
        .get("feedback_interval_s")
        .and_then(Value::as_f64)
        .filter(|s| (0.0..=3600.0).contains(s))
        .map_or(DEFAULT_INTERVAL, Duration::from_secs_f64)
}

/// The comment's marker: one comment per pull request per project (§3.7 item 20).
#[must_use]
pub fn marker(project_id: &str) -> String {
    format!("<!-- ever-preview:{project_id} -->")
}

/// Arms `preview`'s feedback after a status change, in the caller's transaction: when no job is
/// due yet, one is enqueued for `max(now, last write + interval)`. A group that does not follow a
/// pull request has none. Every group's change is also published on its workspace's topic
/// ([`crate::events`]).
///
/// # Errors
/// Storage failures.
pub(crate) async fn arm(
    deps: &Deps,
    conn: &mut PgConnection,
    preview: &str,
) -> Result<(), OneError> {
    // Decision 24: every status change is also a lifecycle event on `previews:<workspace>`.
    crate::events::status_changed(&mut *conn, preview).await?;
    let due: Option<OffsetDateTime> = sqlx::query_scalar(
        "UPDATE p_previews.previews
            SET feedback_due_at = GREATEST(now(),
                    COALESCE(comment_updated_at + make_interval(secs => $2), now()))
          WHERE id = $1 AND origin = 'pr' AND number IS NOT NULL
            AND (feedback_due_at IS NULL
                 OR feedback_due_at < now() - make_interval(secs => $3))
          RETURNING feedback_due_at",
    )
    .bind(preview)
    .bind(deps.feedback_interval.as_secs_f64())
    .bind(STALE_CLAIM_S)
    .fetch_optional(&mut *conn)
    .await
    .map_err(store::pg)?;
    if let Some(at) = due {
        ever_one_db::enqueue_job(
            &mut *conn,
            &JobSpec::at(JOB, json!({ "preview": preview }), at),
        )
        .await
        .map_err(OneError::from)?;
    }
    Ok(())
}

/// After a status change in `start_preview`: records the pull request's repository when the
/// request names it, then arms the feedback.
///
/// # Errors
/// Storage failures.
pub(crate) async fn follow(
    deps: &Deps,
    conn: &mut PgConnection,
    preview: &str,
    host: Option<&str>,
    repo: Option<&str>,
) -> Result<(), OneError> {
    if let (Some(host), Some(repo)) = (host, repo) {
        store::set_source(&mut *conn, preview, host, repo).await?;
    }
    arm(deps, conn, preview).await
}

/// What a group's comment and status are made of, gathered.
#[derive(Debug, Clone)]
pub(crate) struct View<'a> {
    pub(crate) group: &'a store::Preview,
    /// The project's slug (the status context).
    pub(crate) slug: &'a str,
    /// Each instance's name and URL, when it has a host yet.
    pub(crate) instances: &'a [(String, Option<String>)],
    /// Each template database's name and mode (decision 15).
    pub(crate) databases: &'a [(String, String)],
    /// The preview's page in the console.
    pub(crate) page: &'a str,
}

/// A rendered comment and status (`None`: the status stays as it is).
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Rendered {
    pub(crate) body: String,
    pub(crate) status: Option<Value>,
}

/// Markdown that cannot break out of a table cell, a code span or a link.
fn plain(text: &str) -> String {
    text.chars()
        .map(|c| match c {
            '|' | '<' | '>' | '`' | '[' | ']' | '(' | ')' | '\\' | '\n' | '\r' => ' ',
            c => c,
        })
        .collect()
}

/// A failure's code (`untrusted-secret` of `untrusted-secret: …`), never its text.
fn failure_code(reason: Option<&str>) -> Option<&str> {
    let code = reason?.split(':').next()?.trim();
    (!code.is_empty()
        && code.len() <= 40
        && code
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-'))
    .then_some(code)
}

/// The comment and the status a group shows on its pull request.
pub(crate) fn render(view: &View<'_>) -> Rendered {
    let g = view.group;
    let short: String = g
        .head_sha
        .as_deref()
        .unwrap_or("")
        .chars()
        .take(7)
        .collect();
    let approved = g.approved_sha.is_some() && g.approved_sha == g.head_sha;
    let failed = match failure_code(g.reason.as_deref()) {
        Some(code) => format!("failed (`{code}`)."),
        None => "failed.".to_owned(),
    };
    let headline = match g.status.as_str() {
        "pending_approval" => "waiting for a member's approval. Someone who may write to this \
                               repository approves this commit with a `/ever preview` comment, or \
                               in the console."
            .to_owned(),
        "creating" => "deploying.".to_owned(),
        "ready" => "ready.".to_owned(),
        "failed" => failed,
        "limited" => "not deployed: the project runs as many previews as it may.".to_owned(),
        "sleeping" => "sleeping.".to_owned(),
        "destroying" => "being removed.".to_owned(),
        "destroyed" => "removed.".to_owned(),
        other => format!("{}.", plain(other)),
    };
    let mut body = marker(&g.project_id);
    let _ = write!(
        body,
        "\n**Preview** of `{}` at `{}`: {headline}\n",
        plain(view.slug),
        plain(&short)
    );
    if !matches!(g.status.as_str(), "destroying" | "destroyed") && !view.instances.is_empty() {
        body.push_str("\n| Resource | URL |\n| --- | --- |\n");
        for (name, url) in view.instances {
            let url = url.as_deref().map_or_else(|| "–".to_owned(), plain);
            let _ = writeln!(body, "| {} | {url} |", plain(name));
        }
    }
    if !matches!(g.status.as_str(), "destroying" | "destroyed") && !view.databases.is_empty() {
        body.push_str(
            "
**Databases**
",
        );
        for (name, mode) in view.databases {
            let line = if mode == "shared" {
                "⚠️ shared: the template environment's own database. This preview reads and writes                  its data."
                    .to_owned()
            } else {
                format!(
                    "its own `{}` comes with managed databases: not available yet.",
                    plain(mode)
                )
            };
            let _ = writeln!(body, "- `{}`: {line}", plain(name));
        }
    }
    let trust = if g.trust == "trusted" {
        "Trusted: the head is in this repository, by an author who may write to it."
    } else if approved {
        "Untrusted head, approved by a member for this commit: built and run without secrets."
    } else {
        "Untrusted head (a fork, or an author without write access): it is built without secrets \
         once a member approves it."
    };
    let _ = write!(
        body,
        "\n{trust}\nExpires {} UTC. [Details]({})\n",
        expiry(g.expires_at),
        plain(view.page)
    );

    let main_url = view.instances.iter().find_map(|(_, url)| url.clone());
    let status = |state: &str, description: &str, url: Option<String>| {
        Some(json!({
            "context": format!("ever/preview/{}", view.slug),
            "state": state,
            "target_url": url.unwrap_or_else(|| view.page.to_owned()),
            "description": description,
        }))
    };
    let status = match g.status.as_str() {
        "pending_approval" => status("pending", "Waiting for a member's approval", None),
        "creating" => status("pending", "Deploying the preview", None),
        "ready" => status("success", "Preview ready", main_url),
        "failed" => status("failure", "Preview failed", None),
        "limited" => status("error", "Not deployed: the preview cap", None),
        _ => None,
    };
    Rendered { body, status }
}

fn expiry(at: OffsetDateTime) -> String {
    format!(
        "{:04}-{:02}-{:02} {:02}:{:02}",
        at.year(),
        u8::from(at.month()),
        at.day(),
        at.hour(),
        at.minute()
    )
}

/// `previews.feedback`: renders a group's feedback and publishes it.
pub(crate) struct Feedback(pub(crate) Deps);

#[async_trait]
impl JobHandler for Feedback {
    fn kind(&self) -> &'static str {
        JOB
    }

    fn max_attempts(&self) -> i32 {
        // The next change arms another.
        3
    }

    async fn run(&self, payload: Value) -> JobOutcome {
        let Some(preview) = payload["preview"].as_str() else {
            return JobOutcome::Park("a feedback job without a preview".into());
        };
        match write(&self.0, preview).await {
            Ok(()) => JobOutcome::Done,
            Err(e) => {
                release(&self.0, preview).await;
                JobOutcome::Retry(e.to_string())
            }
        }
    }
}

/// After a failed write: the claim cleared the group's due time, so the retry would find nothing
/// to write and a group that changes no more (a removed one) would keep a stale comment. The
/// group is due again; a write that failed before its claim leaves the due time as it was.
async fn release(deps: &Deps, preview: &str) {
    let released = match deps.pool.acquire().await {
        Ok(mut conn) => sqlx::query(
            "UPDATE p_previews.previews SET feedback_due_at = now()
              WHERE id = $1 AND feedback_due_at IS NULL",
        )
        .bind(preview)
        .execute(&mut *conn)
        .await
        .map(|_| ()),
        Err(e) => Err(e),
    };
    if let Err(e) = released {
        tracing::warn!(preview, error = %e, "previews: a failed feedback write was not released");
    }
}

/// The group's instances, with their generated hosts when they have one.
async fn instances(
    deps: &Deps,
    workspace: WorkspaceId,
    group: &store::Preview,
) -> Vec<(String, Option<String>)> {
    let label = PreviewRef::from_key(&group.ref_key).map(|r| r.label());
    let mut out = Vec::new();
    for id in group.members.iter().filter_map(|m| m.instance.as_deref()) {
        let Ok(Some(info)) = deps.catalog.resource(workspace, id).await else {
            continue;
        };
        let url = match &deps.edge {
            Some(edge) => {
                let owner = ever_one_edge_api::RouteOwner {
                    workspace,
                    project: info.project_id.clone(),
                    environment: info.environment_id.clone(),
                    resource: info.id.clone(),
                    instance: label.clone(),
                    route: String::new(),
                };
                edge.generated_host(&owner)
                    .await
                    .ok()
                    .flatten()
                    .map(|host| format!("https://{host}"))
            }
            None => None,
        };
        out.push((info.name, url));
    }
    out
}

/// The group's template databases, by name, with their modes.
async fn databases(
    deps: &Deps,
    workspace: WorkspaceId,
    group: &store::Preview,
) -> Vec<(String, String)> {
    let mut out = Vec::new();
    for member in &group.members {
        let Some(mode) = &member.database else {
            continue;
        };
        if let Ok(Some(info)) = deps.catalog.resource(workspace, &member.template).await {
            out.push((info.name, mode.clone()));
        }
    }
    out.sort();
    out
}

/// Claims `preview`'s due feedback, renders it, and publishes it unless it says nothing new.
async fn write(deps: &Deps, preview: &str) -> Result<(), OneError> {
    let claimed = {
        let mut conn = deps.pool.acquire().await.map_err(store::pg)?;
        sqlx::query(
            "UPDATE p_previews.previews
                SET feedback_due_at = NULL, comment_updated_at = now()
              WHERE id = $1 AND feedback_due_at IS NOT NULL
              RETURNING workspace_id, comment_hash, host, repo",
        )
        .bind(preview)
        .fetch_optional(&mut *conn)
        .await
        .map_err(store::pg)?
    };
    let Some(row) = claimed else {
        return Ok(());
    };
    let workspace: String = row.try_get("workspace_id").map_err(store::pg)?;
    let last: Option<String> = row.try_get("comment_hash").map_err(store::pg)?;
    let host: Option<String> = row.try_get("host").map_err(store::pg)?;
    let repo: Option<String> = row.try_get("repo").map_err(store::pg)?;
    let (Some(host), Some(repo)) = (host, repo) else {
        return Ok(());
    };
    let workspace: WorkspaceId = workspace
        .parse()
        .map_err(|_| OneError::internal("a preview's workspace id"))?;
    let group = {
        let mut conn = deps.pool.acquire().await.map_err(store::pg)?;
        store::get(&mut conn, workspace, preview).await?
    };
    let Some(group) = group else {
        return Ok(());
    };
    let (Some(number), Some(head_sha)) = (group.number, group.head_sha.clone()) else {
        return Ok(());
    };
    let slug = deps
        .projects
        .by_id(&group.project_id)
        .await
        .map_or_else(|_| group.project_id.clone(), |p| p.slug);
    let listed = instances(deps, workspace, &group).await;
    let databases = databases(deps, workspace, &group).await;
    let page = deps.public_url.join(&format!(
        "/projects/{}/previews/{}",
        group.project_id, group.id
    ));
    let rendered = render(&View {
        group: &group,
        slug: &slug,
        instances: &listed,
        databases: &databases,
        page: &page,
    });
    let hash = ever_one_deploy_api::workload::sha256(&format!(
        "{}\n{}",
        rendered.body,
        rendered.status.clone().unwrap_or_default()
    ));
    if last.as_deref() == Some(hash.as_str()) {
        return Ok(());
    }
    let mut tx = deps.pool.begin().await.map_err(store::pg)?;
    OutboxWriter::append(
        &mut tx,
        &PendingEvent::new(
            format!("previews:{workspace}"),
            EVENT,
            json!({
                "project_id": group.project_id,
                "preview": group.id,
                "host": host,
                "repo": repo,
                "number": number,
                "head_sha": head_sha,
                "marker": marker(&group.project_id),
                "body": rendered.body,
                "status": rendered.status,
            }),
        ),
    )
    .await
    .map_err(OneError::from)?;
    sqlx::query("UPDATE p_previews.previews SET comment_hash = $2 WHERE id = $1")
        .bind(preview)
        .bind(&hash)
        .execute(&mut *tx)
        .await
        .map_err(store::pg)?;
    tx.commit().await.map_err(store::pg)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{View, failure_code, interval_of, marker, plain, render};
    use crate::store::Preview;
    use serde_json::json;
    use time::OffsetDateTime;

    fn group(status: &str, trust: &str) -> Preview {
        Preview {
            id: "prv_1".into(),
            project_id: "prj_shop".into(),
            ref_key: "pr:42".into(),
            origin: "pr".into(),
            trust: trust.into(),
            status: status.into(),
            head_sha: Some("c0ffee86d4f094c3e6c9ef40349f7d38b5d27d7a".into()),
            image: None,
            reason: None,
            number: Some(42),
            approved_sha: None,
            created_at: OffsetDateTime::UNIX_EPOCH,
            last_deployed_at: None,
            expires_at: OffsetDateTime::UNIX_EPOCH,
            destroyed_at: None,
            members: Vec::new(),
            workspace_id: "ws".into(),
        }
    }

    fn view<'a>(g: &'a Preview, instances: &'a [(String, Option<String>)]) -> View<'a> {
        View {
            group: g,
            slug: "shop",
            instances,
            databases: &[],
            page: "https://one.example.test/projects/prj_shop/previews/prv_1",
        }
    }

    #[test]
    fn a_ready_preview_lists_its_urls_and_succeeds_with_the_first() {
        let g = group("ready", "trusted");
        let listed = [
            (
                "web".to_owned(),
                Some("https://web-pr-42-shop.example.test".to_owned()),
            ),
            ("worker".to_owned(), None),
        ];
        let r = render(&view(&g, &listed));
        assert!(r.body.starts_with(&marker("prj_shop")), "{}", r.body);
        assert!(
            r.body
                .contains("| web | https://web-pr-42-shop.example.test |")
        );
        assert!(r.body.contains("| worker | – |"));
        assert!(r.body.contains("`c0ffee8`: ready."));
        assert!(r.body.contains("Trusted"));
        assert_eq!(
            r.status,
            Some(json!({
                "context": "ever/preview/shop",
                "state": "success",
                "target_url": "https://web-pr-42-shop.example.test",
                "description": "Preview ready",
            }))
        );
    }

    #[test]
    fn a_failure_shows_its_code_never_its_text() {
        let mut g = group("failed", "untrusted");
        g.reason = Some("untrusted-secret: `SIGNING_KEY` is required and secret".into());
        let r = render(&view(&g, &[]));
        assert!(
            r.body.contains("failed (`untrusted-secret`)."),
            "{}",
            r.body
        );
        assert!(!r.body.contains("SIGNING_KEY"));
        assert_eq!(r.status.unwrap()["state"], "failure");
        g.reason = Some("panicked at src/x.rs: secret=hunter2".into());
        let r = render(&view(&g, &[]));
        assert!(
            !r.body.contains("hunter2") && r.body.contains("failed."),
            "{}",
            r.body
        );
    }

    #[test]
    fn approval_and_removal_say_so() {
        let g = group("pending_approval", "untrusted");
        let r = render(&view(&g, &[]));
        assert!(r.body.contains("/ever preview"), "{}", r.body);
        assert!(r.body.contains("once a member approves it"));
        assert_eq!(r.status.unwrap()["state"], "pending");
        let mut g = group("creating", "untrusted");
        g.approved_sha.clone_from(&g.head_sha);
        assert!(
            render(&view(&g, &[]))
                .body
                .contains("approved by a member for this commit")
        );
        let g = group("destroyed", "trusted");
        let listed = [("web".to_owned(), Some("https://x.example.test".to_owned()))];
        let r = render(&view(&g, &listed));
        assert!(
            r.body.contains("removed.") && !r.body.contains("| web |"),
            "{}",
            r.body
        );
        assert_eq!(r.status, None, "a removed preview leaves the status alone");
    }

    /// Decision 15: a shared database is shown as a warning; one waiting for H14 says
    /// so; a removed preview lists none.
    #[test]
    fn databases_show_their_mode_and_a_shared_one_warns() {
        let g = group("ready", "trusted");
        let databases = [
            ("cache".to_owned(), "instance".to_owned()),
            ("db".to_owned(), "shared".to_owned()),
        ];
        let r = render(&View {
            databases: &databases,
            ..view(&g, &[])
        });
        assert!(
            r.body
                .contains("- `db`: ⚠️ shared: the template environment's own database"),
            "{}",
            r.body
        );
        assert!(
            r.body
                .contains("- `cache`: its own `instance` comes with managed databases"),
            "{}",
            r.body
        );
        let g = group("destroyed", "trusted");
        let r = render(&View {
            databases: &databases,
            ..view(&g, &[])
        });
        assert!(!r.body.contains("Databases"), "{}", r.body);
    }

    #[test]
    fn names_cannot_break_out_of_markdown() {
        assert_eq!(plain("a|b<script>`x`[l](u)"), "a b script  x  l  u ");
        assert_eq!(failure_code(Some("no-builder: …")), Some("no-builder"));
        assert_eq!(failure_code(Some("Some Text: x")), None);
        // A-H12-7: a failing seed's log lines stay on the preview's page.
        assert_eq!(
            failure_code(Some(
                "seed-failed: the seed on res_1 failed (exit 1)\nDATABASE_URL=postgres://x"
            )),
            Some("seed-failed")
        );
        assert_eq!(failure_code(None), None);
    }

    /// The pull request's comment says why an untrusted head was
    /// refused on its push registry, by its code.
    #[test]
    fn a_refusal_on_the_push_registry_shows_its_code() {
        let why = crate::programs::untrusted_registry(
            "an untrusted build (a fork's change) is refused on registry.example.com.",
        );
        assert_eq!(failure_code(Some(&why)), Some("untrusted-registry"));
    }

    #[test]
    fn the_interval_is_the_operators_within_bounds() {
        assert_eq!(interval_of(&json!({})).as_secs(), 30);
        assert_eq!(
            interval_of(&json!({ "feedback_interval_s": 1 })).as_secs(),
            1
        );
        assert_eq!(
            interval_of(&json!({ "feedback_interval_s": 99_999 })).as_secs(),
            30
        );
    }
}
