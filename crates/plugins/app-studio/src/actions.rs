//! One set of operations shared by the action registry and REST. No approval,
//! spending, shipping or settings write is registered as a tool.
use std::sync::Arc;

use async_trait::async_trait;
use ever_one_core::{OneError, Result};
use ever_one_plugin_api::{Action, ActionContext};
use ever_one_starters::{SETUP, Selection as Preview, Template, build_prompt};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::{CREATE, Deps, READ, sessions};

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Op {
    Settings,
    Rights,
    Prompt,
    Templates,
    Template,
    Create,
    Get,
    List,
    Cancel,
}

impl Op {
    fn info(self) -> (&'static str, &'static str) {
        match self {
            Self::Settings => (
                "app-studio.settings.get",
                "Show available App creation modes and session limits.",
            ),
            Self::Rights => (
                "app-studio.rights.get",
                "Show the complete access request for a signed private App placement in your browser.",
            ),
            Self::Prompt => (
                "app-studio.prompts.get",
                "Read the build or setup prompt for your own coding agent.",
            ),
            Self::Templates => (
                "app-studio.templates.list",
                "List templates available for local App creation.",
            ),
            Self::Template => (
                "app-studio.templates.get",
                "Preview a private local starter and its exact file digest.",
            ),
            Self::Create => (
                "app-studio.sessions.create",
                "Record a private template choice for a new local App. Reuse the same request key only for a retry.",
            ),
            Self::Get => (
                "app-studio.sessions.get",
                "Read a template session and its pinned starter selection.",
            ),
            Self::List => (
                "app-studio.sessions.list",
                "List visible template sessions, newest first.",
            ),
            Self::Cancel => (
                "app-studio.sessions.cancel",
                "Cancel a template choice. Local files are unchanged.",
            ),
        }
    }

    pub(super) const fn permission(self) -> &'static str {
        match self {
            Self::Create | Self::Cancel => CREATE,
            _ => READ,
        }
    }

    fn schema(self) -> Value {
        let slug = json!({"type":"string","pattern":"^[a-z]([a-z0-9-]{0,30}[a-z0-9])?$"});
        let template = json!({"type":"string","enum":ids()});
        let id = json!({"type":"string","pattern":"^crs_[0-7][0-9A-HJKMNP-TV-Z]{25}$"});
        let ws = json!({"type":"string","description":"The active workspace ID."});
        let (fields, required) = match self {
            Self::Settings | Self::Templates => (json!({}), vec![]),
            Self::Prompt => (
                json!({"name":{"enum":["build","setup"],"type":"string"}}),
                vec!["name"],
            ),
            Self::Template => (
                json!({"template_id":template,"name":slug}),
                vec!["template_id", "name"],
            ),
            Self::Create => (
                json!({"kind":{"type":"string","enum":["template"]},"workspace_id":ws,
                "request_key":{"type":"string","description":"Fresh ULID for this selection."},
                "template_id":template,"name":slug,"digest":{"type":"string","pattern":"^sha256:[0-9a-f]{64}$"}}),
                vec![
                    "workspace_id",
                    "kind",
                    "request_key",
                    "template_id",
                    "name",
                    "digest",
                ],
            ),
            Self::Rights => (
                json!({"workspace_id":ws,"resource":{"type":"string"},"deployment":{"type":"string"}}),
                vec!["workspace_id", "resource", "deployment"],
            ),
            Self::Get => (json!({"id":id}), vec!["id"]),
            Self::List => (json!({"before":id}), vec![]),
            Self::Cancel => (
                json!({"workspace_id":ws,"id":id}),
                vec!["workspace_id", "id"],
            ),
        };
        json!({"type":"object","properties":fields,"required":required,"additionalProperties":false})
    }

    pub(super) async fn execute(
        self,
        deps: &Deps,
        cx: &ActionContext,
        input: Value,
    ) -> Result<Value> {
        match self {
            Self::Settings => {
                let _: Empty = parse(input)?;
                Ok(
                    json!({"kinds":["template"],"prompt":false,"person_limit":deps.settings.person_limit,
                    "workspace_limit":deps.settings.workspace_limit,"expires_days":30}),
                )
            }
            Self::Prompt => {
                let Prompt { name } = parse(input)?;
                let text = match name.as_str() {
                    "setup" => SETUP.to_owned(),
                    "build" => build_prompt(None)
                        .map_err(|_| OneError::Internal("unavailable prompt".into()))?,
                    _ => return Err(OneError::invalid("choose build or setup")),
                };
                Ok(json!({"name":name,"text":text}))
            }
            Self::Templates => {
                let _: Empty = parse(input)?;
                Ok(json!({"templates":ids()}))
            }
            Self::Template => {
                let Selection { template_id, name } = parse(input)?;
                preview(&template_id, &name)
            }
            Self::Rights => crate::rights::get(deps, cx, parse(input)?).await,
            Self::Create => sessions::create(deps, cx, parse(input)?).await,
            Self::Get => sessions::get(deps, cx, parse(input)?).await,
            Self::List => sessions::list(deps, cx, parse(input)?).await,
            Self::Cancel => sessions::cancel(deps, cx, parse(input)?).await,
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Empty {}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Prompt {
    name: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Selection {
    template_id: String,
    name: String,
}

fn parse<T: serde::de::DeserializeOwned>(input: Value) -> Result<T> {
    if !input.is_object() {
        return Err(OneError::invalid("expected an object"));
    }
    serde_json::from_value(input)
        .map_err(|_| OneError::invalid("check the App Studio input fields"))
}

fn ids() -> [&'static str; 3] {
    Template::ALL.map(Template::id)
}

pub(super) fn preview(id: &str, name: &str) -> Result<Value> {
    let template = Template::ALL
        .into_iter()
        .find(|t| t.id() == id)
        .ok_or_else(|| OneError::invalid("choose an available template"))?;
    let (preview, _) = Preview::private(template, name)
        .map_err(|_| OneError::invalid("check the starter and App name"))?;
    Ok(json!(preview))
}

struct Operation(Deps, Op);

#[async_trait]
impl Action for Operation {
    fn name(&self) -> &'static str {
        self.1.info().0
    }
    fn description(&self) -> &'static str {
        self.1.info().1
    }
    fn permission(&self) -> &'static str {
        self.1.permission()
    }
    fn input_schema(&self) -> Value {
        self.1.schema()
    }
    fn destructive(&self) -> bool {
        self.1 == Op::Cancel
    }
    async fn run(&self, cx: &ActionContext, input: Value) -> Result<Value> {
        self.1.execute(&self.0, cx, input).await
    }
}

pub(super) fn all(deps: &Deps) -> Vec<Arc<dyn Action>> {
    [
        Op::Settings,
        Op::Rights,
        Op::Prompt,
        Op::Templates,
        Op::Template,
        Op::Create,
        Op::List,
        Op::Get,
        Op::Cancel,
    ]
    .into_iter()
    .map(|op| Arc::new(Operation(deps.clone(), op)) as Arc<dyn Action>)
    .collect()
}
