//! The compute simulator uses the same workspace actions as MCP and the console.
//! Invoke each action once. After a lost response the caller reuses the same request key.

use std::io::Write as _;

use anyhow::ensure;
use clap::{Args, Subcommand};
use serde_json::{Value, json};

use crate::resources_cli::{EXIT_ERROR, EXIT_OK, EXIT_REFUSED, invoke};

/// Top-level commands, flattened into the CLI so each family shares its output options.
#[derive(Debug, Subcommand)]
pub(crate) enum Preview {
    /// Simulate VM rentals and quote compute. Preview only, no hardware or charges.
    /// Uses `ONE_URL` and `ONE_API_KEY` on installations that enable the simulator.
    Rentals {
        #[command(subcommand)]
        action: Rentals,
        /// Print only the action response as compact JSON.
        #[arg(long, global = true)]
        json: bool,
    },
    /// Simulate a CI runner. Preview only, no jobs run or charges incurred.
    Runners {
        #[command(subcommand)]
        action: Runners,
        /// Print only the action response as compact JSON.
        #[arg(long, global = true)]
        json: bool,
    },
    /// Simulate snapshots. Preview only, no disk data copied or charges incurred.
    Snapshots {
        #[command(subcommand)]
        action: Snapshots,
        /// Print only the action response as compact JSON.
        #[arg(long, global = true)]
        json: bool,
    },
}

#[derive(Debug, Subcommand)]
pub(crate) enum Rentals {
    /// Show simulated capacity and rates.
    Catalog,
    /// Show simulated usage, remaining budget and every VM, runner and snapshot interval.
    Usage,
    /// Estimate a simulated VM, runner or snapshot without creating it.
    ///
    /// Try `ever-one rentals quote --kind vm --size c4 --seconds 600`.
    Quote(Quote),
    /// Ask a human manager to review this simulated quote in the console.
    /// API keys cannot approve quotes. Requesting review does not extend the expiry.
    RequestApproval {
        quote_id: String,
        /// Confirm sending the request for review.
        #[arg(long, required = true)]
        yes: bool,
    },
    /// Check an unused simulated quote with the same API key that created it.
    QuoteStatus { quote_id: String },
    /// Create a simulated VM from a new VM quote.
    Create(Commit),
    /// List this workspace's simulated VMs.
    List,
    /// Show one simulated VM.
    Get { id: String },
    /// Restart a simulated VM from a quote with --operation start.
    Start(Commit),
    /// Stop a simulated VM.
    Stop(Change),
}

#[derive(Debug, Subcommand)]
pub(crate) enum Runners {
    /// Create a simulated runner using `rentals quote --kind runner`.
    Create(Commit),
    /// List this workspace's simulated runners.
    List,
    /// Show one simulated runner.
    Get { id: String },
    /// Cancel a simulated runner.
    Cancel(Change),
}

#[derive(Debug, Subcommand)]
pub(crate) enum Snapshots {
    /// Record a simulated snapshot using `rentals quote --kind snapshot`.
    Create(Commit),
    /// List this workspace's simulated snapshots.
    List,
    /// Show one simulated snapshot.
    Get { id: String },
    /// Create a simulated VM from a quote with --kind vm --operation restore.
    Restore(Commit),
}

#[derive(Debug, Args)]
pub(crate) struct Quote {
    /// What to simulate.
    #[arg(long, value_parser = ["vm", "runner", "snapshot"])]
    kind: String,
    /// Machine size for a VM or runner.
    #[arg(long, value_parser = ["c4", "c8", "c16", "c32"])]
    size: Option<String>,
    /// Maximum runtime or retention, up to 31 days (6 hours for runners).
    #[arg(long, value_parser = clap::value_parser!(u32).range(1..=2_678_400))]
    seconds: u32,
    /// Simulation region.
    #[arg(long, default_value = "test-1")]
    region: String,
    /// Image for a new VM (default linux-test).
    #[arg(long, conflicts_with = "source_id")]
    image_id: Option<String>,
    /// Restart a stopped VM or restore a snapshot to a new VM.
    #[arg(long, value_parser = ["start", "restore"], requires = "source_id")]
    operation: Option<String>,
    /// Source VM for a snapshot or restart, or source snapshot for a restore.
    #[arg(long)]
    source_id: Option<String>,
    /// Runner repository in owner/name form.
    #[arg(long)]
    repository: Option<String>,
    /// Runner job reference.
    #[arg(long)]
    job_ref: Option<String>,
    /// Storage ceiling in GiB for a snapshot. Must cover the source disk.
    #[arg(long, value_parser = clap::value_parser!(u32).range(1..=4096))]
    gib: Option<u32>,
}

