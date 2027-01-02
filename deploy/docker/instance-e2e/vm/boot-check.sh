#!/usr/bin/env bash
# The machine boots twice more with the image's units for the runtime, as an agent machine boots.
#   1. /srv stays closed (the stand-in's unlock fails, as when the secrets edge does not answer): no unit that
#      uses /srv may start, a harness run may not either, and nothing may be written to the bare /srv (or to
#      the directories the volume's bind mounts cover) on the root disk, which is not encrypted.
#   2. /srv opens: the units start in order after apparmor.service, each under the profile it names.
# The volume's mount points are sealed as the image's last build step leaves them (seal-mount-points.sh): empty
# and immutable. With /srv closed, root's own writes to them are refused; with it open, the volume and the binds
# are mounted over them; unmounted again, they are as they were.
# Both: no ordering cycle at boot (systemd breaks one by dropping start jobs, apparmor.service's among them),
# and enroll, unlock and egress start under the runtime's profile, which attaches to no path.
#   boot-check.sh setup   end of inside.sh: the units, a stand-in for the runtime's binary, the unit for `check`
#   boot-check.sh check   each further boot, as that unit; writes the results and powers the machine off
set -Eeuo pipefail

files=/tools/agent-base/files
out=/out
release=/opt/ever-instance-agent/releases/e2e
state=/var/lib/e2e-boot
# What the bind mounts from the volume cover, besides /srv itself (sbin/ever-srv-binds).
bare=(/srv /home/agent /var/lib/ever-instance-agent)
# The directories seal-mount-points.sh makes immutable: the mount points, then the state directory that holds
# the last two.
sealed=(/srv /home/agent /var/lib/ever-instance-agent/transcripts /var/lib/ever-instance-agent/recordings
  /var/lib/ever-instance-agent)

# The profiles that confine a label, by name: its mode is left out, and so is `unconfined`. A unit with
# NoNewPrivileges runs under its profile stacked on `unconfined` (ever-harness//&unconfined), which
# mediates nothing more.
confining() {
  sed -E 's/ \([a-z]+\)$//; s#//&#\n#g' <<<"$1" | { grep -vx unconfined || true; } | paste -sd' ' -
}

# What is on the root disk at those paths: each entry, its type, size and time of change.
listing() {
  find "${bare[@]}" -xdev -printf '%p %y %s %C@\n' 2>/dev/null | sort || true
}

# The enrollment material, which enrollment consumes: each boot gets it anew.
deliver() {
  install -d -m 0755 /etc/ever-instance-agent
  install -d -m 0700 /etc/ever-instance-agent/enroll
  : >/etc/ever-instance-agent/enroll/enroll.toml
  chmod 0600 /etc/ever-instance-agent/enroll/enroll.toml
}

