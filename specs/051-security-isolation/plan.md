# Plan H30: security and isolation

Spec: [spec.md](spec.md). Constitution check: spec §8. Needs H03, H04 and H05; H07 for the Kubernetes half; H11 for
build-time scanning and `built-here` signatures (node-side scanning works without H11).

## 1. Data model

`compute` (expand-only):

```sql
ALTER TABLE p_compute.targets
  ADD COLUMN trust_domain TEXT NOT NULL DEFAULT 'byo'
    CHECK (trust_domain IN ('fleet','customer-shared','customer-dedicated','byo','lab'));
-- target_offers.isolation_level (H03) is constrained to ('trusted','hardened','sandboxed','vm')
ALTER TABLE p_compute.servers ADD COLUMN sealing_pubkey TEXT, ADD COLUMN posture_score INT,
  ADD COLUMN posture_checked_at TIMESTAMPTZ, ADD COLUMN hardening_opt_outs TEXT[] NOT NULL DEFAULT '{}',
  ADD COLUMN firewall_mode TEXT NOT NULL DEFAULT 'managed-ports' CHECK (firewall_mode IN ('managed-ports','full')),
  ADD COLUMN admin_cidrs CIDR[] NOT NULL DEFAULT '{}';
CREATE TABLE p_compute.posture (
  server_id TEXT NOT NULL, check_id TEXT NOT NULL,
  status TEXT NOT NULL CHECK (status IN ('pass','fail','skipped','opted_out')),
  detail TEXT, fix TEXT, checked_at TIMESTAMPTZ NOT NULL, PRIMARY KEY (server_id, check_id)
);
CREATE TABLE p_compute.bans (
  id TEXT PRIMARY KEY,                                  -- ban_<ulid>
  workspace_id TEXT, trust_domain TEXT, network CIDR NOT NULL,
  reason TEXT NOT NULL CHECK (reason IN ('ssh','edge-auth','manual')), strikes INT NOT NULL DEFAULT 1,
  origin_server_id TEXT, created_by JSONB, created_at TIMESTAMPTZ NOT NULL DEFAULT now(), expires_at TIMESTAMPTZ NOT NULL
);
CREATE INDEX bans_active ON p_compute.bans (workspace_id, expires_at);
CREATE TABLE p_compute.ssh_attempts (workspace_id TEXT NOT NULL, at TIMESTAMPTZ NOT NULL DEFAULT now(), address INET);
```

`resources` environments gain the security policy (H01 environment row, expand-only):
`ALTER TABLE p_resources.environments ADD COLUMN security JSONB NOT NULL DEFAULT '{"isolation_min":"trusted",
"egress":"open","scan_gate":"warn","on_scan_error":"allow"}'` (platform-placed environments
get `egress: open-public` when first placed on Ever-managed capacity).

`security` plugin (`p_security`):

```sql
CREATE TABLE p_security.images (
  digest TEXT PRIMARY KEY, repository TEXT NOT NULL, sbom_key TEXT, scanned_at TIMESTAMPTZ, scanner TEXT,
  db_version TEXT, summary JSONB,                       -- counts by severity, kev count, max epss
  signature JSONB                                       -- {verified, identity, at} (decision 24)
);
CREATE TABLE p_security.findings (
  digest TEXT NOT NULL, vuln_id TEXT NOT NULL, package TEXT NOT NULL, version TEXT NOT NULL,
  severity TEXT NOT NULL, fixed_in TEXT, kev BOOLEAN NOT NULL DEFAULT false, epss REAL,
  first_seen TIMESTAMPTZ NOT NULL DEFAULT now(), PRIMARY KEY (digest, vuln_id, package)
);
CREATE TABLE p_security.ignores (
  id TEXT PRIMARY KEY, workspace_id TEXT NOT NULL, vuln_id TEXT NOT NULL, package TEXT, resource_id TEXT,
  reason TEXT NOT NULL, expires_at TIMESTAMPTZ NOT NULL, created_by JSONB NOT NULL, created_at TIMESTAMPTZ NOT NULL DEFAULT now()
);
CREATE TABLE p_security.bypasses (
  id TEXT PRIMARY KEY, release_id TEXT NOT NULL, environment_id TEXT NOT NULL, reason TEXT NOT NULL,
  findings JSONB NOT NULL, created_by JSONB NOT NULL, created_at TIMESTAMPTZ NOT NULL DEFAULT now()
);
CREATE TABLE p_security.vulndb (scanner TEXT PRIMARY KEY, version TEXT NOT NULL, object_key TEXT NOT NULL,
  sha256 TEXT NOT NULL, fetched_at TIMESTAMPTZ NOT NULL);
CREATE TABLE p_security.kev (vuln_id TEXT PRIMARY KEY, added TIMESTAMPTZ NOT NULL);
CREATE TABLE p_security.epss (vuln_id TEXT PRIMARY KEY, score REAL NOT NULL, at DATE NOT NULL);
```

SBOMs and database bundles live in `storage` under `security/` prefixes (manifest `storage` entry).

## 2. Contracts

- `crates/contracts/deploy`: `enum IsolationLevel { Trusted, Hardened, Sandboxed, Vm }` (ordered), `enum
  TrustDomain`, capability keys `isolation_levels`, `user_namespaces`, `network_policy_enforced`, `mac`; placement
  helper `fn admits(target, workspace, workload_min) -> Result<(), Problem>` used by `compute` (decision 2 table).