impl Quote {
    fn input(&self) -> anyhow::Result<Value> {
        let mut input = json!({
            "kind": self.kind, "seconds": self.seconds, "region": self.region
        });
        ensure!(
            self.size.is_some() == (self.kind != "snapshot"),
            "--size is required for VMs and runners only"
        );
        ensure!(
            self.gib.is_some() == (self.kind == "snapshot"),
            "--gib is required for snapshots only"
        );
        ensure!(
            self.kind == "vm" || (self.operation.is_none() && self.image_id.is_none()),
            "--operation and --image-id apply to VMs only"
        );
        ensure!(
            self.source_id.is_some() == (self.kind == "snapshot" || self.operation.is_some()),
            "--source-id is required only for a snapshot, start or restore"
        );
        if let Some(size) = &self.size {
            input["size"] = json!(size);
        }
        if let Some(source) = &self.source_id {
            input["sourceId"] = json!(source);
        }
        if self.kind == "runner" {
            let (Some(repo), Some(job)) = (&self.repository, &self.job_ref) else {
                anyhow::bail!("a runner requires --repository and --job-ref");
            };
            ensure!(
                self.seconds <= 21_600,
                "a runner is limited to 21600 seconds"
            );
            ensure!(
                (1..=128).contains(&job.len())
                    && job
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b"._:-".contains(&b)),
                "--job-ref must be 1 to 128 ASCII letters, digits or ._:-"
            );
            input["repository"] = json!(repo);
            input["jobRef"] = json!(job);
        } else {
            ensure!(
                self.repository.is_none() && self.job_ref.is_none(),
                "--repository and --job-ref apply to runners only"
            );
            if let Some(gib) = self.gib {
                input["gib"] = json!(gib);
            } else if let Some(operation) = &self.operation {
                input["operation"] = json!(operation);
            } else {
                input["imageId"] = json!(self.image_id.as_deref().unwrap_or("linux-test"));
            }
        }
        Ok(input)
    }
}

#[derive(Debug, Args)]
struct Confirmation {
    /// Use 8 to 80 letters, digits, underscores or hyphens. Reuse this key when retrying.
    #[arg(long)]
    request_key: String,
    /// Confirm this preview change. No real resources or charges.
    #[arg(long, required = true)]
    yes: bool,
}

impl Confirmation {
    fn key(&self) -> anyhow::Result<&str> {
        ensure!(self.yes, "pass --yes to confirm this preview change");
        ensure!(
            (8..=80).contains(&self.request_key.len())
                && self
                    .request_key
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"_-".contains(&b)),
            "--request-key must be 8 to 80 ASCII letters, digits, underscores or hyphens"
        );
        Ok(&self.request_key)
    }
}

#[derive(Debug, Args)]
pub(crate) struct Commit {
    /// ID returned by rentals quote for this operation.
    #[arg(long)]
    quote_id: String,
    /// Exact simulated ceiling in billionths of a US dollar, as a decimal integer.
    #[arg(long)]
    max_nano_usd: String,
    #[command(flatten)]
    confirm: Confirmation,
}

