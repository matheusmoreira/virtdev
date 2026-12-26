#!/usr/bin/env bash
# shellcheck disable=SC2154  # imported runtime/lifecycle constants
set -euo pipefail
repository="$(dirname "$(dirname "$(readlink -f "${BASH_SOURCE[0]}")")")"
if ! systemctl --user show-environment &>/dev/null; then
  printf 'skip - network lifecycle requires a user systemd manager\n'
  exit 0
fi
# shellcheck disable=SC2016  # Exercise literal dollar signs across systemd ExecStart.
scratch="$(mktemp -d --tmpdir 'vdn.$literal.XXXXXXXX')"
export VIRTDEV_HOME="${scratch}"
project="netcheck${scratch##*.}"
unit="virtdev-${project}"
runtime="${scratch}/projects/${project}"
(umask 077; mkdir -p "${runtime}")
config_root="${scratch}/custom config"
mkdir -p "${config_root}/virtdev/zones"
printf 'base none\nport 54321 tcp\nport 5353 udp\n' > "${config_root}/virtdev/zones/probe"
# shellcheck disable=SC1090
source "${repository}/lib/virtdev/import"
import lifecycle machine
# shellcheck disable=SC2329  # EXIT trap
cleanup() {
  if lifecycle_stop_and_clean "${unit}" "${runtime}" 5; then
    systemctl --user reset-failed "${unit}" &>/dev/null || true
    rm -rf -- "${scratch}"
  else
    printf >&2 'Network lifecycle fixture retained at %s\n' "${scratch}"
  fi
}
trap cleanup EXIT
port="$(python3 -c 'import socket; s=socket.socket(); s.bind(("127.0.0.1",0)); print(s.getsockname()[1])')"
systemd-run --quiet --user --unit="${unit}" \
  --description="$(machine_owner "${project}") 11111111111111111111111111111111" \
  --expand-environment=no --setenv="XDG_CONFIG_HOME=${config_root}" \
  --property=MemoryMax=64M --property=MemorySwapMax=0 --property=TimeoutStopSec=5 \
  -- "${repository}/libexec/virtdev/virtdev-netexec" --runtime-dir "${runtime}" \
  --zone probe --forward "${port}" -- /usr/bin/python3 -B "${repository}/tests/network_control_peer.py" "${runtime}"
lifecycle_wait_ready "${unit}" "${runtime}" 5 5
runtime_network_ready "${runtime}"
# A mismatched port cannot publish a misleading SSH endpoint.
if lifecycle_publish_ready "${runtime}" 2222; then exit 1; fi
[[ ! -e "${runtime}/port" ]]
lifecycle_publish_ready "${runtime}" "${port}"
[[ "$(< "${runtime}/port")" == "${port}" ]]
[[ "$("${repository}/bin/virtdev-status" "${project}")" == running ]]
qemu_pid="$("${repository}/bin/virtdev-pid" "${project}")"
owner="$(systemctl --user show "${unit}" --property=ExecMainPID --value)"
[[ "${qemu_pid}" != "${owner}" ]]
[[ "$(ps -o ppid= -p "${qemu_pid}" | tr -d ' ')" == "${owner}" ]]
mapfile -d '' -t qemu_argv < "/proc/${qemu_pid}/cmdline"
[[ " ${qemu_argv[*]} " == *" ${repository}/tests/network_control_peer.py "* ]]
read -r _ _ backend_pid _ _ < "${runtime}/network.state"
mapfile -d '' -t backend_argv < "/proc/${backend_pid}/cmdline"
[[ " ${backend_argv[*]} " == *' --zone=none '* \
  && " ${backend_argv[*]} " == *' --host-port=54321:tcp '* \
  && " ${backend_argv[*]} " == *' --host-port=5353:udp '* ]]
kill -KILL "${backend_pid}"
for _ in {1..100}; do
  runtime_network_ready "${runtime}" || break
  sleep 0.02
done
[[ "$(systemctl --user is-active "${unit}")" == active ]]
[[ "$("${repository}/bin/virtdev-status" "${project}")" == running-offline ]]
if "${repository}/bin/virtdev-port" "${project}" 2>/dev/null; then exit 1; fi
[[ "$("${repository}/bin/virtdev-pid" "${project}")" == "${qemu_pid}" ]]
qmp_query_running_once "${runtime}/qmp.sock" 2
lifecycle_stop_and_clean "${unit}" "${runtime}" 5
[[ ! -e "${runtime}/network.sock" && ! -e "${runtime}/network.state" ]]
[[ ! -e "${runtime}/qemu.state" ]]
printf 'ok - real systemd/QMP readiness, backend death, offline status and terminal cleanup\n'
printf 'ok - service uses the caller configuration root and preserves literal dollar paths\n'
