//! An explicit workspace handoff. Only a built-in template may create files.
//! The response cannot choose a path, supply code or request a public starter.
use super::starter;
use anyhow::{Context as _, Result, ensure};
use ever_one_starters::{Selection, Template};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::io::Write as _;
use std::path::Path;
use ulid::Ulid;

#[derive(Debug, clap::Subcommand)]
pub(crate) enum Command {
    /// List visible sessions in the active workspace, newest first.
    List {
        #[arg(long)]
        before: Option<String>,
        #[arg(long)]
        json: bool,
    },
    /// Remember a private template for an App. Does not create files or deploy.
    Start {
        name: String,
        #[arg(long, value_enum)]
        template: starter::Template,
        #[arg(long)]
        workspace: Ulid,
        /// Supply the original request key to retry after a lost reply.
        #[arg(long)]
        request_key: Option<Ulid>,
        #[arg(long)]
        json: bool,
    },
    /// Write the selected starter from this CLI into a new local folder.
    Open {
        id: String,
        #[arg(long)]
        workspace: Ulid,
        /// Skip local Git initialization and the first commit.
        #[arg(long)]
        no_git: bool,
    },
    /// Cancel this workspace session. Your local files stay in place.
    Cancel {
        id: String,
        #[arg(long)]
        workspace: Ulid,
        #[arg(long)]
        json: bool,
    },
}

#[derive(Deserialize, Serialize)]
struct Session {
    id: String,
    workspace_id: String,
    status: String,
    step: String,
    kind: String,
    template_id: String,
    source: Selection,
}

fn valid_id(id: &str) -> Result<()> {
    ensure!(
        id.strip_prefix("crs_")
            .is_some_and(|s| s.len() == 26 && s.parse::<Ulid>().is_ok_and(|v| v.to_string() == s)),
        "expected a creation session ID"
    );
    Ok(())
}

impl Session {
    fn check(&self) -> Result<Template> {
        valid_id(&self.id)?;
        let s = &self.source;
        // The name is the only value that becomes part of a path. Apply the
        // exact same document and slug rules as a new offline project.
        ever_one_starters::static_document(&s.name, false)?;
        ensure!(
            self.kind == "template"
                && !s.public
                && s.template_id == self.template_id
                && self
                    .workspace_id
                    .parse::<Ulid>()
                    .is_ok_and(|v| v.to_string() == self.workspace_id)
                && matches!(
                    (self.status.as_str(), self.step.as_str()),
                    ("waiting", "starter_ready")
                        | ("expired", "expired")
                        | ("canceled", "canceled")
                )
                && s.digest.strip_prefix("sha256:").is_some_and(
                    |hex| hex.len() == 64 && hex.bytes().all(|c| c.is_ascii_hexdigit())
                ),
            "unexpected App Studio session"
        );
        Template::ALL
            .into_iter()
            .find(|t| t.id() == self.template_id)
            .context("this CLI does not have the selected starter")
    }

    fn local(&self, id: &str, workspace: Ulid) -> Result<ever_one_starters::Files> {
        let template = self.check()?;
        ensure!(
            self.id == id && self.workspace_id == workspace.to_string(),
            "session or workspace changed"
        );
        ensure!(self.status == "waiting", "this session is closed");
        let (expected, files) = Selection::private(template, &self.source.name)?;
        ensure!(
            expected == self.source,
            "the selected files differ from this CLI. Use the original CLI version or start a new session"
        );
        Ok(files)
    }
}

async fn call(operation: &str, body: &Value) -> Result<Value> {
    crate::app_link::platform()?;
    ensure!(
        std::env::var("ONE_API_KEY").is_ok_and(|s| !s.trim().is_empty()),
        "provide ONE_API_KEY"
    );
    let (ok, out) = crate::resources_cli::invoke(operation, body)
        .await
        .map_err(|_| {
            anyhow::anyhow!(
                "could not reach App Studio. Check the workspace session list before retrying"
            )
        })?;
    ensure!(
        ok,
        "One refused {operation}. Check Studio availability, workspace, access, session limit and starter version"
    );
    Ok(out)
}

async fn start(
    name: &str,
    template: starter::Template,
    workspace: Ulid,
    key: Ulid,
    machine: bool,
) -> Result<String> {
    let template = template.recipe();
    let (expected, _) = Selection::private(template, name)?;
    let preview = call(
        "app-studio.templates.get",
        &json!({"template_id":template.id(),"name":name}),
    )
    .await?;
    ensure!(
        preview == json!(expected),
        "this CLI and the server have different starters. Check their versions"
    );
    let input = json!({"name":name,"workspace_id":workspace.to_string(),"kind":"template",
        "template_id":template.id(),"digest":expected.digest,"request_key":key.to_string()});
    let row: Session = serde_json::from_value(
        call("app-studio.sessions.create", &input)
            .await
            .with_context(|| format!("retry with --request-key {key}"))?,
    )?;
    row.check()?;
    ensure!(
        row.source == expected && row.workspace_id == workspace.to_string(),
        "the workspace returned a different starter"
    );
    if machine {
        return Ok(json!({"session":row,"request_key":key.to_string()}).to_string());
    }
    if row.status != "waiting" {
        return Ok(format!("{} is {}.", row.id, row.status));
    }
    Ok(format!(
        "Saved {name}. Run ever one app sessions open {} --workspace {workspace}",
        row.id
    ))
}

