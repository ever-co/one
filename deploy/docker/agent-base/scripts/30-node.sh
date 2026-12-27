#!/usr/bin/env bash
# 30-node: the pinned Node 26 tarball into /opt/ever/node, corepack (pnpm, yarn), a root-owned global
# prefix /opt/ever/npm-global and a user-level prefix for `agent` (PS §4.3).
# shellcheck source=lib.sh
source "${STAGE_DIR:-/tmp/agent-base}/scripts/lib.sh"

ver="$(lock toolchains.node.version)"
tmp="$(mktemp -d)"
fetch "$(lock toolchains.node.url)" "$(lock toolchains.node.sha256)" "${tmp}/node.tar.xz"
install -d -m 0755 /opt/ever/node /opt/ever/npm-global
tar -xJf "${tmp}/node.tar.xz" -C /opt/ever/node --strip-components=1
rm -rf "${tmp}"
chown -R root:root /opt/ever/node

cat >/etc/profile.d/ever-node.sh <<'EOF'
# Node 26 and the root-owned global prefix (provisioning spec §4.3); `agent` gets its own prefix.
export PATH="/opt/ever/node/bin:/opt/ever/npm-global/bin:${PATH}"
if [ "$(id -un)" = "agent" ]; then
  export NPM_CONFIG_PREFIX="${HOME}/.npm-global"
  export PATH="${HOME}/.npm-global/bin:${PATH}"
fi
EOF
export PATH="/opt/ever/node/bin:/opt/ever/npm-global/bin:${PATH}"
npm config set --global prefix /opt/ever/npm-global
npm config set --global fund false
npm config set --global update-notifier false
# Node 25 and later ship without corepack: the pinned npm package (integrity checked) provides it.
if [[ ! -e /opt/ever/node/bin/corepack ]]; then
  npm_verified_install toolchains.corepack
  ln -sf /opt/ever/npm-global/bin/corepack /opt/ever/node/bin/corepack
fi
corepack enable --install-directory /opt/ever/node/bin
for bin in node npm npx corepack pnpm yarn; do
  if [[ -e "/opt/ever/node/bin/${bin}" ]]; then ln -sf "/opt/ever/node/bin/${bin}" "/usr/local/bin/${bin}"; fi
done
[[ "$(node --version)" == "v${ver}" ]] || die "node $(node --version) is not v${ver}"
log "node $(node --version)"
