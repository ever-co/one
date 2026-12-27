//! Every command the SSH bootstrap runs on a host (spec 025 / H04 decision 4, plan §3). Each is a
//! `&'static str` compiled into the binary; `SshSession::exec` accepts nothing else, so no input
//! can become part of a command. Scripts that need a value read it from their standard input.
//!
//! As root a command runs as written; as another user it runs under `sudo -n` (the `SUDO_*`
//! variants), and the validation report prints the sudoers drop-in that allows exactly these.

/// Runs a script given on standard input (no values: the script is the input).
pub(crate) const SH: &str = "sh -s";
/// [`SH`] as root through `sudo` without a password.
pub(crate) const SUDO_SH: &str = "sudo -n sh -s";

/// Installs the container engine unless a supported one answers (decision 2, Q-H04-5): Docker
/// Engine from the upstream package repository, its signing key checked by fingerprint. An engine
/// the user installed is used as it is: never downgraded, never reconfigured.
pub(crate) const INSTALL_ENGINE: &str = r#"set -eu
if command -v docker >/dev/null 2>&1 && docker version --format '{{.Server.Version}}' >/dev/null 2>&1; then
  echo "engine: present $(docker version --format '{{.Server.Version}}')"; exit 0
fi
. /etc/os-release
KEY_FPR=9DC858229FC7DD38854AE2D88D81803C0EBFCD88
case "${ID}" in
  debian|ubuntu|raspbian)
    base=debian; [ "${ID}" = ubuntu ] && base=ubuntu
    export DEBIAN_FRONTEND=noninteractive
    apt-get update -q
    apt-get install -y -q ca-certificates curl gnupg
    install -m 0755 -d /etc/apt/keyrings
    curl -fsSL "https://download.docker.com/linux/${base}/gpg" -o /tmp/ever-docker.asc
    gpg --show-keys --with-colons /tmp/ever-docker.asc | grep -q "fpr:::::::::${KEY_FPR}:" \
      || { echo "engine: the repository key's fingerprint does not match" >&2; exit 3; }
    gpg --dearmor --yes -o /etc/apt/keyrings/docker.gpg /tmp/ever-docker.asc
    echo "deb [arch=$(dpkg --print-architecture) signed-by=/etc/apt/keyrings/docker.gpg] https://download.docker.com/linux/${base} ${VERSION_CODENAME} stable" \
      > /etc/apt/sources.list.d/docker.list
    apt-get update -q
    apt-get install -y -q docker-ce docker-ce-cli containerd.io
    ;;
  rhel|almalinux|rocky|centos)
    dnf -y -q install dnf-plugins-core
    dnf config-manager --add-repo https://download.docker.com/linux/rhel/docker-ce.repo
    dnf -y -q install docker-ce docker-ce-cli containerd.io
    ;;
  fedora)
    dnf -y -q install dnf-plugins-core
    dnf config-manager addrepo --from-repofile=https://download.docker.com/linux/fedora/docker-ce.repo \
      || dnf config-manager --add-repo https://download.docker.com/linux/fedora/docker-ce.repo
    dnf -y -q install docker-ce docker-ce-cli containerd.io
    ;;
  amzn) dnf -y -q install docker ;;
  opensuse-leap|sles) zypper --non-interactive install docker ;;
  *) echo "engine: ${ID} is not supported" >&2; exit 4 ;;
esac
systemctl enable --now docker
echo "engine: installed $(docker version --format '{{.Server.Version}}')"
"#;

/// Stores the agent's settings: standard input is the env file (the URL, the single-use
/// enrolment token, the image). Readable by root only; never in an argument list.
pub(crate) const WRITE_AGENT_ENV: &str = "sh -c 'umask 077; mkdir -p /etc/ever-one && cat > /etc/ever-one/agent.env.tmp && mv /etc/ever-one/agent.env.tmp /etc/ever-one/agent.env'";
/// [`WRITE_AGENT_ENV`] under `sudo`.
pub(crate) const SUDO_WRITE_AGENT_ENV: &str = "sudo -n sh -c 'umask 077; mkdir -p /etc/ever-one && cat > /etc/ever-one/agent.env.tmp && mv /etc/ever-one/agent.env.tmp /etc/ever-one/agent.env'";