#[derive(Deserialize, Serialize)]
struct Page {
    sessions: Vec<Session>,
    next: Option<String>,
}

async fn list(before: Option<&str>, machine: bool) -> Result<String> {
    let mut query = json!({});
    if let Some(id) = before {
        valid_id(id)?;
        query["before"] = json!(id);
    }
    let page: Page = serde_json::from_value(call("app-studio.sessions.list", &query).await?)?;
    let mut lines = Vec::new();
    for row in &page.sessions {
        row.check()?;
        lines.push(format!(
            "{}  {}  {}  {}  {}",
            row.id, row.status, row.source.name, row.template_id, row.workspace_id
        ));
    }
    if let Some(id) = &page.next {
        valid_id(id)?;
        lines.push(format!("More: ever one app sessions list --before {id}"));
    }
    if machine {
        return Ok(serde_json::to_string(&page)?);
    }
    if lines.is_empty() {
        return Ok("No creation sessions.".into());
    }
    Ok(lines.join("\n"))
}

impl Command {
    pub(super) async fn command(&self) -> i32 {
        match self.run().await {
            Ok(text) => {
                let _ = writeln!(std::io::stdout(), "{text}");
                0
            }
            Err(error) => {
                let _ = writeln!(std::io::stderr(), "ever-one app sessions: {error:#}");
                2
            }
        }
    }

    async fn run(&self) -> Result<String> {
        match self {
            Self::List { before, json } => list(before.as_deref(), *json).await,
            Self::Start {
                name,
                template,
                workspace,
                request_key,
                json,
            } => {
                start(
                    name,
                    *template,
                    *workspace,
                    request_key.unwrap_or_else(Ulid::new),
                    *json,
                )
                .await
            }
            Self::Open {
                id,
                workspace,
                no_git,
            } => {
                valid_id(id)?;
                let row: Session = serde_json::from_value(
                    call("app-studio.sessions.get", &json!({"id":id})).await?,
                )?;
                let files = row.local(id, *workspace)?;
                let name = row.source.name;
                let git = !*no_git;
                tokio::task::spawn_blocking(move || {
                    starter::write(Path::new(&name), false, git, files)?;
                    Ok(format!("Created {name}. Run cd ./{name} && ever one dev"))
                })
                .await
                .context("could not finish writing the starter")?
            }
            Self::Cancel {
                id,
                workspace,
                json,
            } => {
                valid_id(id)?;
                let row: Session = serde_json::from_value(
                    call(
                        "app-studio.sessions.cancel",
                        &json!({"id":id,"workspace_id":workspace.to_string()}),
                    )
                    .await?,
                )?;
                row.check()?;
                ensure!(
                    row.id == *id
                        && row.workspace_id == workspace.to_string()
                        && row.status != "waiting",
                    "the session did not close"
                );
                if *json {
                    Ok(serde_json::to_string(&row)?)
                } else {
                    Ok(format!("{id} is {}.", row.status))
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_matching_private_built_in_can_open() {
        let ws = Ulid::new();
        let id = format!("crs_{}", Ulid::new());
        let template = Template::Static;
        let (source, files) = Selection::private(template, "paper").unwrap();
        let data = json!({"workspace_id":ws.to_string(),"id":id,"status":"waiting","step":"starter_ready",
            "template_id":template.id(),"kind":"template","source":source});
        let local = |v: &Value| {
            serde_json::from_value::<Session>(v.clone())
                .unwrap()
                .local(&id, ws)
        };
        assert_eq!(local(&data).unwrap(), files);
        for (path, value) in [
            ("/source/name", json!("../file")),
            ("/source/public", json!(true)),
            ("/source/bytes", json!(0)),
            ("/source/files", json!(1)),
            (
                "/source/digest",
                json!(format!("sha256:{}", "0".repeat(64))),
            ),
            ("/status", json!("expired")),
            ("/workspace_id", json!(Ulid::new().to_string())),
            ("/id", json!(format!("crs_{}", Ulid::new()))),
            ("/template_id", json!("builtin:web")),
        ] {
            let mut changed = data.clone();
            *changed.pointer_mut(path).unwrap() = value;
            assert!(local(&changed).is_err());
        }
    }
}
