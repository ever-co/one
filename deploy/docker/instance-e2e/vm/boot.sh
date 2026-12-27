#!/usr/bin/env bash
# Starts the machine of the agent runtime's e2e, shows its console and ends as its tests ended. The machine
# boots again as often as the boots before asked (boot-check.sh): the runtime's units at boot.
# /target/e2e-vm holds what ../run.sh built, /out gets what the tests leave.
set -euo pipefail

[ -c /dev/kvm ] || { echo "no /dev/kvm on this host" >&2; exit 1; }
work="$(mktemp -d)"
cd "${work}"

qemu-img create -q -f qcow2 -b /base.img -F qcow2 system.qcow2 20G
truncate -s 2G tests.img
mke2fs -q -t ext4 -d /target/e2e-vm tests.img
truncate -s 256M results.img

# Two ways out of cloud-init's first boot: the script ends the machine itself, or the timeout below does.
# The script writes to the serial console. The login prompt there must be gone first: each time it starts,
# systemd hangs up whoever has the console open, and a script whose output is cut ends at its next line.
printf 'instance-id: e2e\nlocal-hostname: ag-e2e\n' >meta-data
cat >user-data <<'YAML'
#cloud-config
runcmd:
  - [bash, -c, "systemctl mask --now serial-getty@ttyS0.service && mkdir /tools && mount -o ro /dev/disk/by-id/virtio-tools /tools && exec bash /tools/inside.sh"]
YAML
printf 'E2E_FILTER=%q\n' "${E2E_FILTER:-}" >seed.env
genisoimage -quiet -output seed.iso -volid cidata -joliet -rock user-data meta-data seed.env

# disk <file> <name> <format> [<more of the drive>] [<more of the device>]
disk() { echo "-drive file=$1,if=none,id=$2,format=$3${4:-} -device virtio-blk-pci,drive=$2,serial=$2${5:-}"; }
# machine <seconds>: one boot of the machine, until it powers off or the time is up.
machine() {
  # shellcheck disable=SC2046 # the words of `disk` are options
  timeout "$1" qemu-system-x86_64 -accel kvm -cpu host -smp "${VM_CPUS:-4}" -m "${VM_MEMORY_MIB:-8192}" \
    -display none -monitor none -serial stdio -no-reboot -nic user,model=virtio-net-pci \
    $(disk system.qcow2 system qcow2 "" ,bootindex=1) \
    $(disk /tools.img tools raw ,readonly=on) \
    $(disk tests.img tests raw ,readonly=on) \
    $(disk results.img results raw) \
    -drive file=seed.iso,media=cdrom,readonly=on </dev/null | sed -u 's/\r$//'
}
machine 3000

mkdir -p /out
tar -xf results.img -C /out || { echo "the machine ended without results" >&2; exit 1; }
# Each "boot again" line in the progress file asks for one more boot (boot-check.sh), three at most.
boots=0
while [ "$(grep -cx 'boot again' /out/progress 2>/dev/null || true)" -gt "${boots}" ] && [ "${boots}" -lt 3 ]; do
  boots=$((boots + 1))
  echo "the machine boots again (${boots}), with the runtime's units:"
  machine 900 || echo "boot ${boots} did not end by itself"
  tar -xf results.img -C /out || { echo "boot ${boots} left no results" >&2; exit 1; }
  if [ "$(grep -c '^another boot' /out/progress || true)" -lt "${boots}" ]; then
    echo "the check of boot ${boots} did not run" >&2
    echo 1 >/out/exit-code
    break
  fi
done
echo "how far the script in the machine got:"
sed 's/^/  /' /out/progress 2>/dev/null || echo "  (it left no progress)"
exit "$(cat /out/exit-code)"
