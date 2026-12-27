#!/usr/bin/env bash
# 00-base: hostname placeholder, locale C.UTF-8, UTC, chrony, apt sources, dist-upgrade (PS §4.3),
# the PS A3 release-upgrade fallback, and the users and groups of PS §4.4 / instance-agent spec §11.3.
# shellcheck source=lib.sh
source "${STAGE_DIR:-/tmp/agent-base}/scripts/lib.sh"

log "image ${IMAGE_VERSION} (${AGENT_IMAGE_FORMAT}, profile ${EVER_IMAGE_PROFILE})"
want_ubuntu="$(lock ubuntu)"

if sandbox; then
  # A container: the pod sets the hostname, C.UTF-8 needs no locales package, and no systemd runs.
  echo 'LANG=C.UTF-8' >/etc/default/locale
  ln -sf /usr/share/zoneinfo/Etc/UTC /etc/localtime
else
  hostnamectl set-hostname ag-image || echo ag-image >/etc/hostname
  localectl set-locale LANG=C.UTF-8 2>/dev/null || update-locale LANG=C.UTF-8
  timedatectl set-timezone UTC 2>/dev/null || ln -sf /usr/share/zoneinfo/UTC /etc/localtime
fi

# apt: the provider's mirror on Hetzner (inside the provider network), Ubuntu's elsewhere.
if [[ "${AGENT_IMAGE_FORMAT}" == "hetzner" ]]; then
  if [[ -f /etc/apt/sources.list.d/ubuntu.sources ]]; then
    sed -i 's#http://archive.ubuntu.com/ubuntu#https://mirror.hetzner.com/ubuntu/packages#; s#http://security.ubuntu.com/ubuntu#https://mirror.hetzner.com/ubuntu/security#' \
      /etc/apt/sources.list.d/ubuntu.sources
  fi
fi

apt-get update -q
apt-get -y -q -o Dpkg::Options::=--force-confold dist-upgrade
if sandbox; then
  # A pod keeps the node's clock (gVisor); no time daemon in the guest (IA §11.7).
  apt-get -y -q install ca-certificates curl gnupg python3 lsb-release
else
  apt-get -y -q install chrony ca-certificates curl gnupg python3 lsb-release
  systemctl enable chrony
fi

if is_true "${BASE_UPGRADE:-false}"; then
  # PS A3 fallback: the provider has no 26.04 image yet.
  apt-get -y -q install ubuntu-release-upgrader-core
  sed -i 's/^Prompt=.*/Prompt=lts/' /etc/update-manager/release-upgrades
  do-release-upgrade -f DistUpgradeViewNonInteractive || do-release-upgrade -d -f DistUpgradeViewNonInteractive
fi

have_ubuntu="$(. /etc/os-release && echo "${VERSION_ID}")"
[[ "${have_ubuntu}" == "${want_ubuntu}" ]] || die "Ubuntu ${have_ubuntu}, the lock wants ${want_ubuntu}"

# ── users and groups (PS §4.4, IA §11.3) ──────────────────────────────────────────────────────────
groupadd --system agentsock 2>/dev/null || true
# Sees every process despite hidepid=2 (the supervisor binds a socket request to its run's process
# tree, spec 016 decision 28); nobody is a member, the supervisor's unit adds it.
groupadd --system ever-proc 2>/dev/null || true

ensure_user() { # name uid(or "") system(yes/no) shell home
  local name="$1" uid="$2" system="$3" shell="$4" home="$5" args=()
  id -u "${name}" >/dev/null 2>&1 && return 0
  [[ "${system}" == "yes" ]] && args+=(--system)
  if [[ -n "${uid}" ]] && ! getent passwd "${uid}" >/dev/null; then args+=(--uid "${uid}"); fi
  if [[ -n "${home}" ]]; then args+=(--create-home --home-dir "${home}"); else args+=(--no-create-home --home-dir /nonexistent); fi
  useradd "${args[@]}" --user-group --shell "${shell}" "${name}"
}

if sandbox; then
  # One uid for every process of the pod (IA §11.7): `ever-agent` (990), its home on the PVC.
  ensure_user ever-agent 990 yes /bin/bash ""
  usermod --home /srv/state/home-agent ever-agent
  usermod -aG agentsock ever-agent
  passwd -l root
  log "users: $(getent passwd ever-agent | cut -d: -f1,3) (sandbox profile: one uid)"
  exit 0
fi
ensure_user ever-agent 990 yes /usr/sbin/nologin ""
ensure_user ever-egress 991 yes /usr/sbin/nologin ""
ensure_user agent 1000 no /bin/bash /home/agent
ensure_user ever-ops 1001 no /bin/bash /home/ever-ops
ensure_user operator "" no /bin/bash /home/operator
ensure_user eval "" yes /usr/sbin/nologin ""
ensure_user ever-install "" yes /usr/sbin/nologin ""

for u in agent ever-agent ever-ops; do usermod -aG agentsock "${u}"; done
# Nobody has a password; root is locked (PS §4.6).
passwd -l root
for u in agent ever-ops operator; do passwd -l "${u}" >/dev/null; done
log "users: $(getent passwd ever-agent ever-egress agent ever-ops operator eval ever-install | cut -d: -f1,3 | tr '\n' ' ')"
