//! `ever-one-provisioner-mocks`: the Hetzner Cloud and Proxmox VE doubles as a standalone process, so an
//! operator can try `ever-one provision` against them without any cloud (spec 015 decision 16). Loopback
//! only unless `--allow-remote`: a test double, never a service.

use clap::Parser;
use ever_one_provisioner_mocks::{HcloudConfig, HcloudMock, PveConfig, PveMock, S3Config, S3Mock};

#[derive(Debug, Parser)]
#[command(
    name = "ever-one-provisioner-mocks",
    version,
    about = "Hetzner Cloud + Proxmox VE API doubles (spec 015) and an S3 double (spec 019)"
)]
struct Args {
    /// Where the Hetzner Cloud double listens.
    #[arg(long, default_value = "127.0.0.1:9551")]
    hcloud: String,
    /// Where the Proxmox VE double listens (TLS, self-signed).
    #[arg(long, default_value = "127.0.0.1:9552")]
    pve: String,
    /// Where the S3 double listens (bucket `ever-one-archive-test`).
    #[arg(long, default_value = "127.0.0.1:9553")]
    s3: String,
    /// The Hetzner token the double accepts.
    #[arg(long, default_value = "hcloud-mock-token")]
    hcloud_token: String,
    /// Polls before an action / task finishes.
    #[arg(long, default_value_t = 2)]
    polls: u32,
    /// Allow a non-loopback bind.
    #[arg(long)]
    allow_remote: bool,
}

fn loopback(addr: &str) -> bool {
    addr.starts_with("127.") || addr.starts_with("localhost:") || addr.starts_with("[::1]")
}

#[tokio::main]
async fn main() -> std::io::Result<()> {
    tracing_subscriber::fmt()
        .with_writer(std::io::stderr)
        .with_env_filter("info")
        .init();
    let args = Args::parse();
    if !args.allow_remote
        && (!loopback(&args.hcloud) || !loopback(&args.pve) || !loopback(&args.s3))
    {
        return Err(std::io::Error::other(
            "refusing a non-loopback bind without --allow-remote: these are test doubles",
        ));
    }
    let hcloud = HcloudMock::spawn_on(
        &args.hcloud,
        HcloudConfig {
            token: args.hcloud_token,
            action_polls: args.polls,
            ..HcloudConfig::default()
        },
    )
    .await?;
    let pve = PveMock::spawn_on(
        &args.pve,
        PveConfig {
            task_polls: args.polls,
            agent_polls: args.polls,
            ..PveConfig::default()
        },
    )
    .await?;
    let s3 = S3Mock::spawn_on(&args.s3, S3Config::default()).await?;
    let (access_key, secret_key, region) = s3.credentials();
    tracing::info!(url = %hcloud.base_url, token = hcloud.token(), "hetzner cloud double");
    tracing::info!(url = %s3.base_url, %access_key, %secret_key, %region, bucket = "ever-one-archive-test", "s3 double (test values, not secrets)");
    tracing::info!(
        url = %pve.base_url,
        token_id = pve.token_id(),
        token_secret = pve.token_secret(),
        tls_fingerprint = %pve.fingerprint,
        "proxmox ve double (test values, not secrets)"
    );
    tokio::signal::ctrl_c().await?;
    Ok(())
}
