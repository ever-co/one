#!/usr/bin/env bash
# 60-ever-binaries: the runtime binary (verified: sha256 + cosign), ever-works-node, the systemd units of
# instance-agent spec §2.4 plus ever-nft / ever-srv-layout / ever-srv-binds, the polkit rule, the sudoers
# files, the base allowlist, the trust anchors and the image version (PS §4.3, §4.4).
# shellcheck source=lib.sh
source "${STAGE_DIR:-/tmp/agent-base}/scripts/lib.sh"
export PATH="/opt/ever/node/bin:/opt/ever/npm-global/bin:/opt/ever/bin:${PATH}"

install -d -m 0755 /usr/share/ever-agent-base

# ── the runtime binary ────────────────────────────────────────────────────────────────────────────
ia_version="$(lock ever.instance_agent.version)"
if [[ -n "${EVER_RUNTIME_LOCAL:-}" ]]; then
  # A development build (spec 020 decision 1): the binary built from this checkout, unsigned, so the
  # image is labelled runtime=local and never selected (like a pending one, spec 015 decision 4).
  [[ -x "${EVER_RUNTIME_LOCAL}" ]] || die "EVER_RUNTIME_LOCAL ${EVER_RUNTIME_LOCAL} is not an executable"
  dir="/opt/ever-instance-agent/releases/local"
  install -d -m 0755 "${dir}"
  install -m 0755 "${EVER_RUNTIME_LOCAL}" "${dir}/ever-instance-agent"
  ln -sfn "${dir}" /opt/ever-instance-agent/current
  ln -sf /opt/ever-instance-agent/current/ever-instance-agent /usr/local/bin/ever-instance-agent
  echo local >/usr/share/ever-agent-base/runtime-state
  log "runtime binary: local build $(sha256sum "${dir}/ever-instance-agent" | cut -c1-16)…, never selectable"
elif [[ "${ia_version}" == pending-* ]]; then
  is_true "${ALLOW_PENDING_RUNTIME:-false}" \
    || die "ever-instance-agent is ${ia_version}: build with allow_pending_runtime=true (never selectable) or pin a released runtime"
  echo pending >/usr/share/ever-agent-base/runtime-state
  log "runtime binary pending; this image is labelled runtime=pending and never selected"
else
  url="$(lock ever.instance_agent.url)"
  dir="/opt/ever-instance-agent/releases/${ia_version}"
  install -d -m 0755 -o ever-agent -g ever-agent "${dir}"
  fetch "${url}" "$(lock ever.instance_agent.sha256)" "${dir}/ever-instance-agent"
  bundle="$(mktemp)"
  curl --proto '=https' -fsSL -o "${bundle}" "${url}.sigstore.json"
  cosign verify-blob --bundle "${bundle}" \
    --certificate-identity-regexp "$(lock ever.instance_agent.cosign_identity)" \
    --certificate-oidc-issuer "$(lock ever.instance_agent.cosign_issuer)" \
    "${dir}/ever-instance-agent"
  echo "cosign verify-blob passed for ever-instance-agent ${ia_version}" >"${BUILD_LOG_DIR}/cosign-verify.ok"
  rm -f "${bundle}"
  chmod 0755 "${dir}/ever-instance-agent"
  # VM: the supervisor self-updates in place. Sandbox: the root filesystem is read-only and root-owned;
  # self-updates go to /srv/agent/bin (IA §11.7).
  sandbox || chown -R ever-agent:ever-agent /opt/ever-instance-agent
  ln -sfn "${dir}" /opt/ever-instance-agent/current
  ln -sf /opt/ever-instance-agent/current/ever-instance-agent /usr/local/bin/ever-instance-agent
  echo present >/usr/share/ever-agent-base/runtime-state
fi
install -d -m 0755 -o root -g root /opt/ever-instance-agent/git-hooks /opt/ever-mcp
sandbox || chown ever-agent:ever-agent /opt/ever-mcp

if sandbox; then
  # The sandbox profile ends here (IA §11.7): no Fleet node unit, no systemd units, polkit or sudoers,
  # no root-only enrollment directory (the enrollment token and the trust anchors arrive as Secrets
  # mounted by the provisioner), no /home/agent skeleton (the home is on the PVC).
  install -d -m 0755 /etc/ever-instance-agent /etc/ever-instance-agent/trust
  install_file egress/egress-base.txt /etc/ever-instance-agent/egress-base.txt 0644
  echo "${IMAGE_VERSION}" >/etc/ever-instance-agent/image-version
  chmod 0644 /etc/ever-instance-agent/image-version
  log "sandbox profile: runtime $(cat /usr/share/ever-agent-base/runtime-state); trust anchors come from the pod's Secret"
  exit 0
