//! Offline S1 comparison. A saved report is descriptive, never deployment authority.
mod rights;

use anyhow::{Context as _, Result, ensure};
use ever_one_app_document::{CapabilityReport, ComparisonOptions, read_for_target};
use serde_json::{Value, json};
use std::io::Write as _;
use std::path::{Path, PathBuf};
use time::{OffsetDateTime, format_description::well_known::Rfc3339};

#[derive(Debug, clap::Args)]
pub(crate) struct TargetOptions {
    /// Show the document's requested access without granting it.
    #[arg(long)]
    rights: bool,
    /// Compare requested rights with an earlier version 2 document of this App.
    #[arg(long, requires = "rights", value_name = "FILE")]
    previous_document: Option<PathBuf>,
    /// Compare with the installed development preview and check prebuilt files.
    #[arg(long)]
    local: bool,
    /// Compare with an S1 JSON capability report. Repeat to supply alternatives.
    #[arg(long, value_name = "FILE")]
    target_report: Vec<PathBuf>,
    /// Environment for target comparisons. Defaults to development.
    #[arg(long)]
    environment: Option<String>,
}

fn local_report(now: OffsetDateTime) -> Result<CapabilityReport> {
    let worker = crate::app_dev::worker::available().is_ok();
    let mut forms = vec!["static"];
    if worker {
        forms.push("worker");
    }
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    let needs = if worker {
        ever_one_local_needs::offered()
    } else {
        json!({})
    };
    #[cfg(not(all(target_os = "linux", target_arch = "x86_64")))]
    let needs = json!({});
    Ok(serde_json::from_value(json!({
        "kind":"local","target":"local","checkedAt":now.format(&Rfc3339)?,
        "privateNetwork":false,"forms":forms,"helpers":[],"needs":needs,
        "domain":{"own":false,"wildcard":false,"freeAddress":true},
        "plan":{"name":"development","schedules":0,"bundleBytes":10*1024*1024},
        "services":{"mail":false,"mailIn":false,"eventRetries":false,"requestBody":"collected"},
        "gradualStart":false
    }))?)
}

fn saved(path: &Path, now: OffsetDateTime, index: usize) -> Result<CapabilityReport> {
    let bytes = super::read_file(path, super::SPEC_LIMIT)?;
    let mut report: CapabilityReport = serde_json::from_slice(&bytes)
        .ok()
        .context("expected an S1 JSON target report")?;
    ensure!(
        matches!(
            report.kind.as_str(),
            "edge-cloud" | "node" | "kubernetes" | "local"
        ),
        "unknown S1 target kind"
    );
    let date = report
        .checked_at
        .as_deref()
        .and_then(|s| OffsetDateTime::parse(s, &Rfc3339).ok())
        .context("target report needs a checkedAt timestamp")?;
    ensure!(
        date <= now && now - date <= time::Duration::hours(24),
        "refresh the target report before comparing"
    );
    // Never print target identifiers or unknown fields supplied by an external report.
    report.target = Some(format!("report-{index}"));
    Ok(report)
}

fn preview(file: &Path, bytes: &[u8]) -> Result<()> {
    ensure!(
        file.ends_with(super::DOCUMENT),
        "use the App's .works/works.yml file"
    );
    let root = file
        .parent()
        .and_then(Path::parent)
        .context("missing App directory")?;
    let root = if root.as_os_str().is_empty() {
        Path::new(".")
    } else {
        root
    }
    .canonicalize()?;
    crate::app_dev::check_secrets(&root)?;
    if let Some(worker) = super::preview_worker(&root)? {
        worker.check_settings()?;
        #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
        worker.check_migrations()?;
        #[cfg(not(all(target_os = "linux", target_arch = "x86_64")))]
        let _ = worker;
    } else {
        super::preview(&root)?;
    }
    ensure!(
        super::read_file(&root.join(super::DOCUMENT), super::SPEC_LIMIT)? == bytes,
        "document changed while checking"
    );
    Ok(())
}

