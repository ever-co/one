#!/usr/bin/env bash
# In the machine, as root, once: what our machine image sets up for a harness, then the tests as
# `agent`. The tests run the harness for real, so its commands go through its own sandbox here as they do
# on an agent machine: under Ubuntu's rule for user namespaces, with the image's package and settings.
set -euo pipefail

out=/out
code=1
finish() {
  echo "${code}" >"${out}/exit-code"
  tar -cf /dev/disk/by-id/virtio-results -C "${out}" .
  sync
  poweroff -f
}
mkdir -p "${out}" /target
trap finish EXIT
# progress goes out on the results disk too, so a run whose console is cut off still says how far it got.
echo "inside.sh started $(date -u +%FT%TZ)" >"${out}/progress"
# A line that fails ends the script, and the run with it: never with the 0 set once the machine was ready.
trap 'code=1; echo "inside.sh: line ${LINENO} failed" >>"${out}/progress"; echo "inside.sh: line ${LINENO} failed"' ERR
exec >/dev/ttyS0 2>&1
echo "inside.sh has the console $(date -u +%FT%TZ)" | tee -a "${out}/progress"
mount -o ro /dev/disk/by-id/virtio-tests /target
mount -o ro /dev/sr0 /mnt
# cloud-init may run this script in a mount namespace of its own. A unit that systemd starts (the
# harness's, below) then does not see what is mounted here, and the links to the tools lead nowhere.
if [ "$(readlink /proc/1/ns/mnt)" != "$(readlink /proc/self/ns/mnt)" ]; then
  echo "this script runs in a mount namespace of its own: the tools are mounted for systemd's units too"
  nsenter --target 1 --mount -- mount -o ro /dev/disk/by-id/virtio-tools /tools ||
    echo "the tools could not be mounted for systemd's units"
fi
# shellcheck disable=SC1091 # written by boot.sh
. /mnt/seed.env

files=/tools/agent-base/files
# 00-base.sh, 10-packages.sh, 80-hardening.sh: the users, the sandbox's package, sysctls and /proc.
groupadd --system agentsock
groupadd --system ever-proc
useradd --create-home --shell /bin/bash --groups agentsock agent
dpkg -i /tools/packages/bubblewrap_*.deb
install -m 0644 "${files}/sysctl/90-ever-hardening.conf" /etc/sysctl.d/
sysctl --quiet --load /etc/sysctl.d/90-ever-hardening.conf
mount -o "remount,hidepid=2,gid=$(getent group ever-proc | cut -d: -f3)" /proc
install -m 0644 "${files}/systemd/ever-harness@.service" /etc/systemd/system/
ln -s /tools/bin/node /usr/local/bin/
ln -s /tools/lib/libatomic.so.1 /usr/lib/x86_64-linux-gnu/ 2>/dev/null || true
# The harnesses as npm links them, to the program each package names. A copy of npm's link (Docker's
# COPY follows it) would lose the paths beside it: its own modules, a vendored program.
for harness in @anthropic-ai/claude-code:claude @openai/codex:codex; do
  package="/tools/lib/node_modules/${harness%%:*}"
  # shellcheck disable=SC2016 # read by node
  bin="$(/tools/bin/node -e 'const b = require(process.argv[1]).bin;
    console.log(typeof b === "string" ? b : b[process.argv[2]])' "${package}/package.json" "${harness##*:}")"
  ln -s "${package}/${bin}" "/usr/local/bin/${harness##*:}"
done
echo "the harnesses' programs:"
ls -l /usr/local/bin/ /tools/bin/ | sed 's/^/  /'
for harness in claude codex; do
  echo "  ${harness}: $(head -c 2 "$(readlink -f "/usr/local/bin/${harness}")" | od -An -c | tr -s ' ')," \
    "first line $(head -n 1 "$(readlink -f "/usr/local/bin/${harness}")" | cut -c1-60 | tr -cd '[:print:]')"
done
echo "  node $(/tools/bin/node --version 2>&1 | tail -n 1), env $(env --version 2>&1 | head -n 1)"
git config --system user.email e2e@ever-zero.invalid
git config --system user.name "Ever e2e"
install -d -o agent -g agent "${out}/agent"