setup() {
  # As 60-ever-binaries.sh installs them, without the ones this machine has nothing for (nftables, the
  # egress seed, the Fleet node, the image's first boot).
  local unit
  for unit in ever-instance-agent.service ever-instance-agent-rollback.service ever-agent-enroll.service \
    ever-agent-enroll.path ever-srv-unlock.service srv.mount ever-srv-layout.service ever-srv-binds.service \
    ever-egress.service ever-harness@.service; do
    install -m 0644 "${files}/systemd/${unit}" /etc/systemd/system/
  done
  install -m 0755 "${files}/sbin/ever-srv-layout" "${files}/sbin/ever-srv-binds" /usr/local/sbin/
  install -d -m 0755 /usr/share/ever-agent-base/home-agent-skel /opt/ever-mcp
  cp -a /home/agent/. /usr/share/ever-agent-base/home-agent-skel/
  id ever-agent >/dev/null 2>&1 || useradd --system --no-create-home --shell /usr/sbin/nologin ever-agent
  id ever-egress >/dev/null 2>&1 || useradd --system --no-create-home --shell /usr/sbin/nologin ever-egress
  # As 90-cleanup.sh leaves them, once the skeleton holds /home/agent.
  bash /tools/agent-base/seal-mount-points.sh | sed 's/^/  /'
  # The data volume: a file the stand-in's unlock maps to /dev/mapper/srv on the boot that opens it.
  install -d "${state}"
  truncate -s 256M "${state}/srv.img"
  mkfs.ext4 -q -F "${state}/srv.img"
  echo closed >"${state}/phase"
  # The runtime's binary: a stand-in that says in its unit's journal which label the unit started it under,
  # and does what the next unit needs. Python, not a shell script, so that egress and the supervisor start
  # no other program, as the real binary for them does not: under NoNewPrivileges a program the runtime's
  # profile has no rule for is refused (egress's `exec sleep` ended with 126). inside.sh checks
  # that refusal on its own.
  install -d "${release}"
  cat >"${release}/ever-instance-agent" <<'STANDIN'
#!/usr/bin/python3
import os, socket, subprocess, sys, time

what = sys.argv[1] if len(sys.argv) > 1 else ""
with open("/proc/self/attr/current") as f:
    label = f.read().strip("\0\n ")
print(f"the runtime's stand-in, {what}, under: {label}", flush=True)
if what == "enroll":
    # The identity the unlock's condition looks for.
    try:
        os.remove("/etc/ever-instance-agent/enroll/enroll.toml")
    except FileNotFoundError:
        pass
    os.makedirs("/run/ever-instance-agent/tls", exist_ok=True)
    os.chmod("/run/ever-instance-agent", 0o751)
    os.chmod("/run/ever-instance-agent/tls", 0o755)
    open("/run/ever-instance-agent/tls/cert.pem", "w").close()
elif what == "unlock":
    with open("/var/lib/e2e-boot/phase") as f:
        if f.read().strip() != "open":
            print("the secrets edge does not answer: /srv stays closed", flush=True)
            sys.exit(1)
    # The unlock's unit has no NoNewPrivileges: it may start the device tools.
    def out(*argv):
        return subprocess.run(argv, check=True, capture_output=True, text=True).stdout.strip()
    loop = out("losetup", "--find", "--show", "/var/lib/e2e-boot/srv.img")
    out("dmsetup", "create", "srv", "--table", f"0 {out('blockdev', '--getsz', loop)} linear {loop} 0")
elif what == "run":
    # The supervisor's unit is Type=notify with a watchdog.
    a = os.environ["NOTIFY_SOCKET"]
    s = socket.socket(socket.AF_UNIX, socket.SOCK_DGRAM)
    try:
        s.connect("\0" + a[1:] if a.startswith("@") else a)
        s.sendall(b"READY=1")
    except OSError as e:
        # Who it is and what it sees, to tell file permissions from a security module.
        seen = []
        for p in (a, os.path.dirname(a)):
            try:
                st = os.stat(p)
                seen.append(f"{p} {oct(st.st_mode)} {st.st_uid}:{st.st_gid}")
            except OSError as e2:
                seen.append(f"{p} {e2}")
        print(f"the stand-in cannot tell systemd it is ready, at {a}: {e}; it runs as {os.getuid()}:{os.getgid()} "
              f"{os.getgroups()}; {'; '.join(seen)}; writable for it: {os.access(a, os.W_OK)}", flush=True)
        sys.exit(1)
    while True:
        time.sleep(20)
        s.sendall(b"WATCHDOG=1")
elif what == "egress":
    while True:
        time.sleep(3600)
STANDIN
  chmod 0755 "${release}/ever-instance-agent"
  ln -sf "${release}/ever-instance-agent" /usr/local/bin/ever-instance-agent
  deliver
  # What 60-ever-binaries.sh enables, of the units above.
  systemctl enable --quiet ever-agent-enroll.service ever-agent-enroll.path ever-srv-unlock.service srv.mount \
    ever-srv-layout.service ever-srv-binds.service ever-instance-agent.service ever-egress.service
  # The check runs once the units it looks at had their turn.
  cat >/etc/systemd/system/e2e-boot-check.service <<'UNIT'
[Unit]
Description=e2e: the runtime's units at boot
After=apparmor.service ever-agent-enroll.service ever-srv-unlock.service ever-egress.service srv.mount
After=ever-srv-binds.service ever-instance-agent.service

[Service]
Type=oneshot
ExecStartPre=/usr/bin/mount -o ro /dev/disk/by-id/virtio-tools /tools
ExecStart=/usr/bin/bash /tools/boot-check.sh check

[Install]
WantedBy=multi-user.target
UNIT
  systemctl enable --quiet e2e-boot-check.service
  listing >"${state}/bare-before"
}