impl Commit {
    fn input(&self) -> anyhow::Result<Value> {
        let max = &self.max_nano_usd;
        ensure!(
            max.bytes().all(|b| b.is_ascii_digit()) && max.parse::<u64>().is_ok(),
            "--max-nano-usd must be an unsigned 64-bit decimal integer"
        );
        Ok(json!({"quoteId": self.quote_id, "requestKey": self.confirm.key()?, "maxNanoUsd": max}))
    }
}

#[derive(Debug, Args)]
pub(crate) struct Change {
    id: String,
    #[command(flatten)]
    confirm: Confirmation,
}

impl Change {
    fn input(&self) -> anyhow::Result<Value> {
        Ok(json!({"id": self.id, "requestKey": self.confirm.key()?}))
    }
}

/// Keep sub-cent precision even for a single second of simulated storage.
fn usd(nano: u128) -> String {
    let whole = nano / 1_000_000_000;
    let fraction = format!("{:09}", nano % 1_000_000_000);
    let digits = fraction.trim_end_matches('0').len().max(2);
    format!("${whole}.{}", &fraction[..digits])
}

/// Show the cost alongside the raw quote, whose exact ID and ceiling are needed to proceed.
fn quote_summary(body: &Value) -> Option<String> {
    if body["currency"] != "USD" || !body["quoteId"].is_string() {
        return None;
    }
    let rate = body["nanoUsdPerSecond"].as_str()?.parse::<u128>().ok()?;
    let total = body["totalNanoUsd"].as_str()?.parse::<u128>().ok()?;
    Some(format!(
        "{} per second · {} per hour · {} maximum",
        usd(rate),
        usd(rate.checked_mul(3600)?),
        usd(total)
    ))
}

impl Preview {
    fn call(&self) -> anyhow::Result<(&'static str, Value, bool)> {
        let ((name, input), json) = match self {
            Self::Rentals { action, json } => (
                match action {
                    Rentals::Catalog => ("compute.rentals.catalog", json!({})),
                    Rentals::Usage => ("compute.rentals.usage", json!({})),
                    Rentals::Quote(args) => ("compute.rentals.quote", args.input()?),
                    Rentals::RequestApproval { quote_id, yes } => {
                        ensure!(*yes, "pass --yes to request a manager's review");
                        ("compute.rentals.request_approval", json!({"id":quote_id}))
                    }
                    Rentals::QuoteStatus { quote_id } => {
                        ("compute.rentals.quote_status", json!({"id":quote_id}))
                    }
                    Rentals::Create(args) => ("compute.rentals.create", args.input()?),
                    Rentals::List => ("compute.rentals.list", json!({})),
                    Rentals::Get { id } => ("compute.rentals.get", json!({"id": id})),
                    Rentals::Start(args) => ("compute.rentals.start", args.input()?),
                    Rentals::Stop(args) => ("compute.rentals.stop", args.input()?),
                },
                json,
            ),
            Self::Runners { action, json } => (
                match action {
                    Runners::Create(args) => ("compute.runners.create", args.input()?),
                    Runners::List => ("compute.runners.list", json!({})),
                    Runners::Get { id } => ("compute.runners.get", json!({"id": id})),
                    Runners::Cancel(args) => ("compute.runners.cancel", args.input()?),
                },
                json,
            ),
            Self::Snapshots { action, json } => (
                match action {
                    Snapshots::Create(args) => ("compute.snapshots.create", args.input()?),
                    Snapshots::List => ("compute.snapshots.list", json!({})),
                    Snapshots::Get { id } => ("compute.snapshots.get", json!({"id": id})),
                    Snapshots::Restore(args) => ("compute.snapshots.restore", args.input()?),
                },
                json,
            ),
        };
        Ok((name, input, *json))
    }

