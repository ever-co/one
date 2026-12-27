#!/usr/bin/env bash
# ever-agent-base: helpers every build script sources. Nothing here prints a secret.
# shellcheck shell=bash

set -euo pipefail

STAGE_DIR="${STAGE_DIR:-/tmp/agent-base}"
LOCK="${STAGE_DIR}/versions.lock.toml"
BUILD_LOG_DIR="/var/log/ever-image"
export DEBIAN_FRONTEND=noninteractive

log() { printf '[agent-base %s] %s\n' "$(basename "${0}")" "$*" >&2; }
die() { log "FAIL: $*"; exit 1; }

# lock <dotted.key> — one scalar from versions.lock.toml (tables addressed with dots).
lock() {
  python3 - "${LOCK}" "$1" <<'PY'
import sys, tomllib
with open(sys.argv[1], "rb") as f:
    node = tomllib.load(f)
for part in sys.argv[2].split("."):
    node = node[part]
if isinstance(node, bool):
    print("true" if node else "false")
else:
    print(node)
PY
}

# fetch <url> <sha256> <dest> — download over HTTPS and refuse anything whose sha256 differs.
fetch() {
  local url="$1" sum="$2" dest="$3"
  [[ -n "${sum}" ]] || die "no checksum for ${url}"
  curl --proto '=https' --tlsv1.2 -fsSL --retry 3 -o "${dest}" "${url}"
  echo "${sum}  ${dest}" | sha256sum -c --status - || die "checksum mismatch for ${url}"
}

# npm_verified_install <table> — `npm pack` the pinned version, compare the tarball's integrity with the
# lock, then install that exact tarball globally (provisioning spec §4.3, 50-runtimes.sh).
npm_verified_install() {
  local table="$1" pkg ver want got tgz dir
  pkg="$(lock "${table}.npm")"
  ver="$(lock "${table}.version")"
  want="$(lock "${table}.integrity")"
  dir="$(mktemp -d)"
  got="$(cd "${dir}" && npm pack --json "${pkg}@${ver}" | python3 -c 'import json,sys; print(json.load(sys.stdin)[0]["integrity"])')"
  [[ "${got}" == "${want}" ]] || die "${pkg}@${ver}: integrity ${got} is not the lock's"
  tgz="$(find "${dir}" -maxdepth 1 -name '*.tgz' | head -n1)"
  npm install --global --no-fund --no-audit "${tgz}"
  rm -rf "${dir}"
  log "${pkg}@${ver} installed (integrity checked)"
}

# apt_key <url> <fingerprint> <keyring> — install a repository key only if its fingerprint matches.
apt_key() {
  local url="$1" want="$2" ring="$3" got tmp
  tmp="$(mktemp)"
  curl --proto '=https' -fsSL -o "${tmp}" "${url}"
  got="$(gpg --show-keys --with-colons "${tmp}" 2>/dev/null | awk -F: '$1=="fpr"{print $10; exit}')"
  [[ "${got}" == "${want}" ]] || die "key ${url}: fingerprint ${got} is not ${want}"
  gpg --dearmor --yes -o "${ring}" "${tmp}" 2>/dev/null || cp "${tmp}" "${ring}"
  chmod 0644 "${ring}"
  rm -f "${tmp}"
}

# install_file <src under files/> <dest> <mode> [owner] — copy one file of files/ into the image.
install_file() {
  local src="${STAGE_DIR}/files/$1" dest="$2" mode="$3" owner="${4:-root:root}"
  [[ -f "${src}" ]] || die "missing files/$1"
  install -D -m "${mode}" -o "${owner%%:*}" -g "${owner##*:}" "${src}" "${dest}"
}

is_true() { [[ "${1:-false}" == "true" ]]; }

# The image profile (spec 020 decision 1): `vm` for every VM format (Hetzner snapshot, Proxmox template,
# qcow2, KubeVirt containerDisk) or `sandbox` for the OCI image of gVisor pods (instance-agent spec
# §11.7: one uid, no init system, no kernel controls inside the guest, no rootless Docker).
EVER_IMAGE_PROFILE="${EVER_IMAGE_PROFILE:-vm}"
[[ "${EVER_IMAGE_PROFILE}" == vm || "${EVER_IMAGE_PROFILE}" == sandbox ]] || die "EVER_IMAGE_PROFILE is vm or sandbox, not ${EVER_IMAGE_PROFILE}"
export EVER_IMAGE_PROFILE
sandbox() { [[ "${EVER_IMAGE_PROFILE}" == sandbox ]]; }
# skip_in_sandbox <what> — ends the calling script early in the sandbox profile, with a log line.
skip_in_sandbox() {
  if sandbox; then
    log "sandbox profile: $* (dropped, instance-agent spec §11.7)"
    exit 0
  fi
}

mkdir -p "${BUILD_LOG_DIR}"
