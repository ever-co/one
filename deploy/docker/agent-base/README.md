# `ever-agent-base` — the agent machines' base image

The image every Ever One agent machine boots (provisioning spec §4, instance-agent
spec §2.4 and §11; [spec 015](../../../specs/015-agent-machines-v0/spec.md) §2.1;
[spec 020](../../../specs/020-image-pipeline-v1/spec.md)). One script set makes **every format of PS §4.1**:

| Format | Profile | Built by | For |
|---|---|---|---|
| Hetzner snapshot | `vm` | `hetzner.pkr.hcl` | Hetzner targets |
| Proxmox template | `vm` | `proxmox.pkr.hcl` | Proxmox targets |
| qcow2 (signed blob) | `vm` | `qemu.pkr.hcl` (KVM runner) | self-hosted and tenant KVM targets, other clouds' import |
| KubeVirt containerDisk `ghcr.io/ever-co/agent-base-vm` | `vm` | `containerdisk/Dockerfile` around the qcow2 | Kubernetes `vm` isolation |
| OCI image `ghcr.io/ever-co/agent-base` | `sandbox` | `oci/Dockerfile` (BuildKit) | gVisor `sandbox` pods (instance-agent spec §11.7) |

The **profile** (`EVER_IMAGE_PROFILE`, `scripts/lib.sh`) is the one switch: `sandbox` drops what a gVisor pod
does without (kernel and boot steps, LUKS, nftables/ufw/unbound, auditd, AppArmor, sysctls, systemd units, rootless
Docker and so OpenClaw/OpenHands, the operator users), keeps one uid `ever-agent` (990) and strips setuid bits.