fi

# ── ever-works-node (the Fleet node, IA §12) ──────────────────────────────────────────────────────
npm_verified_install ever.ever_works_node

# ── units, policy, sudoers ────────────────────────────────────────────────────────────────────────
for unit in ever-instance-agent.service ever-instance-agent-rollback.service ever-agent-enroll.service \
  ever-agent-enroll.path \
  ever-srv-unlock.service srv.mount ever-srv-layout.service ever-srv-binds.service ever-harness@.service \
  ever-egress.service ever-nft.service ever-egress-seed.service ever-egress-seed.timer \
  ever-works-node.service ever-image-firstboot.service; do
  install_file "systemd/${unit}" "/etc/systemd/system/${unit}" 0644
done
install_file sbin/ever-egress-seed /usr/local/sbin/ever-egress-seed 0755
install_file sbin/ever-srv-layout /usr/local/sbin/ever-srv-layout 0755
install_file sbin/ever-srv-binds /usr/local/sbin/ever-srv-binds 0755
install_file sbin/ever-image-firstboot /usr/local/sbin/ever-image-firstboot 0755
install_file polkit/50-ever-agent.rules /etc/polkit-1/rules.d/50-ever-agent.rules 0644
install_file sudoers/operator /etc/sudoers.d/operator 0440
install_file sudoers/ever-ops /etc/sudoers.d/ever-ops 0440
install_file sudoers/ever-agent /etc/sudoers.d/ever-agent 0440
visudo -cf /etc/sudoers.d/operator && visudo -cf /etc/sudoers.d/ever-ops && visudo -cf /etc/sudoers.d/ever-agent

# rootless Docker (the user manager of `agent`) starts only once /home/agent is the volume's bind mount.
agent_uid="$(id -u agent)"
install -d -m 0755 "/etc/systemd/system/user@${agent_uid}.service.d"
install_file systemd/user-agent-binds.conf "/etc/systemd/system/user@${agent_uid}.service.d/ever-srv-binds.conf" 0644

systemctl daemon-reload
systemctl enable ever-nft.service ever-agent-enroll.service ever-agent-enroll.path ever-srv-unlock.service srv.mount \
  ever-srv-layout.service ever-srv-binds.service ever-instance-agent.service ever-egress.service \
  ever-egress-seed.timer ever-works-node.service ever-image-firstboot.service

# ── /etc/ever-instance-agent: trust/, egress-base.txt, runtimes.json, image-version (IT-14) ────────
install -d -m 0755 /etc/ever-instance-agent /etc/ever-instance-agent/trust
# The enrollment file's own directory: root only, so a delivery that leaves the file 0644 (the Proxmox
# guest agent) still exposes nothing (spec 016 decision 5).
install -d -m 0700 -o root -g root /etc/ever-instance-agent/enroll
install_file egress/egress-base.txt /etc/ever-instance-agent/egress-base.txt 0644
anchors=(instance-ca.pem enrollment-response.pub egress-policy.pub release-signing.pub)
for a in "${anchors[@]}"; do
  if [[ -f "${STAGE_DIR}/trust/${a}" ]]; then
    install -m 0644 "${STAGE_DIR}/trust/${a}" "/etc/ever-instance-agent/trust/${a}"
  elif is_true "${ALLOW_PENDING_RUNTIME:-false}"; then
    log "trust anchor ${a} missing (pending image)"
  else
    die "trust anchor ${a} missing: pass -var trust_dir=<dir> (spec 015 decision 6)"
  fi
done
echo "${IMAGE_VERSION}" >/etc/ever-instance-agent/image-version
chmod 0644 /etc/ever-instance-agent/image-version

# The skeleton of /home/agent (rootless Docker's user unit, profile): seeded onto the LUKS volume by
# ever-srv-layout on a machine's first boot, because /home/agent is bind-mounted from /srv there.
install -d -m 0755 /usr/share/ever-agent-base/home-agent-skel
cp -a /home/agent/. /usr/share/ever-agent-base/home-agent-skel/
log "units installed; runtime $(cat /usr/share/ever-agent-base/runtime-state)"
