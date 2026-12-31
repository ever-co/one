//! Read-only local release comparison. Refusals after authentication can explain
//! missing services without allowing those bytes into the local library.
use std::io::Write;

use anyhow::{Result, ensure};
use serde_json::{Value, json};

use super::{Source, Verified, compatible, library, output, profile};

/// The outer error means no trustworthy report can be shown. An inner error
/// means the release was authenticated but the local profile cannot serve it.
pub(super) fn check(
    source: &Source,
    tag: Option<&str>,
    bytes: &[u8],
    pem: &str,
    previous: Option<&Verified>,
    digest: Option<&str>,
) -> Result<(Value, Result<Verified>)> {
    let checked = ever_one_app_release::review_local(source, tag, bytes, pem, previous)?;
    ensure!(
        digest.is_none_or(|d| d == checked.digest),
        "release differs from the requested digest"
    );
    library::tag_pin(&profile(source)?, &checked.tag, &checked.digest, false)?;
    let supported = checked.release.and_then(|release| {
        compatible(release.details(), false)?;
        Ok(release.into_details())
    });
    Ok((checked.report, supported))
}

pub(super) fn refused(json: bool, info: &Value, error: &anyhow::Error) -> Result<i32> {
    // These are host requirements derived from the verified release. Do not
    // suggest passing flags to grant unsupported services or print package text
    // as shell commands.
    let requirements: Vec<_> = [
        ("needs", "service bindings"),
        ("migrations", "database migrations"),
        ("roles", "role assignment"),
        ("tools", "tool authorization"),
        ("schedules", "scheduling"),
    ]
    .into_iter()
    .filter_map(|(key, label)| {
        info[key]
            .as_array()
            .is_some_and(|entries| !entries.is_empty())
            .then_some(label)
    })
    .collect();
    let next = if !requirements.is_empty() {
        format!(
            "Choose a host with {} or ask the publisher for a self-contained release. No local permissions were granted.",
            requirements.join(", ")
        )
    } else if info["form"] == "container" {
        "Run ever one app targets to check workspace targets for this image.".to_owned()
    } else {
        "Ask the publisher for a release compatible with the local gateway.".to_owned()
    };
    output(
        json,
        &json!({"status":"refused","reason":error.to_string(),"code":2,"review":info,
            "requires":requirements,"next":next}),
    )?;
    if !json {
        writeln!(std::io::stderr(), "Local release refused. {error}")?;
    }
    Ok(2)
}

// Never print publisher text or terminal controls without escaping.
fn label(value: &Value) -> String {
    value.as_str().unwrap_or("").escape_debug().to_string()
}

pub(super) fn display(out: &mut impl Write, info: &Value) -> Result<()> {
    writeln!(
        out,
        "Local release review for {} {} ({})",
        label(&info["name"]),
        label(&info["tag"]),
        label(&info["form"])
    )?;
    writeln!(out, "Package  {}", label(&info["package"]))?;
    if info["previous"].is_object() {
        writeln!(
            out,
            "Compared with the signed requests in {}.",
            label(&info["previous"]["tag"])
        )?;
    } else {
        writeln!(out, "Compared with the default requests for a new App.")?;
    }
    writeln!(out, "Requested permissions (no grants from this review)")?;
    for line in info["rights"].as_array().into_iter().flatten() {
        let right = &line["right"];
        let values = right["values"]
            .as_array()
            .into_iter()
            .flatten()
            .map(label)
            .collect::<Vec<_>>()
            .join(", ");
        writeln!(
            out,
            "  {}  {}  {}  {}",
            label(&line["change"]),
            label(&right["kind"]),
            label(&right["name"]),
            values
        )?;
        for old in line["before"].as_array().into_iter().flatten() {
            let values = old["values"]
                .as_array()
                .into_iter()
                .flatten()
                .map(label)
                .collect::<Vec<_>>()
                .join(", ");
            writeln!(
                out,
                "    previously  {}  {}  {}",
                label(&old["kind"]),
                label(&old["name"]),
                values
            )?;
        }
    }
    for role in info["roles"].as_array().into_iter().flatten() {
        writeln!(out, "  Role  {}", label(role))?;
    }
    for need in info["needs"].as_array().into_iter().flatten() {
        writeln!(
            out,
            "  Service  {}  {}",
            label(&need["name"]),
            label(&need["type"])
        )?;
    }
    for tool in info["tools"].as_array().into_iter().flatten() {
        writeln!(
            out,
            "  Tool  {}  {}  {}",
            label(&tool["name"]),
            label(&tool["effect"]),
            label(&tool["hash"])
        )?;
    }
    differences(out, info)
}

fn differences(out: &mut impl Write, info: &Value) -> Result<()> {
    for item in info["serviceChanges"].as_array().into_iter().flatten() {
        writeln!(
            out,
            "  Service {}  {}  {} -> {}",
            label(&item["change"]),
            label(&item["name"]),
            label(&item["before"]),
            label(&item["after"])
        )?;
    }
    for item in info["toolChanges"].as_array().into_iter().flatten() {
        writeln!(
            out,
            "  Tool {}  {}  {} -> {}",
            label(&item["change"]),
            label(&item["name"]),
            label(&item["before"]["hash"]),
            label(&item["after"]["hash"])
        )?;
    }
    for item in info["schemaChanges"].as_array().into_iter().flatten() {
        writeln!(
            out,
            "  Database {}  {} retained  {} added",
            label(&item["store"]),
            item["retained"],
            item["added"]
        )?;
    }
    for step in info["migrations"].as_array().into_iter().flatten() {
        writeln!(
            out,
            "  Migration  {}  {}  {}",
            label(&step["path"]),
            label(&step["phase"]),
            label(&step["digest"])
        )?;
    }
    Ok(())
}
