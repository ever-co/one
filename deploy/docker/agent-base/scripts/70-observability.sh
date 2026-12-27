#!/usr/bin/env bash
# 70-observability: Tailscale (pinned; tailscaled enabled, never logged in), Vector, node-exporter
# (PS §4.3). node-exporter listens on loopback in the image (IT-05); the enroll step adds the tailnet
# address once the device exists, because metrics are scraped over the tailnet only.
# shellcheck source=lib.sh
source "${STAGE_DIR:-/tmp/agent-base}/scripts/lib.sh"

codename="$(lock ubuntu_codename)"
apt_key "https://pkgs.tailscale.com/stable/ubuntu/${codename}.noarmor.gpg" \
  "$(lock observability.tailscale.apt_key_fingerprint)" /usr/share/keyrings/tailscale-archive-keyring.gpg
echo "deb [signed-by=/usr/share/keyrings/tailscale-archive-keyring.gpg] https://pkgs.tailscale.com/stable/ubuntu ${codename} main" \
  >/etc/apt/sources.list.d/tailscale.list
apt-get update -q
apt-get -y -q install "tailscale=$(lock observability.tailscale.version)"
apt-mark hold tailscale
if sandbox; then
  # The runtime starts tailscaled itself in userspace mode with its state on the PVC (IA §11.7); logs go
  # to stdout (the cluster's log agent) and disk metrics come from the kubelet: no Vector, no node-exporter.
  rm -rf /var/lib/tailscale/tailscaled.state
  log "tailscale $(tailscale version | head -n1) (sandbox: userspace, started by the runtime)"
  exit 0
fi
systemctl enable tailscaled
# Never logged in in the image (IT-16); state is per machine.
systemctl stop tailscaled || true
rm -rf /var/lib/tailscale/tailscaled.state

tmp="$(mktemp -d)"
fetch "$(lock observability.vector.url)" "$(lock observability.vector.sha256)" "${tmp}/vector.deb"
apt-get -y -q install "${tmp}/vector.deb"
apt-mark hold vector
install_file vector/vector.yaml /etc/vector/vector.yaml 0644
systemctl enable vector

fetch "$(lock observability.node_exporter.url)" "$(lock observability.node_exporter.sha256)" "${tmp}/ne.tgz"
tar -xzf "${tmp}/ne.tgz" -C "${tmp}"
install -m 0755 "${tmp}"/node_exporter-*/node_exporter /usr/local/bin/node_exporter
rm -rf "${tmp}"
id -u node-exporter >/dev/null 2>&1 || useradd --system --no-create-home --shell /usr/sbin/nologin node-exporter
install_file systemd/prometheus-node-exporter.service /etc/systemd/system/prometheus-node-exporter.service 0644
install_file default/ever-node-exporter /etc/default/ever-node-exporter 0644
systemctl daemon-reload
systemctl enable prometheus-node-exporter
log "tailscale $(tailscale version | head -n1), vector $(vector --version | awk '{print $2}'), node_exporter $(node_exporter --version 2>&1 | head -n1 | awk '{print $3}')"