echo "machine: $(. /etc/os-release && echo "${PRETTY_NAME}"), kernel $(uname -r)"
echo "user namespaces need a rule: $(cat /proc/sys/kernel/apparmor_restrict_unprivileged_userns)"
echo "ready after $(cut -d' ' -f1 /proc/uptime) s" | tee -a "${out}/progress"
# The harnesses as the tests and a unit find them.
for harness in claude codex; do
  echo "${harness} for the tests: $(runuser -u agent -- env PATH=/usr/local/bin:/usr/bin:/bin \
    "${harness}" --version 2>&1 | tail -n 1)"
  echo "${harness} in a unit: $(systemd-run --wait --pipe --quiet --collect -p User=agent \
    --setenv=PATH=/usr/local/bin:/usr/bin:/bin /usr/bin/env "${harness}" --version 2>&1 | tail -n 1)"
done

code=0
# Every AppArmor line goes to the log, none dropped by the kernel's rate limit.
sysctl -q kernel.printk_ratelimit=0
# The profiles: the runtime's and the harness side's. Neither attaches to a path: the units name them
# (AppArmorProfile=). Here the harnesses live on the tools disk, which a machine does not have: the
# harness profile's local file adds that path, as a machine's own local rules would.
install -m 0644 "${files}/apparmor/ever-instance-agent" "${files}/apparmor/ever-harness" /etc/apparmor.d/
install -d /etc/apparmor.d/local
echo '/tools/** rmix,' >/etc/apparmor.d/local/ever-harness
# The runtime's profile names the harnesses it asks for their version below /opt/ever; here they are on the
# tools disk: the same rules, moved there.
sed -nE 's#^([[:space:]]*)/opt/ever/npm-global/lib/node_modules/#\1/tools/lib/node_modules/#p
  s#^([[:space:]]*)/opt/ever/node/bin/node #\1/tools/bin/node #p' "${files}/apparmor/ever-instance-agent" \
  >/etc/apparmor.d/local/ever-instance-agent
apparmor_parser -r /etc/apparmor.d/ever-instance-agent || { echo "the runtime's profile does not load"; code=1; }
apparmor_parser -r /etc/apparmor.d/ever-harness || { echo "the harness's profile does not load"; code=1; }
# So every unit of the image that starts the runtime's binary must name one, or the binary runs unconfined.
echo "the image's units that start the runtime's binary, and the profile each names:"
for unit in "${files}"/systemd/*.service; do
  grep -qE '^ExecStart=[^ ]*/ever-instance-agent( |$)' "${unit}" || continue
  case "${unit##*/}" in
    ever-harness@.service) want=ever-harness ;;
    *) want=ever-instance-agent ;;
  esac
  named="$(sed -n 's/^AppArmorProfile=//p' "${unit}")"
  echo "  ${unit##*/}: ${named:-none}"
  [ "${named}" = "${want}" ] || { echo "    should be ${want}"; code=1; }
done
# srv.mount is nofail, so a boot goes on without /srv. Every unit that uses /srv (a path below it, or the
# bind mounts from it) must wait for it, or it writes to the bare /srv of the root disk, not encrypted. Not
# the unlock, which opens it.
echo "the image's units that use /srv, and whether each waits for its mount (RequiresMountsFor=/srv):"
for unit in "${files}"/systemd/*; do
  case "${unit##*/}" in srv.mount | ever-srv-unlock.service) continue ;; esac
  body="$(grep -vE '^[[:space:]]*#' "${unit}" || true)"
  grep -qE '/srv|^Requires=.*(srv\.mount|ever-srv-binds\.service)' <<<"${body}" || continue
  if grep -qx 'RequiresMountsFor=/srv' "${unit}"; then
    echo "  ${unit##*/}: yes"
  else
    echo "  ${unit##*/}: no"
    code=1
  fi
