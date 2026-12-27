# Spec H30: Security and isolation — trust domains, isolation levels, host hardening, scanning, signing

**Parents:** [H03](../024-compute-targets/spec.md) (target offers with an isolation level; capabilities
`sandboxed_runtime`, `privileged_allowed`), [H04](../025-node-agent/spec.md) (decision 7 host baseline, the link,
secrets just in time, signed self-update), [H05](../026-node-runtime/spec.md) (decision 11 container defaults),
[H06](../027-edge-domains-tls/spec.md) (L4 ports, rate limits), [H07](../028-kubernetes-targets/spec.md) (PSA, RuntimeClass,
NetworkPolicy probe), H11 (builders, SBOM, signing), [H26](../047-node-pools/spec.md) (decision 26 environment
isolation; decision 35 `host.patch`), [H28](../049-managed-kubernetes/spec.md) (decisions 21 and 25),
[architecture](../hosting/01-target-architecture.md) §5.1 and **§13** (untrusted workloads, customer databases and customer
builds never on the fleet cluster, the fleet's shared Postgres or its CI builder pool).

---

## 1. What this adds

| Piece | Where |
|---|---|
| **Trust domains** for every target (`fleet`, `customer-shared`, `customer-dedicated`, `byo`, `lab`) and the placement rules that keep untrusted work off the fleet | `p_compute.targets.trust_domain`; H03 placement validation |
| **Isolation levels** `trusted`, `hardened`, `sandboxed`, `vm` and their enforcement on nodes and clusters | `crates/contracts/deploy` (types), `compute` placement, agent `runtime` module, H07 render inputs |
| **Sandboxed runtime** (gVisor `runsc`) on nodes; RuntimeClasses on clusters | agent `runtime`; H04 bootstrap step `install_runtime` |
| **Network isolation and egress policy** per workspace and environment | agent `firewall` (nftables table `inet ever`) |
| **Host hardening baseline v2**, posture report, drift, `host.patch` | agent `harden`, `posture`, `patch`; `compute` |
| **Firewall automation** and **brute-force protection** (SSH guard, edge guard, shared ban lists) | agent `firewall`, `guard` |
| **Secrets on hosts**: sealed end to end to the node key, tmpfs delivery through the `ever-exec` shim, log redaction | agent, `ever-exec` binary, `compute` |
| **Image scanning**: the `image-scan` contract, providers, deploy gate, KEV/EPSS, ignore rules, recommendations | `crates/contracts/image-scan`; plugins `security`, `scanner-grype`, `scanner-trivy`, `scanner-fake` |
| **Signed agents and images**: release signing, verified self-update, workload signature policy | release workflow, agent `update`, `security` plugin |
| **Control-plane guards**: SSH bootstrap SSRF rules and rate limits, no shell interpolation | `compute`, agent |
| **The hosting threat model** (boundaries B9–B20) | `specs/007-hardening/threat-model.md` |

## 2. User scenarios

1. **Two workspaces on shared capacity (P1).** Workspaces A and B run on one Ever-managed node. Every container runs
   under gVisor; A's process cannot connect to B's, read host files, reach the metadata address, the agent's sockets or
   the host's other addresses. *Test:* the isolation probe image (plan §6) on `node-sandbox`; the same probes on a
   `trusted` node detect the openings (control).
2. **The fleet stays separate (P1).** A customer workspace's resource placed on a `fleet` target is refused with
   `trust_domain_forbidden`, whatever offer exists; a customer build is never scheduled on a fleet builder. *Test:*
   placement matrix; the staff workspace's GitOps app on the fleet target is the control.
3. **A posture report (P1).** A newly attached VPS shows 18 checks; "SSH password login enabled" fails with its fix;
   Apply fixes it; a day later someone re-enables it and `security.drift` fires. *Test:* sandbox fixtures per check.
4. **SSH brute force (P1).** Five failed logins from one address in 10 minutes ban it for an hour; a repeat doubles
   the ban; the ban reaches the workspace's other nodes within 10 s; an admin unbans. *Test:* sandbox with a failing
   SSH client and a second node.
5. **A vulnerable image (P1).** Production's gate is `block-kev`; a release whose image has a known-exploited
   vulnerability is refused with the list; an admin bypasses with a reason (audited). Next day a new KEV entry matches
   a running image and the owners are notified. *Test:* `scanner-fake` + a fixture image with a known CVE in the
   live tier.
6. **Secrets never touch the disk (P1).** After deploying a process with planted secrets, a scan of the node's disk
   and of `docker inspect` finds none, and the process sees them in its environment. *Test:* sandbox; an
   `engine-env` process is the control the scan must catch.
7. **A tampered agent release (P1).** An update whose Ed25519 signature or digest does not verify is refused; the
   node stays on its version. *Test:* fault-injected release.
8. **Ports (P2).** Allocating L4 port 15432 opens it; releasing it closes it; a container port published outside One
   is unreachable from outside. *Test:* port scan from a second sandbox host.
9. **Egress allow-list (P2).** An environment set to `allowlist [api.stripe.com:443]` reaches that host and nothing
   else except DNS. *Test:* sandbox with a fake upstream.

## 3. Decisions

### 3.1 Trust domains and isolation levels

1. **Trust domains** (`p_compute.targets.trust_domain`, set by staff for platform targets; always `byo` for a
   workspace's own targets): `fleet` (Ever's own production infrastructure: the fleet cluster, its GitOps target, the
   fleet's shared Postgres, its CI builder pool), `customer-shared` (Ever-managed capacity serving several workspaces),
   `customer-dedicated` (Ever-managed capacity rented for one workspace), `byo`, `lab` (H22's catalogue boot tests).
2. **Placement rules** (H03 decision 9, re-checked by the agent on `apply`): `fleet` accepts only workspaces listed in
   `ONE_FLEET_WORKSPACES` (the staff workspace) and only images under `ghcr.io/ever-co/` (spec 021 Q21-12) — so
   untrusted workloads, customer databases and customer builds never land there (architecture §13); `customer-shared`
   requires isolation ≥ `sandboxed`; `customer-dedicated` ≥ `hardened`; `lab` accepts only `catalog.verify` resources;
   `byo` any level the target offers. H14 decision 12 (the fleet's shared Postgres only for the staff workspace's GitOps
   apps) is the database form of the same rule.
3. **Isolation levels** (ordered; a target offer states the level it enforces, H03 decision 6):
   - `trusted`: H05 decision 11 and H07's pod defaults (non-root where declared, `no-new-privileges`, capabilities
     dropped, seccomp default, no privileged or host namespaces on platform targets). Default on BYO and the fleet.
   - `hardened`: + user namespaces (engine `userns-remap` with a per-node subordinate range; Kubernetes `hostUsers:
     false`), read-only root filesystem unless a process declares `writable_root`, AppArmor (`docker-default`) or
     SELinux (`container_t`) enforcing, pids ≤ 4096, a memory limit on every process, the workspace network rules of
     decision 7, metadata blocked.
   - `sandboxed`: + every container under **gVisor** (`runsc`, Apache-2.0; platform `systrap`, `--directfs`), one
     cgroup slice per workspace, the egress policy of decision 8 (`open-public` at least), no host paths beyond
     declared volumes. Kubernetes: `runtimeClassName: gvisor`.
   - `vm`: one workspace's workloads in their own virtual machine: an H31 VM enrolled as a `node` target (H31
     scenario "a VM becomes a node"), or a cluster RuntimeClass `kata`/`kubevirt` where offered; until H31 ships, a
     `customer-dedicated` server per workspace satisfies `vm`.
4. **Capabilities** (H03 decision 7's closed set) gain `isolation_levels[]`, `user_namespaces`, `network_policy_enforced`
   (verified by H07's probe, never assumed) and `mac` (`apparmor|selinux|none`). A resource's minimum is the highest of:
   its environment's `isolation_min` (new environment setting, default `trusted`), H20's `tenancy.isolation_min`,
   and the trust-domain rule. A placement below it is refused naming the level.
5. **gVisor on nodes:** H04 bootstrap gains step `install_runtime` (a pinned `runsc` release, SHA-512 checked;
   engine `runtimes.runsc` in `daemon.json`, or Podman `--runtime`), mandatory on platform nodes, opt-in on BYO.
   Processes needing `ptrace`, raw sockets, `/dev/fuse`, nested containers or GPUs are refused at `sandboxed` with the
   reason (they need `vm` or `customer-dedicated`). Databases (H14) on shared capacity also run under `runsc` with
   `directfs` (Q-H30-3).
6. **Kubernetes** (H07 renders what this spec decides): Pod Security Admission `restricted` enforced on every namespace
   One creates, on every cluster (H07 decision 10, H28 decision 21; system namespaces keep `baseline`); a RuntimeClass
   per level; `hostUsers: false` at ≥ `hardened` when the cluster reports `user_namespaces`; default-deny NetworkPolicy
   plus the enforcement probe.

### 3.2 Networks

7. **Workspace isolation on nodes** (beside H26 decision 26's per-environment rule): the agent's nftables table
   `inet ever`, jumped from the engine's `DOCKER-USER` chain, drops traffic between bridge networks of different
   workspaces; from containers to the host's addresses except the edge upstream port and node-local DNS; to
   `169.254.169.254`, `fd00:ec2::254` and link-local ranges; and to the agent's sockets. Same-environment traffic
   passes; an H09 reference opens one precise rule.
8. **Egress policy per environment** (`egress`): `open` (default on BYO), `open-public` (default on Ever-managed
   capacity: the internet yes; RFC 1918, 100.64.0.0/10, link-local and the node's other ranges no), `allowlist`
   (`host:port` entries resolved by a node DNS proxy that pins answers into an nftables set, refreshed per TTL,
   minimum 30 s), `none`. **Outbound TCP 25 is blocked** on Ever-managed capacity unless staff lift it for a
   workspace; new outbound connections per container are limited on shared capacity (200/s, burst 400).
9. **Kubernetes:** the same policies as NetworkPolicies; `ipBlock`s use the cluster's real pod and service ranges from
   discovery, never assumed ones.
9a. **Internal TLS policy** (this spec states it; H26 implements it for pools, H07 for clusters): traffic between
   nodes is always encrypted — pools by H26's WireGuard mesh, clusters One creates by the CNI (H28 decision 12), and
   an attached cluster whose discovery reports `cni_encryption` false is flagged in its posture. Service-to-service
   TLS (a port marked `internal_tls`, H07 decision 16 / H26 decision 27a) is optional by default; the environment
   policy field `require_internal_tls` (default false) makes a plan with an unmarked internal port fail, naming it.

### 3.3 Host hardening and firewall (extends H04 decision 7)

10. **Baseline v2**, applied by bootstrap and re-checked daily by the agent's `posture` command; every item is reported;
    on BYO each item may be opted out per server, on platform nodes all are mandatory:
    - **SSH:** drop-in `/etc/ssh/sshd_config.d/00-ever.conf` (`PasswordAuthentication no`,
      `KbdInteractiveAuthentication no`, `PermitRootLogin prohibit-password` or `no` when a sudo user bootstraps,
      `MaxAuthTries 3`, `LoginGraceTime 30`, `X11Forwarding no`, `AllowAgentForwarding no`, `LogLevel VERBOSE`); the
      previous file kept; `sshd -t` before reload; automatic restore if the agent cannot reconnect over SSH within 60 s
      when SSH is its only repair path.
    - **Kernel:** `kernel.kptr_restrict=2`, `kernel.dmesg_restrict=1`, `kernel.unprivileged_bpf_disabled=1`,
      `net.core.bpf_jit_harden=2`, `kernel.yama.ptrace_scope=1`, `fs.protected_hardlinks=1`,
      `fs.protected_symlinks=1`, `fs.suid_dumpable=0`, `net.ipv4.conf.all.rp_filter=1`, redirects off (v4 and v6).
    - **Engine daemon:** `live-restore`, `no-new-privileges`, `icc: false`, `userland-proxy: false`, log rotation
      10 MiB × 5, `userns-remap` at ≥ `hardened`.
    - **MAC:** AppArmor or SELinux enforcing where the distribution ships one (reported, not installed elsewhere).
    - **Updates:** unattended security updates (H04) + reboot-required detection. **`host.patch`** (the command H26
      decision 35 and H28 decision 25 call): apply security updates, reboot when required, report kernel and package
      versions; scheduled in the node's `MaintenanceWindow` (H01 decision 28; the pool's for pooled nodes, H26) through
      H02's window gate (decision 9a), with drain.
    - **Memory and files:** swap off or encrypted on platform nodes; core dumps disabled for containers; `/tmp`
      `noexec` on platform nodes; agent state `0700`; no login-capable users on platform nodes other than the
      bootstrap user.
11. **Posture report:** rows `{check, status pass|fail|skipped|opted_out, detail, fix}` and a score; shown on the
    server page and by API; a failure on a platform node alerts staff (H17); any change since the last run emits
    `security.drift`.
12. **Firewall automation:** the agent owns table `inet ever` and never flushes other tables; with ufw or firewalld
    present on BYO it only adds accepts for the ports it manages (opt-in "managed firewall: full" sets the input
    policy to drop). Open: SSH (configured port, optional admin CIDRs), 80/443 (edge), H06's allocated L4 node ports,
    H26's WireGuard port, ICMP rate-limited; on platform nodes everything else drops. Container ports are never
    published on `0.0.0.0` except through the edge, and `DOCKER-USER` drops inbound traffic to published ports One did
    not allocate. Provider firewalls are H27 decision 14.

### 3.4 Brute-force protection

13. **SSH guard**, native in the agent (no extra daemon): it follows sshd's journal (`journalctl -f -o json` child
    process; `/var/log/auth.log` tail where there is no journal); 5 failures from one address within 10 minutes →
    ban 1 h, doubling on each repeat within 24 h up to 7 days; IPv6 per /64; never bans One's egress addresses, the
    admin CIDRs or an address with a live session. An nftables rate limit (10 new SSH connections per minute per
    source, burst 20) applies before authentication.
14. **Edge guard:** on platform nodes `max_connections_per_ip` 200 and 50 new connections per second per address
    (beside H06's per-route limits); 20 failed basic-auth attempts within a minute on a route → ban 15 minutes.
15. **Shared bans:** a ban reaches every node of the same workspace and, on platform targets, of the same trust
    domain within 10 s; manual ban/unban with expiry; events `security.ip_banned|unbanned`.
15a. **Login activity:** the SSH guard also records successful logins and open sessions (user, source,
    method, key fingerprint, time) from the same journal; they show on the server Security tab and in
    `security.posture.get`. On a platform node a login by anything other than the bootstrap user's registered key emits
    `security.drift` and alerts staff (H17).
15b. **Abuse quarantine:** an abuse hold (in `billing`) — placed by staff, or proposed to staff when the signals of
    decisions 8 and 13–15 cross staff-set thresholds — quarantines the workspace's hosting. On Ever-managed capacity its
    processes and jobs stop with their desired state kept, its routes serve the platform's suspended page (H06's route
    `maintenance` flag) and its workloads' outbound traffic is dropped; on BYO targets only routes on One's generated
    domains are suspended and running workloads are left alone; everywhere new deploys are refused. **Quarantine never
    deletes or alters data:** volumes, databases, backups and releases stay as they are and exports stay available (H37
    decision 20); lifting the hold restores the previous desired state. Staff-only actions
    `security.quarantine.place|lift` (`admin:staff`, decision 30a); events `security.quarantined` and
    `security.quarantine_lifted` notify the workspace's owners (H17).

### 3.5 Secrets on hosts (extends H04 decisions 9 and 12)

16. **Sealed to the node:** at enrollment the agent creates an X25519 key pair; the private half stays in
    `/var/lib/ever-one/keys` (`0600`), the public half is registered (`p_compute.servers.sealing_pubkey`). One seals
    every secret value in `apply` and `exec` payloads to it (age, as `crates/contracts/workspace-export` already does),
    so a TLS-terminating proxy in front of the link (the fleet's edge, H04 plan §4) never sees a value.
17. **Delivery:** values reach a process as tmpfs files (`/run/ever/<process>/secrets/<NAME>`, mode 0400, the
    container's uid) and as environment variables set by **`ever-exec`**, a static Rust shim mounted read-only as the
    entrypoint wrapper (`ever-exec -- <image entrypoint and command>`) that reads the tmpfs file and `exec`s. Values
    therefore never appear in the engine's on-disk container configuration or in `inspect` (H04's A-H04-9).
    `secret_delivery: engine-env` is an audited opt-out on BYO only. Kubernetes keeps H07's immutable Secrets.
18. **Redaction:** the agent replaces exact occurrences of a process's secret values (≥ 8 characters) in shipped log
    lines with `[redacted:<NAME>]`.
18a. **Workload identity tokens:** a process may declare `identity: { audiences[] }` (default none). One's
    workload issuer `https://<api host>/v1/security/oidc` (discovery and JWKS public; ES256 keys sealed, rotated
    quarterly, two published during rotation) signs one JWT per audience with claims `sub = resource:<id>`, `workspace`,
    `project`, `environment`, `resource`, `release`, `aud`, valid 1 h. The agent refreshes it at half-life and delivers
    it like a secret (decision 17: `/run/ever/<process>/identity/<audience>.jwt`; on Kubernetes H07's in-cluster agent
    keeps it in the pod's Secret). It is the credential a workload uses to call One (exchanged for a scoped token
    through a service account trust rule that names One's issuer, H23 decision 16) or a cloud API that federates OIDC
    identities, so apps hold no static cloud keys. Tokens never reach the engine configuration, logs or releases.

### 3.6 Image scanning

19. **Contract `image-scan`** (T1): `scan(digest, credentials ref) → Report { sbom (SPDX JSON), vulns [{id, severity,
    package, version, fixed_in, kev, epss}] }`, `rescan(sbom) → vulns`. Providers: **`scanner-grype`** (default: Syft
    for the SBOM, Grype for matching; both Apache-2.0, operated as pinned containers), **`scanner-trivy`**
    (Apache-2.0), **`scanner-fake`**. Images H11 built reuse H11's SBOM attestation (H11 decision 32); pulled images get
    one from Syft. Scans run on the builder node (H11) or the target node — images never leave the workspace's
    capacity. One mirrors the vulnerability databases daily and serves them to agents (air-gapped installs
    import a database bundle); the KEV catalogue (CISA) and EPSS scores (FIRST) refresh daily.
20. **When:** every digest a release names (H01) is scanned once per installation (cached by digest, SBOM kept);
    running digests are re-matched daily from their SBOMs; a new known-exploited match raises
    `security.vulnerability_exploited` (H17).
21. **Gate per environment** (`scan_gate`): `off`, `warn` (default), `block-kev` (suggested for production),
    `block-critical`; `on_scan_error: allow` (default, with a warning) or `block`. An `admin` on the environment may
    bypass a block with a typed reason (audited). Ignore rules `{vuln, package?, resource?, expires_at ≤ 90 days,
    reason}` are audited. The gate runs in H10's `artefacts` step beside H11's signature check, through a slot
    **`ArtefactChecks`** this spec adds to `crates/contracts/deploy` (`check(release, environment) → Pass | Warn(findings)
    | Block(findings) | Pending`) and H10's step calls for every registered check.
22. **Views:** resource Security tab (status, counts by severity, KEV, SBOM download as SPDX or CycloneDX), a workspace
    Vulnerabilities page, a daily digest; **version recommendations** for image-source resources and catalogue
    services: up to 5 newer tags per resource per day are scanned and the least-vulnerable compatible one suggested.

### 3.7 Signing and supply chain

23. **One's own artefacts** (the One image, the agent image and static binaries, the `runsc` mirror, `ever-exec`, H22
    bundles) are signed twice: cosign keyless in the release workflow (spec 020's pattern, public verification) and an
    **Ed25519 release key** (private half in OpenBao for the release job only; public halves pinned in the agent and
    in One; two accepted during rotation). The agent checks the Ed25519 signature and SHA-256 before every self-update
    (H04 decision 15) and before running any downloaded helper — offline-capable. Each release ships an SPDX SBOM and
    checksums.
24. **Workload signatures are H11's** (`require_signed`, default on for production; `ImageVerifier`; the agent checks
    the workspace key before pulling, H11 decisions 31 and 33). This spec adds: (a) `trusted_signers[]` per workspace
    — external public keys or keyless signing identities (e.g. `ghcr.io/ever-co/*` from the `ever-co` release
    workflows) — verified by a second `ImageVerifier` provider built on the `sigstore` crate (Apache-2.0), so
    upstream-signed third-party images can pass; (b) digests pinned in a verified H22 bundle count as signed (the
    bundle's Ed25519 signature covers them); (c) `require_signed` is forced on for `fleet` targets. The agent runs only
    digests the release names; it never resolves tags.
25. **No phone-home:** no licence check and no telemetry by default; agents call only the configured One API,
    configured registries, the relay, ACME directories and the update channel.

### 3.8 Control-plane guards

26. **SSH bootstrap targets** (H04): on the hosted installation an address that resolves to a private, loopback,
    link-local or CGNAT range, or to the fleet's pod (10.0.0.0/8) or service (10.96.0.0/12) ranges, is refused — the
    rule `outbound::public` applies to HTTP — unless reached through a declared jump host with a public address;
    self-hosters may allow private ranges (`compute.ssh_allow_private`). Bootstrap attempts: 10 per workspace per
    hour, 3 concurrent. SSH runs only inside worker programs, never in an HTTP handler.
27. **No shell interpolation on hosts:** the agent drives the engine API and nftables through JSON; bootstrap scripts
    read one JSON document on stdin; names reach a host only after H01's patterns validated them.

### 3.9 The hosting threat model

28. `specs/007-hardening/threat-model.md` gains STRIDE tables for **B9** One ↔ node link (pinned One certificate, H04
    decision 14; generation guard; sealed secrets), **B10** workload ↔ host kernel (levels, gVisor), **B11** tenant ↔
    tenant network (7–9), **B12** workload ↔ host secrets (16–18), **B13** builds of untrusted code (H11 builders only
    in `customer-*` domains at ≥ `sandboxed`), **B14** image supply chain (19–24), **B15** public ingress (14–15,
    H06), **B16** SSH bootstrap credentials and SSRF (26, H04 key sealing), **B17** attached cluster credentials (H07
    kubeconfig hardening), **B18** catalogue templates (H22 lint, `byo_only`), **B19** the per-tenant vendor API (H20
    pinned identities), **B20** fleet separation (1–2). The §5 checklist gains "a new host-side command" and "a new
    target kind or trust domain".

### 3.10 Surfaces

29. **Actions:** `security.posture.get|apply`, `security.firewall.get`, `security.bans.list|create|delete`,
    `security.scans.get|rescan`, `security.ignores.list|create|delete`, `security.vulnerabilities.list`,
    `security.policy.get|set` (per environment: `isolation_min`, `egress`, `scan_gate`, `require_internal_tls`),
    `security.signers.list|add| remove`. **REST:** `/v1/security/servers/{id}/posture[:apply]`,
    `/v1/security/servers/{id}/firewall`, `/v1/security/bans`, `/v1/security/images/{digest}`, `/v1/security/ignores`,
    `/v1/security/vulnerabilities`, `/v1/security/environments/{id}/policy`. **CLI:** `ever-one security
    posture|firewall|bans|scan|ignore|policy`. **MCP** tools. **Console:** server Security tab (posture, open ports,
    bans), resource Security tab, workspace Vulnerabilities page, environment settings → Security.
30. **Permissions:** `security:read` (a sensitive read, H23), `security:write` (bans, ignores, rescans),
    `security:manage` (policies, posture apply); trust domains and platform offers stay staff-only (`admin:staff`).
30a. **Staff hosting actions:** staff act on hosting only through actions with an `admin:*` scope (H36
    decision 6). On platform capacity `admin:staff` may cordon, drain or patch a node, set trust domains and offers,
    place or lift an abuse quarantine (decision 15b) and ban addresses across a trust domain; inside a customer
    workspace staff act only under an owner-approved support grant (H23 decision 25). Every staff hosting action needs a
    fresh TOTP step-up (the existing `admin` step-up) and a typed reason, and is written to the staff audit and to the
    affected workspace's audit log with the reason; an action that changes a customer's running workloads also notifies
    its owners (event `staff.hosting_action`, H17).

## 4. Plugin and crate surface

| Crate / package | Tier | Change |
|---|---|---|
| `crates/contracts/deploy` | T1 | `IsolationLevel`, `TrustDomain`, capability keys; the `ArtefactChecks` slot (H10 calls it) |
| `crates/contracts/node-proto` | T1 | commands `posture`, `harden.apply`, `firewall.apply`, `guard.bans`, `host.patch`, `runtime.install`; `apply` gains `isolation`, `egress`, sealed secrets |
| `crates/contracts/image-scan` | T1 | new: scanner trait, report types, registry `ImageScanners`, conformance |
| `crates/plugins/compute` | T4 | `trust_domain`, isolation enforcement in placement, posture rows, bans, SSH target rules, sealing keys |
| `crates/plugins/security` | T4 | new: scans, SBOMs, vulnerabilities, ignores, gates, policies, DB mirror, digests |
| `crates/plugins/scanner-{grype,trivy,fake}` | T4 | new providers |
| `crates/runner-agent` (agent) | T2 | modules `runtime`, `firewall`, `harden`, `posture`, `guard`, `patch`, `redact`; sealed-secret opening |
| `crates/ever-exec` | — | new static binary (musl), the entrypoint shim |
| `tools/isolation-probes` | — | probe image and runner used by tests and the live tier |

## 5. Acceptance criteria

- **A-H30-1** Placement matrix: every (trust domain × workspace kind × level × image origin) pair answers as decisions
  2–4 say; a customer workspace can never reach a `fleet` target (the staff workspace's GitOps app is the control).
- **A-H30-2** Isolation probes on a `sandboxed` node (cross-workspace TCP, host addresses, metadata, agent socket,
  `/proc/1/root`, `mount`, raw sockets, `ptrace` of a neighbour) all fail; on a `trusted` node the probes detect the
  openings they are meant to find (control).
- **A-H30-3** `hardened` processes run in a user namespace (`/proc/self/uid_map` is not the identity map) with a
  read-only root; `sandboxed` processes report gVisor's kernel; refused workloads (ptrace, FUSE, GPU) are named.
- **A-H30-4** Egress: `open-public` blocks RFC 1918 and metadata; `allowlist` admits exactly its entries and DNS;
  outbound port 25 is blocked on platform targets (a BYO node passes, control).
- **A-H30-5** Each baseline item is detected failing and passing on sandbox fixtures; Apply fixes it; a later manual
  change emits `security.drift`; the SSH drop-in restores itself when `sshd -t` fails.
- **A-H30-6** Firewall: allocated ports open and close with their allocation; a container port published outside One
  is unreachable from a second host; tables other than `inet ever` are byte-identical before and after.
- **A-H30-7** SSH guard bans after 5 failures, doubles on repeat, never bans an allow-listed address or a live
  session's address, and propagates to a second node within 10 s.
- **A-H30-8** No secret value on the node's disk or in `inspect` after deploys with planted secrets (an `engine-env`
  process is caught by the same scan, control); a payload captured at a TLS-terminating proxy contains no value.
- **A-H30-9** Logs shipped from a process that prints its secret show `[redacted:<NAME>]`.
- **A-H30-10** Scanning: a digest is scanned once (cache hit on the second release); `block-kev` refuses a release with
  a KEV match and passes one without (control); a bypass needs a reason and is audited; an expired ignore stops
  applying; the daily rematch raises the event for a newly listed KEV.
- **A-H30-11** `scanner-grype`, `scanner-trivy` and `scanner-fake` pass the `image-scan` conformance suite.
- **A-H30-12** An agent refuses an update with a bad Ed25519 signature or digest (a valid one is the control);
  with `require_signed` on, an image signed by a `trusted_signers` identity and a digest pinned in a verified H22
  bundle pass, an unsigned third-party digest is refused (H11's own-key path as control).
- **A-H30-13** SSH bootstrap to a private, loopback, link-local or fleet-range address is refused on the hosted
  configuration and accepted with `ssh_allow_private` (control); the rate limit answers 429 past 10 per hour; no HTTP
  route reaches the SSH client (route enumeration test).
- **A-H30-14** Names and labels with shell metacharacters never reach a host unvalidated (fuzz test over the agent's
  command builders).
- **A-H30-15** The threat model holds B9–B20 with a control and a proof or an open item per row (reviewed with the
  document).
- **A-H30-16** Every action of §3.10 is reachable on REST, CLI and MCP.
- **A-H30-17** `host.patch` on a sandbox image with pending security updates installs them, reboots only when the
  image reports a reboot is required, drains a pooled node first and uncordons it after (H26), and reports kernel and
  package versions; control: an up-to-date image makes no reboot.
- **A-H30-18** An abuse hold on a workspace with workloads on an Ever-managed node and on a BYO node: within 1 minute the
  Ever-managed processes stop and their routes serve the suspended page, the BYO processes keep running with only
  generated-domain routes suspended, and a new deploy is refused; volume, database and backup checksums are equal
  before and after; lifting the hold restores every process.
- **A-H30-19** A successful SSH login and its open session appear on the server Security tab with user, source and
  method; on a platform node a login with a key other than the bootstrap user's emits `security.drift` (control: the
  bootstrap key does not).
- **A-H30-20** With `require_internal_tls` on, a plan with an internal port not marked `internal_tls` fails naming the
  port (control: the same plan passes with the policy off); an attached cluster reporting `cni_encryption` false is
  flagged in its posture (an encrypting profile as control).

## 6. Not in this spec

A key management service, including wrapping One's seal key ring under a KMS root (H34 decision 28);
encryption at rest of volumes and block devices (H13, H32); provider firewalls (H27); DDoS scrubbing and WAF rule sets
(later); runtime threat detection (later); CI runner isolation (H33); VM isolation internals (H31); compliance
certifications (later); abuse holds and reputation scoring (in `billing`; their effect on hosting is decision 15b); fork
pull-request preview safety (H12).

## 7. Settled choices

| # | Topic | Choice |
|---|---|---|
| Q-H30-1 | Isolation for shared Ever-managed capacity | `sandboxed` (gVisor) minimum; `vm` on request. |
| Q-H30-2 | Untrusted workloads on the fleet cluster | Never; enforced by trust domains, not by convention. |
| Q-H30-3 | Databases on shared capacity | Under gVisor with `directfs`; dedicated nodes when the plan buys `customer-dedicated`. |
| Q-H30-4 | Default scanner | Syft + Grype; Trivy as the second provider. |
| Q-H30-5 | Default deploy gate | `warn` everywhere; the console suggests `block-kev` for production. |
| Q-H30-6 | Outbound SMTP on Ever-managed capacity | Blocked unless staff lift it per workspace. |
| Q-H30-7 | Secret delivery default | Tmpfs + `ever-exec` everywhere; `engine-env` opt-out on BYO only. |
| Q-H30-8 | Release key custody | Ed25519 key in OpenBao used only by the release job; yearly rotation with two keys accepted. |
| Q-H30-9 | Hardening opt-outs | Per item on BYO; none on platform nodes. |
| Q-H30-10 | Ban engine | Native in the agent (uniform across distributions, reports to One); no fail2ban dependency. |

## 8. Constitution check

I (scanners behind a contract with two real providers and a fake; agent modules behind `node-proto`; the gate is a
slot) ✓ · II (gVisor, Syft, Grype and Trivy are operated, Apache-2.0; linked: `sigstore` Apache-2.0, `nftables` JSON via
the system binary, age already in the tree) ✓ · III (BYO opt-outs; uninstall leaves the host's own firewall untouched;
SBOMs exportable) ✓ · IV (posture, bans and scan status live) ✓ · VII (A-H30-1…16 with controls; probes on sandboxes) ✓
· VIII (a self-host needs no extra service; scanning is optional) ✓ · IX ✓ · XII (posture shows what is really
enforced) ✓ · XIII (D-H0) ✓.
