#!/usr/bin/env bash
# validate.sh — everything about ever-agent-base that can be checked without building it (spec 015
# decision 8, acceptance A3-2). CI runs it on every change to this directory.
#
#   validate.sh [--as-of YYYY-MM-DD] [--strict] [--skip-packer] [--skip-docker] [--lock-only]
#
# 1. versions.lock.toml: every artefact has a checksum (sha256 / npm integrity / image digest) and a
#    `published` day; the 7-day adoption rule (Q-NEW-P10: >= 7 days public unless a security release)
#    is reported per entry on --as-of (default: today, UTC) and enforced with --strict (the build job);
#    the runtime binary may only be `pending-release` (decision 4).
# 2. Packer: `init`, `fmt -check`, `validate` of every source with placeholder variables (no API call).
# 3. shellcheck of every script (both profiles live in the same scripts, spec 020 decision 1).
# 4. tests/goss.yaml (vm) and tests/goss-sandbox.yaml render for both stages and every runtime state and
#    parse as YAML; tests/goss-vars.py runs on the lock.
# 5. The pins the build files repeat match the lock: the qcow2 base in variables.pkr.hcl, the OCI base
#    in oci/Dockerfile (spec 020 decisions 2–3); the Dockerfiles pass `docker build --check` when Docker
#    is present (--skip-docker to skip).
#
# Tools: python3 (>= 3.11, tomllib; PyYAML), packer, shellcheck — on PATH, or PACKER / SHELLCHECK.
set -euo pipefail
cd "$(dirname "$0")"

as_of="$(date -u +%Y-%m-%d)"
skip_packer=false
skip_docker=false
strict=false
lock_only=false
while (($#)); do
  case "$1" in
    --as-of) as_of="$2"; shift 2 ;;
    --skip-packer) skip_packer=true; shift ;;
    --skip-docker) skip_docker=true; shift ;;
    --strict) strict=true; shift ;;
    --lock-only) lock_only=true; shift ;;
    *) echo "unknown argument: $1" >&2; exit 2 ;;
  esac
done
PACKER="${PACKER:-packer}"
SHELLCHECK="${SHELLCHECK:-shellcheck}"
PYTHON="${PYTHON:-python3}"
command -v "${PYTHON}" >/dev/null || PYTHON=python
fail=0
step() { printf '\n== %s\n' "$*"; }

step "versions.lock.toml (as of ${as_of})"
"${PYTHON}" - "${as_of}" "${strict}" <<'PY' || fail=1
import datetime, re, sys, tomllib
as_of = datetime.date.fromisoformat(sys.argv[1])
strict = sys.argv[2] == "true"
lock = tomllib.load(open("versions.lock.toml", "rb"))
problems, rows, warnings = [], [], []

def walk(prefix, node):
    if isinstance(node, dict):
        if "version" in node or "toolchain" in node or "digest" in node:
            yield prefix, node
        for k, v in node.items():
            if isinstance(v, dict):
                yield from walk(f"{prefix}.{k}" if prefix else k, v)

for name, e in walk("", lock):
    version = e.get("version") or e.get("toolchain") or e.get("tag")
    if name == "toolchains.python":
        continue
    if name == "ever.instance_agent":
        if version.startswith("pending-"):
            rows.append((name, version, "pending: image only with allow_pending_runtime"))
            continue
        for k in ("url", "sha256", "cosign_identity", "cosign_issuer"):
            if not e.get(k):
                problems.append(f"{name}: `{k}` is required once the runtime is released")
    has_sum = bool(e.get("sha256") or e.get("rustup_sha256") or e.get("integrity") or e.get("digest")
                   or e.get("apt_key_fingerprint"))
    if not has_sum:
        problems.append(f"{name}: no checksum (sha256, integrity, digest or a pinned apt key)")
    if e.get("integrity") and not re.fullmatch(r"sha512-[A-Za-z0-9+/]{86}==", e["integrity"]):
        problems.append(f"{name}: integrity is not an npm sha512")
    for k in ("sha256", "rustup_sha256"):
        if e.get(k) and not re.fullmatch(r"[0-9a-f]{64}", e[k]):
            problems.append(f"{name}: {k} is not a sha256")
    if e.get("digest") and not re.fullmatch(r"sha256:[0-9a-f]{64}", e["digest"]):
        problems.append(f"{name}: digest is not sha256:<64 hex>")
    if e.get("apt_key_fingerprint") and not re.fullmatch(r"[0-9A-F]{40}", e["apt_key_fingerprint"]):
        problems.append(f"{name}: apt_key_fingerprint is not 40 hex")
    pub = e.get("published")
    if not pub:
        problems.append(f"{name}: no `published` day")
        continue
    day = datetime.date.fromisoformat(pub)
    age = (as_of - day).days
    security = bool(e.get("security"))
    note = f"published {pub} ({age} d)" + (", security release" if security else "")
    if age < 0:
        problems.append(f"{name}: published in the future ({pub})")
    elif age < 7 and not security:
        note += f" -> buildable from {day + datetime.timedelta(days=7)}"
        (problems if strict else warnings).append(
            f"{name} {version}: public {age} days on {as_of}, the rule is >= 7 (Q-NEW-P10)")
    rows.append((name, version, note))

for r in rows:
    print(f"  {r[0]:<34} {r[1]:<34} {r[2]}")
for w in warnings:
    print("  WARNING (enforced by --strict when building): " + w)
