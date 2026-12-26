#!/usr/bin/env bash
# shellcheck disable=SC2329  # test doubles are resolved by imported functions

set -euo pipefail

repository="$(dirname "$(dirname "$(readlink -f "${BASH_SOURCE[0]}")")")"
test_tmp="$(mktemp -d)"
export VIRTDEV_HOME="${test_tmp}/home"
qmp_listener_pid=""
stubborn_pid=""
cleanup() {
  if [[ "${stubborn_pid}" =~ ^[0-9]+$ ]]; then
    kill -KILL "${stubborn_pid}" 2>/dev/null || true
  fi
  if [[ -n "${qmp_listener_pid}" ]]; then
    kill "${qmp_listener_pid}" 2>/dev/null || true
    wait "${qmp_listener_pid}" 2>/dev/null || true
  fi
  rm -rf -- "${test_tmp}"
}
trap cleanup EXIT

# shellcheck disable=SC1090,SC1091
source "${repository}/lib/virtdev/import"
import ssh
import qmp

client_key="${test_tmp}/client-key"
printf 'test key\n' > "${client_key}"
chmod 600 "${client_key}"
mkdir -p "${VIRTDEV_HOME}/projects/probe"
printf 'ssh-host-identity=1\n' > "${VIRTDEV_HOME}/projects/probe/guest-contract"
# shellcheck disable=SC1090
source "${repository}/tests/support/store.bash"
fixture_identity probe
fixture_endpoint probe

fixture_bin="${test_tmp}/bin"
ssh_args="${test_tmp}/ssh.args"
mkdir "${fixture_bin}"
ln -s "${repository}/tests/fixtures/systemctl" "${fixture_bin}/systemctl"
export PATH="${fixture_bin}:${PATH}"
# shellcheck disable=SC2016  # expanded by the generated fixture at execution
printf '%s\n' \
  '#!/usr/bin/env bash' \
  'printf '\''%s\n'\'' "$@" > "${SSH_PROBE_ARGS:?}"' \
  'sleep 30' > "${fixture_bin}/ssh"
chmod +x "${fixture_bin}/ssh"

export SSH_PROBE_ARGS="${ssh_args}"
# Start the one-second case at a full monotonic tick. Otherwise preparing
# the key can legitimately consume the entire partial first second.
tick=${BASH_MONOSECONDS}
while (( BASH_MONOSECONDS == tick )); do sleep 0.01; done
started=${BASH_MONOSECONDS}
status=0
SYSTEMCTL_ACTIVE_STATE=active \
  ssh_poll_until_ready probe "${client_key}" 2222 virtdev-test 1 || status=$?
elapsed=$(( BASH_MONOSECONDS - started ))

if (( status != 1 || elapsed > 2 )); then
  printf 'one-second SSH poll returned %d after %d seconds\n' \
    "${status}" "${elapsed}" >&2
  exit 1
fi
if [[ ! -s "${ssh_args}" ]] \
    || ! grep -Fxq 'ConnectTimeout=1' "${ssh_args}"; then
  printf 'SSH probe did not inherit the one-second outer budget\n' >&2
  exit 1
fi

# Reuse identity preparation across attempts, and reject a changed launch
# even if the replacement advertises the very same loopback port.
export PROBE_COUNT="${test_tmp}/count" KEY_COUNT="${test_tmp}/key-count"
export SYSTEMCTL_DESCRIPTION_FILE="${test_tmp}/description"
printf '%s %032d\n' "$(machine_owner probe)" 1 > "${SYSTEMCTL_DESCRIPTION_FILE}"
cat > "${fixture_bin}/ssh-keygen" <<'SCRIPT'
#!/usr/bin/env bash
echo key >> "$KEY_COUNT"
exec /usr/bin/ssh-keygen "$@"
SCRIPT
chmod +x "${fixture_bin}/ssh-keygen"
cat > "${fixture_bin}/ssh" <<'SCRIPT'
#!/usr/bin/env bash
echo probe >> "$PROBE_COUNT"
[[ "$(wc -l < "$PROBE_COUNT")" -gt 1 ]] || exit 255
sed -i 's/1$/2/' "$SYSTEMCTL_DESCRIPTION_FILE"
SCRIPT
sleep() { :; }
status=0
SYSTEMCTL_ACTIVE_STATE=active \
  ssh_poll_until_ready probe "${client_key}" 2222 virtdev-probe 6 || status=$?
[[ "${status}" == 3 && "${VIRTDEV_SSH_POLL_STATE}" == changed ]]
[[ "$(wc -l < "${PROBE_COUNT}")" == 2 && "$(wc -l < "${KEY_COUNT}")" == 1 ]]
unset -f sleep
unset SYSTEMCTL_DESCRIPTION_FILE

status=0
started=${BASH_MONOSECONDS}
SYSTEMCTL_ACTIVE_STATE=active \
SYSTEMCTL_SHOW_DELAY=5 \
  ssh_poll_until_ready probe "${client_key}" 2222 virtdev-test 1 || status=$?
elapsed=$(( BASH_MONOSECONDS - started ))
if (( status != 1 || elapsed > 3 )) \
    || [[ "${VIRTDEV_SSH_POLL_STATE}" != timeout ]]; then
  printf 'stalled SSH unit query returned %d/%s after %ds\n' \
    "${status}" "${VIRTDEV_SSH_POLL_STATE}" "${elapsed}" >&2
  exit 1
fi

