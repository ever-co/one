#!/usr/bin/env bash
# The agent runtime's container e2e (spec 016 A5-8, A5-9, A5-11): builds the image with the pinned
# runtimes, then runs, as a non-root user, the real-process runs (Claude Code CLI, the Agent SDK,
# Codex), the sessions with tmux, the adapter contract and the fakes e2e. What the fake controller
# received lands in ${1:-target/instance-e2e} for the PR evidence. No cloud resource, no model key.
set -euo pipefail

root="$(cd "$(dirname "$0")/../../.." && pwd)"
out="${1:-${root}/target/instance-e2e}"
mkdir -p "${out}"
# Git Bash on Windows: hand Docker native paths.
if command -v cygpath >/dev/null 2>&1; then
  export MSYS_NO_PATHCONV=1
  root_host="$(cygpath -m "${root}")"
  out_host="$(cygpath -m "${out}")"
else
  root_host="${root}"
  out_host="${out}"
fi
image="ever-one/instance-e2e:local"

docker build -f "${root_host}/deploy/docker/instance-e2e/Dockerfile" -t "${image}" "${root_host}"

# Named volumes keep cargo's registry and build between runs; the source is mounted read-only.
tests=(-p ever-one-instance-agent --test runtimes --test sessions --test adapters --test e2e)
in_image=(docker run --rm
  -v "${root_host}:/src:ro"
  -v ever-one-instance-e2e-target:/target
  -v ever-one-instance-e2e-cargo:/home/tester/.cargo
  -v "${out_host}:/out"
  -e E2E_FILTER="${E2E_FILTER:-}")

# The harness runs its commands in a sandbox of its own, and a kernel may refuse one: Ubuntu 24.04 and
# later do, unless the machine has a rule for the program. Our agent machines have that rule. So where
# the host can start a virtual machine, the tests run in one: the system image our machine image is
# built on, with the package, the settings and the unit it gets from us (vm/inside.sh).
if docker run --rm --device /dev/kvm "${image}" true 2>/dev/null; then
  lock() { sed -n '/^\[images.ubuntu_cloud\]/,/^\[/s/^'"$1"' = "\(.*\)"$/\1/p' "${root}/deploy/docker/agent-base/versions.lock.toml"; }
  docker build -f "${root_host}/deploy/docker/instance-e2e/vm/Dockerfile" -t ever-one/instance-e2e-vm:local \
    --build-arg TOOLS_IMAGE="${image}" --build-arg CLOUD_IMAGE_URL="$(lock url)" \
    --build-arg CLOUD_IMAGE_SHA256="$(lock sha256)" "${root_host}"
  # The tests find the runtime's program at the path it was built at, so the machine gets the same one.
  "${in_image[@]}" "${image}" bash -euo pipefail -c '
    cargo test --locked --no-run --message-format=json-render-diagnostics "$@" >/target/built.json
    rm -rf /target/e2e-vm && mkdir -p /target/e2e-vm/debug/deps
    grep -o "\"executable\":\"[^\"]*\"" /target/built.json | cut -d\" -f4 | sort -u | while read -r program; do
      cp "${program}" "/target/e2e-vm/${program#/target/}"
    done
    ls -l /target/e2e-vm/debug /target/e2e-vm/debug/deps' -- "${tests[@]}"
  docker run --rm --device /dev/kvm \
    -v ever-one-instance-e2e-target:/target:ro -v "${out_host}:/out" -e E2E_FILTER="${E2E_FILTER:-}" \
    ever-one/instance-e2e-vm:local
  echo "artefacts: ${out}"
  exit 0
fi

# No virtual machine: the tests run in the container itself. Docker's default seccomp and AppArmor
# profiles refuse user namespaces too, so this throwaway container runs without those two.
"${in_image[@]}" \
  -e EVER_E2E_ARTIFACTS=/out \
  -e EVER_E2E_CODEX_SANDBOX="${EVER_E2E_CODEX_SANDBOX:-workspace-write}" \
  --security-opt seccomp=unconfined \
  --security-opt apparmor=unconfined \
  "${image}" \
  bash -c '
    cargo test --locked --no-fail-fast "$@" -- --nocapture --test-threads=1 ${E2E_FILTER:-} 2>&1 | tee /out/test.log
    code=${PIPESTATUS[0]}
    # The last line of a red run names the machine, when it is the cause.
    if [ "${code}" -ne 0 ] && ! why="$(codex sandbox -c "sandbox_mode=\"${EVER_E2E_CODEX_SANDBOX}\"" \
      -c sandbox_workspace_write.network_access=true -- true 2>&1)"; then
      echo "this machine does not allow a sandbox: $(grep -v WARNING <<<"${why}" | tail -n 1)" | tee -a /out/test.log
    fi
    exit "${code}"' -- "${tests[@]}"

echo "artefacts: ${out}"
