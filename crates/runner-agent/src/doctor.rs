//! The agent's `doctor` command (spec 025 / H04 decision 3): the node validates its own host
//! with the same checks the SSH bootstrap runs (`ever_one_node_proto::doctor`). The probes the
//! facts do not carry are read here: listening ports, free space where the engine keeps its data,
//! whether the clock is synchronised and how far it is from One's (the command's `now_ms`).

use std::path::Path;
use std::sync::Arc;

use async_trait::async_trait;
use ever_one_node_proto::command::{Command, ErrorCode, Outcome};
use ever_one_node_proto::doctor::{self, Probes};

use crate::facts::{FactsSource, Probe};
use crate::link::CommandHandler;

/// Ports something listens on, from `/proc/net/tcp` and `/proc/net/tcp6` (state `0A`).
fn listening(probe: &Probe) -> Vec<u16> {
    let mut ports = Vec::new();
    for table in ["/proc/net/tcp", "/proc/net/tcp6"] {
        let Ok(text) = std::fs::read_to_string(probe.root.join(table.trim_start_matches('/')))
        else {
            continue;
        };
        ports.extend(parse_tcp(&text));
    }
    ports.sort_unstable();
    ports.dedup();
    ports
}

/// The listening ports of one `/proc/net/tcp*` table.
fn parse_tcp(text: &str) -> Vec<u16> {
    text.lines()
        .skip(1)
        .filter_map(|line| {
            let mut fields = line.split_whitespace();
            let local = fields.nth(1)?;
            let state = fields.nth(1)?;
            (state == "0A")
                .then(|| local.rsplit(':').next())
                .flatten()
                .and_then(|port| u16::from_str_radix(port, 16).ok())
        })
        .collect()
}

/// Free space where the engine keeps its data (`/var/lib/docker`, else `/var/lib`, else `/`).
fn data_free_mib(probe: &Probe) -> Option<u64> {
    ["var/lib/docker", "var/lib", ""]
        .iter()
        .map(|p| probe.root.join(p))
        .find(|p| p.exists())
        .and_then(|p| crate::facts::space(&p))
        .map(|(_, free)| free)
}

/// Whether systemd-timesyncd (or chrony, through it) reports the clock synchronised.
fn time_synced(root: &Path) -> Option<bool> {
    let systemd = root.join("run/systemd/system").exists();
    systemd.then(|| root.join("run/systemd/timesync/synchronized").exists())
}

fn local_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX))
}

/// `doctor`: payload `{ "now_ms": <One's clock> }` (optional); answers the report.
pub(crate) struct Doctor(pub(crate) Probe);

#[async_trait]
impl CommandHandler for Doctor {
    async fn handle(&self, command: &Command) -> Outcome {
        let facts = self.0.facts().await;
        let probe = self.0.clone();
        let one_now = command
            .payload
            .get("now_ms")
            .and_then(serde_json::Value::as_i64);
        let probes = tokio::task::spawn_blocking(move || Probes {
            listening: listening(&probe),
            clock_offset_ms: one_now.map(|one| local_ms() - one),
            time_synced: time_synced(&probe.root),
            data_free_mib: data_free_mib(&probe),
            // The agent already runs as root (or with the engine's group): not a question here.
            sudo_needs_password: None,
        })
        .await;
        let Ok(probes) = probes else {
            return Outcome::error(ErrorCode::FAILED, "the probes could not run");
        };
        match serde_json::to_value(doctor::check(&facts, &probes)) {
            Ok(value) => Outcome::Ok { value },
            Err(e) => Outcome::error(ErrorCode::FAILED, e.to_string()),
        }
    }
}

/// The handler, shared.
pub(crate) fn handler(probe: &Probe) -> Arc<dyn CommandHandler> {
    Arc::new(Doctor(probe.clone()))
}

#[cfg(test)]
mod tests {
    use super::{parse_tcp, time_synced};

    #[test]
    fn listening_ports_are_read_from_the_kernel_table() {
        let table = "  sl  local_address rem_address   st tx_queue rx_queue tr tm->when retrnsmt   uid  timeout inode
   0: 00000000:0016 00000000:0000 0A 00000000:00000000 00:00000000 00000000     0        0 1 1 0000000000000000 100 0 0 10 0
   1: 0100007F:1F90 00000000:0000 0A 00000000:00000000 00:00000000 00000000     0        0 2 1 0000000000000000 100 0 0 10 0
   2: 0A00000F:0016 0A000001:D2A4 01 00000000:00000000 02:000A3D70 00000000     0        0 3 4 0000000000000000 20 4 30 10 -1
";
        // SSH (22) and 8080 listen; an established connection is not a listening port.
        assert_eq!(parse_tcp(table), vec![22, 8080]);
        assert_eq!(parse_tcp("header only\n"), [] as [u16; 0]);
    }

    #[test]
    fn time_sync_is_read_where_systemd_runs() {
        let dir = std::env::temp_dir().join(format!("ever-one-doctor-{}", ulid::Ulid::new()));
        assert_eq!(time_synced(&dir), None);
        std::fs::create_dir_all(dir.join("run/systemd/system")).unwrap();
        assert_eq!(time_synced(&dir), Some(false));
        std::fs::create_dir_all(dir.join("run/systemd/timesync")).unwrap();
        std::fs::write(dir.join("run/systemd/timesync/synchronized"), "").unwrap();
        assert_eq!(time_synced(&dir), Some(true));
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