- `crates/contracts/node-proto` (additive, advertised in `hello`): `runtime.install`, `posture` → `PostureReport`,
  `harden.apply {items, opt_outs}`, `firewall.apply {generation, open_ports, workspace_networks, egress_sets, bans}`,
  `guard.bans {add, remove}`, `host.patch {reboot: auto|never}` → `PatchReport`; `apply` gains per-process `isolation`,
  `egress`, `secrets: SealedBox` (age X25519) and `secret_delivery`.
- `crates/contracts/image-scan` (new): `trait ImageScanner { fn id(); async fn scan(&self, req) -> Result<Report>;
  async fn rescan(&self, sbom, db) -> Result<Vec<Finding>> }`, registry `ImageScanners`, conformance scenarios (known
  fixture SBOMs with expected findings).

## 3. Agent modules (`crates/runner-agent`, feature `node`)

| Module | Work |
|---|---|
| `runtime` | install/verify `runsc` (pinned version + SHA-512), engine runtime config, per-workspace cgroup slices, `userns-remap` setup |
| `firewall` | render `inet ever` as JSON → `nft -j -f -` (atomic per generation); DOCKER-USER jump; DNS proxy for allow-lists (in-process resolver pinning answers into sets) |
| `harden` | each baseline item as `{check, apply, revert}`; SSH drop-in with `sshd -t` and timed restore |
| `posture` | run checks, diff with last run, report |
| `guard` | journal follower, strike table, bans to `firewall`, local allow-list (One egress, admin CIDRs, live sessions) |
| `patch` | distro package manager driver (apt, dnf, zypper), reboot-required detection, report |
| `secrets` | open sealed boxes in memory, write tmpfs files, mount `ever-exec` and the env file |
| `redact` | per-process Aho-Corasick matcher over secret values ≥ 8 bytes on the log path |

`crates/ever-exec`: a small std-only Rust binary built static (musl, x86_64 and aarch64), ≤ 1 MiB, reads
`/run/ever/<process>/env` (NUL-separated), sets env, `execve`s the original argv; no network, no other files.

## 4. Programs (H02) and schedules

| Program | Steps |
|---|---|
| `servers.harden` | `posture` → `confirm` (BYO: show the plan; platform: auto) → `apply` → `posture` → `report` |
| `servers.patch` (called by H26/H28 maintenance and by schedule) | `drain` (H05/H26) → `host.patch` → `reboot_if_needed` → `wait_agent` → `uncordon` |
| `security.scan` | `resolve_scanner_node` → `scan` (agent runs the provider container) → `store_sbom` → `store_findings` → `gate_result` |
| `security.vulndb_sync` (daily 03:00 UTC) | fetch provider DBs, KEV, EPSS → store → bump `vulndb.version` → enqueue rematch |
| `security.rematch` | per running digest: `rescan(sbom)` → new KEV → event |
| `security.recommend` (daily) | per image-source resource: list newer tags → scan ≤ 5 → suggestion |
| `compute.posture_daily` (daily, jittered) | `posture` on every node → drift events |
| `compute.bans_expire` (every minute) | expire bans, push removals |

The scan gate implements `ArtefactCheck` (slot `ArtefactChecks`, called by H10's `artefacts` step): `Pass`,
`Warn(findings)`, `Block(findings)` or, while a scan still runs, `Pending` until it ends (timeout 10 min →
`on_scan_error`). `p_security.signers (workspace_id, kind key|keyless, value, created_by, created_at)` backs
`trusted_signers` and the `sigstore`-based `ImageVerifier` provider.

## 5. Release signing

`.github/workflows/k8s-build-one.yml` (or its Argo equivalent) adds: SBOM (Syft) → cosign keyless sign → Ed25519 sign
(`ever-one release sign`, key from OpenBao) → publish `SHA256SUMS`, `SHA256SUMS.sig`,
SBOM. The agent embeds the public keys (`crates/runner-agent/keys/release-*.pub`). `ever-one release verify <file>`
for operators.

## 6. Tests

- `tools/isolation-probes`: an image whose binary tries each escape and reports JSON (`tcp_other_workspace`,
  `metadata`, `host_address`, `agent_socket`, `proc_root`, `mount`, `raw_socket`, `ptrace_neighbour`,
  `kernel_banner`); run in CI on `node-sandbox` at each level, with `trusted` as the control.
- Agent unit tests with fakes for `nft`, journal and package managers (golden JSON); fuzz tests for command builders.
- Sandbox e2e: baseline fixtures per check (Debian, Ubuntu, Alma), firewall port scans from a second host, SSH guard
  with a scripted failing client, disk scan for planted secrets, TLS-terminating proxy capture.
- Scanner conformance against fixture SBOMs; live tier scans a known-vulnerable public image.
- Placement matrix in `compute` integration tests (real Postgres).

## 7. Phases

1. Trust domains, isolation levels, capabilities, placement rules (A-H30-1).
2. `runtime` (gVisor, userns) + `firewall` (workspace isolation, egress, ports) (A-H30-2, 3, 4, 6).
3. `harden`, `posture`, `patch`, drift (A-H30-5).
4. `guard` and shared bans (A-H30-7).
5. Sealed secrets, `ever-exec`, redaction (A-H30-8, 9).
6. `image-scan` contract, providers, `security` plugin, gate, rematch, recommendations (A-H30-10, 11).
7. Release signing and workload signature policy (A-H30-12).
8. SSH target rules, injection fuzzing, threat model, surfaces, docs (A-H30-13…16).
