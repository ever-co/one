//! Local adoption by the same bounded detector as repository deployment.
//! The reviewed result is data. No repository command is run or copied.
#[cfg(test)]
mod tests;

use anyhow::{Context as _, Result, ensure};
use ever_one_app_document::{DraftRuntime, draft};
use ever_one_build_detect::{
    Analysis, Budget, BudgetTree, Builder, DirTree, EntryKind, FileTree, Kind, Options, analyze,
    builtin, worker_hints,
};
use serde_json::{Value, json};
use sha2::{Digest as _, Sha256};
use std::io::Write as _;
use std::path::Path;

use super::{DOCUMENT, starter};

type Files = std::collections::BTreeSet<String>;

fn suggested_start(plan: &Analysis) -> Option<&str> {
    // Do not echo entrypoint text, a Procfile, source strings or script bodies.
    // These are literal commands chosen by the built-in language rules.
    plan.plan.start.as_deref().filter(|start| {
        matches!(
            *start,
            "npm start"
                | "pnpm start"
                | "yarn start"
                | "bun run start"
                | "npm run start:prod"
                | "pnpm run start:prod"
                | "yarn start:prod"
                | "node server.js"
                | "node app.js"
                | "node main.js"
                | "node index.js"
                | "node dist/main.js"
                | "uvicorn main:app --host 0.0.0.0 --port 8000"
                | "uvicorn app:app --host 0.0.0.0 --port 8000"
                | "gunicorn app:app --bind 0.0.0.0:8000"
                | "gunicorn main:app --bind 0.0.0.0:8000"
                | "gunicorn wsgi:app --bind 0.0.0.0:8000"
                | "./bin/app"
                | "deno task start"
                | "mix phx.server"
                | "bundle exec rails server -b 0.0.0.0 -p $PORT"
                | "php -S 0.0.0.0:$PORT"
        ) || (plan.framework.as_deref() == Some("django")
            && start
                .strip_prefix("gunicorn ")
                .and_then(|s| s.strip_suffix(".wsgi --bind 0.0.0.0:8000"))
                .is_some_and(|module| {
                    (1..=64).contains(&module.len())
                        && module
                            .bytes()
                            .all(|c| c.is_ascii_alphanumeric() || c == b'_')
                }))
    })
}

fn found(file: &str, line: usize) -> Value {
    json!({"source":"found","file":file,"line":line})
}

fn guessed(reason: &str) -> Value {
    json!({"source":"guessed","reason":reason})
}

fn site(files: &Files, analysis: &Analysis) -> Option<(&'static str, Value)> {
    let output = analysis.plan.static_output.as_deref();
    if let Some(dir) = ["dist", "build", "out", "site", "public"]
        .into_iter()
        .find(|d| Some(*d) == output)
    {
        let path = format!("{dir}/index.html");
        return Some((
            dir,
            if files.contains(&path) {
                found(&path, 1)
            } else {
                guessed("Expected framework build output. Run the reviewed build separately.")
            },
        ));
    }
    for folder in ["public", "dist", "out", "build", "site"] {
        let path = format!("{folder}/index.html");
        if files.contains(&path) {
            return Some((folder, found(&path, 1)));
        }
    }
    if analysis.kind == Some(Kind::Static) || files.contains("index.html") {
        let output = analysis
            .plan
            .static_output
            .as_deref()
            .filter(|dir| *dir != ".")
            .unwrap_or("public");
        let dir = match output {
            "dist" => "dist",
            "out" => "out",
            "build" => "build",
            _ => "public",
        };
        return Some((
            dir,
            guessed("Dedicated output folder. Copy or build the public files here."),
        ));
    }
    None
}

fn runtime(
    plan: &Analysis,
    files: &Files,
    name: &str,
    fields: &mut Value,
    questions: &mut Vec<&'static str>,
) -> Result<String> {
    ensure!(
        plan.kind != Some(Kind::Stack),
        "a stack has several services. Choose one App folder"
    );
    ensure!(
        !plan.monorepo || plan.root.as_deref() == Some(""),
        "choose a single App folder with --dir"
    );
    let app = matches!(plan.kind, Some(Kind::App | Kind::Image))
        || plan.builder == Some(Builder::Dockerfile);
    if !app && let Some((output, source)) = site(files, plan) {
        fields["runtime.static.dir"] = source;
        fields["runtime.static.notFound"] = guessed("Return 404 for files outside the output.");
        fields["runtime.form"] = guessed("Static output detected without a server entry point.");
        questions.push(
            "Is this the complete public output folder? Review its contents before packaging.",
        );
        return draft(name, DraftRuntime::Static(output)).context("invalid static draft or name");
    }
    ensure!(
        app,
        "no single runtime found. Choose an App folder or initialize a static project"
    );
    fields["runtime.form"] =
        if plan.builder == Some(Builder::Dockerfile) && files.contains("Dockerfile") {
            found("Dockerfile", 1)
        } else {
            guessed("A server process needs a container image.")
        };
    questions.push("Which separately built image digest should this release use?");
    questions.push("Confirm the start command, port and required services before building.");
    draft(name, DraftRuntime::Container).context("invalid container draft or name")
}