    pub(crate) async fn run(self) -> i32 {
        let result = async {
            let (name, input, json) = self.call()?;
            let (ok, body) = invoke(name, &input).await?;
            anyhow::Ok((ok, body, json))
        }
        .await;
        match result {
            Ok((true, body, json)) => {
                if json {
                    let _ = writeln!(std::io::stdout(), "{body}");
                } else {
                    let mut out = std::io::stdout().lock();
                    let _ = writeln!(out, "Preview only. No charges or hardware allocated.");
                    if let Some(summary) = quote_summary(&body) {
                        let _ = writeln!(out, "{summary}");
                    }
                    match body["approval"].as_str() {
                        Some("required") => {
                            let _ = writeln!(
                                out,
                                "A manager must review this quote in the console. Run `ever-one rentals request-approval <quote-id> --yes`."
                            );
                        }
                        Some("pending") => {
                            let _ = writeln!(
                                out,
                                "Waiting for a manager in the console. Check with `ever-one rentals quote-status <quote-id>`."
                            );
                        }
                        _ => {}
                    }
                    let _ = writeln!(out, "{body:#}");
                }
                EXIT_OK
            }
            Ok((false, body, true)) => {
                let _ = writeln!(std::io::stderr(), "{body}");
                EXIT_REFUSED
            }
            Ok((false, body, false)) => {
                let detail = body["detail"]
                    .as_str()
                    .unwrap_or("the platform refused this request");
                let _ = writeln!(std::io::stderr(), "refused: {detail}");
                EXIT_REFUSED
            }
            Err(error) => {
                let _ = writeln!(std::io::stderr(), "error: {error:#}");
                EXIT_ERROR
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use clap::Parser as _;
    use serde_json::{Value, json};

    use crate::{Cli, Command};

    #[test]
    fn quote_summary_keeps_single_nano_dollars_and_large_exact_amounts() {
        let body = json!({"quoteId":"q1", "currency":"USD", "nanoUsdPerSecond":"1",
            "totalNanoUsd":"9007199254740993"});
        assert_eq!(
            super::quote_summary(&body).unwrap(),
            "$0.000000001 per second · $0.0000036 per hour · $9007199.254740993 maximum"
        );
        assert_eq!(super::usd(1_100_000_000), "$1.10");
        assert!(super::quote_summary(&json!({"state":"ready"})).is_none());
    }

    /// Exercise the actual CLI grammar and validation without sending a request.
    fn parse(words: &str) -> anyhow::Result<(&'static str, Value, bool)> {
        let args = std::iter::once("ever-one").chain(words.split_whitespace());
        match Cli::try_parse_from(args)?.command {
            Command::ComputePreview(preview) => preview.call(),
            _ => anyhow::bail!("unexpected command"),
        }
    }

    #[test]
    fn vm_quotes_distinguish_new_stopped_and_restored_sources() {
        let quote = "rentals quote --kind vm --size c4 --seconds 60";
        assert_eq!(
            parse(&format!("{quote} --json")).unwrap(),
            (
                "compute.rentals.quote",
                json!({"kind":"vm","size":"c4","seconds":60,"region":"test-1","imageId":"linux-test"}),
                true,
            )
        );
        for operation in ["start", "restore"] {
            let input = parse(&format!("{quote} --operation {operation} --source-id src"))
                .unwrap()
                .1;
            assert_eq!(
                input,
                json!({"kind":"vm","size":"c4","seconds":60,"region":"test-1",
                "operation":operation,"sourceId":"src"})
            );
        }
    }

    #[test]
    fn runner_and_snapshot_quotes_send_only_their_fields() {
        let runner = parse(
            "rentals quote --kind runner --repository org/repo --job-ref ci:1.0_test-1 \
             --size c8 --seconds 21600",
        )
        .unwrap();
        assert_eq!(
            runner.1,
            json!({"kind":"runner","size":"c8","region":"test-1","repository":"org/repo",
            "jobRef":"ci:1.0_test-1","seconds":21600})
        );
        let copy =
            parse("rentals quote --kind snapshot --source-id vm_1 --gib 32 --seconds 2678400")
                .unwrap();
        assert_eq!(
            copy.1,
            json!({"kind":"snapshot","sourceId":"vm_1","gib":32,
            "seconds":2_678_400,"region":"test-1"})
        );
    }

    #[test]
    fn approval_commands_can_request_and_check_but_never_decide() {
        assert_eq!(
            parse("rentals request-approval q1 --yes --json").unwrap(),
            ("compute.rentals.request_approval", json!({"id":"q1"}), true)
        );
        assert_eq!(
            parse("rentals quote-status q1").unwrap(),
            ("compute.rentals.quote_status", json!({"id":"q1"}), false)
        );
        assert!(parse("rentals quote-status q1 --json").unwrap().2);
        for args in [
            "rentals request-approval q1",
            "rentals request-approval --yes",
            "rentals request-approval q1 --yes --decision approve",
            "rentals quote-status",
            "rentals approve q1 --yes",
            "rentals reject q1 --yes",
        ] {
            assert!(parse(args).is_err(), "{args}");
        }
    }

    #[test]
    fn reads_and_mutations_reach_the_matching_actions() {
        assert_eq!(
            parse("rentals catalog").unwrap(),
            ("compute.rentals.catalog", json!({}), false)
        );
        assert_eq!(
            parse("rentals usage --json").unwrap(),
            ("compute.rentals.usage", json!({}), true)
        );
        for family in ["rentals", "runners", "snapshots"] {
            let (name, body, _) = parse(&format!("{family} list")).unwrap();
            assert_eq!(name, format!("compute.{family}.list"));
            assert_eq!(body, json!({}));
            let (name, body, _) = parse(&format!("{family} get item")).unwrap();
            assert_eq!(name, format!("compute.{family}.get"));
            assert_eq!(body, json!({"id":"item"}));
        }
        let confirm = "--request-key retry_01 --yes --json";
        for command in [
            "rentals create",
            "rentals start",
            "snapshots create",
            "snapshots restore",
            "runners create",
        ] {
            let (name, body, json) = parse(&format!(
                "{command} --quote-id q1 --max-nano-usd 9007199254740993 {confirm}"
            ))
            .unwrap();
            assert_eq!(name, format!("compute.{}", command.replace(' ', ".")));
            assert_eq!(
                body,
                json!({"quoteId":"q1","requestKey":"retry_01","maxNanoUsd":"9007199254740993"})
            );
            assert!(json);
        }
        for command in ["rentals stop", "runners cancel"] {
            let (name, body, _) = parse(&format!("{command} id_1 {confirm}")).unwrap();
            assert_eq!(name, format!("compute.{}", command.replace(' ', ".")));
            assert_eq!(body, json!({"id":"id_1","requestKey":"retry_01"}));
        }
    }

    #[test]
    fn ambiguous_quotes_and_unconfirmed_changes_fail_before_transport() {
        for args in [
            "rentals quote --kind vm --seconds 0 --size c4",
            "rentals quote --kind vm --seconds 60 --size c4 --source-id vm_1",
            "rentals quote --kind vm --seconds 60 --operation restore --source-id s1",
            "rentals quote --kind vm --seconds 60 --size c8 --operation start",
            "rentals quote --kind runner --size c8 --seconds 60 --repository a/b",
            "rentals quote --kind runner --size c8 --seconds 21601 --repository a/b --job-ref job",
            "rentals quote --kind snapshot --seconds 60 --source-id vm_1 --gib 4097",
            "rentals quote --kind snapshot --seconds 60 --source-id vm_1 --gib 32 --size c4",
            "rentals create --quote-id q1 --request-key retry_01 --max-nano-usd 1000",
            "rentals start --quote-id q1 --request-key short --max-nano-usd 1000 --yes",
            "snapshots create --quote-id q1 --request-key retry_01 --max-nano-usd 1.5 --yes",
            "rentals create --quote-id q1 --request-key retry_01 --max-nano-usd 18446744073709551616 --yes",
            "runners create --quote-id q1 --request-key retry_01 --yes",
            "rentals stop vm_1 --request-key retry_01",
            "runners cancel job1 --request-key invalid.key --yes",
        ] {
            assert!(parse(args).is_err(), "{args}");
        }
    }
}