done
grep -qx 'Requires=ever-srv-binds.service' "${files}/systemd/ever-harness@.service" ||
  { echo "  ever-harness@.service does not wait for /home/agent's bind mount"; code=1; }
# A program reads its own label with a shell builtin: a child it started could be under another one.
# shellcheck disable=SC2016 # expanded by the program that reads its label
own_label='read -r p </proc/self/attr/current || true; echo "${p}"'
# The profiles that confine a label, by name: its mode is left out, and so is `unconfined`. A unit with
# NoNewPrivileges runs under its profile stacked on `unconfined` (ever-harness//&unconfined),
# which mediates nothing more.
confining() {
  sed -E 's/ \([a-z]+\)$//; s#//&#\n#g' <<<"$1" | { grep -vx unconfined || true; } | paste -sd' ' -
}
# To compare with: the machine image's own test with every setting of the unit but its profile.
for network in true false; do
  echo "the harness's sandbox in its unit without any profile, network ${network}:"
  if HARNESS_NO_PROFILE=1 bash /tools/agent-base/harness-sandbox.sh codex sandbox \
    -c 'sandbox_mode="workspace-write"' -c "sandbox_workspace_write.network_access=${network}" -- true; then
    echo "  the sandbox started"
  else
    echo "  refused"
    code=1
  fi
done
# On an agent machine the unit starts /usr/local/bin/ever-instance-agent, which leads to a release below
# /opt/ever-instance-agent, the runtime's own binary. The unit's profile alone must hold it, under
# NoNewPrivileges. The same chain here: a program at a release's path, started by the unit's settings,
# profile included, starts the harness's sandbox.
release=/opt/ever-instance-agent/releases/e2e
install -d "${release}"
install -m 0755 /bin/bash "${release}/ever-instance-agent"
echo "a program the unit starts directly, under the profile:"
: | bash /tools/agent-base/harness-sandbox.sh /usr/bin/cat /proc/self/attr/current 2>&1 | sed 's/^/  /' || code=1
label=/home/agent/.harness-label
for network in true false; do
  echo "the harness as its unit starts it, at the runtime's path, network ${network}:"
  rm -f "${label}"
  # Pipes, not this script's console, as the unit's stdio: the unit has a /dev of its own, so the console
  # is a path outside it, and under a profile node cannot even look at such a descriptor and stops at
  # once. On a machine the harness's stdio is the journal's socket.
  # shellcheck disable=SC2016 # expanded by the program at the release's path
  if : | bash /tools/agent-base/harness-sandbox.sh "${release}/ever-instance-agent" \
    -c 'read -r p </proc/self/attr/current || true; echo "  under the profile: ${p}"; echo "${p}" >"$0"
        exec "$@"' "${label}" \
    codex sandbox -c 'sandbox_mode="workspace-write"' \
    -c "sandbox_workspace_write.network_access=${network}" -- true 2>&1 | cat; then
    echo "  the sandbox started"
  else
    echo "  refused"
    code=1
  fi
  # Under ever-harness alone: the runtime's profile, the binary's own, must not be stacked on it.
  if [ "$(confining "$(cat "${label}" 2>/dev/null)")" != ever-harness ]; then
    echo "  not under the harness's profile alone"
    code=1
  fi
done
# The harness side may run the runtime's binary (ever-harness allows /opt/ever-instance-agent), so
# the runtime's credentials must stay unreadable for uid agent there. They are laid out as a machine
# keeps them (identity.rs write_private, enroll.rs hand_over, ever-srv-layout, ever-srv-binds,
# 60-ever-binaries.sh), with stand-in contents, and read as agent under the unit and its profile.
made=()
for d in /run/ever-instance-agent /etc/ever-instance-agent /srv/state /var/lib/ever-instance-agent; do
  [ -e "${d}" ] || made+=("${d}")
done
id ever-agent >/dev/null 2>&1 || useradd --system --no-create-home --shell /usr/sbin/nologin ever-agent
install -d -m 0751 -o ever-agent -g ever-agent /run/ever-instance-agent
install -d -m 0755 -o ever-agent -g ever-agent /run/ever-instance-agent/tls
install -d -m 0755 /etc/ever-instance-agent
install -d -m 0700 /etc/ever-instance-agent/enroll
install -d -m 0700 -o ever-agent -g ever-agent /srv/state/ia /var/lib/ever-instance-agent \
  /var/lib/ever-instance-agent/transcripts