finish() {
  echo "${code}" >"${out}/exit-code"
  tar -cf /dev/disk/by-id/virtio-results -C "${out}" .
  sync
  poweroff -f
}

# bare_and_sealed: each sealed directory is on the root disk (no mount over it), immutable, and, but for the
# state directory that holds two of them, empty.
bare_and_sealed() {
  local d attrs
  for d in "${sealed[@]}"; do
    attrs="$(lsattr -d "${d}" 2>&1 | cut -d' ' -f1)"
    if mountpoint -q "${d}"; then
      echo "  ${d}: STILL MOUNTED ($(findmnt -n -o SOURCE "${d}"))"
      code=1
    elif [[ "${attrs}" != *i* ]]; then
      echo "  ${d}: NOT IMMUTABLE (${attrs})"
      code=1
    elif [ "${d}" != /var/lib/ever-instance-agent ] && [ -n "$(find "${d}" -mindepth 1 -print -quit)" ]; then
      echo "  ${d}: NOT EMPTY ($(find "${d}" -mindepth 1 -maxdepth 1 -printf '%f ' | head -c 200))"
      code=1
    else
      echo "  ${d}: bare, immutable (${attrs})$([ "${d}" = /var/lib/ever-instance-agent ] || echo ', empty')"
    fi
  done
}

# A unit's state: active state, sub state, result, and its main process's exit status.
state_of() {
  local p
  for p in ActiveState SubState Result ExecMainStatus; do systemctl show -p "${p}" --value "$1"; done | paste -sd' ' -
}

# expect <unit> <state> <profile>: the unit's state, and the profile the stand-in says it ran under.
expect() {
  local unit="$1" want="$2" profile="$3" got journal under
  got="$(state_of "${unit}")"
  echo "${unit}: ${got} (should be ${want}), started at $(systemctl show -p ExecMainStartTimestampMonotonic \
    --value "${unit}") µs"
  if [ "${got}" != "${want}" ]; then
    code=1
    journalctl -b -u "${unit}" -o cat -n 8 | sed 's/^/  last: /' || true
  fi
  echo "  ordered after apparmor.service: $(systemctl list-dependencies --after --plain --no-legend "${unit}" |
    grep -c -w apparmor.service || true)"
  journal="$(journalctl -b -u "${unit}" -o cat)"
  grep -i -E "apparmor|stand-in|secrets edge" <<<"${journal}" | sed 's/^/  journal: /' || true
  if grep -q 'Failed to prepare AppArmor profile change' <<<"${journal}"; then code=1; fi
  under="$(sed -n 's/^the runtime.s stand-in, [a-z-]*, under: //p' <<<"${journal}" | tail -n 1)"
  if [ "$(confining "${under}")" != "${profile}" ]; then
    echo "  not under ${profile}: ${under:-it did not start}"
    code=1
  fi
}

# never_started <unit>...: the units did not start at this boot.
never_started() {
  local unit
  for unit in "$@"; do
    if [ "$(systemctl show -p InactiveExitTimestampMonotonic --value "${unit}")" = 0 ]; then
      echo "  ${unit}: did not start ($(state_of "${unit}"))"
    else
      echo "  ${unit}: STARTED ($(state_of "${unit}"))"
      code=1
    fi
  done
}

# notify_cases: why the supervisor's READY fails (EACCES on /run/systemd/notify, and no
# AppArmor line for it). Copies of its unit run the stand-in's `run`, each with one thing taken away: the
# profile, every setting that gives it a mount namespace of its own (Protect*, Private*, ReadWritePaths,
# RuntimeDirectory), or its user. Only printed; the result does not change.
notify_cases() {
  local name drop unit got
  echo "the supervisor's READY, in copies of its unit with one thing taken away:"
  install -d /run/systemd/system
  while read -r name drop; do
    unit="e2e-notify-${name}.service"
    sed -E -e '/^(OnFailure|Requires|After|ConditionPathExists|WantedBy)=/d' -e "/^(${drop})=/d" \
      -e 's#^ExecStart=.*#ExecStart=/usr/local/bin/ever-instance-agent run#' -e 's#^Restart=.*#Restart=no#' \
      -e 's#^\[Service\]$#[Service]\nTimeoutStartSec=15#' \
      /etc/systemd/system/ever-instance-agent.service >"/run/systemd/system/${unit}"
    systemctl daemon-reload
    systemctl start "${unit}" 2>/dev/null || true
    got="$(state_of "${unit}")"
    echo "  without ${drop//|/, }: ${got}"
    journalctl -b -u "${unit}" -o cat | grep -E 'stand-in' | sed 's/^/    /' || true
    systemctl stop "${unit}" 2>/dev/null || true
    rm -f "/run/systemd/system/${unit}"
  done <<'CASES'
none Nothing
profile AppArmorProfile
namespace Protect[A-Za-z]*|Private[A-Za-z]*|ReadWritePaths|RuntimeDirectory
user User|Group|SupplementaryGroups
profile-and-namespace AppArmorProfile|Protect[A-Za-z]*|Private[A-Za-z]*|ReadWritePaths|RuntimeDirectory
CASES
  systemctl daemon-reload
}

