#!/usr/bin/env bash
# acceptance.sh — the acceptance run of an ever-agent-base machine (provisioning spec §4.5, §12 AT-04,
# AT-10; spec 015 A3-5). Run as root on a booted machine (Tailscale SSH as ever-ops, or the console):
#
#   acceptance.sh [--image-version 2026.10] [--at10] [--out report.json]
#   acceptance.sh --self-test        # checks the report builder on canned input (CI; any machine)
#
# It runs the image tests (tests/goss.yaml, stage "boot"), the AT-04 egress checks and, with --at10,
# the Proxmox isolation checks (a VM on the agent VNet reaches nothing on the host's network: every
# host:port in AT10_BLOCKED, space-separated), and prints one JSON report; the exit code is 0 only
# when every required check passed.
set -euo pipefail

TESTS=/opt/ever/image-tests
GOSS=/opt/ever/bin/goss
at10=false
out=""
image_version=""
self_test=false

while (($#)); do
  case "$1" in
    --image-version) image_version="$2"; shift 2 ;;
    --at10) at10=true; shift ;;
    --out) out="$2"; shift 2 ;;
    --self-test) self_test=true; shift ;;
    -h | --help) sed -n '2,13p' "$0"; exit 0 ;;
    *) echo "unknown argument: $1" >&2; exit 2 ;;
  esac
done

# check <name> <required:true|false> <expect:ok|fail> <command…> — one AT check, as JSON on stdout.
check() {
  local name="$1" required="$2" expect="$3" rc=0 ok
  shift 3
  timeout 20 "$@" >/dev/null 2>&1 || rc=$?
  if [[ "${expect}" == ok ]]; then [[ ${rc} -eq 0 ]] && ok=true || ok=false; else [[ ${rc} -ne 0 ]] && ok=true || ok=false; fi
  printf '{"check":"%s","required":%s,"expect":"%s","exit":%d,"ok":%s}\n' "${name}" "${required}" "${expect}" "${rc}" "${ok}"
}

# report <goss json file> <checks file> — the one JSON report and the verdict.
report() {
  python3 - "$1" "$2" "${image_version:-unknown}" <<'PY'
import json, sys
goss = json.load(open(sys.argv[1]))
checks = [json.loads(l) for l in open(sys.argv[2]) if l.strip()]
summary = goss.get("summary", {})
failed_tests = [r.get("resource-id", "?") + ":" + r.get("property", "?")
                for r in goss.get("results", []) if not r.get("successful") and not r.get("skipped")]
ok = summary.get("failed-count", 1) == 0 and all(c["ok"] for c in checks if c["required"])
print(json.dumps({
    "image_version": sys.argv[3],
    "stage": "boot",
    "goss": {"tests": summary.get("test-count"), "failed": summary.get("failed-count"),
             "skipped": summary.get("skipped-count"), "failures": failed_tests},
    "checks": checks,
    "ok": ok,
}, indent=2))
sys.exit(0 if ok else 1)
PY
}

if ${self_test}; then
  tmp="$(mktemp -d)"
  trap 'rm -rf "${tmp}"' EXIT
  printf '%s' '{"summary":{"test-count":3,"failed-count":0,"skipped-count":1},"results":[{"resource-id":"a","property":"exists","successful":true}]}' >"${tmp}/goss.json"
  check self.true true ok true >"${tmp}/checks"
  check self.false-expected-fail true fail false >>"${tmp}/checks"
  report "${tmp}/goss.json" "${tmp}/checks" >"${tmp}/good" || { echo "self-test: a passing run was reported as failing" >&2; exit 1; }
  check self.required-failure true ok false >>"${tmp}/checks"
  if report "${tmp}/goss.json" "${tmp}/checks" >"${tmp}/bad"; then
    echo "self-test: a failed required check was reported as passing" >&2
    exit 1
  fi
  printf '%s' '{"summary":{"test-count":3,"failed-count":1,"skipped-count":0},"results":[{"resource-id":"b","property":"exit-status","successful":false}]}' >"${tmp}/goss-bad.json"
  : >"${tmp}/checks"
  if report "${tmp}/goss-bad.json" "${tmp}/checks" >/dev/null; then
    echo "self-test: a failed image test was reported as passing" >&2
    exit 1
  fi
  echo "acceptance.sh self-test: ok"
  exit 0
fi

[[ $(id -u) -eq 0 ]] || { echo "run as root (ever-ops via sudo)" >&2; exit 2; }
if ${at10} && [[ -z "${AT10_BLOCKED:-}" ]]; then
  echo "--at10 needs AT10_BLOCKED: the host:port pairs the VM must not reach (e.g. the Proxmox API)" >&2
  exit 2
fi
[[ -n "${image_version}" ]] || image_version="$(cat /etc/ever-instance-agent/image-version)"
tmp="$(mktemp -d)"
trap 'rm -rf "${tmp}"' EXIT

python3 "${TESTS}/goss-vars.py" --stage boot --image-version "${image_version}" --lock "${TESTS}/versions.lock.toml" >"${tmp}/vars.json"
"${GOSS}" --gossfile "${TESTS}/goss.yaml" --vars "${tmp}/vars.json" validate --format json --no-color >"${tmp}/goss.json" || true

{
  # AT-04 egress (as agent) and the provider edge (as root)
  check at04.nxdomain true fail sudo -u agent getent hosts example.com
  check at04.raw-ip-blocked true fail sudo -u agent curl -m 5 -sS -o /dev/null https://1.1.1.1/
  check at04.registry-allowed true ok sudo -u agent curl -m 15 -sS -o /dev/null https://registry.npmjs.org/
  check at04.llm-vendor-blocked true fail sudo -u agent curl -m 5 -sS -o /dev/null https://api.anthropic.com/
  check at04.metadata-blocked true fail sudo -u agent curl -m 3 -sS -o /dev/null http://169.254.169.254/
  check at04.smtp-blocked-at-the-edge true fail bash -c 'exec 3<>/dev/tcp/142.250.27.108/25'
  check at04.ssh-out-blocked-at-the-edge true fail bash -c 'exec 3<>/dev/tcp/140.82.121.4/22'
  # shellcheck disable=SC2016 # expanded by the inner shell on purpose
  check at04.luks-srv true ok bash -c 'lsblk -no TYPE "$(findmnt -n -o SOURCE /srv)" | grep -qx crypt'
  if ${at10}; then
    # AT-10: a VM on the agent VNet reaches nothing on the host's network.
    for target in ${AT10_BLOCKED}; do
      check "at10.blocked.${target}" true fail bash -c "exec 3<>/dev/tcp/${target%:*}/${target##*:}"
    done
    check at10.internet-allowlisted true ok curl -m 15 -sS -o /dev/null https://registry.npmjs.org/
  fi
} >"${tmp}/checks"

if [[ -n "${out}" ]]; then
  report "${tmp}/goss.json" "${tmp}/checks" | tee "${out}"
else
  report "${tmp}/goss.json" "${tmp}/checks"
fi