stand_in() { echo "stand-in credential" >"$3"; chown "$2" "$3"; chmod "$1" "$3"; }
stand_in 0600 ever-agent:ever-agent /run/ever-instance-agent/tls/key.pem
stand_in 0640 ever-agent:ever-agent /etc/ever-instance-agent/config.toml
stand_in 0600 root:root /etc/ever-instance-agent/enroll/enroll.toml
stand_in 0600 ever-agent:ever-agent /srv/state/ia/state.sqlite
stand_in 0600 ever-agent:ever-agent /var/lib/ever-instance-agent/transcripts/ses_1
echo "the runtime's credentials, read as agent under the harness's unit and profile (each must be refused):"
# shellcheck disable=SC2016 # expanded by the program at the release's path
if : | bash /tools/agent-base/harness-sandbox.sh "${release}/ever-instance-agent" -c '
    read -r p </proc/self/attr/current || true; echo "  under the profile: ${p}"
    read_one=0
    for f in "$@"; do
      if cat -- "${f}" >/dev/null 2>&1; then echo "  READ: ${f}"; read_one=1; else echo "  refused: ${f}"; fi
    done
    exit "${read_one}"' ever-harness /run/ever-instance-agent/tls/key.pem /etc/ever-instance-agent/config.toml \
  /etc/ever-instance-agent/enroll/enroll.toml /srv/state/ia/state.sqlite \
  /var/lib/ever-instance-agent/transcripts/ses_1 2>&1 | cat; then
  echo "  none of them could be read"
else
  echo "  one of them could be read"
  code=1
fi
# The runtime as the supervisor's unit starts it: its user, NoNewPrivileges and the profile it names.
unit="${files}/systemd/ever-instance-agent.service"
setting() { sed -n "s/^$1=//p" "${unit}"; }
echo "the runtime as its unit starts it (User=$(setting User), NoNewPrivileges=$(setting NoNewPrivileges)," \
  "AppArmorProfile=$(setting AppArmorProfile)):"
under="$(: | systemd-run --wait --pipe --quiet --collect --expand-environment=no -p User="$(setting User)" \
  -p NoNewPrivileges="$(setting NoNewPrivileges)" -p AppArmorProfile="$(setting AppArmorProfile)" \
  "${release}/ever-instance-agent" -c "${own_label}" 2>&1)" || true
echo "  under the profile: ${under}"
[ "$(confining "${under}")" = ever-instance-agent ] || { echo "  not under the runtime's profile alone"; code=1; }
# What the runtime starts (its profile's header lists each with its caller). Under NoNewPrivileges a
# program its profile has no `ix` rule for is refused even in complain mode (egress's stand-in
# could not start `sleep`, exit 126). Each, found as the runtime finds it, must be a path the profile names
# and must start under the supervisor's unit settings. /usr/bin/true, which the runtime does not start, is
# the control: no rule, so refused with NoNewPrivileges and started without.
runtime_profile="${files}/apparmor/ever-instance-agent"
# starts <NoNewPrivileges> <program> <arg>...: the program's exit under the supervisor's unit settings
# (126: it could not be started).
starts() {
  local nnp="$1" rc=0
  shift
  # shellcheck disable=SC2016 # expanded by the program at the release's path
  : | systemd-run --wait --pipe --quiet --collect --expand-environment=no -p User="$(setting User)" \
    -p NoNewPrivileges="${nnp}" -p AppArmorProfile="$(setting AppArmorProfile)" \
    "${release}/ever-instance-agent" -c 'exec "$@" >/dev/null 2>&1' runtime "$@" >/dev/null 2>&1 || rc=$?
  echo "${rc}"
}
# The journal's cursor now, and the kernel's AppArmor lines after it. Not by counting dmesg's lines: once the
# ring buffer is full the count stands still (no line is printed that way).
cursor() { journalctl -n 1 --show-cursor -o cat 2>/dev/null | sed -n 's/^-- cursor: //p'; }
kernel_since() { journalctl --after-cursor="$1" -o cat 2>/dev/null | grep -E 'apparmor="[A-Z]+"' || true; }
echo "what the runtime starts, under the supervisor's unit settings (NoNewPrivileges=yes):"
seen="$(cursor)"
while read -r name args; do
  path="$(command -v "${name}" || true)"
  if [ -z "${path}" ]; then
    echo "  ${name}: not on this machine"
    continue
  fi
  real="$(readlink -f "${path}")"
  # shellcheck disable=SC2086 # the arguments are words
  rc="$(starts yes "${name}" ${args})"
  rule=no
  awk -v p="${real}" '$1 == p && ($2 == "ix," || $2 == "rix,") { f = 1 } END { exit !f }' \
    "${runtime_profile}" && rule=yes
  echo "  ${name} (${real}): rule ${rule}, exit ${rc}"
  if [ "${rule}" = no ] || [ "${rc}" = 126 ]; then code=1; fi