# A VM entering shutdown during the authenticated probe is no longer ready.
(
  export SYSTEMCTL_ACTIVE_SEQUENCE_FILE="${test_tmp}/during-probe"
  printf 'active\ndeactivating\n' > "${SYSTEMCTL_ACTIVE_SEQUENCE_FILE}"
  printf '#!/bin/sh\nexit 0\n' > "${fixture_bin}/ssh"
  status=0
  ssh_poll_until_ready probe "${client_key}" 2222 virtdev-probe 5 || status=$?
  [[ "${status}" == 2 && "${VIRTDEV_SSH_POLL_STATE}" == nonterminal ]]

  printf 'active\ndeactivating\n' > "${SYSTEMCTL_ACTIVE_SEQUENCE_FILE}"
  status=0
  VIRTDEV_SSH_KEY="${client_key}" VIRTDEV_WAIT_TIMEOUT=5 \
    "${repository}/bin/virtdev-wait" probe 2>"${test_tmp}/transition" || status=$?
  [[ "${status}" == 6 ]]
  grep -Fq 'virtdev status -- probe' "${test_tmp}/transition"
  [[ "$(< "${test_tmp}/transition")" != *'exited'* ]]
)

# A slow final owner lookup is a timeout even after a successful SSH probe.
(
  export RECHECK="${test_tmp}/recheck" FIXTURE_MANAGER="${repository}/tests/fixtures/systemctl"
  rm -- "${fixture_bin}/systemctl"
  cat > "${fixture_bin}/systemctl" <<'MANAGER'
#!/usr/bin/env bash
if [[ -e "$RECHECK" && "$*" == *--property=Description* ]]; then
  echo checking > "$RECHECK"
  sleep 10
fi
exec "$FIXTURE_MANAGER" "$@"
MANAGER
  chmod +x "${fixture_bin}/systemctl"
  # shellcheck disable=SC2016
  printf '%s\n' '#!/bin/sh' 'touch "$RECHECK"' > "${fixture_bin}/ssh"
  status=0
  SYSTEMCTL_ACTIVE_STATE=active \
    ssh_poll_until_ready probe "${client_key}" 2222 virtdev-probe 2 || status=$?
  [[ -s "${RECHECK}" && "${status}" == 1 && "${VIRTDEV_SSH_POLL_STATE}" == timeout ]]
)

qmp_sock="${test_tmp}/qmp.sock"
/usr/bin/socat UNIX-LISTEN:"${qmp_sock}",fork EXEC:/bin/true >/dev/null 2>&1 &
qmp_listener_pid=$!
for (( attempt = 0; attempt < 100; ++attempt )); do
  [[ -S "${qmp_sock}" ]] && break
  sleep 0.01
done
if [[ ! -S "${qmp_sock}" ]]; then
  printf 'failed to create QMP test socket\n' >&2
  exit 1
fi

stubborn_bin="${test_tmp}/stubborn-bin"
stubborn_pid_file="${test_tmp}/stubborn.pid"
mkdir "${stubborn_bin}"
# shellcheck disable=SC2016  # expanded by the generated fixture
printf '%s\n' \
  '#!/usr/bin/env bash' \
  'printf "%s\n" "${BASHPID}" > "${QMP_STUBBORN_PID_FILE:?}"' \
  'trap "" TERM' \
  'exec sleep 30' \
  > "${stubborn_bin}/socat"
chmod 0755 "${stubborn_bin}/socat"
status=0
started=${BASH_MONOSECONDS}
PATH="${stubborn_bin}:${fixture_bin}:${PATH}" \
QMP_STUBBORN_PID_FILE="${stubborn_pid_file}" \
  _qmp_exchange "${qmp_sock}" 1 virtdev-stubborn \
    '{"execute":"query-status","id":"virtdev-stubborn"}' \
    >/dev/null || status=$?
elapsed=$(( BASH_MONOSECONDS - started ))
stubborn_pid="$(< "${stubborn_pid_file}")"
if (( status != 1 || elapsed > 3 )) \
    || kill -0 "${stubborn_pid}" 2>/dev/null; then
  printf 'stubborn QMP client was not killed/reaped (status %d, %ds)\n' \
    "${status}" "${elapsed}" >&2
  exit 1
fi
stubborn_pid=''

qmp_timeout="${test_tmp}/qmp.timeout"
qmp_poll_sleep="${test_tmp}/qmp.sleep"
_qmp_exchange() {
  printf '%s\n' "${2}" > "${qmp_timeout}"
  command sleep "${2}"
  return 1
}
sleep() {
  : > "${qmp_poll_sleep}"
  command sleep "$@"
}

started=${BASH_MONOSECONDS}
status=0
SYSTEMCTL_ACTIVE_STATE=active qmp_query_running "${qmp_sock}" 1 || status=$?
elapsed=$(( BASH_MONOSECONDS - started ))
if (( status != 1 || elapsed > 2 )) || [[ ! -s "${qmp_timeout}" ]]; then
  printf 'one-second QMP poll did not complete inside its outer budget\n' >&2
  exit 1
fi
if [[ "$(< "${qmp_timeout}")" != 1 || -e "${qmp_poll_sleep}" ]]; then
  printf 'one-second QMP poll returned %d after %d seconds (probe %s)\n' \
    "${status}" "${elapsed}" "$(< "${qmp_timeout}")" >&2
  exit 1
fi

printf 'ok - SSH probes and retries stay inside their outer deadline\n'
printf 'ok - QMP launch probes stay inside their outer deadline\n'
printf 'ok - stalled manager queries and QMP client reaping stay bounded\n'
