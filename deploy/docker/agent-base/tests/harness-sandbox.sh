#!/usr/bin/env bash
# Runs the command given here the way a harness runs on this machine: as a unit of its own, as `agent`,
# with what ever-harness@.service sets. Run as root.
#
# The harness starts every command in a sandbox of its own. A setting of the machine or of the unit can
# stop that one alone, and then everything else still looks well: the version, the start, the login.
set -euo pipefail

unit="${HARNESS_UNIT:-/etc/systemd/system/ever-harness@.service}"
# HARNESS_NO_PROFILE=1: every setting of the unit but its AppArmor profile, to compare with.
skip='Type|ExecStart|ReadWritePaths'
[ "${HARNESS_NO_PROFILE:-}" = 1 ] && skip="${skip}|AppArmorProfile"
set_by_unit=()
while IFS= read -r line; do
  set_by_unit+=(-p "${line}")
done < <(sed -n '/^\[Service\]/,/^\[/p' "${unit}" | grep -E '^[A-Z][A-Za-z]+=' |
  grep -Ev "^(${skip})=")
[ "${#set_by_unit[@]}" -gt 0 ] || { echo "no settings in ${unit}" >&2; exit 1; }

# The data volume (/srv) is not there before the first boot, so the run writes below /home/agent only.
work="$(mktemp -d /home/agent/.sandbox-check.XXXXXX)"
trap 'rm -rf "${work}"' EXIT
chown agent:agent "${work}"
# --expand-environment=no: the command as given. systemd would otherwise put its own values (empty ones
# too) for every $NAME and ${NAME} in it, as the harness's own command line never gets.
systemd-run --wait --pipe --quiet --collect --expand-environment=no "${set_by_unit[@]}" \
  -p ReadWritePaths=/home/agent \
  -p WorkingDirectory="${work}" --setenv=HOME=/home/agent --setenv=CODEX_HOME="${work}" \
  --setenv=PATH=/opt/ever/node/bin:/opt/ever/npm-global/bin:/usr/local/bin:/usr/bin:/bin /usr/bin/env "$@"
