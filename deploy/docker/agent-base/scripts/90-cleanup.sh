#!/usr/bin/env bash
# 90-cleanup: the last step that uses the build's SSH session. Purges openssh-server (IA §11.1),
# removes host keys and caches, empties machine-id, runs the image tests (IT-01…IT-18) and trims
# (PS §4.3, §4.5). A failing test fails the build.
# shellcheck source=lib.sh
source "${STAGE_DIR:-/tmp/agent-base}/scripts/lib.sh"
export PATH="/opt/ever/node/bin:/opt/ever/npm-global/bin:/opt/ever/bin:${PATH}"

# The Proxmox build logs in as the cloud image's default user: lock it now, ever-image-firstboot
# deletes it on the first boot of every machine. The sandbox image has one user only (IA §11.7).
if id -u ubuntu >/dev/null 2>&1; then
  if sandbox; then
    userdel -r ubuntu 2>/dev/null || userdel ubuntu
  else
    usermod -L -e 1 -s /usr/sbin/nologin ubuntu
    rm -f /home/ubuntu/.ssh/authorized_keys
  fi
fi
if sandbox; then
  # Nothing setuid or setgid in the pod's image (no privilege escalation path, IA §11.7).
  find / -xdev -type f -perm /6000 -exec chmod ug-s {} + 2>/dev/null || true
fi

apt-get -y -q purge openssh-server
# The third-party apt sources served their pinned installs (held); upgrades of those come by rebuild,
# and their hosts are not on the resolver allowlist.
rm -f /etc/apt/sources.list.d/docker.list /etc/apt/sources.list.d/tailscale.list
apt-get -y -q autoremove --purge
apt-get -y -q clean
rm -rf /var/lib/apt/lists/* /root/.npm /home/agent/.npm /tmp/npm-* /root/.cache
rm -f /etc/ssh/ssh_host_*
cloud-init clean --logs --machine-id 2>/dev/null || true
truncate -s 0 /etc/machine-id
rm -f /var/lib/dbus/machine-id

# The data volume's mount points, empty and immutable on the root disk: the last step that writes to
# them, so a later one that tries fails the build. The image tests below check them.
sandbox || bash "${STAGE_DIR}/scripts/seal-mount-points.sh"

# The image tests, then the tests travel with the image for acceptance.sh (first boot).
gossfile=goss.yaml
sandbox && gossfile=goss-sandbox.yaml
install -d -m 0755 /opt/ever/image-tests
install -m 0644 "${STAGE_DIR}/tests/${gossfile}" "/opt/ever/image-tests/${gossfile}"
install -m 0644 "${LOCK}" /opt/ever/image-tests/versions.lock.toml
install -m 0755 "${STAGE_DIR}/tests/goss-vars.py" /opt/ever/image-tests/goss-vars.py
install -m 0755 "${STAGE_DIR}/tests/harness-sandbox.sh" /opt/ever/image-tests/harness-sandbox.sh
install -m 0755 "${STAGE_DIR}/acceptance.sh" /opt/ever/image-tests/acceptance.sh
python3 /opt/ever/image-tests/goss-vars.py --stage image --image-version "${IMAGE_VERSION}" \
  --lock "${LOCK}" --runtime-state "$(cat /usr/share/ever-agent-base/runtime-state)" \
  >/opt/ever/image-tests/vars-image.json
goss --gossfile "/opt/ever/image-tests/${gossfile}" --vars /opt/ever/image-tests/vars-image.json \
  validate --format documentation --no-color | tee "${BUILD_LOG_DIR}/goss-image.txt"

find /var/log -type f -name '*.log' -exec truncate -s 0 {} +
journalctl --rotate >/dev/null 2>&1 && journalctl --vacuum-time=1s >/dev/null 2>&1 || true
rm -rf "${STAGE_DIR}"
fstrim -av >/dev/null 2>&1 || true
log "image ${IMAGE_VERSION} clean; tests passed"