| File | What |
|---|---|
| `versions.lock.toml` | every pinned version, its checksum and the day it became public (Q-NEW-P10) |
| `plugins.pkr.hcl`, `variables.pkr.hcl`, `build.pkr.hcl` | the Packer plugins (MPL-2.0), variables and the one build |
| `hetzner.pkr.hcl`, `proxmox.pkr.hcl` | the `hcloud` and `proxmox-clone` sources |
| `scripts/00…90` | the build itself (PS §4.3); `scripts/lib.sh` holds the checksum-verifying helpers |
| `files/` | what the scripts install (units, nftables, unbound, auditd, sysctl, AppArmor, Vector, sudoers, polkit) |
| `tests/goss.yaml`, `tests/goss-sandbox.yaml`, `tests/goss-vars.py` | the image tests IT-01…IT-18 (PS §4.5), and the sandbox profile's set |
| `tests/harness-sandbox.sh` | runs a command as a harness runs: as `agent`, with the settings of `ever-harness@.service` (IT-03: the harness's sandbox starts) |
| `qemu.pkr.hcl`, `containerdisk/Dockerfile`, `oci/Dockerfile` | the qcow2, the containerDisk and the OCI image (spec 020) |
| `validate.sh` | everything checkable without building (lock, Packer, shellcheck, goss) — CI runs it |
| `acceptance.sh` | the acceptance run on a booted machine (IT tests + AT-04, `--at10` for Proxmox) |

## Validate (no credentials, no cloud)

```sh
deploy/docker/agent-base/validate.sh            # needs packer, shellcheck, python3 (+ PyYAML)
PACKER_GITHUB_API_TOKEN=$(gh auth token) …      # avoids GitHub's rate limit on `packer init`
```

## Build (an operator action)

```sh
cd deploy/docker/agent-base
packer init .
validate.sh --strict                              # the 7-day rule is enforced when building
# Hetzner (stage project token in HCLOUD_TOKEN):
packer build -only='hcloud.agent' -var image_version=2026.10 -var trust_dir=/path/to/trust .
# Proxmox (PROXMOX_URL / PROXMOX_TOKEN_ID / PROXMOX_TOKEN_SECRET; the runner trusts the cluster CA):
packer build -only='proxmox-clone.agent' -var image_version=2026.10 -var trust_dir=/path/to/trust .
```

While `ever-instance-agent` has no release, a build needs `-var allow_pending_runtime=true`; such an
image is labelled `one.ever.co/runtime=pending` (Proxmox tag `runtime-pending`), its IT-04 is
skipped, and the provisioner's `resolve_image` never selects it (spec 015 decision 4). Every build
lands on `canary`; promotion to `stable` is PS §4.7.

## The OCI image (sandbox profile)

```sh
cd deploy/docker/agent-base
docker buildx build -f oci/Dockerfile --build-arg IMAGE_VERSION=2026.11 --build-arg ALLOW_PENDING_RUNTIME=true   -t agent-base:2026.11 .
# a development build with a runtime binary from this checkout (labelled runtime=local, never selectable):
docker buildx build -f oci/Dockerfile --build-arg IMAGE_VERSION=2026.11   --build-context runtime=/path/to/dir-with-ever-instance-agent -t agent-base:2026.11-local .
```

The build runs `tests/goss-sandbox.yaml` as its last step; the workflow's `oci` job runs it again in a container
and probes the runtime binary.

## Acceptance (on a booted machine)

```sh
sudo /opt/ever/image-tests/acceptance.sh --out /tmp/acceptance.json   # IT-01…IT-18 (boot stage) + AT-04
sudo AT10_BLOCKED="<pve-host>:8006 <lan-gateway>:80" /opt/ever/image-tests/acceptance.sh --at10   # + AT-10 on a Proxmox agent VM
```

## Coverage (PS §4.4 / §4.6, IA §2.4 / §11 → files)

| Requirement | Where |
|---|---|
| users `ever-agent` (990), `ever-egress` (991), `agent`, `eval`, `ever-install`, `operator`, `ever-ops`; group `agentsock`; root locked, no passwords | `scripts/00-base.sh` |
| rootless Docker for `agent`, system daemon masked, no `docker` group, AppArmor for `rootlesskit` | `scripts/20-docker-rootless.sh`, `files/apparmor/usr.bin.rootlesskit` |
| Node 26 in `/opt/ever/node`, root-owned global prefix, per-user prefix | `scripts/30-node.sh` |
| Rust read-only in `/opt/ever/rust`, per-user `CARGO_HOME` | `scripts/40-rust.sh` |
| all four runtimes pinned and enabled, OpenHands by digest, `runtimes.json` | `scripts/50-runtimes.sh` |
| the runtime binary (sha256 + cosign), the units of IA §2.4, polkit, sudoers, `egress-base.txt`, trust anchors, `image-version` | `scripts/60-ever-binaries.sh`, `files/systemd/`, `files/polkit/`, `files/sudoers/` |
| `/srv` = LUKS volume opened by `ever-srv-unlock` (`nofail`: every unit that uses it has `RequiresMountsFor=/srv`), layout of IA §11.4, bind mounts, `/home/agent` seeded from the image's skeleton | `files/systemd/srv.mount`, `files/sbin/ever-srv-layout`, `files/sbin/ever-srv-binds` |
| the volume's mount points empty and immutable on the root disk, so nothing is written there while `/srv` is closed | `scripts/seal-mount-points.sh` |
| Tailscale (never logged in), Vector → Loki, node-exporter (loopback; tailnet added at enrollment) | `scripts/70-observability.sh`, `files/vector/`, `files/default/ever-node-exporter` |
| unattended-upgrades security-only, no reboot | `files/apt/` |
| `ufw` deny incoming; nftables `inet ever_egress` (per-uid egress, metadata root-only, DNS local only) | `scripts/80-hardening.sh`, `files/nftables/ever-egress.nft` |
| unbound the only resolver, allowlisted names only, provider resolvers upstream | `files/unbound/`, `files/egress/`, `files/resolved/` |
| auditd `ever.rules` (identity, config, runtime, modules, mount, setuid, time) | `files/audit/ever.rules` |
| AppArmor enforce (`rootlesskit`, Chromium; the runtime's profile and the harness side's (`ever-harness`, with `userns` and `attach_disconnected` for bwrap; the runtime's with `attach_disconnected.path=/att/ever-instance-agent/` for systemd's notify socket) in complain until the binary has a release; both attach by name only) | `files/apparmor/` |
| sysctls (IT-13 + ptrace 2, redirects, rp_filter), `hidepid=2`, `/tmp` tmpfs, no core dumps | `files/sysctl/`, `files/systemd/proc-hidepid.service`, `files/systemd/tmp.mount`, `files/coredump/` |
| cloud-init limited to write_files, runcmd, growpart, resizefs, set_hostname | `files/cloud/99-ever.cfg` |
| `openssh-server` purged, host keys removed, machine-id empty, image tests | `scripts/90-cleanup.sh`, `tests/goss.yaml` |

## Deviations recorded (spec 015 §2.10)

- **IT-14's secret scan** covers `/etc`, `/root`, `/home`, `/usr/share/ever-agent-base`, `/var/lib/cloud` and
  `/var/log` — every place a build or a user could leave a secret — not all of `/`: the npm packages
  under `/opt/ever` ship test fixtures with fake keys that a whole-root scan reports.
- **node-exporter** binds loopback in the image (IT-05) and is scraped over the tailnet once the enroll step
  adds the tailnet address (PS §4.3 says "127.0.0.1:9100").
- **DNS for root**: the per-uid DNS rule restricts `agent`, `eval`, `ever-egress` and `ever-agent`; root's
  services (apt, `tailscaled`) resolve through the same unbound with their own names
  (`files/egress/root-names.txt`), since nftables cannot tell `tailscaled` from other root processes by uid.
- **The OpenHands image** is kept as a verified archive under `/opt/ever/images/` because `agent`'s Docker
  store lives on the data volume; the runtime loads it on first use.
- **Licences of what the image carries**: Claude Code and the Agent SDK are under Anthropic's terms, Codex
  Apache-2.0, OpenClaw and OpenHands MIT, `ever-works-node` AGPL-3.0 (Ever's own Fleet node). They are
  separate programs the machine runs side by side (IA §12), never linked into Ever One;
  Packer (BUSL-1.1) is the build tool only (spec 015 decision 9).