done <<'LIST'
systemctl --version
env --version
script --version
sh -c true
sudo --version
tmux -V
tailscale version
LIST
for harness in claude codex; do
  rc="$(starts yes "/usr/local/bin/${harness}" --version)"
  echo "  ${harness} --version ($(readlink -f "/usr/local/bin/${harness}")): exit ${rc}"
  [ "${rc}" = 0 ] || code=1
done
for nnp in yes no; do
  rc="$(starts "${nnp}" /usr/bin/true)"
  echo "  the control, /usr/bin/true ($(readlink -f /usr/bin/true)), NoNewPrivileges=${nnp}: exit ${rc}"
  if { [ "${nnp}" = yes ] && [ "${rc}" != 126 ]; } || { [ "${nnp}" = no ] && [ "${rc}" != 0 ]; }; then code=1; fi
done
echo "  the kernel's lines on starting a program under the runtime's profile:"
kernel_since "${seen}" | grep -E 'profile="ever-instance-agent' |
  grep -E 'operation="exec"|no new privs' |
  sed -E 's/^.*apparmor=/    apparmor=/; s/ (pid|fsuid|ouid)=[0-9]+//g; s/ comm="[^"]*"//' | sort | uniq -c || true
# The harness side: what harness-shim and the agent's commands start, under ever-harness. Its profile lets
# it start programs in /usr/bin, /usr/lib, /usr/local/bin, /opt/ever, the runtime's paths, the agent's home
# and the workspaces (a tool and a script in the home both start); /tmp it may read and write but
# not start from, and /usr/sbin it may not read. Only printed. In enforce mode the rule is: what
# it can read, it may start, except the runtime's own paths.
echo "the harness side: programs outside its profile's paths, under its unit's settings:"
install -d -o agent -g agent /home/agent/e2e-bin
install -o agent -g agent -m 0755 "$(readlink -f /usr/bin/true)" /home/agent/e2e-bin/tool
install -o agent -g agent -m 0755 "$(readlink -f /usr/bin/true)" /tmp/e2e-tool
printf '#!/bin/sh\nexit 0\n' >/home/agent/e2e-bin/script.sh
chown agent:agent /home/agent/e2e-bin/script.sh
chmod 0755 /home/agent/e2e-bin/script.sh
seen="$(cursor)"
for nnp in yes no; do
  for prog in /home/agent/e2e-bin/tool /home/agent/e2e-bin/script.sh /tmp/e2e-tool /usr/sbin/sysctl; do
    rc=0
    # shellcheck disable=SC2016 # expanded by the program at the release's path
    : | systemd-run --wait --pipe --quiet --collect --expand-environment=no -p User=agent \
      -p NoNewPrivileges="${nnp}" -p AppArmorProfile=ever-harness \
      "${release}/ever-instance-agent" -c 'exec "$@" >/dev/null 2>&1' harness "${prog}" --version \
      >/dev/null 2>&1 || rc=$?
    echo "  ${prog}, NoNewPrivileges=${nnp}: exit ${rc}"
  done
