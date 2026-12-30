//! Read-only authoring comparison. Never read credentials, run an App or write a grant.
use std::io::Write as _;

use anyhow::Result;
use ever_one_app_document::AppPlace;
use serde_json::Value;

impl super::TargetOptions {
    pub(super) fn rights_report(
        &self,
        candidate: &super::super::Document,
        kind: &str,
        environment: &str,
    ) -> Result<Option<Value>> {
        if !self.rights || !candidate.is_clean() {
            return Ok(None);
        }
        let previous = self
            .previous_document
            .as_ref()
            .map(|path| super::super::read_file(path, super::super::SPEC_LIMIT))
            .transpose()?;
        let previous = previous.as_deref().map(super::super::read_bytes);
        let place = AppPlace {
            target: Some(kind),
            environment: Some(environment),
        };
        ever_one_app_release::review_documents(previous.as_ref(), candidate, place).map(Some)
    }
}

/// Quote the values as data even in the terminal. Do not copy document descriptions.
pub(super) fn print(out: &mut impl std::io::Write, report: &Value) -> Result<()> {
    writeln!(
        out,
        "Requested rights for {} on {} in {}",
        report["name"], report["target"], report["environment"]
    )?;
    if report["previousRightsHash"].is_null() {
        writeln!(out, "Compared with default access.")?;
    } else {
        writeln!(out, "Previous request  {}", report["previousRightsHash"])?;
    }
    for line in report["rights"].as_array().into_iter().flatten() {
        writeln!(
            out,
            "  {}  {}",
            line["change"].as_str().unwrap_or_default(),
            line["right"]
        )?;
    }
    for key in ["roles", "needs", "schedules"] {
        if report[key].as_array().is_some_and(|a| !a.is_empty()) {
            writeln!(out, "  {key}  {}", report[key])?;
        }
    }
    writeln!(out, "Rights hash  {}", report["rightsHash"])?;
    writeln!(out, "Document comparison only. No rights were granted.")?;
    Ok(())
}

pub(super) fn standalone(
    read: &super::super::Document,
    machine: bool,
    report: Option<&Value>,
) -> Result<()> {
    let mut out = std::io::stdout().lock();
    if let Some(report) = report {
        if machine {
            let mut result = super::super::check_json(read);
            result["review"] = report.clone();
            writeln!(out, "{result}")?;
        } else {
            writeln!(out, "{}", super::super::check_report(read, false))?;
            print(&mut out, report)?;
        }
    } else {
        writeln!(out, "{}", super::super::check_report(read, machine))?;
    }
    Ok(())
}
