#!/usr/bin/env bash
# seal-mount-points: the directories the data volume is mounted over, empty and immutable on the root
# disk (chattr +i). srv.mount mounts /srv over its bare directory, and ever-srv-binds mounts /home/agent
# and the runtime's transcripts and recordings from /srv over theirs; a mount over an immutable directory
# is allowed. Anything that writes to one of them while /srv is closed gets EPERM instead of writing to the
# root disk, which is not encrypted. The runtime's state directory, which holds the two last ones, is made
# here with its owner and mode and is immutable too; ever-srv-binds makes it only when it is missing.
#
# Run as root by the image's last build step (90-cleanup.sh, before the image tests), after
# 60-ever-binaries.sh copied /home/agent to the skeleton that ever-srv-layout seeds the volume from: the
# image's own /home/agent is emptied here. Also run by the e2e boot check (instance-e2e/vm/boot-check.sh).
# The VM profile only: the sandbox has no /srv and no units, and an OCI layer keeps no file attributes.
# Never with the volume mounted: what is emptied here would then be the agent's own home. It refuses that.
set -euo pipefail

state=/var/lib/ever-instance-agent
leaves=("${state}/transcripts" "${state}/recordings")
sealed=(/srv /home/agent "${leaves[@]}" "${state}")

fail() {
  echo "seal-mount-points: $*" >&2
  exit 1
}

for d in "${sealed[@]}"; do
  if mountpoint -q "${d}"; then
    fail "${d} is mounted: this is for the bare directories on the root disk"
  fi
done
[[ -d /usr/share/ever-agent-base/home-agent-skel ]] ||
  fail "no /home/agent skeleton: it is copied first (60-ever-binaries.sh), or the home is lost"
# Again from an image that has them already (a rebuild of this step): attributes first, then the rest.
chattr -i "${sealed[@]}" 2>/dev/null || true

# Made as ever-srv-binds made them at boot until now (install -d, then mkdir -p).
install -d -m 0700 -o ever-agent -g ever-agent "${state}"
install -d -m 0755 -o root -g root "${leaves[@]}"
find /home/agent -mindepth 1 -delete

# A mount point holds nothing of its own: what is there would be hidden by the volume, or read while
# /srv is closed.
for d in /srv /home/agent "${leaves[@]}"; do
  [[ -z "$(find "${d}" -mindepth 1 -print -quit)" ]] || fail "${d} is not empty: $(find "${d}" -mindepth 1 -maxdepth 1 -printf '%f ' | head -c 200)"
done
extra="$(find "${state}" -mindepth 1 -maxdepth 1 ! -path "${leaves[0]}" ! -path "${leaves[1]}" -print -quit)"
[[ -z "${extra}" ]] || fail "${state} holds more than its two mount points: ${extra}"

chattr +i "${sealed[@]}"
for d in "${sealed[@]}"; do
  lsattr -d "${d}" | grep -qE '^[^ ]*i[^ ]* ' || fail "${d} is not immutable"
  echo "sealed ${d} ($(stat -c '%A %U:%G' "${d}"))"
done
