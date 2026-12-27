#!/usr/bin/env bash
# 10-packages: the PS §4.3 package set, plus gh and kubectl as pinned downloads with sha256 checks.
# shellcheck source=lib.sh
source "${STAGE_DIR:-/tmp/agent-base}/scripts/lib.sh"

common=(build-essential pkg-config libssl-dev git git-lfs curl jq unzip zip zstd age tmux ripgrep fd-find
  sqlite3 postgresql-client python3-pip pipx acl)
if sandbox; then
  # No LUKS, nftables, unbound, auditd, AppArmor, ufw, guest agent or rootless Docker inside a gVisor pod
  # (IA §11.7): the CSI driver, the network policy and the sandbox replace them.
  apt-get -y -q install "${common[@]}"
else
  # bubblewrap: the harness's sandbox. Ubuntu lets a program make a user namespace only with an AppArmor
  # profile, and it ships one for this package's /usr/bin/bwrap. The copy inside the harness has none.
  apt-get -y -q install "${common[@]}" bubblewrap cryptsetup nftables unbound auditd apparmor-utils ufw \
    qemu-guest-agent uidmap dbus-user-session fuse-overlayfs slirp4netns unattended-upgrades policykit-1
fi

tmp="$(mktemp -d)"
fetch "$(lock tools.gh.url)" "$(lock tools.gh.sha256)" "${tmp}/gh.deb"
apt-get -y -q install "${tmp}/gh.deb"
fetch "$(lock tools.kubectl.url)" "$(lock tools.kubectl.sha256)" "${tmp}/kubectl"
install -m 0755 "${tmp}/kubectl" /usr/local/bin/kubectl
rm -rf "${tmp}"

# The test tools the image keeps (IT-14 runs on first boot too): goss, gitleaks, cosign under /opt/ever/bin.
install -d -m 0755 /opt/ever/bin
tmp="$(mktemp -d)"
fetch "$(lock tools.goss.url)" "$(lock tools.goss.sha256)" "${tmp}/goss.tgz"
tar -xzf "${tmp}/goss.tgz" -C "${tmp}" goss
install -m 0755 "${tmp}/goss" /opt/ever/bin/goss
fetch "$(lock tools.gitleaks.url)" "$(lock tools.gitleaks.sha256)" "${tmp}/gitleaks.tgz"
tar -xzf "${tmp}/gitleaks.tgz" -C "${tmp}" gitleaks
install -m 0755 "${tmp}/gitleaks" /opt/ever/bin/gitleaks
fetch "$(lock tools.cosign.url)" "$(lock tools.cosign.sha256)" "${tmp}/cosign"
install -m 0755 "${tmp}/cosign" /opt/ever/bin/cosign
rm -rf "${tmp}"

# The guest agent is the Proxmox delivery path for enroll.toml (PS §5.3); harmless elsewhere.
sandbox || systemctl enable qemu-guest-agent 2>/dev/null || true
log "gh $(gh --version | head -n1 | awk '{print $3}'), kubectl $(kubectl version --client -o json | python3 -c 'import json,sys; print(json.load(sys.stdin)["clientVersion"]["gitVersion"])')"