# harness <name>: starts a harness run's unit, as the supervisor does, and waits until it is over.
harness() {
  install -d -m 0755 /run/ever-instance-agent/runs
  systemctl start "ever-harness@$1.service" 2>&1 | sed 's/^/  systemctl: /' || true
  local tries=30
  while [ "${tries}" -gt 0 ] && [ "$(systemctl show -p ActiveState --value "ever-harness@$1.service")" = active ]; do
    tries=$((tries - 1))
    sleep 1
  done
}

check() {
  exec >/dev/ttyS0 2>&1
  # The first boot's result stands unless something here fails.
  code="$(cat "${out}/exit-code" 2>/dev/null || echo 1)"
  trap finish EXIT
  trap 'code=1; echo "boot-check.sh: line ${LINENO} failed" | tee -a "${out}/progress"' ERR
  local phase changed line d refused m
  phase="$(cat "${state}/phase")"
  echo "another boot, /srv ${phase}, $(date -u +%FT%TZ)" | tee -a "${out}/progress"
  echo "ordering cycles systemd broke at this boot:"
  if journalctl -b -o cat | grep -E 'ordering cycle' | sed 's/^/  /' | grep .; then code=1; else echo "  none"; fi
  echo "apparmor.service: $(state_of apparmor.service), ended at $(systemctl show -p \
    ExecMainExitTimestampMonotonic --value apparmor.service) µs"
  echo "  our profiles in the kernel: $({ grep -oE '^ever-(harness|instance-agent) \([a-z]+\)' \
    /sys/kernel/security/apparmor/profiles || true; } | paste -sd',' -)"
  if [ "$(systemctl show -p ActiveState --value apparmor.service)" != active ] ||
    [ "$(systemctl show -p Result --value apparmor.service)" != success ]; then
    code=1
  fi
  expect ever-agent-enroll.service "inactive dead success 0" ever-instance-agent
  expect ever-egress.service "active running success 0" ever-instance-agent
  case "${phase}" in
    closed)
      expect ever-srv-unlock.service "failed failed exit-code 1" ever-instance-agent
      echo "with /srv closed, the units that use it:"
      never_started srv.mount ever-srv-layout.service ever-srv-binds.service ever-instance-agent.service
      echo "a harness run, started as the supervisor starts one:"
      harness e2e-closed
      never_started ever-harness@e2e-closed.service
      echo "the bare /srv, /home/agent and /var/lib/ever-instance-agent on the root disk:"
      changed="$(listing | diff "${state}/bare-before" - || true)"
      if [ -n "${changed}" ]; then
        while IFS= read -r line; do echo "  ${line}"; done <<<"${changed}"
        echo "  written to while /srv was closed"
        code=1
      else
        echo "  as before this boot"
      fi
      echo "the volume's mount points on the root disk:"
      bare_and_sealed
      echo "root writing to each of them (each must be refused: they are immutable):"
      # The shell opens the file itself: GNU touch hides an EPERM behind "No such file or directory".
      for d in "${sealed[@]}"; do
        if refused="$({ : >"${d}/.e2e-probe"; } 2>&1)"; then
          echo "  WRITTEN: ${d}"
          rm -f "${d}/.e2e-probe"
          code=1
        elif grep -q 'Operation not permitted' <<<"${refused}"; then
          echo "  refused: ${d}"
        else
          echo "  refused, not for its attribute: ${refused}"
          code=1
        fi
      done
      # The state the image's own tests run in at its last build step (90-cleanup.sh): no volume, the mount
      # points sealed. IT-03 starts the harness's sandbox there under the unit's settings and profile, its
      # work below /run and its home sealed. Pipes, not the console, as a harness gets (inside.sh).
      echo "the image's test IT-03 in that state (the harness's sandbox, under its unit and profile):"
      for network in true false; do
        if : | bash /tools/agent-base/harness-sandbox.sh codex sandbox -c 'sandbox_mode="workspace-write"' \
          -c "sandbox_workspace_write.network_access=${network}" -- true 2>&1 | sed 's/^/    /'; then
          echo "  network ${network}: the sandbox started"
        else
          echo "  network ${network}: REFUSED"
          code=1
        fi
      done
      # The next boot opens /srv. The path unit would start enrollment at once on the new material.
      echo open >"${state}/phase"
      systemctl stop ever-agent-enroll.path
      deliver
      echo "boot again" >>"${out}/progress"
      ;;
    open)
      expect ever-srv-unlock.service "active exited success 0" ever-instance-agent
      echo "srv.mount: $(state_of srv.mount), /srv from $(findmnt -n -o SOURCE /srv || echo nothing)"
      [ "$(findmnt -n -o SOURCE /srv || true)" = /dev/mapper/srv ] || code=1
      echo "ever-srv-layout.service: $(state_of ever-srv-layout.service)"
      echo "ever-srv-binds.service: $(state_of ever-srv-binds.service), mounted over the immutable directories:"
      for m in /home/agent /var/lib/ever-instance-agent/transcripts /var/lib/ever-instance-agent/recordings; do
        echo "  ${m} from $(findmnt -n -o SOURCE "${m}" || echo the root disk)"
        mountpoint -q "${m}" || code=1
      done
      expect ever-instance-agent.service "active running success 0" ever-instance-agent
      echo "a harness run, started as the supervisor starts one:"
      harness e2e-open
      expect ever-harness@e2e-open.service "inactive dead success 0" ever-harness
      notify_cases
      # It empties /home/agent, which is the volume's here: it must refuse, and leave the home alone.
      echo "seal-mount-points.sh with the volume mounted (it must refuse):"
      if refused="$(bash /tools/agent-base/seal-mount-points.sh 2>&1)"; then
        echo "  SEALED"
        code=1
      elif grep -q 'is mounted' <<<"${refused}" && [ -e /home/agent/.ever-seeded ]; then
        echo "  refused: ${refused}"
      else
        echo "  refused for another reason, or the home is gone: ${refused}"
        code=1
      fi
      echo "with the volume closed again (its units stopped, the binds and /srv unmounted):"
      systemctl stop ever-instance-agent.service ever-srv-binds.service srv.mount 2>&1 |
        sed 's/^/  systemctl: /' || true
      bare_and_sealed
      echo finished >"${state}/phase"
      ;;
    *) echo "nothing more to check at this boot" ;;
  esac
  # Every line, not only exec: a refusal the kernel makes in complain mode too (a failed name lookup, say)
  # shows only here. From the journal, not dmesg: the ring buffer may have dropped this boot's first lines.
  echo "the kernel's AppArmor lines at this boot for our profiles (count, line):"
  journalctl -k -b -o cat | grep -E 'apparmor="[A-Z]+"' | grep -E 'ever-(instance-agent|harness)' |
    sed -E 's/^.*apparmor=/apparmor=/; s/ (pid|fsuid|ouid)=[0-9]+//g; s/ comm="[^"]*"//' |
    sort | uniq -c | sort -rn | awk 'NR <= 150' | sed 's/^/  /' || echo "  none"
  echo "systemd-analyze verify of the units:"
  systemd-analyze verify --man=no ever-agent-enroll.service ever-srv-unlock.service srv.mount \
    ever-egress.service ever-instance-agent.service ever-instance-agent-rollback.service \
    ever-harness@verify.service 2>&1 | grep -v -E 'not found|not executable|No such file' | sed 's/^/  /' ||
    echo "  nothing to say"
  echo "this boot ended with ${code}" | tee -a "${out}/progress"
}

case "${1:-}" in
  setup) setup ;;
  check) check ;;
  *) echo "usage: $0 setup|check" >&2; exit 64 ;;
esac