/// Starts the agent's container from the stored settings (decision 1's container packaging),
/// replacing an earlier one of the same name. The image is the env file's `ONE_AGENT_IMAGE`.
/// What it created is listed in `/etc/ever-one/artefacts` for the uninstall.
pub(crate) const INSTALL_AGENT: &str = r#"set -eu
image=$(sed -n 's/^ONE_AGENT_IMAGE=//p' /etc/ever-one/agent.env)
[ -n "${image}" ] || { echo "agent: no image in the settings" >&2; exit 5; }
docker pull -q "${image}"
docker rm -f ever-one-agent >/dev/null 2>&1 || true
docker run -d --restart unless-stopped --name ever-one-agent --user 0 \
  --env-file /etc/ever-one/agent.env \
  -v /var/run/docker.sock:/var/run/docker.sock -v /:/host:ro -e ONE_AGENT_HOST_ROOT=/host \
  -v ever-one-agent:/var/lib/ever-one -e ONE_AGENT_STATE=/var/lib/ever-one \
  "${image}" connect
printf '%s
' 'container ever-one-agent' 'volume ever-one-agent' 'dir /etc/ever-one' > /etc/ever-one/artefacts
echo "agent: started"
"#;

/// Drops the spent enrolment token from the settings once the agent has enrolled (the agent
/// keeps its own token in its state directory; the rest of the file is what the host service
/// starts from).
pub(crate) const FORGET_AGENT_ENV: &str = "sh -c 'f=/etc/ever-one/agent.env; [ -f \"$f\" ] || exit 0; grep -v ^ONE_AGENT_ENROLL= \"$f\" > \"$f.tmp\" || true; mv \"$f.tmp\" \"$f\"'";
/// [`FORGET_AGENT_ENV`] under `sudo`.
pub(crate) const SUDO_FORGET_AGENT_ENV: &str = "sudo -n sh -c 'f=/etc/ever-one/agent.env; [ -f \"$f\" ] || exit 0; grep -v ^ONE_AGENT_ENROLL= \"$f\" > \"$f.tmp\" || true; mv \"$f.tmp\" \"$f\"'";