if problems:
    print("\n".join("  PROBLEM: " + p for p in problems))
    sys.exit(1)
print("  lock ok")
PY

if ${lock_only}; then
  ((fail)) && { printf '\nvalidate.sh --lock-only: FAILED\n'; exit 1; }
  printf '\nvalidate.sh --lock-only: lock ok\n'
  exit 0
fi

step "tests: goss-vars.py, goss.yaml and goss-sandbox.yaml (both stages, every runtime state)"
"${PYTHON}" - <<'PY' || fail=1
import json, re, subprocess, sys
try:
    import yaml
except ImportError:
    sys.exit("PyYAML is required (pip install pyyaml)")
for gossfile in ("tests/goss.yaml", "tests/goss-sandbox.yaml"):
    for stage in ("image", "boot"):
        for state in ("present", "pending", "local"):
            out = subprocess.run([sys.executable, "tests/goss-vars.py", "--stage", stage, "--image-version", "2026.10",
                                  "--lock", "versions.lock.toml", "--runtime-state", state],
                                 check=True, capture_output=True, text=True).stdout
            v = json.loads(out)
            text = open(gossfile, encoding="utf-8").read()
            def sub(m):
                val = v[m.group(1)]
                return ("true" if val else "false") if isinstance(val, bool) else str(val)
            rendered = re.sub(r"\{\{\.Vars\.([a-z0-9_]+)\}\}", sub, text)
            if "{{" in rendered:
                sys.exit(f"{gossfile} {stage}/{state}: an unrendered template remains")
            doc = yaml.safe_load(rendered)
            if state != "present":
                continue
            ids = [k for section in doc.values() for k in section]
            it = sorted({m for k in ids for m in re.findall(r"it-(\d\d)", k)})
            print(f"  {gossfile} {stage}: {sum(len(s) for s in doc.values())} tests, command ids cover IT-{', IT-'.join(it)}")
print("  goss ok")
PY

step "pins repeated outside the lock (spec 020 decisions 2–3)"
"${PYTHON}" - <<'PY' || fail=1
import re, sys, tomllib
lock = tomllib.load(open("versions.lock.toml", "rb"))
problems = []
cloud = lock["images"]["ubuntu_cloud"]
variables = open("variables.pkr.hcl", encoding="utf-8").read()
def default(name):
    m = re.search(r'variable "' + name + r'" \{[^}]*?default\s*=\s*"([^"]*)"', variables, re.S)
    return m.group(1) if m else None
if default("qemu_base_url") != cloud["url"]:
    problems.append("variables.pkr.hcl qemu_base_url is not the lock's images.ubuntu_cloud.url")
if default("qemu_base_sha256") != cloud["sha256"]:
    problems.append("variables.pkr.hcl qemu_base_sha256 is not the lock's images.ubuntu_cloud.sha256")
base = lock["images"]["oci_base"]
want = f'{base["image"]}:{base["version"]}@{base["digest"]}'
dockerfile = open("oci/Dockerfile", encoding="utf-8").read()
m = re.search(r"^ARG BASE=(\S+)$", dockerfile, re.M)
if not m or m.group(1) != want:
    problems.append(f"oci/Dockerfile ARG BASE is not {want}")
for p in problems:
    print("  PROBLEM: " + p)
if problems:
    sys.exit(1)
print("  pins ok")
PY

if ! ${skip_docker}; then
  step "docker build --check (oci, containerdisk)"
  if command -v docker >/dev/null && docker info >/dev/null 2>&1; then
    docker buildx build --check -f oci/Dockerfile . >/dev/null && echo "  oci/Dockerfile ok" || fail=1
    docker buildx build --check -f containerdisk/Dockerfile . >/dev/null && echo "  containerdisk/Dockerfile ok" || fail=1
  else
    echo "  docker not available: skipped (CI runs it)"
  fi
fi

step "shellcheck"
if command -v "${SHELLCHECK}" >/dev/null; then
  "${SHELLCHECK}" -x -P scripts scripts/*.sh files/sbin/* tests/*.sh acceptance.sh validate.sh && echo "  shellcheck ok" || fail=1
else
  echo "  shellcheck not found (set SHELLCHECK)"; fail=1
fi

step "acceptance.sh --self-test"
bash acceptance.sh --self-test || fail=1

if ! ${skip_packer}; then
  step "packer init / fmt / validate"
  if command -v "${PACKER}" >/dev/null; then
    # Pull requests download anonymously. A runner cache can reduce GitHub rate limits.
    if init_out="$("${PACKER}" init . 2>&1)"; then echo "  init ok"; else echo "${init_out}"; fail=1; fi
    "${PACKER}" fmt -check -diff . && echo "  fmt ok" || fail=1
    "${PACKER}" validate \
      -var image_version=2026.10 \
      -var allow_pending_runtime=true \
      -var hcloud_token=validate-only-not-a-token \
      -var proxmox_url=https://pve.invalid:8006/api2/json \
      -var 'proxmox_token_id=validate@pve!only' \
      -var proxmox_token_secret=validate-only-not-a-secret \
      -var qemu_build_password=validate-only-not-a-secret \
      . || fail=1
  else
    echo "  packer not found (set PACKER)"; fail=1
  fi
fi

if ((fail)); then
  printf '\nvalidate.sh: FAILED\n'
  exit 1
fi
printf '\nvalidate.sh: all checks passed\n'
