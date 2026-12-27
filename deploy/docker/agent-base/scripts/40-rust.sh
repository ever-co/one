#!/usr/bin/env bash
# 40-rust: rustup into /opt/ever/rust with the pinned toolchain (minimal + clippy, rustfmt); RUSTUP_HOME and
# the toolchain read-only; a per-user CARGO_HOME for `agent` (PS §4.3).
# shellcheck source=lib.sh
source "${STAGE_DIR:-/tmp/agent-base}/scripts/lib.sh"

toolchain="$(lock toolchains.rust.toolchain)"
export RUSTUP_HOME=/opt/ever/rust/rustup CARGO_HOME=/opt/ever/rust/cargo
tmp="$(mktemp -d)"
fetch "$(lock toolchains.rust.rustup_url)" "$(lock toolchains.rust.rustup_sha256)" "${tmp}/rustup-init"
chmod +x "${tmp}/rustup-init"
"${tmp}/rustup-init" -y --no-modify-path --profile minimal --default-toolchain "${toolchain}" -c clippy -c rustfmt
rm -rf "${tmp}"
chown -R root:root /opt/ever/rust
chmod -R go-w /opt/ever/rust
# Wrappers, not symlinks: rustup's proxies need RUSTUP_HOME, and a process that is not a login shell
# (goss at build time, the supervisor's units, a sandbox pod) never reads /etc/profile.d.
for bin in rustc cargo rustup cargo-clippy clippy-driver rustfmt cargo-fmt; do
  rm -f "/usr/local/bin/${bin}"
  # shellcheck disable=SC2016 # the wrapper expands RUSTUP_HOME, not this script
  printf '#!/bin/sh\nexport RUSTUP_HOME="${RUSTUP_HOME:-/opt/ever/rust/rustup}"\nexec /opt/ever/rust/cargo/bin/%s "$@"\n' "${bin}" >"/usr/local/bin/${bin}"
  chmod 0755 "/usr/local/bin/${bin}"
done
cat >/etc/profile.d/ever-rust.sh <<'EOF'
# Rust from the image (read-only); each user builds into its own CARGO_HOME (provisioning spec §4.3).
export RUSTUP_HOME=/opt/ever/rust/rustup
export CARGO_HOME="${HOME}/.cargo"
EOF
[[ "$(rustc --version | awk '{print $2}')" == "${toolchain}" ]] || die "rustc is not ${toolchain}"
log "$(rustc --version)"