/// Installs the agent as a host service from the static binary (amendment R: the default on a
/// person's own server; it sees the process table, the service manager and the host's files).
/// The binary's address and SHA-256 come from the stored settings; a mismatch installs nothing.
///
/// It also makes the edge's group `ever-edge` and the app gateway's user `ever-app-gateway`, whose
/// primary group it is (spec 088 decision 8): the group reaches the gateway's sockets, so it must
/// hold that user alone. A group of that name with other members is reported, and the agent starts
/// no gateway until it is the edge's alone. Both are listed as installed only when this made them.
pub(crate) const INSTALL_AGENT_BINARY: &str = r#"set -eu
url=$(sed -n 's/^ONE_AGENT_BINARY_URL=//p' /etc/ever-one/agent.env)
sum=$(sed -n 's/^ONE_AGENT_BINARY_SHA256=//p' /etc/ever-one/agent.env)
[ -n "${url}" ] && [ -n "${sum}" ] || { echo "agent: no binary in the settings" >&2; exit 5; }
case "$(uname -m)" in x86_64|amd64) ;; *) echo "agent: the published binary is for x86_64" >&2; exit 6 ;; esac
curl -fsSL --retry 3 -o /usr/local/bin/ever-node.new "${url}"
echo "${sum}  /usr/local/bin/ever-node.new" | sha256sum -c - >/dev/null   || { rm -f /usr/local/bin/ever-node.new; echo "agent: the binary's checksum does not match" >&2; exit 7; }
chmod 0755 /usr/local/bin/ever-node.new
mv /usr/local/bin/ever-node.new /usr/local/bin/ever-node
install -d -m 0700 /var/lib/ever-one
had() { grep -qx "$1" /etc/ever-one/artefacts 2>/dev/null; }
grp=""; had 'group ever-edge' && grp=1
getent group ever-edge >/dev/null || { groupadd --system ever-edge; grp=1; }
usr=""; had 'user ever-app-gateway' && usr=1
getent passwd ever-app-gateway >/dev/null || { useradd --system --gid ever-edge --no-create-home --home-dir /nonexistent --shell /usr/sbin/nologin ever-app-gateway; usr=1; }
gid=$(getent group ever-edge | cut -d: -f3)
others=$( { getent group ever-edge | cut -d: -f4 | tr ',' '\n'; getent passwd | awk -F: -v g="$gid" '$4 == g { print $1 }'; } | grep -vx 'ever-app-gateway' | grep -v '^$' | sort -u | tr '\n' ' ' || true)
[ -z "${others}" ] || echo "agent: the group ever-edge also holds ${others}(the app gateway starts only when it holds ever-app-gateway alone)" >&2
cat > /etc/systemd/system/ever-one-agent.service <<'UNIT'
[Unit]
Description=Ever One node agent
After=network-online.target
Wants=network-online.target
[Service]
EnvironmentFile=/etc/ever-one/agent.env
Environment=ONE_AGENT_STATE=/var/lib/ever-one
ExecStart=/usr/local/bin/ever-node connect
Restart=always
RestartSec=5
KillSignal=SIGINT
[Install]
WantedBy=multi-user.target
UNIT
printf '%s
' 'unit ever-one-agent.service' 'file /usr/local/bin/ever-node'   'file /etc/systemd/system/ever-one-agent.service' 'dir /var/lib/ever-one' 'dir /etc/ever-one'   > /etc/ever-one/artefacts
[ -z "${usr}" ] || echo 'user ever-app-gateway' >> /etc/ever-one/artefacts
[ -z "${grp}" ] || echo 'group ever-edge' >> /etc/ever-one/artefacts
systemctl daemon-reload
systemctl enable --now ever-one-agent.service
echo "agent: started (host service)"
"#;

/// Adds a public key to the login user's `authorized_keys` (standard input: the key's line),
/// once.
pub(crate) const ADD_KEY: &str = "sh -c 'k=$(head -n 1); case \"$k\" in ssh-*|ecdsa-*) ;; *) exit 2;; esac; umask 077; mkdir -p ~/.ssh; touch ~/.ssh/authorized_keys; grep -qxF -- \"$k\" ~/.ssh/authorized_keys || printf \"%s\\n\" \"$k\" >> ~/.ssh/authorized_keys'";

/// Removes a public key from the login user's `authorized_keys` (standard input: the key's
/// line). Other keys are kept as they are.
pub(crate) const REMOVE_KEY: &str = "sh -c 'k=$(head -n 1); [ -n \"$k\" ] || exit 2; f=~/.ssh/authorized_keys; [ -f \"$f\" ] || exit 0; grep -vxF -- \"$k\" \"$f\" > \"$f.ever\" || true; cat \"$f.ever\" > \"$f\"; rm -f \"$f.ever\"'";

/// Host baseline (decision 7), each item opt-out per server. Unattended security updates.
pub(crate) const BASELINE_UPDATES: &str = r#"set -eu
. /etc/os-release
case "${ID}" in
  debian|ubuntu|raspbian)
    export DEBIAN_FRONTEND=noninteractive
    apt-get install -y -q unattended-upgrades
    printf 'APT::Periodic::Update-Package-Lists "1";\nAPT::Periodic::Unattended-Upgrade "1";\n' > /etc/apt/apt.conf.d/20auto-upgrades
    ;;
  rhel|almalinux|rocky|centos|fedora|amzn)
    dnf -y -q install dnf-automatic
    sed -i 's/^upgrade_type.*/upgrade_type = security/; s/^apply_updates.*/apply_updates = yes/' /etc/dnf/automatic.conf
    systemctl enable --now dnf-automatic.timer
    ;;
  opensuse-leap|sles) zypper --non-interactive install -y yast2-online-update-configuration || true ;;