fn worker(
    file: &str,
    bytes: &[u8],
    name: &str,
    fields: &mut Value,
    questions: &mut Vec<&'static str>,
) -> Result<(String, Vec<&'static str>)> {
    let info = worker_hints::read(file, bytes)
        .context("cannot read the worker settings as JSON or TOML")?;
    let entry = info
        .entry
        .as_deref()
        .context("set main to prebuilt JavaScript in a dedicated output folder")?;
    let date = info
        .date
        .as_deref()
        .context("supply a fixed compatibility_date in the worker settings")?;
    let text = std::str::from_utf8(bytes)?;
    let source = |key: &str| {
        let lines: Vec<_> = text
            .lines()
            .enumerate()
            .filter(|(_, l)| l.contains(key))
            .collect();
        if let [(line, _)] = lines.as_slice() {
            found(file, line + 1)
        } else {
            guessed("Review the matching worker setting.")
        }
    };
    fields["runtime.form"] = guessed("Worker settings with a JavaScript entry.");
    fields["runtime.worker.entry"] = source("main");
    fields["runtime.worker.compatibilityDate"] = source("compatibility_date");
    fields["runtime.worker.nodeCompatibility"] =
        guessed("Node compatibility is off by default in this draft.");
    if info.assets.is_some() {
        fields["runtime.worker.assets.dir"] = source("directory");
    }
    questions.push("Does the bundle require Node compatibility or additional bindings?");
    questions.push("Account settings, identifiers, credentials and variable values are excluded. Review service needs separately.");
    let proposal = draft(
        name,
        DraftRuntime::Worker {
            entry,
            date,
            assets: info.assets.as_deref(),
        },
    )
    .context("invalid worker draft or name")?;
    Ok((proposal, info.needs))
}

async fn uses_zero(files: &Files, limited: &BudgetTree<'_>, budget: Budget) -> Result<bool> {
    Ok(if files.contains("package.json") {
        let package = limited
            .read("package.json", budget.per_file)
            .await
            .map_err(|_| anyhow::anyhow!("cannot safely inspect the framework manifest"))?
            .and_then(|data| serde_json::from_slice::<Value>(&data).ok());
        package.is_some_and(|p| {
            ["@ever-zero/core", "@ever-zero/kit-html"]
                .into_iter()
                .all(|id| {
                    ["dependencies", "devDependencies"]
                        .into_iter()
                        .any(|key| p[key][id].is_string())
                })
        })
    } else {
        false
    })
}

fn destination(root: &Path) -> Result<()> {
    ensure!(root.is_dir(), "select an existing project directory");
    let existing = root.join(DOCUMENT);
    if let Ok(meta) = root.join(".works").symlink_metadata() {
        ensure!(
            meta.is_dir() && !meta.is_symlink(),
            ".works must be a regular directory"
        );
    }
    ensure!(
        !existing.try_exists()? && existing.symlink_metadata().is_err(),
        "an App document already exists. Run ever one app check"
    );
    Ok(())
}