impl TargetOptions {
    pub(super) fn run(self, file: &Path, machine: bool) -> Result<i32> {
        let bytes = super::read_file(file, super::SPEC_LIMIT)?;
        if !self.local && self.target_report.is_empty() {
            ensure!(
                self.environment.is_none(),
                "select --local or --target-report for an environment"
            );
            let read = super::read_bytes(&bytes);
            let report = self.rights_report(&read, "local", "development")?;
            rights::standalone(&read, machine, report.as_ref())?;
            return Ok(i32::from(!read.is_clean()));
        }
        let environment = self.environment.as_deref().unwrap_or("development");
        ensure!(
            !environment.is_empty()
                && environment.len() <= 64
                && environment
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'-'),
            "invalid environment name"
        );
        ensure!(
            !self.local || environment == "development",
            "the local preview uses the development environment"
        );
        ensure!(self.target_report.len() <= 16, "supply at most 16 reports");
        let now = OffsetDateTime::now_utc();
        let mut reports = Vec::new();
        if self.local {
            reports.push(local_report(now)?);
        }
        for (i, path) in self.target_report.iter().enumerate() {
            reports.push(saved(path, now, i + 1)?);
        }
        let (primary, others) = reports.split_first().context("missing target")?;
        let options = || ComparisonOptions {
            environment: Some(environment),
            others: &[],
            settled: &[],
        };
        let (read, comparison) = read_for_target(&bytes, primary, options());
        let local_error = self.local && read.is_clean() && preview(file, &bytes).is_err();
        let valid = read.is_clean() && !local_error;
        let mut fits = Vec::new();
        if !valid {
            for other in others {
                let (candidate, choice) = read_for_target(&bytes, other, options());
                if candidate.is_clean() && choice.is_some() {
                    fits.push(
                        other
                            .target
                            .as_deref()
                            .context("missing alternative name")?,
                    );
                }
            }
        }
        let report = self.rights_report(&read, &primary.kind, environment)?;
        let outcome = Outcome {
            report: report.as_ref(),
            environment,
            primary,
            read: &read,
            comparison: comparison.as_ref(),
            fits: &fits,
            local: self.local,
            local_error,
        };
        outcome.print(machine)?;
        Ok(i32::from(!valid))
    }
}

struct Outcome<'a> {
    report: Option<&'a Value>,
    environment: &'a str,
    primary: &'a CapabilityReport,
    read: &'a super::Document,
    comparison: Option<&'a ever_one_app_document::Comparison>,
    fits: &'a [&'a str],
    local: bool,
    local_error: bool,
}

impl Outcome<'_> {
    fn print(self, machine: bool) -> Result<()> {
        let Self {
            report,
            environment,
            primary,
            read,
            comparison,
            fits,
            local,
            local_error,
        } = self;
        let valid = read.is_clean() && !local_error;
        let form = comparison.and_then(|c| c.form.as_deref());
        let needs = comparison.map_or(&[][..], |c| c.needs.as_slice());
        let mut out = std::io::stdout().lock();
        if machine {
            let mut result = super::check_json(read);
            result["valid"] = json!(valid);
            if let Some(review) = report {
                result["review"] = review.clone();
            }
            result["target"] = json!(primary.target);
            result["kind"] = json!(primary.kind);
            result["form"] = json!(form);
            let resolved = needs.iter().enumerate().map(|(index, item)| {
                json!({
                    "index": index,
                    "kind": item.kind,
                    "how": item.how,
                    "engine": item.engine
                })
            });
            result["needs"] = Value::Array(resolved.collect());
            result["fits"] = json!(fits);
            if local {
                result["localReport"] = serde_json::to_value(primary)?;
            }
            if local_error {
                result["issues"]
                    .as_array_mut()
                    .context("missing issues")?
                    .push(json!({
                        "level":"error","code":"local_preview_unavailable"
                    }));
            }
            writeln!(out, "{result}")?;
        } else {
            writeln!(out, "Checking {} for {environment}.", primary.kind)?;
            for issue in &read.issues {
                writeln!(
                    out,
                    "{}:{} {} ({:?})",
                    issue.line,
                    issue.column,
                    issue.code.as_str(),
                    issue.level
                )?;
            }
            if local_error {
                writeln!(
                    out,
                    "local_preview_unavailable. Check .works/works.yml, service settings and prebuilt files."
                )?;
            }
            if let Some(form) = form {
                writeln!(out, "Runtime  {form}")?;
            }
            for item in needs {
                writeln!(
                    out,
                    "Need  {}  {}",
                    item.kind,
                    item.engine.as_deref().unwrap_or_default()
                )?;
            }
            if let Some(review) = report {
                rights::print(&mut out, review)?;
            }
            if !fits.is_empty() {
                writeln!(out, "Other reports that fit  {}", fits.join(", "))?;
            }
            writeln!(
                out,
                "{}",
                if valid {
                    "Target check passed."
                } else {
                    "Target check failed."
                }
            )?;
        }
        Ok(())
    }
}