esac
echo "updates: on"
"#;

/// The metadata cut-off: containers never reach the cloud's metadata address (it was applied by
/// cloud-init only; now on every node).
pub(crate) const BASELINE_METADATA: &str = r#"set -eu
cat > /etc/systemd/system/ever-one-metadata.service <<'UNIT'
[Unit]
Description=Cut containers off from cloud metadata
Before=docker.service
[Service]
Type=oneshot
ExecStart=/bin/sh -c '/usr/sbin/iptables -N DOCKER-USER 2>/dev/null; /usr/sbin/iptables -C DOCKER-USER -d 169.254.169.254 -j DROP 2>/dev/null || /usr/sbin/iptables -I DOCKER-USER -d 169.254.169.254 -j DROP'
RemainAfterExit=yes
[Install]
WantedBy=multi-user.target
UNIT
systemctl daemon-reload
systemctl enable --now ever-one-metadata.service
echo "metadata: cut off"
"#;

/// Time sync.
pub(crate) const BASELINE_TIME: &str = r#"set -eu
if command -v timedatectl >/dev/null 2>&1; then timedatectl set-ntp true || true; fi
if systemctl list-unit-files chronyd.service >/dev/null 2>&1; then systemctl enable --now chronyd || true; fi
echo "time: synchronised"
"#;

/// A firewall baseline that keeps SSH (the port on standard input), 80 and 443 open (H30 owns the
/// full policy). Applied only when the host has `ufw` or `firewalld`; nothing is installed.
pub(crate) const BASELINE_FIREWALL: &str = "sh -c 'read -r port; case \"$port\" in \"\"|*[!0-9]*) exit 2;; esac; if command -v ufw >/dev/null 2>&1; then ufw allow \"$port\"/tcp && ufw allow 80/tcp && ufw allow 443/tcp && ufw --force enable; elif command -v firewall-cmd >/dev/null 2>&1; then firewall-cmd --permanent --add-port=\"$port\"/tcp && firewall-cmd --permanent --add-service=http && firewall-cmd --permanent --add-service=https && firewall-cmd --reload; else echo \"firewall: none on this host\"; fi'";
/// [`BASELINE_FIREWALL`] under `sudo`.
pub(crate) const SUDO_BASELINE_FIREWALL: &str = "sudo -n sh -c 'read -r port; case \"$port\" in \"\"|*[!0-9]*) exit 2;; esac; if command -v ufw >/dev/null 2>&1; then ufw allow \"$port\"/tcp && ufw allow 80/tcp && ufw allow 443/tcp && ufw --force enable; elif command -v firewall-cmd >/dev/null 2>&1; then firewall-cmd --permanent --add-port=\"$port\"/tcp && firewall-cmd --permanent --add-service=http && firewall-cmd --permanent --add-service=https && firewall-cmd --reload; else echo \"firewall: none on this host\"; fi'";

/// Every command, for the tests.
#[cfg(test)]
pub(crate) const ALL: &[&str] = &[
    SH,
    SUDO_SH,
    WRITE_AGENT_ENV,
    SUDO_WRITE_AGENT_ENV,
    FORGET_AGENT_ENV,
    SUDO_FORGET_AGENT_ENV,
    ADD_KEY,
    REMOVE_KEY,
    BASELINE_FIREWALL,
    SUDO_BASELINE_FIREWALL,
];

/// The sudoers drop-in the report prints for a user that is not root (decision 6): exactly the
/// commands bootstrap runs under `sudo`, never `ALL`.
#[must_use]
pub(crate) fn sudoers(user: &str) -> String {
    format!(
        "# /etc/sudoers.d/ever-one — the commands Ever One's bootstrap runs as root.\n\
         # They are a shell reading a fixed script, so they are as powerful as root: remove\n\
         # this file once the agent has linked (everything after that goes over the link).\n\
         {user} ALL=(root) NOPASSWD: /bin/sh -s, /usr/bin/sh -s, /bin/sh -c *, /usr/bin/sh -c *\n"
    )
}