async fn inspect(root: &Path, chosen: Option<&str>) -> Result<Value> {
    destination(root)?;
    let name = chosen
        .or_else(|| root.file_name()?.to_str())
        .context("give the App a name with --name")?;
    let budget = Budget::default();
    let tree = DirTree::new(root).until(std::time::Instant::now() + budget.time);
    let limited = BudgetTree::new(&tree, budget);
    let listing = limited
        .list(5000)
        .await
        .context("cannot list the project")?;
    let files: Files = listing
        .entries
        .into_iter()
        .filter(|e| e.kind == EntryKind::File)
        .map(|e| e.path)
        .collect();
    let configs: Vec<_> = ["wrangler.json", "wrangler.toml", "wrangler.jsonc"]
        .into_iter()
        .filter(|p| files.contains(*p))
        .collect();
    ensure!(
        configs.len() <= 1,
        "choose one worker settings file before drafting"
    );
    let zero = uses_zero(&files, &limited, budget).await?;
    let presets = builtin().map_err(|_| anyhow::anyhow!("could not load framework rules"))?;
    let analysis = analyze(&limited, &presets, &Options::default())
        .await
        .map_err(|_| anyhow::anyhow!("cannot inspect the selected folder"))?;
    let mut fields = json!({
        "version":guessed("Use version 2."),"kind":guessed("Create an App."),
        "name":guessed(if chosen.is_some(){"Use the supplied name."}else{"Use the project folder name."}),
        "appSpecVersion":guessed("Use the current S1 document rules."),
    });
    let mut questions =
        vec!["Who may use this App? It starts private. No public access is requested."];
    let (text, needs) = if let Some(file) = configs.first() {
        let bytes = limited
            .read(file, budget.per_file)
            .await
            .map_err(|_| anyhow::anyhow!("cannot safely read the worker settings"))?
            .context("worker settings disappeared")?;
        worker(file, &bytes, name, &mut fields, &mut questions)?
    } else if zero {
        let folder = ["public", "dist", "out", "site"]
            .into_iter()
            .find(|dir| files.contains(&format!("{dir}/index.html")))
            .context("render the Zero site into a dedicated output folder before drafting")?;
        fields["runtime.static.dir"] = found(&format!("{folder}/index.html"), 1);
        fields["runtime.form"] = guessed("Pre-rendered HTML from a Zero project.");
        fields["runtime.static.notFound"] = guessed("Return 404 for files outside the output.");
        questions.push("Include only final rendered files. Dynamic routes and model access need a separate service.");
        (
            draft(name, DraftRuntime::Static(folder)).context("invalid static draft or name")?,
            vec![],
        )
    } else {
        (
            runtime(&analysis, &files, name, &mut fields, &mut questions)?,
            vec![],
        )
    };
    let stats = limited.stats();
    ensure!(
        stats.spent.is_none() && !stats.truncated && stats.skipped.is_empty(),
        "inspection was incomplete. Choose a smaller App folder"
    );
    let mut result = json!({"status":"draft","name":name,"document":text,"fields":fields,"questions":questions,
        "framework":analysis.framework,"language":analysis.plan.language,"start":suggested_start(&analysis),
        "port":analysis.port,"providerNeeds":needs,"serviceHints":analysis.wants.iter().map(|w|&w.kind).collect::<Vec<_>>(),
        "reviewBuild":analysis.plan.build.is_some(),"settingsCount":analysis.variables.len()});
    let form = super::read_bytes(text.as_bytes())
        .value
        .context("missing draft")?["spec"]["runtime"]["form"]
        .clone();
    if zero {
        result["framework"] = json!("ever-zero");
    }
    if form != "container" {
        result["start"] = Value::Null;
        result["port"] = if form == "static" {
            json!(8080)
        } else {
            Value::Null
        };
    }
    result["form"] = form;
    fingerprint(root, result)
}

fn fingerprint(root: &Path, mut result: Value) -> Result<Value> {
    // Bind acceptance to the reviewed folder as well as every displayed value.
    let mut hash = Sha256::new();
    hash.update(b"one.local-app-draft.v1");
    hash.update(Sha256::digest(root.as_os_str().as_encoded_bytes()));
    hash.update(serde_json::to_vec(&result)?);
    result["digest"] = json!(format!("sha256:{}", hex::encode(hash.finalize())));
    Ok(result)
}

async fn render(dir: &Path, name: Option<&str>, json: bool, approved: Option<&str>) -> Result<()> {
    let root = dir
        .canonicalize()
        .context("open an existing project directory")?;
    let report = inspect(&root, name).await?;
    let text = report["document"].as_str().context("missing draft")?;
    let mut out = std::io::stdout().lock();
    if let Some(pin) = approved {
        ensure!(
            report["digest"] == pin,
            "draft changed. Review a new proposal"
        );
        starter::write_document(&root, text)?;
        writeln!(
            out,
            "Created {DOCUMENT}. Review the document before packaging."
        )?;
    } else if json {
        writeln!(out, "{report}")?;
    } else {
        writeln!(out, "{text}")?;
        for key in [
            "framework",
            "language",
            "start",
            "port",
            "providerNeeds",
            "serviceHints",
            "settingsCount",
        ] {
            if !report[key].is_null() {
                writeln!(out, "{key}  {}", report[key])?;
            }
        }
        for question in report["questions"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
        {
            writeln!(out, "- {question}")?;
        }
        writeln!(
            out,
            "Review field sources with --json. To create {DOCUMENT}, run ever one app init with the same folder and name options and --from-draft {}",
            report["digest"].as_str().unwrap_or_default()
        )?;
    }
    Ok(())
}

pub(super) async fn command(dir: &Path, name: Option<&str>, json: bool, pin: Option<&str>) -> i32 {
    match render(dir, name, json, pin).await {
        Ok(()) => 0,
        Err(error) => {
            if json {
                let _ = writeln!(
                    std::io::stdout(),
                    "{}",
                    json!({"status":"refused","reason":error.to_string()})
                );
            } else {
                let _ = writeln!(std::io::stderr(), "ever-one app: {error}");
            }
            2
        }
    }
}
