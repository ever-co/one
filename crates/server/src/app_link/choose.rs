//! First deployment from a terminal. No destination is implied by list order,
//! a lone result or a saved credential. The normal placement flow still reads
//! and checks the chosen objects and asks before creating the resource.
use super::{Link, Snapshot, field, fleet, placement, platform};
use anyhow::{Context as _, Result, ensure};
use serde_json::{Value, json};
use std::io::{BufRead as _, IsTerminal as _, Read as _, Write as _};

fn answer(prompt: &str) -> Result<String> {
    let mut out = std::io::stderr().lock();
    write!(out, "{prompt}")?;
    out.flush()?;
    let mut line = String::new();
    std::io::stdin().lock().take(256).read_line(&mut line)?;
    ensure!(
        line.is_empty() || line.ends_with('\n'),
        "incomplete selection"
    );
    Ok(line.trim().to_owned())
}

fn selected(line: &str, count: usize) -> Result<Option<usize>> {
    if line.is_empty() {
        return Ok(None);
    }
    let index = line
        .parse::<usize>()
        .ok()
        .filter(|n| (1..=count).contains(n));
    Ok(Some(index.context("choose a number from the list")? - 1))
}

fn menu(title: &str, choices: &[(String, String)]) -> Result<Option<String>> {
    ensure!(
        choices.len() <= 100,
        "too many choices. Use deploy --app-project SLUG --target ID --plan"
    );
    let mut out = std::io::stderr().lock();
    writeln!(out, "{title}")?;
    for (index, (_, label)) in choices.iter().enumerate() {
        writeln!(out, "  {}. {label}", index + 1)?;
    }
    drop(out);
    let line = answer("Number (Enter cancels): ")?;
    Ok(selected(&line, choices.len())?.map(|i| choices[i].0.clone()))
}

fn projects(rows: &Value) -> Result<Vec<(String, String)>> {
    let mut options = Vec::new();
    for row in rows.as_array().context("missing workspace projects")? {
        if row["kind"] == "app" {
            let slug = field(&row["slug"])?;
            options.push((slug.clone(), slug));
        }
    }
    options.sort();
    ensure!(
        !options.is_empty(),
        "create an App project in this workspace first"
    );
    ensure!(
        options.windows(2).all(|pair| pair[0] != pair[1]),
        "ambiguous App project"
    );
    Ok(options)
}

async fn create(app: &Snapshot, group: Option<&str>) -> Result<i32> {
    ensure!(
        std::io::stdout().is_terminal() && std::io::stderr().is_terminal(),
        "review the deployment in a terminal or use --app-project SLUG --target ID --plan"
    );
    ensure!(
        app.public_access && app.standard_output,
        "first deployment requires explicit public access and prebuilt public/ files. Use a gateway for a private App"
    );
    super::protected_path()?;
    writeln!(
        std::io::stderr(),
        "One workspace at {}. Only development deployments are available here.",
        platform()?
    )?;
    let list = placement::request("projects.list", json!({})).await?;
    let Some(project) = menu("App project", &projects(&list)?)? else {
        return Ok(6);
    };
    let mut choices = Vec::new();
    for row in fleet::visible(group).await? {
        let id = field(&row["id"])?;
        let name = field(&row["name"])?;
        let kind = field(&row["kind"])?;
        choices.push((id.clone(), format!("{name} ({kind}, {id})")));
    }
    ensure!(
        !choices.is_empty(),
        "no healthy matching workspace targets. Run ever one app targets to check availability"
    );
    let Some(target) = menu("Deployment target", &choices)? else {
        return Ok(6);
    };
    placement::folder(&project, Some(&target), group, None, false, false).await
}

/// A new destination completes the whole flow. Linking an existing resource
/// continues through the normal linked-folder checks.
pub(super) async fn first(app: &Snapshot) -> Result<Option<i32>> {
    let line = answer(
        "Existing One resource (res_…), new, or new GROUP for a server group (Enter cancels): ",
    )?;
    let fields: Vec<_> = line.split_whitespace().collect();
    match fields.as_slice() {
        [] => Ok(Some(6)),
        ["new"] => Ok(Some(create(app, None).await?)),
        ["new", group] => Ok(Some(create(app, Some(group)).await?)),
        [resource] => {
            let code = super::connect(&Link {
                resource: (*resource).to_owned(),
                json: false,
            })
            .await?;
            Ok((code != 0).then_some(code))
        }
        _ => {
            anyhow::bail!("enter an existing resource id, new, or new followed by the server group")
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn public_menu_is_unambiguous_and_has_no_default() -> Result<()> {
        assert_eq!(selected("", 1)?, None);
        assert_eq!(selected("2", 2)?, Some(1));
        for value in [
            "0",
            "3",
            "-1",
            "one",
            "1 extra",
            "99999999999999999999999999999999",
        ] {
            assert!(selected(value, 2).is_err());
        }
        let row = json!({"kind":"app","slug":"one","secret":"never shown"});
        assert_eq!(
            projects(&json!([{"slug":"other"},row]))?,
            [("one".to_owned(), "one".to_owned())]
        );
        assert!(projects(&json!([row, row])).is_err());
        assert!(projects(&json!([{"kind":"app","slug":"bad\nname"}])).is_err());
        Ok(())
    }
}
