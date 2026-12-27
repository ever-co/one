#!/usr/bin/env bash
# 50-runtimes: every runtime, pinned and integrity-checked, enabled in runtimes.json; the
# OpenHands agent-server by digest into `agent`'s rootless store; Playwright's system dependencies
# (PS §4.3). Runtimes install under /opt/ever (root, 0755), so `agent` cannot modify them (PS §4.2).
# shellcheck source=lib.sh
source "${STAGE_DIR:-/tmp/agent-base}/scripts/lib.sh"
export PATH="/opt/ever/node/bin:/opt/ever/npm-global/bin:${PATH}"

tables=(runtimes.claude_code runtimes.claude_agent_sdk runtimes.codex)
# OpenClaw and OpenHands need rootless Docker, so they ship in the vm profile only (IA §6.7, §6.8, §11.7).
sandbox || tables+=(runtimes.openclaw)
for table in "${tables[@]}"; do
  npm_verified_install "${table}"
done

# ever-cc-bridge: the claude-code adapter's `sdk` driver (spec 016 decision 22). It resolves the
# integrity-checked global Agent SDK through a link, so nothing is installed twice.
install -d -m 0755 /opt/ever-cc-bridge/node_modules/@anthropic-ai
install -m 0755 "${STAGE_DIR:-/tmp/agent-base}/files/ever-cc-bridge/bridge.mjs" /opt/ever-cc-bridge/bridge.mjs
install -m 0644 "${STAGE_DIR:-/tmp/agent-base}/files/ever-cc-bridge/package.json" /opt/ever-cc-bridge/package.json
ln -sfn /opt/ever/npm-global/lib/node_modules/@anthropic-ai/claude-agent-sdk /opt/ever-cc-bridge/node_modules/@anthropic-ai/claude-agent-sdk
lock runtimes.claude_agent_sdk.version >/opt/ever-cc-bridge/sdk-version
chmod 0644 /opt/ever-cc-bridge/sdk-version

# OpenHands by digest (IA §6.8 needs rootless Docker). `agent`'s Docker store lives under /home/agent,
# which at runtime is the LUKS volume (/srv/state/home-agent, PS §8.1), so the image keeps the pulled
# image as a root-owned archive on the root disk; `ever-srv-layout.service` loads it into the volume's
# store on the first boot of every machine.
if ! sandbox; then # OpenHands: vm profile only.
digest="$(lock runtimes.openhands.digest)"
image="$(lock runtimes.openhands.image)@${digest}"
uid="$(id -u agent)"
install -d -m 0755 /opt/ever/images
as_agent() {
  sudo -iu agent env XDG_RUNTIME_DIR="/run/user/${uid}" DOCKER_HOST="unix:///run/user/${uid}/docker.sock" "$@"
}
as_agent systemctl --user start docker
as_agent docker pull "${image}"
got="$(as_agent docker image inspect --format '{{index .RepoDigests 0}}' "${image}")"
[[ "${got}" == *"${digest}" ]] || die "openhands: pulled ${got}, the lock wants ${digest}"
as_agent docker save "${image}" | zstd -q -T0 -o "/opt/ever/images/openhands-${digest#sha256:}.tar.zst"
as_agent docker image rm "${image}" >/dev/null
chmod 0644 /opt/ever/images/*.tar.zst
fi

# Playwright's system dependencies only; browsers are fetched per repository (PS §4.2).
npx --yes "playwright@$(lock tools.playwright.version)" install-deps chromium

# runtimes.json: what the runtime may start, all four enabled, plus the switches of PS §4.4.
install -d -m 0755 /etc/ever-instance-agent
python3 - "${LOCK}" "${EVER_IMAGE_PROFILE}" >/etc/ever-instance-agent/runtimes.json <<'PY'
import json, sys, tomllib
with open(sys.argv[1], "rb") as f:
    lock = tomllib.load(f)
r = lock["runtimes"]
sandbox = sys.argv[2] == "sandbox"
doc = {
    "schema_version": 1,
    "runtimes": {
        "claude-code": {
            "enabled": True,
            "command": "/opt/ever/npm-global/bin/claude",
            "version": r["claude_code"]["version"],
            "drivers": {"cli": True, "sdk": {"package": r["claude_agent_sdk"]["npm"], "version": r["claude_agent_sdk"]["version"]}},
            "env": {"DISABLE_AUTOUPDATER": "1", "CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC": "1"},
        },
        "codex": {
            "enabled": True,
            "command": "/opt/ever/npm-global/bin/codex",
            "version": r["codex"]["version"],
            "env": {"CODEX_DISABLE_UPDATE_CHECK": "1"},
        },
        "openclaw": {
            "enabled": True,
            "command": "/opt/ever/npm-global/bin/openclaw",
            "version": r["openclaw"]["version"],
            "requires": ["rootless-docker", "vm"],
            "env": {"OPENCLAW_DISABLE_UPDATE_CHECK": "1"},
        },
        "openhands": {
            "enabled": True,
            "image": r["openhands"]["image"] + "@" + r["openhands"]["digest"],
            "archive": "/opt/ever/images/openhands-" + r["openhands"]["digest"].removeprefix("sha256:") + ".tar.zst",
            "version": r["openhands"]["tag"],
            "requires": ["rootless-docker", "vm"],
        },
    },
    "reserved": ["ever-zero"],
    "playwright_browsers_path": "/home/agent/.cache/ms-playwright",
    "model_relay": {"url": "http://127.0.0.1:8787", "key": "ever-local"},
}
if sandbox:
    # Only what runs without rootless Docker (IA §11.7); the pod's single uid owns the home.
    for gone in ("openclaw", "openhands"):
        del doc["runtimes"][gone]
    doc["profile"] = "sandbox"
    doc["playwright_browsers_path"] = "/srv/state/home-agent/.cache/ms-playwright"
else:
    doc["profile"] = "vm"
print(json.dumps(doc, indent=2, sort_keys=True))
PY
chmod 0644 /etc/ever-instance-agent/runtimes.json
if sandbox; then
  log "runtimes (sandbox): claude $(claude --version 2>/dev/null | head -n1), codex $(codex --version 2>/dev/null | head -n1)"
else
  log "runtimes: claude $(claude --version 2>/dev/null | head -n1), codex $(codex --version 2>/dev/null | head -n1), openclaw $(openclaw --version 2>/dev/null | head -n1), openhands ${image}"
fi
