#!/usr/bin/env bash
# 20-docker-rootless: docker-ce at the pinned version, the system daemon disabled, no `docker` group,
# rootless Docker for user `agent` with lingering on, and the AppArmor profile rootlesskit needs because
# Ubuntu restricts unprivileged user namespaces (PS §4.3).
# shellcheck source=lib.sh
source "${STAGE_DIR:-/tmp/agent-base}/scripts/lib.sh"
skip_in_sandbox "rootless Docker (OpenClaw and OpenHands run on vm only)"

codename="$(lock ubuntu_codename)"
apt_key https://download.docker.com/linux/ubuntu/gpg "$(lock tools.docker.apt_key_fingerprint)" /etc/apt/keyrings/docker.gpg
echo "deb [arch=amd64 signed-by=/etc/apt/keyrings/docker.gpg] https://download.docker.com/linux/ubuntu ${codename} stable" \
  >/etc/apt/sources.list.d/docker.list
apt-get update -q
apt-get -y -q install \
  "docker-ce=$(lock tools.docker.docker_ce)" \
  "docker-ce-cli=$(lock tools.docker.docker_ce_cli)" \
  "docker-ce-rootless-extras=$(lock tools.docker.docker_ce_rootless_extras)" \
  "containerd.io=$(lock tools.docker.containerd_io)" \
  "docker-buildx-plugin=$(lock tools.docker.docker_buildx_plugin)" \
  "docker-compose-plugin=$(lock tools.docker.docker_compose_plugin)"
apt-mark hold docker-ce docker-ce-cli docker-ce-rootless-extras containerd.io docker-buildx-plugin docker-compose-plugin

# The system daemon never runs; nobody is in `docker` (it would be root-equivalent, IA §11.3).
systemctl disable --now docker.service docker.socket containerd.service 2>/dev/null || true
systemctl mask docker.service docker.socket
if getent group docker >/dev/null; then
  for member in $(getent group docker | cut -d: -f4 | tr ',' ' '); do gpasswd -d "${member}" docker; done
fi

install_file apparmor/usr.bin.rootlesskit /etc/apparmor.d/usr.bin.rootlesskit 0644
apparmor_parser -r /etc/apparmor.d/usr.bin.rootlesskit || true

# Rootless Docker for `agent` (its data lands under /home/agent, which is /srv/state/home-agent at runtime).
loginctl enable-linger agent
uid="$(id -u agent)"
for _ in $(seq 1 30); do [[ -d "/run/user/${uid}" ]] && break; sleep 1; done
sudo -iu agent env XDG_RUNTIME_DIR="/run/user/${uid}" dockerd-rootless-setuptool.sh install --skip-iptables
install -d -m 0755 /etc/profile.d
cat >/etc/profile.d/ever-docker-rootless.sh <<'EOF'
# Rootless Docker for the agent user (provisioning spec §4.3).
if [ "$(id -un)" = "agent" ]; then
  export DOCKER_HOST="unix:///run/user/$(id -u)/docker.sock"
fi
EOF
log "docker $(docker --version | awk '{print $3}' | tr -d ,) rootless for agent"