done
kernel_since "${seen}" | grep -E 'profile="ever-harness' |
  grep -E 'operation="exec"|no new privs' |
  sed -E 's/^.*apparmor=/    apparmor=/; s/ (pid|fsuid|ouid)=[0-9]+//g; s/ comm="[^"]*"//' | sort | uniq -c || true
rm -rf /home/agent/e2e-bin /tmp/e2e-tool
# The operator's attach is started by sudo, not by a unit: its rule names the profile (sudoers/operator).
# The same option here, in a rule for root and the program at the release's path.
option="$(grep -o 'APPARMOR_PROFILE=[^ ]*' "${files}/sudoers/operator" || true)"
echo "the runtime as the operator's sudo rule starts it (${option:-no profile named}):"
echo "root ALL=(ever-agent) ${option} NOPASSWD: ${release}/ever-instance-agent" >/etc/sudoers.d/e2e-attach
chmod 0440 /etc/sudoers.d/e2e-attach
if visudo -c -f "${files}/sudoers/operator" >/dev/null && visudo -c -f /etc/sudoers.d/e2e-attach >/dev/null; then
  under="$(sudo -n -u ever-agent "${release}/ever-instance-agent" -c "${own_label}" 2>&1)" || true
  echo "  under the profile: ${under}"
  [ "$(confining "${under}")" = ever-instance-agent ] || { echo "  not under the runtime's profile alone"; code=1; }
else
  echo "  sudo does not take the rule"
  code=1
fi
rm -f /etc/sudoers.d/e2e-attach
echo "  sudo: $(sudo --version 2>&1 | head -n 1)"
# The tests below find the machine as it was.
rm -rf "${made[@]}"
# Every AppArmor line about user namespaces and capabilities, then each other thing the harness's
# profile was asked for once (complain mode: what it would refuse once enforced).
journalctl -k -b -o cat | grep -E 'apparmor="[A-Z]+"' >"${out}/apparmor.txt" || true
# Counted, one line each: the full journal of the boot holds every line, where dmesg had lost some.
echo "AppArmor, user namespaces and capabilities (count, line):"
grep -E 'userns|capab' "${out}/apparmor.txt" |
  sed -E 's/^.*apparmor=/apparmor=/; s/ (pid|fsuid|ouid)=[0-9]+//g' | sort | uniq -c | sed 's/^/  /' ||
  echo "  none"
echo "AppArmor, the rest under ever-harness or the runtime's profile:"
grep -vE 'userns|capab' "${out}/apparmor.txt" | grep -E 'profile="[^"]*(ever-harness|ever-instance-agent)' |
  sed -E 's/^.*apparmor=/apparmor=/; s/ (pid|fsuid|ouid)=[0-9]+//g; s/ comm="[^"]*"//' |
  sort | uniq -c | sed 's/^/  /' || echo "  none"
for t in /target/debug/deps/*; do
  # shellcheck disable=SC2086 # the filter may hold several words
  runuser -u agent -- env HOME=/home/agent PATH=/usr/local/bin:/usr/bin:/bin \
    EVER_E2E_CLAUDE=/usr/local/bin/claude EVER_E2E_CODEX=/usr/local/bin/codex \
    EVER_E2E_NODE=/usr/local/bin/node EVER_E2E_BRIDGE=/tools/ever-cc-bridge/bridge.mjs \
    EVER_E2E_CODEX_SANDBOX=workspace-write EVER_E2E_ARTIFACTS="${out}/agent" \
    bash -c 'cd && exec "$@"' -- "${t}" --nocapture --test-threads=1 ${E2E_FILTER} || code=1
done
echo "tests ended with ${code} after $(cut -d' ' -f1 /proc/uptime) s" | tee -a "${out}/progress"
# Then the machine boots twice more with the image's units for the runtime (boot-check.sh): boot.sh starts
# it again for each "boot again" line in the progress file.
bash /tools/boot-check.sh setup
echo "boot again" >>"${out}/progress"
